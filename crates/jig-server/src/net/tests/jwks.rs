//! `jwks = "https://…"`: the key set is downloaded over HTTPS from a local test server (self-signed certificate
//! that the issuer config trusts through `jwks_ca_file`), cached, renewed on an unknown `kid` with a
//! rate limit, and the last good copy survives a failing download.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::super::auth::{Authenticator, Credentials, Principal};
use super::super::config;
use super::{AUD, Ed, ISS, T0, claims, header, jwt};

/// What the test server answers next.
#[derive(Clone)]
struct Reply {
    status: u16,
    body: Vec<u8>,
    delay: Duration,
    /// Send `Content-Length` (otherwise the body ends when the connection closes).
    length: bool,
}

struct Site {
    port: u16,
    ca: String,
    reply: Arc<Mutex<Reply>>,
    hits: Arc<AtomicUsize>,
    dir: tempfile::TempDir,
}

fn keys(list: &[Value]) -> Vec<u8> {
    json!({"keys": list}).to_string().into_bytes()
}

impl Site {
    fn start(first: Vec<u8>) -> Site {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.cert.der().clone()], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let reply = Arc::new(Mutex::new(Reply {
            status: 200,
            body: first,
            delay: Duration::ZERO,
            length: true,
        }));
        let hits = Arc::new(AtomicUsize::new(0));
        let (r, h) = (Arc::clone(&reply), Arc::clone(&hits));
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let (config, r, h) = (Arc::clone(&config), Arc::clone(&r), Arc::clone(&h));
                std::thread::spawn(move || {
                    let conn = rustls::ServerConnection::new(config).unwrap();
                    let mut tls = rustls::StreamOwned::new(conn, tcp);
                    let mut seen = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match tls.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => seen.extend_from_slice(&chunk[..n]),
                        }
                    }
                    h.fetch_add(1, Ordering::SeqCst);
                    let reply = r.lock().unwrap().clone();
                    std::thread::sleep(reply.delay);
                    let mut head = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nConnection: close\r\n",
                        reply.status
                    );
                    if reply.length {
                        head += &format!("Content-Length: {}\r\n", reply.body.len());
                    }
                    head += "\r\n";
                    let _ = tls.write_all(head.as_bytes());
                    let _ = tls.write_all(&reply.body);
                    let _ = tls.flush();
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.pem"), cert.cert.pem()).unwrap();
        Site {
            port,
            ca: cert.cert.pem(),
            reply,
            hits,
            dir,
        }
    }

    fn set(&self, f: impl FnOnce(&mut Reply)) {
        f(&mut self.reply.lock().unwrap());
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn config(&self, extra: &str) -> Result<Authenticator, String> {
        let text = format!(
            "[net]\nlisten = \"127.0.0.1:0\"\n[auth.issuers.a]\niss = \"{ISS}\"\naudience = \"{AUD}\"\n\
             jwks = \"https://localhost:{}/jwks.json\"\njwks_ca_file = \"ca.pem\"\ndpop = \"off\"\n{extra}\n",
            self.port
        );
        let cfg = config::parse(&text, self.dir.path())
            .map_err(|e| e.message)?
            .unwrap();
        Ok(Authenticator::new(&cfg.issuers))
    }
}

fn ask(auth: &Authenticator, key: &Ed, kid: &str, at: u64) -> Result<Principal, String> {
    let token = jwt(
        key,
        &header("Ed25519", kid),
        &claims(at, AUD, "all:read", None),
    );
    auth.authenticate(
        &Credentials {
            authorization: Some(&format!("Bearer {token}")),
            dpop: &[],
            method: "POST",
            htu: "https://jigd.test/v1/log",
        },
        at * 1000,
    )
    .map_err(|d| d.0)
}

#[test]
fn keys_are_downloaded_cached_and_renewed_on_an_unknown_kid_with_a_rate_limit() {
    let (old, new) = (Ed::new(), Ed::new());
    let site = Site::start(keys(&[old.kid_jwk("k1")]));
    let auth = site.config("").unwrap();
    auth.check_keys(T0 * 1000).unwrap();
    assert_eq!(site.hits(), 1);
    // The start left the keys in the cache: the tokens that follow download nothing.
    assert!(ask(&auth, &old, "k1", T0 + 1).is_ok());
    assert!(ask(&auth, &old, "k1", T0 + 2).is_ok());
    assert_eq!(site.hits(), 1);
    // The issuer rotated; the first token with the new kid forces one download (the last attempt
    // was more than `min_refresh_s` = 10 s ago, the start's).
    site.set(|r| r.body = keys(&[old.kid_jwk("k1"), new.kid_jwk("k2")]));
    assert!(ask(&auth, &new, "k2", T0 + 30).is_ok());
    let after = site.hits();
    assert_eq!(after, 2);
    // Unknown kids in a row: at most one download per `min_refresh_s`.
    let ghost = Ed::new();
    for t in 31..39 {
        assert!(
            ask(&auth, &ghost, "nope", T0 + t)
                .unwrap_err()
                .contains("kid")
        );
    }
    assert_eq!(site.hits(), after, "el límite de frecuencia");
    assert!(ask(&auth, &ghost, "nope", T0 + 60).is_err());
    assert_eq!(site.hits(), after + 1);
    // The cache expires by itself (default 300 s): one download, and a retired key stops working.
    site.set(|r| r.body = keys(&[new.kid_jwk("k2")]));
    assert!(ask(&auth, &new, "k2", T0 + 400).is_ok());
    assert!(
        ask(&auth, &old, "k1", T0 + 401)
            .unwrap_err()
            .contains("kid")
    );
}

