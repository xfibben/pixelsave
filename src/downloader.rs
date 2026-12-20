use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chromiumoxide::{
    Browser, BrowserConfig, Page,
    cdp::browser_protocol::network::{Cookie, EventLoadingFinished, EventResponseReceived, GetResponseBodyParams},
};
use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT};
use serde::Deserialize;
use tokio::{fs, io::AsyncWriteExt, process::Command, time::timeout};
use url::Url;
use uuid::Uuid;

use crate::{
    config::Config,
    media::{self, Kind},
};

const MAX_CANDIDATES: usize = 10;
const MAX_SCANNED_BODY: f64 = 5.0 * 1024.0 * 1024.0;

/// Lo que se ve en la pagina: elementos multimedia, metadatos y scripts que mencionan videos.
const INSPECT_PAGE: &str = r#"(() => {
  const urls = [];
  const add = (value) => { if (typeof value === "string" && value.startsWith("http")) urls.push(value); };
  document.querySelectorAll("video, audio").forEach((media) => {
    add(media.currentSrc);
    add(media.src);
    media.querySelectorAll("source").forEach((source) => add(source.src));
  });
  document.querySelectorAll("[data-video-url]").forEach((node) => add(node.getAttribute("data-video-url")));
  const meta = (name) => document.querySelector(`meta[property="${name}"], meta[name="${name}"]`)?.content;
  ["og:video:secure_url", "og:video:url", "og:video", "twitter:player:stream", "og:audio:secure_url", "og:audio"]
    .forEach((name) => add(meta(name)));
  const scripts = Array.from(document.scripts, (script) => script.textContent || "")
    .filter((text) => /\.(mp4|m4v|mov|webm|m3u8|mpd)|"playAddr"/i.test(text));
  // TikTok declara aqui el video de la pagina, con una URL sin extension; el primero es el pedido.
  for (const text of scripts) {
    const match = text.match(/"playAddr":("http[^"]+")/);
    if (match) add(JSON.parse(match[1]));
  }
  const thumbnail = meta("og:image") || document.querySelector("video[poster]")?.poster || "";
  return { title: meta("og:title") || document.title || "", thumbnail, urls, scripts };
})()"#;

#[derive(Deserialize, Default)]
struct PageInfo {
    title: String,
    thumbnail: String,
    urls: Vec<String>,
    scripts: Vec<String>,
}

/// URLs vistas en la red, de mas a menos fiables.
#[derive(Default)]
struct Seen {
    streams: Vec<Url>,
    files: Vec<Url>,
    mentioned: Vec<Url>,
}

pub struct Download {
    pub path: PathBuf,
    pub title: String,
    pub extension: &'static str,
    pub content_type: &'static str,
    pub size: u64,
}

struct Saved {
    path: PathBuf,
    extension: &'static str,
    content_type: &'static str,
    tracks: Tracks,
}

#[derive(Clone, Copy, Default)]
struct Tracks {
    video: bool,
    audio: bool,
    seconds: f64,
}

impl Tracks {
    fn complete(self) -> bool {
        self.video && self.audio
    }

    /// Dos pistas de la misma duracion son, en la practica, del mismo video.
    fn same_length(self, other: Self) -> bool {
        (self.seconds - other.seconds).abs() <= 1.0
    }
}

/// Contexto con el que se pide un medio, para que el servidor vea lo mismo que desde la pagina.
struct Origin {
    page: Url,
    user_agent: String,
    cookies: Vec<Cookie>,
}

pub struct Downloader {
    config: Arc<Config>,
    proxy: String,
    http: reqwest::Client,
}

