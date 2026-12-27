//! Downloading an issuer's key set over HTTPS (`jwks = "https://…"`): one GET with rustls, a deadline for the
//! whole exchange, a ceiling on the size of the answer and no redirects. The caching, the renewal and
//! the rate limit live in `auth::KeyStore`; this file only fetches.
//!
//! Trust: the issuer's certificate is checked against `jwks_ca_file` when it is set (a private CA),
//! and otherwise against the system's bundle of root certificates (the first of the usual paths that
//! exists). There is no way to switch the check off.

// lang:file

use jig_types::{msg, tr};
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;

use crate::jwt::{Check, Denied};

/// Everything needed to fetch one key set.
#[derive(Debug, Clone)]
pub struct JwksUrl {
    pub url: String,
    pub ca_file: Option<PathBuf>,
    pub timeout: Duration,
    pub max_bytes: usize,
}

struct Target {
    host: String,
    port: u16,
    authority: String,
    path: String,
}

/// Splits `https://host[:port]/path?query`. No other scheme, no user info, no fragment.
fn parse_url(url: &str) -> Result<Target, String> {
    let rest = url.strip_prefix("https://").ok_or(
        msg!(es: "la URL debe empezar por https://", en: "the URL must start with https://").get(),
    )?;
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
        Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(msg!(
            es: "la URL no trae servidor, o trae usuario (no se admite)",
            en: "the URL has no host, or has a user (not allowed)"
        )
        .get()
        .into());
    }
    if path.contains('#') || path.chars().any(|c| c.is_control() || c == ' ') {
        return Err(msg!(
            es: "la URL no puede llevar fragmento, espacios ni caracteres de control",
            en: "the URL cannot have a fragment, spaces or control characters"
        )
        .get()
        .into());
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner
            .split_once(']')
            .ok_or(msg!(es: "dirección IPv6 sin cerrar", en: "unclosed IPv6 address").get())?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => {
                return Err(msg!(
                    es: "texto sobrante tras la dirección IPv6",
                    en: "extra text after the IPv6 address"
                )
                .get()
                .into());
            }
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(p) => p.parse::<u16>().map_err(|_| {
            msg!(es: "puerto inválido", en: "invalid port")
                .get()
                .to_string()
        })?,
        None => 443,
    };
    if host.is_empty() {
        return Err(
            msg!(es: "la URL no trae servidor", en: "the URL has no host")
                .get()
                .into(),
        );
    }
    Ok(Target {
        host: host.to_string(),
        port,
        authority: authority.to_string(),
        path,
    })
}

/// Checks the URL at configuration time.
pub fn check_url(url: &str) -> Result<(), String> {
    parse_url(url).map(|_| ())
}

async fn get(src: &JwksUrl) -> Check<String> {
    let target = parse_url(&src.url).map_err(Denied::new)?;
    let tls = crate::tls_connector(src.ca_file.as_deref()).map_err(Denied::new)?;
    let name = ServerName::try_from(target.host.clone()).map_err(|_| {
        Denied::new(msg!(es: "nombre de servidor inválido", en: "invalid host name").get())
    })?;
    let tcp = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .map_err(|e| {
            Denied::new(tr!(es: "no se pudo conectar: {e}", en: "could not connect: {e}"))
        })?;
    let stream = tls
        .connect(name, tcp)
        .await
        .map_err(|e| Denied::new(format!("TLS: {e}")))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| Denied::new(format!("HTTP: {e}")))?;
    tokio::spawn(conn);
    let request = Request::get(target.path.as_str())
        .header(header::HOST, target.authority.as_str())
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, "jigd")
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .map_err(|e| Denied::new(tr!(es: "petición inválida: {e}", en: "invalid request: {e}")))?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| Denied::new(format!("HTTP: {e}")))?;
    if response.status() != StatusCode::OK {
        return Err(Denied::new(
            tr!(es: "el JWKS respondió {}", en: "the JWKS answered {}",
                response.status()
            ),
        ));
    }
    let too_big = || {
        Denied::new(
            tr!(es: "el JWKS pasa de {} bytes", en: "the JWKS is over {} bytes", src.max_bytes),
        )
    };
    if response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|n| n > src.max_bytes)
    {
        return Err(too_big());
    }
    let mut body = response.into_body();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| Denied::new(format!("HTTP: {e}")))?;
        if let Some(data) = frame.data_ref() {
            if buf.len() + data.len() > src.max_bytes {
                return Err(too_big());
            }
            buf.extend_from_slice(data);
        }
    }
    String::from_utf8(buf).map_err(|_| {
        Denied::new(msg!(es: "el JWKS no es UTF-8", en: "the JWKS is not UTF-8").get())
    })
}

/// Downloads the key set, blocking the calling thread for at most `src.timeout`. The exchange runs on
/// a thread and a small runtime of its own, so it is safe to call from inside the server's runtime.
pub fn fetch(src: &JwksUrl) -> Check<String> {
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Denied::new(tr!(es: "no se pudo crear el motor: {e}", en: "could not create the runtime: {e}")))?;
        runtime.block_on(async {
            tokio::time::timeout(src.timeout, get(src))
                .await
                .map_err(|_| Denied::new(msg!(es: "tiempo agotado descargando el JWKS", en: "timed out downloading the JWKS").get()))?
        })
    };
    let result = std::thread::scope(|s| s.spawn(run).join());
    result.map_err(|_| {
        Denied::new(msg!(es: "falló la descarga del JWKS", en: "the JWKS download failed").get())
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_split_and_the_odd_ones_refused() {
        let t = parse_url("https://id.example.com/.well-known/jwks.json").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("id.example.com", 443, "/.well-known/jwks.json")
        );
        let t = parse_url("https://127.0.0.1:8443").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("127.0.0.1", 8443, "/")
        );
        let t = parse_url("https://[::1]:9/k?x=1").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("::1", 9, "/k?x=1")
        );
        assert_eq!(parse_url("https://h?x=1").unwrap().path, "/?x=1");
        for bad in [
            "http://h/k",
            "ftp://h/k",
            "h/k",
            "https://",
            "https:///k",
            "https://u:p@h/k",
            "https://h:99999/k",
            "https://h/k#f",
            "https://h/a b",
            "https://[::1/k",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }
}
