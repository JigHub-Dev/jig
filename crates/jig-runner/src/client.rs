//! How a runner talks to a `jigd`: `POST /v1/<op>` over HTTPS with its token and a DPoP proof signed by the
//! runner's own Ed25519 key, the same key that signs its results (P16 §2.3). The runner is always the client:
//! it opens no port. The token is issued by someone else and read from a file before every request, so
//! whoever issues it (the issuer, or the test double in `examples/`) only has to rewrite that file.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper::{Request, Response, header};
use hyper_util::rt::TokioIo;
use jig_types::{ErrorCode, JigError, Result};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};

use crate::login::Session;
use crate::tips::{self, SseEvent, SseParser};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Where the system keeps its root certificates, in the order they are tried.
const SYSTEM_BUNDLES: [&str; 4] = [
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
];
/// Time a request may take beyond what the server is asked to wait.
const SLACK: Duration = Duration::from_secs(60);

fn fail(message: impl Into<String>) -> JigError {
    JigError::new(ErrorCode::Io, message)
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .to_vec()
}

pub(crate) fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| fail("no hay azar del sistema"))?;
    Ok(b64(&bytes))
}

/// An Ed25519 key kept in a file only its owner reads. It is never printed.
pub struct Key {
    pair: Ed25519KeyPair,
}

impl Key {
    /// Reads the key of `path`, creating it (mode 0600) the first time.
    pub fn load_or_create(path: &Path) -> Result<Key> {
        if !path.exists() {
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .map_err(|_| fail("no se pudo generar la clave"))?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(pkcs8.as_ref())?;
        }
        let bytes = std::fs::read(path)?;
        let pair = Ed25519KeyPair::from_pkcs8(&bytes)
            .map_err(|_| fail(format!("{} no es una clave Ed25519", path.display())))?;
        Ok(Key { pair })
    }

    /// The public key as a JWK.
    pub fn jwk(&self) -> Value {
        json!({"kty": "OKP", "crv": "Ed25519", "x": b64(self.pair.public_key().as_ref())})
    }

    /// The RFC 7638 thumbprint: what a token's `cnf.jkt` must say.
    pub fn thumbprint(&self) -> String {
        let canonical = format!(
            "{{\"crv\":\"Ed25519\",\"kty\":\"OKP\",\"x\":\"{}\"}}",
            b64(self.pair.public_key().as_ref())
        );
        b64(&sha256(canonical.as_bytes()))
    }

    /// A DPoP proof (RFC 9449) of a `POST` to `url`, bound to `token` when there is one.
    pub(crate) fn dpop(&self, url: &str, token: Option<&str>) -> Result<String> {
        self.proof("POST", url, token)
    }

    fn proof(&self, method: &str, url: &str, token: Option<&str>) -> Result<String> {
        let mut claims = json!({"jti": random_id()?, "htm": method, "htu": url, "iat": now_s()});
        if let Some(token) = token {
            claims["ath"] = json!(b64(&sha256(token.as_bytes())));
        }
        Ok(self.jws(
            &json!({"typ": "dpop+jwt", "alg": "Ed25519", "jwk": self.jwk()}),
            &claims,
        ))
    }

    /// A compact JWS of `claims` under `header`, signed with this key.
    pub fn jws(&self, header: &Value, claims: &Value) -> String {
        let input = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let signature = b64(self.pair.sign(input.as_bytes()).as_ref());
        format!("{input}.{signature}")
    }
}