impl Downloader {
    pub fn new(config: Arc<Config>, proxy: SocketAddr) -> Result<Self> {
        let proxy = format!("http://{proxy}");
        let http = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(&proxy)?)
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self { config, proxy, http })
    }

    /// Descarga el medio de `source` dentro de `dir`. El mensaje del error se muestra al usuario.
    pub async fn run(&self, source: &Url, dir: &Path) -> Result<Download> {
        match timeout(self.config.job_timeout, self.resolve(source, dir)).await {
            Ok(result) => result,
            Err(_) => bail!("La descarga superó el tiempo máximo permitido"),
        }
    }

    async fn resolve(&self, source: &Url, dir: &Path) -> Result<Download> {
        // Un enlace que ya apunta al medio no necesita navegador.
        if let Some(kind) = media::kind_from_url(source) {
            let origin = Origin { page: source.clone(), user_agent: "Mozilla/5.0".into(), cookies: Vec::new() };
            match self.fetch(source, kind, &origin, dir).await {
                Ok(saved) => return finish(saved, "").await,
                Err(error) => tracing::info!("descarga directa fallida, se prueba con navegador: {error:#}"),
            }
        }

        let browser_config = BrowserConfig::builder()
            .chrome_executable(&self.config.chromium)
            .new_headless_mode()
            // El contenedor ya aisla el proceso y no permite los namespaces que pide el sandbox.
            .no_sandbox()
            .user_data_dir(dir.join("chromium"))
            .window_size(1440, 1024)
            .viewport(None)
            .arg(("proxy-server", self.proxy.as_str()))
            // Chromium se salta el proxy para localhost salvo que se le diga lo contrario.
            .arg(("proxy-bypass-list", "<-loopback>"))
            .arg(("force-webrtc-ip-handling-policy", "disable_non_proxied_udp"))
            .arg(("autoplay-policy", "no-user-gesture-required"))
            .arg("disable-site-isolation-trials")
            .arg("mute-audio")
            .launch_timeout(Duration::from_secs(40))
            .build()
            .map_err(anyhow::Error::msg)?;
        let (mut browser, mut handler) =
            Browser::launch(browser_config).await.context("No se pudo iniciar el navegador")?;
        let events = tokio::spawn(async move { while handler.next().await.is_some() {} });

        let result = self.browse(&browser, source, dir).await;

        let _ = timeout(Duration::from_secs(5), browser.close()).await;
        let _ = browser.kill().await;
        events.abort();
        result
    }

    async fn browse(&self, browser: &Browser, source: &Url, dir: &Path) -> Result<Download> {
        let user_agent = browser.user_agent().await?.replace("HeadlessChrome", "Chrome");
        let cookies = media::parse_cookies(&self.config.cookies);
        if !cookies.is_empty() {
            browser.set_cookies(cookies).await.context("Las cookies configuradas no son válidas")?;
        }

        let mut tried = HashSet::new();
        let mut last_failure = None;
        for target in media::pages_to_visit(source) {
            let page = browser.new_page("about:blank").await?;
            page.set_user_agent(user_agent.as_str()).await?;
            let seen = watch_network(&page).await?;

            // Aunque la carga falle o se eternice, puede haber aparecido ya el video.
            match timeout(self.config.browser_timeout, page.goto(target.as_str())).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::info!("error de navegacion: {error}");
                    last_failure = Some("No se pudo abrir la página".to_owned());
                }
                Err(_) => last_failure = Some("La página tardó demasiado en cargar".to_owned()),
            }
            tokio::time::sleep(self.config.browser_wait).await;

            let info = match timeout(Duration::from_secs(15), page.evaluate(INSPECT_PAGE)).await {
                Ok(Ok(value)) => value.into_value::<PageInfo>().unwrap_or_default(),
                _ => PageInfo::default(),
            };
            let page_url = page.url().await.ok().flatten().and_then(|url| Url::parse(&url).ok()).unwrap_or(target);
            let origin = Origin {
                page: page_url,
                user_agent: user_agent.clone(),
                cookies: browser.get_cookies().await.unwrap_or_default(),
            };
            let candidates = media::prefer_main(candidates(&info, &seen.lock().unwrap()), &info.thumbnail, source);
            let _ = page.close().await;

            // Meta y otros sirven imagen y sonido por separado. Si lo primero que aparece es una sola
            // pista, se busca su pareja entre el resto; lo que dure distinto es otro contenido.
            let mut partial: Option<Saved> = None;
            for (url, kind) in candidates {
                if tried.len() >= MAX_CANDIDATES || !tried.insert(url.clone()) {
                    continue;
                }
                // Sin la query, que suele llevar firmas.
                tracing::info!(host = url.host_str(), path = url.path(), "probando candidato");
                match self.fetch(&url, kind, &origin, dir).await {
                    Ok(saved) => match partial.take() {
                        None if saved.tracks.complete() => return finish(saved, &info.title).await,
                        None => partial = Some(saved),
                        Some(first) if !first.tracks.same_length(saved.tracks) => partial = Some(first),
                        Some(_) if saved.tracks.complete() => return finish(saved, &info.title).await,
                        Some(first) if first.tracks.video != saved.tracks.video => {
                            return finish(join_tracks(first, saved, dir).await?, &info.title).await;
                        }
                        Some(first) => partial = Some(first),
                    },
                    Err(error) => {
                        tracing::info!(host = url.host_str(), "candidato descartado: {error:#}");
                        last_failure = Some(format!("Se detectó un video pero no se pudo descargar: {error}"));
                    }
                }
            }
            // Sin pareja: es un video mudo o un audio suelto, y vale tal cual.
            if let Some(saved) = partial {
                return finish(saved, &info.title).await;
            }
        }
        bail!(last_failure.unwrap_or_else(|| {
            "No se encontró ningún video o audio público en ese enlace. Puede que requiera iniciar sesión.".to_owned()
        }))
    }

    async fn fetch(&self, url: &Url, kind: Kind, origin: &Origin, dir: &Path) -> Result<Saved> {
        let mut saved = match kind {
            Kind::Stream => self.fetch_stream(url, origin, dir).await?,
            Kind::File => self.fetch_file(url, origin, dir).await?,
        };
        saved.tracks = probe(&saved.path).await?;
        Ok(saved)
    }

    async fn fetch_file(&self, url: &Url, origin: &Origin, dir: &Path) -> Result<Saved> {
        let mut request = self
            .http
            .get(url.clone())
            .header(USER_AGENT, &origin.user_agent)
            .header(REFERER, origin.page.as_str())
            .header(ORIGIN, origin.page.origin().ascii_serialization())
            .header(ACCEPT, "*/*");
        if let Some(cookies) = media::cookie_header(url, &origin.cookies) {
            request = request.header(COOKIE, cookies);
        }
        // Las URLs de medios suelen ir firmadas: fuera de los mensajes de error.
        let response = request.send().await.map_err(|error| error.without_url()).context("error de conexión")?;
        ensure!(response.status().is_success(), "el servidor respondió {}", response.status().as_u16());

        let mime = response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or_default();
        let mime = mime.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        match media::kind_from_response(response.url(), &mime) {
            Some(Kind::Stream) => return self.fetch_stream(url, origin, dir).await,
            Some(Kind::File) => {}
            None => bail!("el servidor no devolvió un video"),
        }
        let limit = self.config.max_file_bytes;
        ensure!(response.content_length().unwrap_or(0) <= limit, "el archivo supera el tamaño máximo");

        let (extension, content_type) = media::file_type(response.url(), &mime);
        let path = dir.join(format!("{}.{extension}", Uuid::new_v4()));
        let mut file = fs::File::create(&path).await?;
        let mut written = 0;
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|error| error.without_url()).context("la descarga se interrumpió")?;
            written += chunk.len() as u64;
            ensure!(written <= limit, "el archivo supera el tamaño máximo");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(Saved { path, extension, content_type, tracks: Tracks::default() })
    }

    async fn fetch_stream(&self, url: &Url, origin: &Origin, dir: &Path) -> Result<Saved> {
        let path = dir.join(format!("{}.mp4", Uuid::new_v4()));
        // ffmpeg recibe las cookies con su dominio, para no mandarlas a todos los segmentos.
        let cookies: String = origin
            .cookies
            .iter()
            .map(|cookie| format!("{}={}; path={}; domain={}\r\n", cookie.name, cookie.value, cookie.path, cookie.domain))
            .collect();
        let limit = self.config.max_file_bytes;

        let mut command = Command::new("ffmpeg");
        command
            .args(["-nostdin", "-y", "-v", "error", "-protocol_whitelist", "http,https,httpproxy,tcp,tls,crypto,data"])
            .args(["-user_agent", &origin.user_agent, "-referer", origin.page.as_str()])
            .args(["-headers", &format!("Origin: {}\r\n", origin.page.origin().ascii_serialization())]);
        if !cookies.is_empty() {
            command.args(["-cookies", &cookies]);
        }
        let output = command
            .args(["-i", url.as_str(), "-c", "copy", "-movflags", "+faststart", "-fs", &limit.to_string()])
            .arg(&path)
            // ffmpeg usa http_proxy tambien para https.
            .env("http_proxy", &self.proxy)
            .env_remove("no_proxy")
            .kill_on_drop(true)
            .output()
            .await
            .context("no se pudo ejecutar ffmpeg")?;
        if !output.status.success() {
            tracing::info!("ffmpeg: {}", String::from_utf8_lossy(&output.stderr).trim());
            bail!("ffmpeg no pudo descargar el stream");
        }
        // Con -fs ffmpeg corta al llegar al limite sin avisar: un archivo asi esta incompleto.
        let size = fs::metadata(&path).await?.len();
        ensure!(size + 16 * 1024 * 1024 < limit, "el archivo supera el tamaño máximo");
        Ok(Saved { path, extension: "mp4", content_type: "video/mp4", tracks: Tracks::default() })
    }
}