#[test]
fn a_failing_download_keeps_the_last_good_copy_and_the_issuer_comes_back() {
    let (a, b) = (Ed::new(), Ed::new());
    let site = Site::start(keys(&[a.kid_jwk("k1")]));
    let auth = site.config("").unwrap();
    auth.check_keys(T0 * 1000).unwrap();
    for (status, body) in [
        (500, b"boom".to_vec()),
        (200, b"not json".to_vec()),
        (200, keys(&[])),
    ] {
        site.set(|r| {
            r.status = status;
            r.body = body;
        });
        // Far beyond the cache time, and the old key still works.
        let at = T0 + 1000 * (1 + site.hits() as u64);
        assert!(ask(&auth, &a, "k1", at).is_ok(), "{status}");
    }
    // The issuer is back with another key set.
    site.set(|r| {
        r.status = 200;
        r.body = keys(&[b.kid_jwk("k2")]);
    });
    let at = T0 + 100_000;
    assert!(ask(&auth, &b, "k2", at).is_ok());
    assert!(ask(&auth, &a, "k1", at + 1).is_err());
}

#[test]
fn a_failing_download_is_not_repeated_on_every_request() {
    let a = Ed::new();
    let site = Site::start(keys(&[a.kid_jwk("k1")]));
    let auth = site.config("").unwrap();
    auth.check_keys(T0 * 1000).unwrap();
    site.set(|r| r.status = 503);
    let before = site.hits();
    for i in 0..8 {
        assert!(ask(&auth, &a, "k1", T0 + 1000 + i).is_ok());
    }
    assert_eq!(site.hits(), before + 1);
}

#[test]
fn the_start_fails_when_the_first_download_does() {
    let a = Ed::new();
    let site = Site::start(keys(&[a.kid_jwk("k1")]));
    site.set(|r| r.status = 404);
    let e = site.config("").unwrap().check_keys(T0 * 1000).unwrap_err();
    assert!(e.contains("404"), "{e}");
    site.set(|r| {
        r.status = 200;
        r.body = b"{\"keys\": 3}".to_vec();
    });
    assert!(site.config("").unwrap().check_keys(T0 * 1000).is_err());
}

#[test]
fn the_answer_has_a_size_ceiling_with_or_without_content_length() {
    let a = Ed::new();
    let small = keys(&[a.kid_jwk("k1")]);
    let site = Site::start(small.clone());
    let cap = format!("jwks_max_bytes = {}", small.len());
    site.config(&cap).unwrap().check_keys(T0 * 1000).unwrap();
    let mut big = small.clone();
    big.extend(std::iter::repeat_n(b' ', 1));
    for length in [true, false] {
        site.set(|r| {
            r.body = big.clone();
            r.length = length;
        });
        let e = site
            .config(&cap)
            .unwrap()
            .check_keys(T0 * 1000)
            .unwrap_err();
        assert!(e.contains("pasa de"), "{length}: {e}");
    }
    // A huge body does not wait to be read whole either.
    site.set(|r| {
        r.body = vec![b' '; 4 * 1024 * 1024];
        r.length = false;
    });
    assert!(
        site.config("")
            .unwrap()
            .check_keys(T0 * 1000)
            .unwrap_err()
            .contains("pasa de")
    );
}

#[test]
fn a_slow_server_hits_the_deadline() {
    let a = Ed::new();
    let site = Site::start(keys(&[a.kid_jwk("k1")]));
    site.set(|r| r.delay = Duration::from_secs(4));
    let started = std::time::Instant::now();
    let e = site
        .config("jwks_timeout_s = 1")
        .unwrap()
        .check_keys(T0 * 1000)
        .unwrap_err();
    assert!(e.contains("tiempo agotado"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_certificate_the_issuer_config_does_not_trust_is_refused() {
    let a = Ed::new();
    let site = Site::start(keys(&[a.kid_jwk("k1")]));
    // Another CA than the one that signed the server's certificate.
    let other = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(site.dir.path().join("ca.pem"), other.cert.pem()).unwrap();
    let e = site.config("").unwrap().check_keys(T0 * 1000).unwrap_err();
    assert!(e.contains("TLS"), "{e}");
    assert!(!site.ca.is_empty());
}

#[test]
fn jwks_in_the_configuration() {
    let dir = Path::new(".");
    let with = |extra: &str| {
        let text = format!(
            "[net]\nlisten = \"127.0.0.1:0\"\n[auth.issuers.a]\niss = \"i\"\naudience = \"a\"\n{extra}\n"
        );
        config::parse(&text, dir).map(|_| ()).map_err(|e| e.message)
    };
    assert!(with("jwks = \"https://id.example.com/jwks.json\"").is_ok());
    assert!(with("jwks = \"https://id.example.com/jwks.json\"\njwks_ca_file = \"ca.pem\"").is_ok());
    for bad in [
        "jwks = \"http://id.example.com/jwks.json\"",
        "jwks = \"https://u:p@id.example.com/jwks.json\"",
        "jwks = \"https://id.example.com/jwks.json\"\njwks_url = \"https://id.example.com/jwks.json\"",
        "jwks = \"https://id.example.com/jwks.json\"\njwks_timeout_s = 0",
        "jwks = \"https://id.example.com/jwks.json\"\njwks_max_bytes = 0",
        "jwks = \"file://k.json\"\njwks_ca_file = \"ca.pem\"",
        "jwks_timeout_s = 3",
        "jwks = \"/etc/jwks.json\"",
        "jwks = \"file://\"",
    ] {
        assert!(with(bad).is_err(), "{bad}");
    }
}
