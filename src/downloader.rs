use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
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
    tracks: Tracks,
}

struct Saved {
    path: PathBuf,
    extension: &'static str,
    content_type: &'static str,
    tracks: Tracks,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Tracks {
    video: bool,
    audio: bool,
    seconds: f64,
    /// Codecs que reproduce cualquier movil, navegador o reproductor.
    h264: bool,
    aac: bool,
    /// Lado corto de la imagen, el numero de "1080p", tambien en videos verticales.
    height: u32,
}

impl Download {
    /// Calidad del video entregado, o `None` si es solo audio.
    pub fn height(&self) -> Option<u32> {
        (self.tracks.video && self.tracks.height > 0).then_some(self.tracks.height)
    }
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

    pub fn job_timeout(&self) -> Duration {
        self.config.job_timeout
    }

    /// Descarga el medio de `source` dentro de `dir`. El mensaje del error se muestra al usuario.
    pub async fn run(&self, source: &Url, dir: &Path) -> Result<Download> {
        match timeout(self.config.job_timeout, self.resolve(source, dir)).await {
            Ok(result) => result,
            Err(_) => bail!("La descarga superó el tiempo máximo permitido"),
        }
    }

    async fn resolve(&self, source: &Url, dir: &Path) -> Result<Download> {
        let download = match media::detect_platform(source) {
            "youtube" => self.ytdlp(source, dir).await?,
            "generic" => match self.resolve_page(source, dir).await {
                Ok(download) => download,
                Err(reason) => {
                    tracing::info!("se prueba con yt-dlp: {reason:#}");
                    self.ytdlp(source, dir).await.map_err(|error| prefer_specific(error, reason))?
                }
            },
            // En las redes sociales yt-dlp ve todas las calidades y se queda con la mejor; el
            // navegador solo ve la que eligio el reproductor, a menudo baja. Queda de respaldo.
            _ => match self.ytdlp(source, dir).await {
                // Un archivo sin imagen es que la plataforma nego la pista de video.
                Ok(download) if download.tracks.video => download,
                outcome => {
                    let error = outcome.err().unwrap_or_else(|| anyhow!(media::YTDLP_GENERIC_ERROR));
                    tracing::info!("se prueba con el navegador: {error:#}");
                    self.resolve_page(source, dir).await.map_err(|reason| prefer_specific(error, reason))?
                }
            },
        };
        make_compatible(download, dir).await
    }

    async fn ytdlp(&self, source: &Url, dir: &Path) -> Result<Download> {
        let output_dir = dir.join("yt-dlp");
        fs::create_dir_all(&output_dir).await?;
        let mut command = Command::new("yt-dlp");
        command
            .args(["--ignore-config", "--no-playlist", "--no-progress", "--no-simulate", "--no-mtime"])
            .args(["--match-filter", "!is_live", "--socket-timeout", "30", "--proxy", &self.proxy])
            .args(["--max-filesize", &self.config.max_file_bytes.to_string()])
            // La mayor resolucion (hasta 4K) y, a igualdad, H.264 y AAC, que no hay que convertir.
            .args(["-S", "res:2160,vcodec:h264,acodec:aac", "--merge-output-format", "mp4"])
            .arg("-P")
            .arg(&output_dir)
            .args(["-o", "%(id).80B.%(ext)s", "-O", "after_move:filepath", "-O", "after_move:title"]);
        if !self.config.cookies.trim().is_empty() {
            // yt-dlp reescribe el archivo de cookies, asi que cada trabajo usa su copia.
            let cookies = dir.join("cookies.txt");
            fs::write(&cookies, media::netscape_cookie_file(&self.config.cookies)).await?;
            command.arg("--cookies").arg(&cookies);
        }
        let output = command
            .arg("--")
            .arg(source.as_str())
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .context("no se pudo ejecutar yt-dlp")?;
        if !output.status.success() {
            let errors = String::from_utf8_lossy(&output.stderr);
            tracing::info!("yt-dlp: {}", errors.trim());
            bail!(media::ytdlp_error(&errors));
        }

        let printed = String::from_utf8_lossy(&output.stdout);
        let mut lines = printed.lines();
        let path = PathBuf::from(lines.next().unwrap_or_default().trim());
        let title = lines.next().unwrap_or_default();
        // Sin archivo y sin error: yt-dlp lo salto por ser un directo o por pasar del tamano maximo.
        ensure!(
            path.starts_with(&output_dir) && fs::metadata(&path).await.is_ok(),
            "No se pudo descargar: puede ser un directo o superar el tamaño máximo"
        );
        let tracks = probe(&path).await?;
        let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default();
        let (extension, content_type) = media::file_type_from_extension(extension);
        let saved = Saved { path, extension, content_type, tracks };
        finish(saved, title).await
    }