async fn finish(saved: Saved, title: &str) -> Result<Download> {
    Ok(Download {
        size: fs::metadata(&saved.path).await?.len(),
        path: saved.path,
        title: media::clean_title(title),
        extension: saved.extension,
        content_type: saved.content_type,
    })
}

/// Comprueba que el archivo se puede reproducir y dice que pistas trae.
async fn probe(path: &Path) -> Result<Tracks> {
    let command = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type:format=duration", "-of", "default=nw=1"])
        .arg(path)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(30), command).await.context("no se pudo comprobar el archivo")??;
    let mut tracks = Tracks::default();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        match line.split_once('=') {
            Some(("codec_type", "video")) => tracks.video = true,
            Some(("codec_type", "audio")) => tracks.audio = true,
            Some(("duration", value)) => tracks.seconds = value.parse().unwrap_or(0.0),
            _ => {}
        }
    }
    ensure!(output.status.success() && (tracks.video || tracks.audio), "el archivo recibido no es reproducible");
    Ok(tracks)
}

async fn join_tracks(first: Saved, second: Saved, dir: &Path) -> Result<Saved> {
    let (video, audio) = if first.tracks.video { (first, second) } else { (second, first) };
    let path = dir.join(format!("{}.mp4", Uuid::new_v4()));
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-v", "error", "-i"])
        .arg(&video.path)
        .arg("-i")
        .arg(&audio.path)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy", "-movflags", "+faststart"])
        .arg(&path)
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        tracing::info!("ffmpeg: {}", String::from_utf8_lossy(&output.stderr).trim());
        bail!("no se pudieron unir el video y el audio");
    }
    let tracks = Tracks { video: true, audio: true, seconds: video.tracks.seconds };
    Ok(Saved { path, extension: "mp4", content_type: "video/mp4", tracks })
}