/// A TLS client that trusts `ca_file` when given (a private CA) and the system's roots otherwise. There is no
/// way to switch the check off.
pub fn tls_connector(ca_file: Option<&Path>) -> std::result::Result<TlsConnector, String> {
    let mut roots = rustls::RootCertStore::empty();
    let path = match ca_file {
        Some(path) => path,
        None => SYSTEM_BUNDLES
            .iter()
            .map(Path::new)
            .find(|p| p.is_file())
            .ok_or("no hay almacén de certificados del sistema: indica un archivo de CA")?,
    };
    let mut added = 0;
    for cert in CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?
    {
        let cert = cert.map_err(|e| format!("{}: certificado ilegible: {e}", path.display()))?;
        // A bundle may carry a certificate rustls does not like; the rest still count.
        if roots.add(cert).is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err(format!("{} no trae ningún certificado", path.display()));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("versiones de TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Why there is no connection, for a person: a name that does not exist is not a server that is down.
fn unreachable(host: &str, address: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::ConnectionRefused {
        format!("{address} no acepta conexiones: el servidor está caído o el puerto no es ese")
    } else if e.to_string().contains("lookup address") {
        format!("no se encuentra {host}: revisa que esté bien escrito y que haya red")
    } else {
        format!("no se pudo conectar con {address}: comprueba la red")
    }
}

fn cut(host: &str) -> String {
    format!("se cortó la conexión con {host}")
}

/// Opens the connection, sends the request and returns the answer with its body still to be read,
/// with the sender that keeps the connection while the body is read.
async fn open(
    tls: &TlsConnector,
    host: &str,
    address: &str,
    request: Request<Full<Bytes>>,
) -> Result<(SendRequest<Full<Bytes>>, Response<Incoming>)> {
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| fail("nombre de servidor inválido"))?;
    let tcp = TcpStream::connect(address)
        .await
        .map_err(|e| fail(unreachable(host, address, &e)))?;
    let stream = tls.connect(name, tcp).await.map_err(|e| {
        fail(if e.to_string().contains("certificate") {
            format!("el certificado de {host} no es de confianza: comprueba la dirección")
        } else {
            format!("no se pudo abrir una conexión segura con {host}")
        })
    })?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| fail(cut(host)))?;
    tokio::spawn(conn);
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| fail(cut(host)))?;
    Ok((sender, response))
}

/// Status, the `Jig-Tip` header when the answer has one, and the whole body.
async fn send(
    tls: &TlsConnector,
    host: &str,
    address: &str,
    request: Request<Full<Bytes>>,
) -> Result<(u16, Option<String>, Vec<u8>)> {
    let (_sender, response) = open(tls, host, address, request).await?;
    let status = response.status().as_u16();
    let tip = tip_of(&response);
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|_| fail(cut(host)))?
        .to_bytes();
    Ok((status, tip, body.to_vec()))
}

