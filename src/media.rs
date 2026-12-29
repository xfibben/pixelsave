//! Reglas puras sobre URLs, tipos de medio, nombres y cookies.

use std::sync::LazyLock;

use chromiumoxide::cdp::browser_protocol::network::{Cookie, CookieParam, TimeSinceEpoch};
use regex::Regex;
use url::Url;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// Manifest HLS o DASH, que descarga ffmpeg.
    Stream,
    /// Archivo completo, que se descarga por HTTP.
    File,
}

/// Extension, tipo MIME.
const FILE_TYPES: [(&str, &str); 11] = [
    ("mp4", "video/mp4"),
    ("m4v", "video/x-m4v"),
    ("mov", "video/quicktime"),
    ("webm", "video/webm"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("ogg", "audio/ogg"),
    ("wav", "audio/wav"),
    ("aac", "audio/aac"),
    ("opus", "audio/ogg"),
    ("flac", "audio/flac"),
];

static MEDIA_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)https?://[^"'\\\s<>]+?\.(?:mp4|m4v|mov|webm|m3u8|mpd)\b(?:\?[^"'\\\s<>]*)?"#).unwrap()
});

static LONG_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{12,}").unwrap());

pub fn detect_platform(url: &Url) -> &'static str {
    let host = url.host_str().unwrap_or_default();
    [
        ("instagram.com", "instagram"),
        ("facebook.com", "facebook"),
        ("fb.watch", "facebook"),
        ("x.com", "x"),
        ("twitter.com", "x"),
        ("tiktok.com", "tiktok"),
        ("youtube.com", "youtube"),
        ("youtu.be", "youtube"),
    ]
    .into_iter()
    .find(|(domain, _)| in_domain(host, domain))
    .map_or("generic", |(_, platform)| platform)
}

fn in_domain(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain).is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
}

fn extension(url: &Url) -> String {
    let name = url.path().rsplit('/').next().unwrap_or_default();
    name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default()
}

pub fn kind_from_url(url: &Url) -> Option<Kind> {
    match extension(url).as_str() {
        "m3u8" | "mpd" => Some(Kind::Stream),
        ext => FILE_TYPES.iter().any(|(known, _)| *known == ext).then_some(Kind::File),
    }
}

/// Clasifica una respuesta por su tipo MIME y, si no es concluyente, por la URL.
/// Los segmentos sueltos de un stream se descartan: no son un video completo.
pub fn kind_from_response(url: &Url, mime: &str) -> Option<Kind> {
    let mime = mime.to_ascii_lowercase();
    if mime.contains("mpegurl") || mime.contains("dash+xml") {
        return Some(Kind::Stream);
    }
    if mime.starts_with("text/html") || mime.starts_with("image/") || mime.contains("json") {
        return None;
    }
    if mime == "video/mp2t" || matches!(extension(url).as_str(), "ts" | "m4s") {
        return None;
    }
    if mime.starts_with("video/") || mime.starts_with("audio/") {
        return Some(Kind::File);
    }
    kind_from_url(url)
}

/// Extension y tipo MIME con los que guardar un archivo directo.
pub fn file_type(url: &Url, mime: &str) -> (&'static str, &'static str) {
    let ext = extension(url);
    FILE_TYPES
        .into_iter()
        .find(|(_, known)| *known == mime)
        .or_else(|| FILE_TYPES.into_iter().find(|(known, _)| *known == ext))
        .unwrap_or(FILE_TYPES[0])
}

pub fn file_type_from_extension(extension: &str) -> (&'static str, &'static str) {
    let extension = extension.to_ascii_lowercase();
    FILE_TYPES.into_iter().find(|(known, _)| *known == extension).unwrap_or(FILE_TYPES[0])
}

/// yt-dlp exige la cabecera del formato Netscape, que algunas extensiones no escriben.
pub fn netscape_cookie_file(cookies: &str) -> String {
    if cookies.starts_with("# Netscape") || cookies.starts_with("# HTTP Cookie File") {
        cookies.to_owned()
    } else {
        format!("# Netscape HTTP Cookie File\n{cookies}")
    }
}

