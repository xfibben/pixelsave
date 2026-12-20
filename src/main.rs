mod config;
mod db;
mod downloader;
mod media;
mod proxy;
mod web;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use tokio::{fs, net::TcpListener, signal::unix::SignalKind, sync::Notify};
use url::Url;

use crate::{
    config::Config,
    db::{ClaimedJob, Db, FinishedFile},
    downloader::Downloader,
};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,chromiumoxide=error".into()),
        )
        .init();

    let config = Arc::new(Config::from_env()?);
    let files = config.data_dir.join("files");
    let temp = config.data_dir.join("tmp");
    let _ = fs::remove_dir_all(&temp).await;
    for dir in [&files, &temp] {
        fs::create_dir_all(dir).await.with_context(|| format!("no se puede escribir en {}", dir.display()))?;
    }

    let db = Db::open(&config.data_dir.join("pixelsave.db"))?;
    db.recover_interrupted()?;

    let proxy = proxy::start(config.clone()).await?;
    let downloader = Arc::new(Downloader::new(config.clone(), proxy)?);
    let queue = Arc::new(Notify::new());

    for _ in 0..config.workers {
        tokio::spawn(work(db.clone(), downloader.clone(), queue.clone(), temp.clone(), files.clone()));
    }
    tokio::spawn(purge_expired(db.clone(), config.retention, files.clone()));
    tokio::spawn(update_ytdlp());

    let listener = TcpListener::bind(("0.0.0.0", config.port)).await?;
    tracing::info!("PixelSave escuchando en el puerto {}", config.port);
    axum::serve(listener, web::router(db, queue, files, config.gtm_id.as_deref(), config.public_url.clone()))
        .with_graceful_shutdown(async {
            let mut terminate = tokio::signal::unix::signal(SignalKind::terminate()).expect("SIGTERM");
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        })
        .await?;
    Ok(())
}

async fn purge_expired(db: Db, retention: chrono::Duration, files: PathBuf) {
    loop {
        match db.purge_before(Utc::now() - retention) {
            Ok(ids) => {
                for id in ids {
                    let _ = fs::remove_file(files.join(id)).await;
                }
            }
            Err(error) => tracing::error!("no se pudieron purgar los trabajos: {error}"),
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

/// YouTube cambia a menudo y solo la ultima version de yt-dlp le sigue el paso.
async fn update_ytdlp() {
    loop {
        match tokio::process::Command::new("yt-dlp").arg("-U").output().await {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout);
                tracing::info!("yt-dlp: {}", text.lines().last().unwrap_or_default());
            }
            Err(error) => tracing::warn!("no se pudo actualizar yt-dlp: {error}"),
        }
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    }
}

async fn work(db: Db, downloader: Arc<Downloader>, queue: Arc<Notify>, temp: PathBuf, files: PathBuf) {
    loop {
        let job = match db.claim_next() {
            Ok(Some(job)) => job,
            Ok(None) => {
                // El limite de espera cubre los avisos que se fundan en uno solo.
                let _ = tokio::time::timeout(Duration::from_secs(5), queue.notified()).await;
                continue;
            }
            Err(error) => {
                tracing::error!("no se pudo leer la cola: {error}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        tracing::info!(job = job.id, "descarga iniciada");
        let outcome = match process(&job, &downloader, &temp, &files).await {
            Ok(file) => {
                tracing::info!(job = job.id, bytes = file.size, "descarga completada");
                db.complete(&job.id, &file)
            }
            Err(error) => {
                tracing::warn!(job = job.id, "descarga fallida: {error:#}");
                db.fail(&job.id, &error.to_string())
            }
        };
        if let Err(error) = outcome {
            tracing::error!(job = job.id, "no se pudo guardar el resultado: {error}");
        }
    }
}

/// Los procesos de Chromium pueden seguir escribiendo en su perfil un instante tras cerrarse.
async fn remove_dir(dir: PathBuf) {
    for _ in 0..10 {
        if fs::remove_dir_all(&dir).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    tracing::warn!("no se pudo borrar {}", dir.display());
}

async fn process(job: &ClaimedJob, downloader: &Downloader, temp: &Path, files: &Path) -> Result<FinishedFile> {
    let source = Url::parse(&job.source_url)?;
    let dir = temp.join(&job.id);
    fs::create_dir(&dir).await?;
    let result = async {
        let download = downloader.run(&source, &dir).await?;
        fs::rename(&download.path, files.join(&job.id)).await?;
        anyhow::Ok(download)
    }
    .await;
    tokio::spawn(remove_dir(dir));
    let download = result?;

    let title = if download.title.is_empty() {
        format!("{}-{}", media::detect_platform(&source), &job.id[..8])
    } else {
        download.title
    };
    Ok(FinishedFile {
        filename: format!("{title}.{}", download.extension),
        title,
        content_type: download.content_type.to_owned(),
        size: download.size,
    })
}