fn tip_of(response: &Response<Incoming>) -> Option<String> {
    response
        .headers()
        .get(tips::TIP_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// One HTTPS request and its whole answer, within `limit`.
pub(crate) fn exchange(
    tls: &TlsConnector,
    host: &str,
    address: &str,
    request: Request<Full<Bytes>>,
    limit: Duration,
) -> Result<(u16, Vec<u8>)> {
    exchange_with_tip(tls, host, address, request, limit).map(|(status, _, body)| (status, body))
}

/// Like [`exchange`], keeping the `Jig-Tip` header of the answer.
fn exchange_with_tip(
    tls: &TlsConnector,
    host: &str,
    address: &str,
    request: Request<Full<Bytes>>,
    limit: Duration,
) -> Result<(u16, Option<String>, Vec<u8>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
    runtime.block_on(async {
        tokio::time::timeout(limit, send(tls, host, address, request))
            .await
            .map_err(|_| fail("tiempo agotado hablando con el servidor"))?
    })
}

/// Where the server is and who this runner is.
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// The server's public URL, `https://host[:port]`.
    pub url: String,
    /// `host:port` to connect to instead of the URL's (the certificate is still checked against the URL).
    pub connect: Option<String>,
    pub ca_file: Option<PathBuf>,
    /// The access token, read before every request.
    pub token_file: PathBuf,
}

/// The authenticated client of one runner.
pub struct Client {
    endpoint: Endpoint,
    authority: String,
    host: String,
    address: String,
    tls: TlsConnector,
    pub key: Key,
    /// Renews the token file when this machine logged in by itself (`jig runner login`).
    session: Option<Session>,
    /// Where the trunk tips the server announces are kept (the session's directory).
    tips: Option<PathBuf>,
}

impl Client {
    /// The server's public URL, as this runner was given it.
    pub(crate) fn server(&self) -> &str {
        &self.endpoint.url
    }

    pub fn new(endpoint: Endpoint, key: Key) -> Result<Client> {
        let url = endpoint.url.trim_end_matches('/');
        let authority = url
            .strip_prefix("https://")
            .filter(|a| !a.is_empty() && !a.contains(['/', '@', '?', '#']))
            .ok_or_else(|| {
                JigError::invalid("la URL del servidor es https://servidor[:puerto], sin ruta")
            })?
            .to_string();
        let (host, has_port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.parse::<u16>().is_ok() => (host.to_string(), true),
            _ => (authority.clone(), false),
        };
        let host = host.trim_matches(['[', ']']).to_string();
        let address = match &endpoint.connect {
            Some(a) => a.clone(),
            None if has_port => authority.clone(),
            None => format!("{authority}:443"),
        };
        let tls = tls_connector(endpoint.ca_file.as_deref()).map_err(JigError::invalid)?;
        let endpoint = Endpoint {
            url: url.to_string(),
            ..endpoint
        };
        Ok(Client {
            endpoint,
            authority,
            host,
            address,
            tls,
            key,
            session: None,
            tips: None,
        })
    }

    /// Keeps the token file fresh with the session of `dir`.
    pub fn with_session(mut self, session: Session) -> Client {
        self.session = Some(session);
        self
    }

    /// Keeps in `dir` the trunk tips the answers announce.
    pub fn keeping_tips(mut self, dir: &Path) -> Client {
        self.tips = Some(dir.to_path_buf());
        self
    }

    fn note_tip(&self, header: Option<&str>) {
        if let (Some(dir), Some(header)) = (&self.tips, header) {
            tips::record_header(dir, header);
        }
    }

    /// A `GET` request of `path` with the token and its proof. The proof covers the path without its
    /// query (RFC 9449).
    fn get_request(&self, path: &str, extra: &[(&str, &str)]) -> Result<Request<Full<Bytes>>> {
        let token = self.token()?;
        let bare = path.split('?').next().unwrap_or(path);
        let proof = self
            .key
            .proof("GET", &format!("{}{bare}", self.endpoint.url), Some(&token))?;
        let mut request = Request::get(path)
            .header(header::HOST, self.authority.as_str())
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof)
            .header(header::USER_AGENT, "jig");
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        request
            .body(Full::new(Bytes::new()))
            .map_err(|e| fail(format!("petición inválida: {e}")))
    }

    /// A conditional `GET` within `limit`: with `etag`, the server answers 304 and no body when
    /// nothing changed.
    pub fn get_if(
        &self,
        path: &str,
        etag: Option<&str>,
        limit: Duration,
    ) -> Result<(u16, Vec<u8>)> {
        let mut extra = vec![("accept", "application/json")];
        if let Some(etag) = etag {
            extra.push(("if-none-match", etag));
        }
        let request = self.get_request(path, &extra)?;
        let (status, tip, body) =
            exchange_with_tip(&self.tls, &self.host, &self.address, request, limit)?;
        self.note_tip(tip.as_deref());
        Ok((status, body))
    }

    /// Reads the server-sent events of `path` until the server ends the stream or `on_event` says
    /// `false`. `idle` is the longest silence accepted (the server sends heartbeats). Returns the HTTP
    /// status; anything but 200 carries no events.
    pub fn stream(
        &self,
        path: &str,
        last_event_id: Option<&str>,
        idle: Duration,
        on_event: &mut dyn FnMut(SseEvent) -> bool,
    ) -> Result<u16> {
        let mut extra = vec![("accept", "text/event-stream")];
        if let Some(id) = last_event_id {
            extra.push(("last-event-id", id));
        }
        let request = self.get_request(path, &extra)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
        runtime.block_on(async {
            let late = || fail("el servidor dejó de responder");
            let (_sender, response) =
                tokio::time::timeout(idle, open(&self.tls, &self.host, &self.address, request))
                    .await
                    .map_err(|_| late())??;
            let status = response.status().as_u16();
            if status != 200 {
                return Ok(status);
            }
            self.note_tip(tip_of(&response).as_deref());
            let mut body = response.into_body();
            let mut parser = SseParser::default();
            loop {
                let frame = tokio::time::timeout(idle, body.frame())
                    .await
                    .map_err(|_| late())?;
                let Some(frame) = frame else {
                    return Ok(status);
                };
                let frame = frame.map_err(|_| fail(cut(&self.host)))?;
                if let Ok(data) = frame.into_data() {
                    for event in parser.push(&data) {
                        if !on_event(event) {
                            return Ok(status);
                        }
                    }
                }
            }
        })
    }

    fn token(&self) -> Result<String> {
        if let Some(session) = &self.session {
            session.renew(&self.key)?;
        }
        let text = std::fs::read_to_string(&self.endpoint.token_file).map_err(|e| {
            fail(format!(
                "no se pudo leer el token de {}: {e}",
                self.endpoint.token_file.display()
            ))
        })?;
        Ok(text.trim().to_string())
    }

    /// Calls `op` and returns its result; the server's error keeps its `details.reason`.
    pub fn call(&self, op: &str, args: Value) -> Result<Value> {
        let (status, reply) = self.request(&random_id()?, op, args)?;
        if reply["ok"] == true {
            return Ok(reply["result"].clone());
        }
        let error = &reply["error"];
        let code = match error["code"].as_str() {
            Some("Gone") => ErrorCode::Gone,
            Some("Forbidden") => ErrorCode::Forbidden,
            Some("InvalidArgument") => ErrorCode::InvalidArgument,
            _ => ErrorCode::Io,
        };
        Err(JigError::new(
            code,
            format!(
                "{op}: el servidor respondió {status} {}",
                error["message"].as_str().unwrap_or_default()
            ),
        )
        .with_details(error["details"].clone()))
    }

    /// `GET <url><path>` with the token and its proof, as they are sent to `/v1`: the HTTP status and the
    /// body. The address is always this server's; redirects are not followed.
    pub fn get(&self, path: &str) -> Result<(u16, Vec<u8>)> {
        let token = self.token()?;
        let proof = self
            .key
            .proof("GET", &format!("{}{path}", self.endpoint.url), Some(&token))?;
        let request = Request::get(path)
            .header(header::HOST, self.authority.as_str())
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof)
            .header(header::ACCEPT, "application/json")
            .header(header::USER_AGENT, "jig")
            .body(Full::new(Bytes::new()))
            .map_err(|e| fail(format!("petición inválida: {e}")))?;
        exchange(&self.tls, &self.host, &self.address, request, SLACK)
    }

    /// Sends one request with the id `id` and returns the HTTP status and the whole answer, the same
    /// object the local socket answers. `Err` means there is no answer: repeat with the same `id`.
    pub fn request(&self, id: &str, op: &str, args: Value) -> Result<(u16, Value)> {
        let token = self.token()?;
        let path = format!("/v1/{op}");
        let proof = self
            .key
            .dpop(&format!("{}{path}", self.endpoint.url), Some(&token))?;
        let limit = SLACK + Duration::from_millis(args["wait_ms"].as_u64().unwrap_or(0));
        let body = json!({"id": id, "op": op, "args": args}).to_string();
        let request = Request::post(path.as_str())
            .header(header::HOST, self.authority.as_str())
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, "jig")
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| fail(format!("petición inválida: {e}")))?;
        let (status, tip, bytes) =
            exchange_with_tip(&self.tls, &self.host, &self.address, request, limit)?;
        self.note_tip(tip.as_deref());
        let reply: Value = serde_json::from_slice(&bytes)
            .map_err(|_| {
                fail(format!(
                    "{} respondió algo que no es de jig (código {status}): comprueba la dirección o inténtalo más tarde",
                    self.authority
                ))
            })?;
        Ok((status, reply))
    }
}