pub const YTDLP_GENERIC_ERROR: &str = "No se pudo descargar el video.";

/// Traduce los errores habituales de yt-dlp a un mensaje para el usuario.
pub fn ytdlp_error(errors: &str) -> &'static str {
    let errors = errors.to_ascii_lowercase();
    if errors.contains("sign in to confirm") || errors.contains("not a bot") {
        "YouTube bloqueó la descarga desde este servidor. Configura cookies de una cuenta (ver .env.example)."
    } else if errors.contains("unsupported url") {
        "Esa página no es compatible."
    } else if ["private", "login", "log in", "logged-in", "sign in", "--cookies", "age-restricted"]
        .iter()
        .any(|word| errors.contains(word))
    {
        "El video es privado o requiere iniciar sesión."
    } else if errors.contains("no video could be found") {
        "Ese tuit no tiene un video público. Si es contenido marcado como sensible, X solo lo muestra con sesión iniciada."
    } else if errors.contains("not available") || errors.contains("unavailable") || errors.contains("removed") {
        "El video no está disponible."
    } else {
        YTDLP_GENERIC_ERROR
    }
}

/// Meta pide los videos por trozos con estos parametros; sin ellos devuelve el archivo entero.
pub fn without_byte_range(mut url: Url) -> Url {
    let is_range = |key: &str| key == "bytestart" || key == "byteend";
    if url.query_pairs().any(|(key, _)| is_range(&key)) {
        let kept: Vec<_> = url.query_pairs().into_owned().filter(|(key, _)| !is_range(key)).collect();
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    url
}

/// Videos propios de la web, que no son el contenido pedido: animaciones de TikTok, como su
/// logo, o los anuncios de X a quien no tiene sesion (abs.twimg.com/images/radar_promo_v2.mp4).
/// En X el video de un tuit siempre esta en video.twimg.com; cualquier otro es de la web.
pub fn is_site_asset(url: &Url, source: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    match detect_platform(source) {
        "x" => !in_domain(host, "video.twimg.com"),
        _ => in_domain(host, "ttwstatic.com") || in_domain(host, "abs.twimg.com"),
    }
}

/// Una pagina puede cargar varios videos (respuestas, recomendados). Si la miniatura principal
/// y un video comparten identificador numerico largo, ese es el que se ha pedido.
pub fn prefer_main(candidates: Vec<(Url, Kind)>, thumbnail: &str, source: &Url) -> Vec<(Url, Kind)> {
    let ids: Vec<&str> = LONG_ID.find_iter(thumbnail).map(|id| id.as_str()).collect();
    let (mut main, others): (Vec<_>, Vec<_>) =
        candidates.into_iter().partition(|(url, _)| ids.iter().any(|id| url.path().contains(id)));
    // En X la miniatura de un video siempre lleva su id: si ninguno coincide, los demas son de otro tuit.
    if !(detect_platform(source) == "x" && thumbnail.contains("_video_thumb/")) {
        main.extend(others);
    }
    main
}

/// Busca URLs de medios dentro de JSON o JavaScript, donde suelen venir escapadas.
pub fn scan_text(text: &str) -> Vec<Url> {
    let text = text.replace("\\u0026", "&").replace("\\u002F", "/").replace("\\/", "/").replace("&amp;", "&");
    MEDIA_URL.find_iter(&text).filter_map(|found| Url::parse(found.as_str()).ok()).collect()
}

/// Paginas a visitar: en Instagram el embed publico suele exponer el video sin sesion.
pub fn pages_to_visit(source: &Url) -> Vec<Url> {
    let mut pages = vec![source.clone()];
    let path = source.path().trim_end_matches('/');
    if detect_platform(source) == "instagram"
        && !path.contains("/embed")
        && ["/reel/", "/p/", "/tv/"].iter().any(|token| path.contains(token))
    {
        for suffix in ["embed/captioned/", "embed/"] {
            let mut page = source.clone();
            page.set_path(&format!("{path}/{suffix}"));
            page.set_query(None);
            pages.push(page);
        }
    }
    pages
}

pub fn clean_title(title: &str) -> String {
    let cleaned: String =
        title.chars().map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { ' ' } else { c }).collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = cleaned.chars().take(100).collect();
    short.trim_matches(['.', ' ']).to_owned()
}

