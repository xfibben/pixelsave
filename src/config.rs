use std::{env, path::PathBuf, str::FromStr, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, prelude::BASE64_STANDARD};
use url::Url;

pub struct Config {
    pub port: u16,
    pub data_dir: PathBuf,
    pub gtm_id: Option<String>,
    /// Direccion publica del sitio (https://midominio.com) para la URL canonica y el sitemap.
    pub public_url: Option<String>,
    pub workers: usize,
    /// Tiempo maximo que un archivo listo espera en el disco a que lo descarguen.
    pub retention: chrono::Duration,
    pub job_timeout: Duration,
    pub browser_timeout: Duration,
    pub browser_wait: Duration,
    pub max_file_bytes: u64,
    /// Contenido de un cookies.txt en formato Netscape.
    pub cookies: String,
    pub upstream_proxy: Option<Url>,
    pub allow_private_networks: bool,
    pub chromium: PathBuf,
}

/// Compose pasa las variables sin definir como cadena vacia: se tratan igual que ausentes.
fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn parse<T: FromStr>(name: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match var(name) {
        Some(value) => value.trim().parse().with_context(|| format!("{name} no es valido: {value}")),
        None => Ok(default),
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let cookies = if let Some(path) = var("COOKIES_FILE") {
            std::fs::read_to_string(&path).with_context(|| format!("no se pudo leer COOKIES_FILE ({path})"))?
        } else if let Some(text) = var("COOKIES_TEXT") {
            text
        } else if let Some(encoded) = var("COOKIES_BASE64") {
            let bytes = BASE64_STANDARD.decode(encoded.trim()).context("COOKIES_BASE64 no es base64 valido")?;
            String::from_utf8(bytes).context("COOKIES_BASE64 no contiene texto UTF-8")?
        } else {
            String::new()
        };

        let upstream_proxy = match var("PROXY_URL") {
            Some(value) => {
                // No se incluye el valor en el error: puede llevar credenciales.
                let url = Url::parse(value.trim()).context("PROXY_URL no es una URL valida")?;
                ensure!(url.scheme() == "http" && url.host_str().is_some(), "PROXY_URL debe empezar por http://");
                Some(url)
            }
            None => None,
        };

        let gtm_id = var("GTM_ID");
        if let Some(id) = &gtm_id
            && !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            bail!("GTM_ID solo puede contener letras, numeros y guiones");
        }

        let public_url = match var("PUBLIC_URL") {
            Some(value) => {
                let url = Url::parse(value.trim()).context("PUBLIC_URL no es una URL valida")?;
                ensure!(
                    matches!(url.scheme(), "http" | "https") && url.host_str().is_some() && url.query().is_none(),
                    "PUBLIC_URL debe ser algo como https://midominio.com"
                );
                Some(url.as_str().trim_end_matches('/').to_owned())
            }
            None => None,
        };

        Ok(Self {
            port: parse("PORT", 8080)?,
            data_dir: parse("DATA_DIR", PathBuf::from("/data"))?,
            gtm_id,
            public_url,
            workers: parse("WORKER_CONCURRENCY", 2usize)?.max(1),
            retention: chrono::Duration::minutes(parse("FILE_RETENTION_MINUTES", 15u32)?.into()),
            job_timeout: Duration::from_secs(parse("JOB_TIMEOUT_SECONDS", 600)?),
            browser_timeout: Duration::from_secs(parse("BROWSER_TIMEOUT_SECONDS", 90)?),
            browser_wait: Duration::from_millis(parse("BROWSER_WAIT_AFTER_LOAD_MS", 4000)?),
            max_file_bytes: parse("MAX_FILE_SIZE_MB", 2048u64)?.saturating_mul(1024 * 1024),
            cookies,
            upstream_proxy,
            allow_private_networks: parse("ALLOW_PRIVATE_NETWORKS", false)?,
            chromium: parse("CHROMIUM_PATH", PathBuf::from("/usr/bin/chromium"))?,
        })
    }
}
