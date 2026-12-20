//! Proxy HTTP local por el que sale todo el trafico de Chromium, ffmpeg y reqwest.
//!
//! Como el servicio abre URLs que envia cualquiera, este es el unico punto donde se
//! resuelve el DNS y se comprueba que el destino sea una IP publica. Asi una redireccion,
//! un subrecurso o un manifest no pueden alcanzar la red interna ni los metadatos de la nube.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, prelude::BASE64_STANDARD};
use percent_encoding::percent_decode_str;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream, lookup_host},
    time::timeout,
};
use url::Url;

use crate::config::Config;

const MAX_HEAD: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub async fn start(config: Arc<Config>) -> Result<SocketAddr> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let config = config.clone();
            tokio::spawn(async move {
                if let Err(error) = handle(client, &config).await {
                    tracing::debug!("proxy: {error:#}");
                }
            });
        }
    });
    Ok(address)
}

async fn handle(mut client: TcpStream, config: &Config) -> Result<()> {
    let (head, rest) = timeout(CONNECT_TIMEOUT, read_head(&mut client)).await??;
    match open(&head, config).await {
        Ok((mut server, to_server, to_client)) => {
            server.write_all(&to_server).await?;
            server.write_all(&rest).await?;
            client.write_all(&to_client).await?;
            copy_bidirectional(&mut client, &mut server).await?;
            Ok(())
        }
        Err(error) => {
            client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            Err(error)
        }
    }
}

/// Lee hasta la linea en blanco; devuelve la cabecera y los bytes sobrantes.
async fn read_head(stream: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            buffer.truncate(end);
            return Ok((String::from_utf8(buffer)?, rest));
        }
        ensure!(buffer.len() < MAX_HEAD, "cabecera demasiado grande");
        ensure!(stream.read_buf(&mut buffer).await? > 0, "conexion cerrada antes de la cabecera");
    }
}

/// Conecta con el destino. Devuelve tambien lo que hay que enviar a cada lado al empezar.
async fn open(head: &str, config: &Config) -> Result<(TcpStream, Vec<u8>, Vec<u8>)> {
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target)) = (request.next(), request.next()) else {
        bail!("peticion mal formada");
    };
    let is_connect = method == "CONNECT";
    let url = Url::parse(&if is_connect { format!("http://{target}") } else { target.to_owned() })?;
    ensure!(url.scheme() == "http", "esquema no permitido");
    let host = url.host_str().context("falta el host")?;
    let port = if is_connect {
        // Url omite el puerto 80 por ser el predeterminado de http.
        url.port().unwrap_or(80)
    } else {
        url.port_or_known_default().context("falta el puerto")?
    };

    let addresses = resolve(host, port, config.allow_private_networks).await?;
    let upstream = config.upstream_proxy.as_ref();
    let mut server = match upstream {
        Some(proxy) => {
            let address = (proxy.host_str().unwrap_or_default().to_owned(), proxy.port_or_known_default().unwrap_or(80));
            timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await?.context("proxy externo inaccesible")?
        }
        None => timeout(CONNECT_TIMEOUT, TcpStream::connect(&addresses[..])).await??,
    };

    if is_connect {
        let mut leftover = Vec::new();
        if let Some(proxy) = upstream {
            let hello = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{}\r\n", proxy_auth(proxy));
            server.write_all(hello.as_bytes()).await?;
            let (reply, rest) = timeout(CONNECT_TIMEOUT, read_head(&mut server)).await??;
            ensure!(reply.split(' ').nth(1) == Some("200"), "el proxy externo rechazo la conexion");
            leftover = rest;
        }
        let mut to_client = b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec();
        to_client.extend(leftover);
        return Ok((server, Vec::new(), to_client));
    }

    // Peticion http:// en claro: una por conexion, para que cada destino pase por el filtro.
    let target = match upstream {
        Some(_) => url.as_str().to_owned(),
        None => url[url::Position::BeforePath..url::Position::AfterQuery].to_owned(),
    };
    let mut to_server = format!("{method} {target} HTTP/1.1\r\n");
    for line in lines {
        let name = line.split(':').next().unwrap_or_default().to_ascii_lowercase();
        if !name.starts_with("proxy-") && name != "connection" {
            to_server.push_str(line);
            to_server.push_str("\r\n");
        }
    }
    if let Some(proxy) = upstream {
        to_server.push_str(&proxy_auth(proxy));
    }
    to_server.push_str("Connection: close\r\n\r\n");
    Ok((server, to_server.into_bytes(), Vec::new()))
}

fn proxy_auth(proxy: &Url) -> String {
    if proxy.username().is_empty() {
        return String::new();
    }
    let decode = |value| percent_decode_str(value).decode_utf8_lossy().into_owned();
    let credentials = format!("{}:{}", decode(proxy.username()), decode(proxy.password().unwrap_or_default()));
    format!("Proxy-Authorization: Basic {}\r\n", BASE64_STANDARD.encode(credentials))
}

async fn resolve(host: &str, port: u16, allow_private: bool) -> Result<Vec<SocketAddr>> {
    let host = host.trim_matches(['[', ']']);
    let addresses: Vec<_> = timeout(CONNECT_TIMEOUT, lookup_host((host, port)))
        .await?
        .with_context(|| format!("no se pudo resolver {host}"))?
        .filter(|address| allow_private || is_public(address.ip()))
        .collect();
    ensure!(!addresses.is_empty(), "{host} apunta a una red no permitida");
    Ok(addresses)
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(|| is_public_v6(ip), is_public_v4),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // Solo unicast global, sin Teredo, documentacion ni 6to4 (que pueden ocultar una IPv4 privada).
    let [a, b, ..] = ip.segments();
    a & 0xe000 == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b == 0 || b == 0x0db8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses() {
        for ip in ["8.8.8.8", "1.1.1.1", "172.32.0.1", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1", "10.0.0.1", "172.17.0.1", "192.168.1.1", "169.254.169.254", "0.0.0.0", "100.64.0.1",
            "224.0.0.1", "::1", "::", "fe80::1", "fc00::1", "::ffff:127.0.0.1", "2002:7f00:1::", "64:ff9b::7f00:1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn blocks_names_that_resolve_to_loopback() {
        assert!(resolve("localhost", 80, false).await.is_err());
        assert!(resolve("[::1]", 80, false).await.is_err());
        assert!(resolve("localhost", 80, true).await.is_ok());
    }
}