/// Primero lo que reproduce la pagina, luego manifests y archivos de la red, y al final menciones en texto.
fn candidates(info: &PageInfo, seen: &Seen) -> Vec<(Url, Kind)> {
    let page = info.urls.iter().filter_map(|url| Url::parse(url).ok()).map(|url| {
        let kind = media::kind_from_url(&url).unwrap_or(Kind::File);
        (url, kind)
    });
    let network = (seen.streams.iter().map(|url| (url.clone(), Kind::Stream)))
        .chain(seen.files.iter().map(|url| (url.clone(), Kind::File)));
    let mentioned = (info.scripts.iter().flat_map(|text| media::scan_text(text)))
        .chain(seen.mentioned.iter().cloned())
        .filter_map(|url| media::kind_from_url(&url).map(|kind| (url, kind)));

    let mut unique = HashSet::new();
    page.chain(network)
        .chain(mentioned)
        .map(|(url, kind)| (media::without_byte_range(url), kind))
        .filter(|(url, _)| !media::is_site_asset(url) && unique.insert(url.clone()))
        .collect()
}

async fn watch_network(page: &Page) -> Result<Arc<Mutex<Seen>>> {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let mut responses = page.event_listener::<EventResponseReceived>().await?;
    let mut finished = page.event_listener::<EventLoadingFinished>().await?;
    let (page, output) = (page.clone(), seen.clone());

    tokio::spawn(async move {
        let mut readable = HashSet::new();
        loop {
            tokio::select! {
                // La respuesta siempre llega antes que su fin de carga: se atiende primero.
                biased;
                Some(event) = responses.next() => {
                    let Ok(url) = Url::parse(&event.response.url) else { continue };
                    if !matches!(url.scheme(), "http" | "https") {
                        continue;
                    }
                    let mime = &event.response.mime_type;
                    match media::kind_from_response(&url, mime) {
                        Some(Kind::Stream) => output.lock().unwrap().streams.push(url),
                        Some(Kind::File) => output.lock().unwrap().files.push(url),
                        None if mime.contains("json") || mime.contains("javascript") => {
                            readable.insert(event.request_id.clone());
                        }
                        None => {}
                    }
                }
                Some(event) = finished.next() => {
                    if readable.remove(&event.request_id) && event.encoded_data_length < MAX_SCANNED_BODY {
                        let (page, output, id) = (page.clone(), output.clone(), event.request_id.clone());
                        tokio::spawn(async move {
                            if let Ok(body) = page.execute(GetResponseBodyParams::new(id)).await
                                && !body.result.base64_encoded
                            {
                                let urls = media::scan_text(&body.result.body);
                                output.lock().unwrap().mentioned.extend(urls);
                            }
                        });
                    }
                }
                else => break,
            }
        }
    });
    Ok(seen)
}