    async fn resolve_page(&self, source: &Url, dir: &Path) -> Result<Download> {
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
            let candidates = media::prefer_main(candidates(&info, &seen.lock().unwrap(), source), &info.thumbnail, source);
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

/// Si yt-dlp sabe por que fallo (privado, no disponible...), ese mensaje explica mas al usuario.
fn prefer_specific(ytdlp: anyhow::Error, other: anyhow::Error) -> anyhow::Error {
    tracing::info!("tampoco se pudo: {other:#}");
    if ytdlp.to_string() != media::YTDLP_GENERIC_ERROR { ytdlp } else { other }
}

/// Reduce un MP4 ya compatible a la calidad pedida (`height` es el lado corto).
pub async fn convert(source: &Path, height: u32, dir: &Path, limit: Duration) -> Result<PathBuf> {
    let path = dir.join(format!("{}.mp4", Uuid::new_v4()));
    // ffmpeg gira antes los videos con rotacion, asi que iw e ih ya son los que se ven.
    let scale = format!("scale='if(gt(iw,ih),-2,{height})':'if(gt(iw,ih),{height},-2)'");
    let command = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-v", "error", "-protocol_whitelist", "file", "-i"])
        .arg(source)
        .args(["-map", "0:v:0", "-map", "0:a:0?", "-vf", &scale])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "copy", "-movflags", "+faststart"])
        .arg(&path)
        .kill_on_drop(true)
        .output();
    let output = timeout(limit, command).await.map_err(|_| anyhow!("La conversión superó el tiempo máximo permitido"))??;
    if !output.status.success() {
        tracing::info!("ffmpeg: {}", String::from_utf8_lossy(&output.stderr).trim());
        bail!("No se pudo convertir el video a esa calidad");
    }
    let tracks = probe(&path).await?;
    ensure!(tracks.video, "No se pudo convertir el video a esa calidad");
    Ok(path)
}

async fn finish(saved: Saved, title: &str) -> Result<Download> {
    Ok(Download {
        size: fs::metadata(&saved.path).await?.len(),
        path: saved.path,
        title: media::clean_title(title),
        extension: saved.extension,
        content_type: saved.content_type,
        tracks: saved.tracks,
    })
}

/// Entrega siempre un MP4 con H.264 y AAC. Copia las pistas que ya lo son y convierte el resto
/// (VP9, AV1, HEVC, Opus...), que muchos moviles y reproductores no saben abrir.
async fn make_compatible(mut download: Download, dir: &Path) -> Result<Download> {
    let tracks = download.tracks;
    let audio_ok = tracks.aac || !tracks.audio;
    if !tracks.video || (tracks.h264 && audio_ok && download.extension == "mp4") {
        return Ok(download);
    }
    tracing::info!(h264 = tracks.h264, aac = tracks.aac, "convirtiendo a MP4 compatible");
    let path = dir.join(format!("{}.mp4", Uuid::new_v4()));
    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-y", "-v", "error", "-protocol_whitelist", "file", "-i"]).arg(&download.path).args(["-map", "0:v:0", "-map", "0:a:0?"]);
    if tracks.h264 {
        command.args(["-c:v", "copy"]);
    } else {
        command.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p"]);
    }
    if tracks.aac {
        command.args(["-c:a", "copy"]);
    } else {
        command.args(["-c:a", "aac", "-b:a", "160k"]);
    }
    let output = command.args(["-movflags", "+faststart"]).arg(&path).kill_on_drop(true).output().await?;
    if !output.status.success() {
        tracing::info!("ffmpeg: {}", String::from_utf8_lossy(&output.stderr).trim());
        bail!("No se pudo convertir el video a un formato compatible");
    }
    let converted = probe(&path).await?;
    ensure!(converted.video, "No se pudo convertir el video a un formato compatible");
    let _ = fs::remove_file(&download.path).await;
    download.size = fs::metadata(&path).await?.len();
    download.path = path;
    download.extension = "mp4";
    download.content_type = "video/mp4";
    download.tracks = Tracks { h264: true, aac: tracks.audio, ..tracks };
    Ok(download)
}

/// Comprueba que el archivo se puede reproducir y dice que pistas trae.
async fn probe(path: &Path) -> Result<Tracks> {
    let command = Command::new("ffprobe")
        .args(["-v", "error", "-protocol_whitelist", "file", "-of", "compact=p=0"])
        .args(["-show_entries", "stream=codec_name,codec_type,width,height:stream_disposition=attached_pic:format=duration"])
        .arg(path)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(30), command).await.context("no se pudo comprobar el archivo")??;
    let tracks = parse_probe(&String::from_utf8_lossy(&output.stdout));
    ensure!(
        output.status.success() && (tracks.video || tracks.audio) && tracks.seconds > 0.1,
        "el archivo recibido no es reproducible"
    );
    Ok(tracks)
}

