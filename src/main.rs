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

/// Mientras el usuario elige la calidad, el video original espera en `files/{id}.source`.
pub fn source_path(files: &Path, id: &str) -> PathBuf {
    files.join(format!("{id}.source"))
}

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
                    let _ = fs::remove_file(files.join(&id)).await;
                    let _ = fs::remove_file(source_path(&files, &id)).await;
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

        tracing::info!(job = job.id, quality = job.quality, "trabajo iniciado");
        let outcome = match process(&job, &downloader, &temp, &files).await {
            Ok(Outcome::Choose { title, height, size }) => {
                tracing::info!(job = job.id, height, bytes = size, "video listo, falta elegir la calidad");
                db.await_choice(&job.id, &title, height, size)
            }
            Ok(Outcome::Done(file)) => {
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

enum Outcome {
    /// Bajado en su mejor calidad; hay varias entre las que elegir.
    Choose { title: String, height: u32, size: u64 },
    Done(FinishedFile),
}

async fn process(job: &ClaimedJob, downloader: &Downloader, temp: &Path, files: &Path) -> Result<Outcome> {
    let dir = temp.join(&job.id);
    // Tras un reinicio puede quedar la carpeta de un intento anterior.
    let _ = fs::remove_dir_all(&dir).await;
    fs::create_dir(&dir).await?;
    let result = match (job.quality, job.source_height) {
        (Some(quality), Some(source_height)) => {
            let title = job.title.as_deref().unwrap_or_default();
            let file = if quality < source_height {
                deliver_converted(&job.id, files, &dir, quality, title, downloader.job_timeout()).await
            } else {
                deliver_original(&job.id, files, title).await
            };
            file.map(Outcome::Done)
        }
        _ => fetch_best(job, downloader, &dir, files).await,
    };
    tokio::spawn(remove_dir(dir));
    result
}

async fn fetch_best(job: &ClaimedJob, downloader: &Downloader, dir: &Path, files: &Path) -> Result<Outcome> {
    let source = Url::parse(&job.source_url)?;
    let download = downloader.run(&source, dir).await?;
    let title = if download.title.is_empty() {
        format!("{}-{}", media::detect_platform(&source), &job.id[..8])
    } else {
        download.title.clone()
    };
    // Con una sola calidad posible (audio, o 360p o menos) no hay nada que elegir.
    if let Some(height) = download.height().filter(|height| db::qualities(*height).len() > 1) {
        fs::rename(&download.path, source_path(files, &job.id)).await?;
        return Ok(Outcome::Choose { title, height, size: download.size });
    }
    fs::rename(&download.path, files.join(&job.id)).await?;
    Ok(Outcome::Done(FinishedFile {
        filename: format!("{title}.{}", download.extension),
        title,
        content_type: download.content_type.to_owned(),
        size: download.size,
    }))
}

/// El video original, tal cual: es la calidad maxima y no hay que convertir nada.
pub async fn deliver_original(id: &str, files: &Path, title: &str) -> Result<FinishedFile> {
    let target = files.join(id);
    fs::rename(source_path(files, id), &target).await.context("El video ya no está disponible")?;
    finished(&target, video_title(id, title), None).await
}

/// El video reducido a la calidad elegida (`quality` es el lado corto de la imagen).
async fn deliver_converted(id: &str, files: &Path, dir: &Path, quality: u32, title: &str, limit: Duration) -> Result<FinishedFile> {
    let source = source_path(files, id);
    let target = files.join(id);
    let converted = downloader::convert(&source, quality, dir, limit).await?;
    fs::rename(&converted, &target).await?;
    let _ = fs::remove_file(&source).await;
    finished(&target, video_title(id, title), Some(quality)).await
}

fn video_title(id: &str, title: &str) -> String {
    if title.is_empty() { format!("video-{}", &id[..8]) } else { title.to_owned() }
}

async fn finished(path: &Path, title: String, quality: Option<u32>) -> Result<FinishedFile> {
    let filename = match quality {
        Some(quality) => format!("{title} {quality}p.mp4"),
        None => format!("{title}.mp4"),
    };
    let size = fs::metadata(path).await?.len();
    Ok(FinishedFile { title, filename, content_type: "video/mp4".to_owned(), size })
}