/// Lee cookies en formato Netscape (cookies.txt).
pub fn parse_cookies(text: &str) -> Vec<CookieParam> {
    text.lines()
        .filter_map(|line| {
            // El prefijo #HttpOnly_ no es un comentario: marca cookies HttpOnly, como las de sesion.
            let (line, http_only) = match line.strip_prefix("#HttpOnly_") {
                Some(rest) => (rest, true),
                None => (line, false),
            };
            if line.starts_with('#') {
                return None;
            }
            let fields: [&str; 7] = line.split('\t').collect::<Vec<_>>().try_into().ok()?;
            let [domain, _, path, secure, expires, name, value] = fields;
            let mut cookie = CookieParam::new(name, value);
            cookie.domain = Some(domain.to_owned());
            cookie.path = Some(if path.is_empty() { "/" } else { path }.to_owned());
            cookie.secure = Some(secure.eq_ignore_ascii_case("true"));
            cookie.http_only = Some(http_only);
            cookie.expires = expires.parse::<f64>().ok().filter(|time| *time > 0.0).map(TimeSinceEpoch::new);
            Some(cookie)
        })
        .collect()
}

/// Cabecera Cookie con solo las cookies que el navegador mandaria a esa URL.
pub fn cookie_header(url: &Url, cookies: &[Cookie]) -> Option<String> {
    let host = url.host_str()?;
    let values: Vec<_> = cookies
        .iter()
        .filter(|cookie| match cookie.domain.strip_prefix('.') {
            Some(domain) => in_domain(host, domain),
            None => host == cookie.domain,
        })
        .filter(|cookie| url.path().starts_with(&cookie.path) && (!cookie.secure || url.scheme() == "https"))
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect();
    (!values.is_empty()).then(|| values.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn platforms_match_whole_domains() {
        assert_eq!(detect_platform(&url("https://www.instagram.com/reel/a")), "instagram");
        assert_eq!(detect_platform(&url("https://x.com/a/status/1")), "x");
        assert_eq!(detect_platform(&url("https://www.netflix.com/")), "generic");
    }

    #[test]
    fn classifies_media() {
        assert_eq!(kind_from_url(&url("https://a.co/v/master.M3U8?x=1")), Some(Kind::Stream));
        assert_eq!(kind_from_url(&url("https://a.co/page")), None);
        assert_eq!(kind_from_response(&url("https://a.co/v"), "video/mp4"), Some(Kind::File));
        assert_eq!(kind_from_response(&url("https://a.co/1.m4s"), "video/mp4"), None);
        assert_eq!(kind_from_response(&url("https://a.co/v.mp4"), "text/html"), None);
        assert_eq!(kind_from_response(&url("https://a.co/v.mp4"), "application/octet-stream"), Some(Kind::File));
        assert_eq!(file_type(&url("https://a.co/v.webm"), "application/octet-stream"), ("webm", "video/webm"));
    }

    #[test]
    fn finds_escaped_urls() {
        let found = scan_text(r#"{"u":"https:\/\/cdn.movies.co\/a.mp4?x=1\u0026y=2","z":"https://cdn.movies.co/a.png"}"#);
        assert_eq!(found, [url("https://cdn.movies.co/a.mp4?x=1&y=2")]);
    }

    #[test]
    fn strips_byte_ranges_only_when_present() {
        let ranged = url("https://a.co/v.mp4?k=1&bytestart=0&byteend=9");
        assert_eq!(without_byte_range(ranged), url("https://a.co/v.mp4?k=1"));
        let signed = "https://a.co/v.mp4?sig=a%2Fb";
        assert_eq!(without_byte_range(url(signed)).as_str(), signed);
    }

    #[test]
    fn prefers_the_video_of_the_thumbnail() {
        let reply = (url("https://video.twimg.com/amplify_video/1732825400169078784/a.m3u8"), Kind::Stream);
        let main = (url("https://video.twimg.com/ext_tw_video/1732820284301058052/b.m3u8"), Kind::Stream);
        let thumbnail = "https://pbs.twimg.com/ext_tw_video_thumb/1732820284301058052/pu/img/x";
        let tweet = url("https://x.com/a/status/1");
        assert_eq!(prefer_main(vec![reply.clone(), main.clone()], thumbnail, &tweet), [main.clone()]);
        assert!(prefer_main(vec![reply.clone()], thumbnail, &tweet).is_empty());

        let generic = url("https://a.co/");
        assert_eq!(prefer_main(vec![reply.clone(), main.clone()], thumbnail, &generic), [main.clone(), reply.clone()]);
        assert_eq!(prefer_main(vec![reply.clone(), main.clone()], "", &generic), [reply, main]);
    }

    #[test]
    fn x_only_takes_tweet_videos() {
        let tweet = url("https://x.com/a/status/1");
        assert!(is_site_asset(&url("https://abs.twimg.com/images/radar_promo_v2.mp4"), &tweet));
        assert!(is_site_asset(&url("https://chat.x.com/embed-v1.json"), &tweet));
        assert!(!is_site_asset(&url("https://video.twimg.com/ext_tw_video/1/pu/vid/a.mp4"), &tweet));
        let other = url("https://a.co/page");
        assert!(is_site_asset(&url("https://abs.twimg.com/images/radar_promo_v2.mp4"), &other));
        assert!(!is_site_asset(&url("https://video.twimg.com/a.mp4"), &other));
        assert!(!is_site_asset(&url("https://cdn.a.co/v.mp4"), &other));
    }

    #[test]
    fn ytdlp_helpers() {
        assert_eq!(file_type_from_extension("WEBM"), ("webm", "video/webm"));
        assert!(netscape_cookie_file(".a.co\tTRUE").starts_with("# Netscape HTTP Cookie File\n.a.co"));
        assert_eq!(netscape_cookie_file("# Netscape HTTP Cookie File\nx"), "# Netscape HTTP Cookie File\nx");
        let bot = "ERROR: [youtube] abc: Sign in to confirm you’re not a bot.";
        assert!(ytdlp_error(bot).starts_with("YouTube bloqueó"));
        assert_eq!(ytdlp_error("ERROR: Unsupported URL: https://a.co"), "Esa página no es compatible.");
        let instagram = "ERROR: Check if this post is accessible in your browser without being logged-in.";
        assert_eq!(ytdlp_error(instagram), "El video es privado o requiere iniciar sesión.");
        assert_eq!(ytdlp_error("ERROR: boom"), YTDLP_GENERIC_ERROR);
        let tombstone = "ERROR: [twitter] 2137882962909614523: No video could be found in this tweet";
        assert!(ytdlp_error(tombstone).starts_with("Ese tuit no tiene"));
    }

    #[test]
    fn instagram_embeds() {
        let pages = pages_to_visit(&url("https://www.instagram.com/reel/abc/?igsh=1"));
        assert_eq!(pages[1].as_str(), "https://www.instagram.com/reel/abc/embed/captioned/");
        assert_eq!(pages_to_visit(&url("https://a.co/p/1")).len(), 1);
    }

    #[test]
    fn titles_are_safe_filenames() {
        assert_eq!(clean_title("  ../a/b:\n c? "), "a b c");
        assert_eq!(clean_title("..."), "");
    }

    #[test]
    fn netscape_cookies() {
        let text = "# Netscape\n#HttpOnly_.a.co\tTRUE\t/\tTRUE\t0\tsid\tx\r\n.a.co\tTRUE\t/\tFALSE\t99\tb\ty\nbad";
        let cookies = parse_cookies(text);
        assert_eq!(cookies.len(), 2);
        assert_eq!((cookies[0].http_only, cookies[0].value.as_str()), (Some(true), "x"));
        assert!(cookies[0].expires.is_none() && cookies[1].expires.is_some());
    }
}