/// Lee la salida de ffprobe: una linea por pista y otra con la duracion.
fn parse_probe(text: &str) -> Tracks {
    let mut tracks = Tracks::default();
    for line in text.lines() {
        let fields: Vec<_> = line.split('|').filter_map(|field| field.split_once('=')).collect();
        let field = |name: &str| fields.iter().find(|(key, _)| *key == name).map(|(_, value)| *value);
        if let Some(seconds) = field("duration") {
            tracks.seconds = seconds.parse().unwrap_or(0.0);
        }
        let codec = field("codec_name").unwrap_or_default();
        match field("codec_type") {
            // La caratula de un MP3 aparece como pista de video, pero no lo es.
            Some("video") if field("disposition:attached_pic") != Some("1") && !tracks.video => {
                tracks.video = true;
                tracks.h264 = codec == "h264";
                let size = |name| field(name).and_then(|value| value.parse::<u32>().ok()).unwrap_or(0);
                tracks.height = size("width").min(size("height"));
            }
            Some("audio") if !tracks.audio => {
                tracks.audio = true;
                tracks.aac = codec == "aac";
            }
            _ => {}
        }
    }
    tracks
}

async fn join_tracks(first: Saved, second: Saved, dir: &Path) -> Result<Saved> {
    let (video, audio) = if first.tracks.video { (first, second) } else { (second, first) };
    let path = dir.join(format!("{}.mp4", Uuid::new_v4()));
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-v", "error", "-protocol_whitelist", "file", "-i"])
        .arg(&video.path)
        .args(["-protocol_whitelist", "file", "-i"])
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
    let tracks = Tracks { audio: true, aac: audio.tracks.aac, ..video.tracks };
    Ok(Saved { path, extension: "mp4", content_type: "video/mp4", tracks })
}

/// Primero lo que reproduce la pagina, luego manifests y archivos de la red, y al final menciones en texto.
fn candidates(info: &PageInfo, seen: &Seen, source: &Url) -> Vec<(Url, Kind)> {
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
        .filter(|(url, _)| !media::is_site_asset(url, source) && unique.insert(url.clone()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ffprobe_tracks() {
        let init_segment = "codec_name=h264|codec_type=video|disposition:attached_pic=0\nduration=N/A";
        assert_eq!(parse_probe(init_segment).seconds, 0.0);

        let video = "codec_name=vp9|codec_type=video|width=1080|height=1920|disposition:attached_pic=0\n\
                     codec_name=aac|codec_type=audio|disposition:attached_pic=0\nduration=12.5";
        let expected = Tracks { video: true, audio: true, seconds: 12.5, h264: false, aac: true, height: 1080 };
        assert_eq!(parse_probe(video), expected);

        let song = "codec_name=mp3|codec_type=audio|disposition:attached_pic=0\n\
                    codec_name=mjpeg|codec_type=video|disposition:attached_pic=1\nduration=3";
        let tracks = parse_probe(song);
        assert!(tracks.audio && !tracks.video && !tracks.complete());
    }
}
