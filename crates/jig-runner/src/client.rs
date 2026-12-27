//! How a runner talks to a `jigd`: `POST /v1/<op>` over HTTPS with its token and a DPoP proof signed by the
//! runner's own Ed25519 key, the same key that signs its results (P16 §2.3). The runner is always the client:
//! it opens no port. The token is issued by someone else and read from a file before every request, so
//! whoever issues it (the issuer, or the test double in `examples/`) only has to rewrite that file.

// lang:file

use jig_fs::os::OpenOptionsExt;
use jig_types::{msg, tr};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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
use rustls::pki_types::ServerName;
use serde_json::{Value, json};

use crate::login::Session;
use crate::tips::{self, SseEvent, SseParser};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Time a request may take beyond what the server is asked to wait.
const SLACK: Duration = Duration::from_secs(60);

/// How long the answer to `op` is waited for.
fn patience(op: &str, args: &Value) -> Duration {
    // An uploaded history is checked and entered commit by commit before the answer, and the first
    // piece of a download waits for the whole bundle to be written.
    let work = if matches!(op, "git_bundle_apply" | "git_bundle") {
        Duration::from_secs(3600)
    } else if matches!(op, "history_apply" | "push_apply") {
        // The proxy in front of a hosted server waits this long; past it the request is asked again
        // and the server answers what it already did.
        Duration::from_secs(540)
    } else {
        Duration::from_millis(args["wait_ms"].as_u64().unwrap_or(0))
    };
    // Only in a debug build: a test makes a short wait of it.
    #[cfg(debug_assertions)]
    if op == "history_apply"
        && let Some(ms) = std::env::var("JIG_TEST_APPLY_PATIENCE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    SLACK + work
}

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
        .map_err(|_| fail(msg!(es: "no hay azar del sistema", en: "no system randomness").get()))?;
    Ok(b64(&bytes))
}

/// An Ed25519 key kept in a file only its owner reads. It is never printed.
pub struct Key {
    pair: Ed25519KeyPair,
}

impl Key {
    /// A key kept only in memory, for a client that signs nothing (see [`Client::anonymous`]).
    pub fn ephemeral() -> Result<Key> {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| {
            fail(msg!(es: "no se pudo generar la clave", en: "could not generate the key").get())
        })?;
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| {
            fail(msg!(es: "no se pudo generar la clave", en: "could not generate the key").get())
        })?;
        Ok(Key { pair })
    }

    /// Reads the key of `path`, creating it (mode 0600) the first time.
    pub fn load_or_create(path: &Path) -> Result<Key> {
        if !path.exists() {
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| {
                fail(
                    msg!(es: "no se pudo generar la clave", en: "could not generate the key").get(),
                )
            })?;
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
            .map_err(|_| fail(tr!(es: "{} no es una clave Ed25519", en: "{} is not an Ed25519 key", path.display())))?;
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

    pub(crate) fn proof(&self, method: &str, url: &str, token: Option<&str>) -> Result<String> {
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

/// Why there is no connection, for a person: a name that does not exist is not a server that is down.
fn unreachable(host: &str, address: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::ConnectionRefused {
        tr!(
            es: "{address} no acepta conexiones: el servidor está caído o el puerto no es ese",
            en: "{address} refuses connections: the server is down or the port is wrong")
    } else if e.to_string().contains("lookup address") {
        tr!(
            es: "no se encuentra {host}: revisa que esté bien escrito y que haya red",
            en: "{host} was not found: check the spelling and the network")
    } else {
        tr!(
            es: "no se pudo conectar con {address}: comprueba la red",
            en: "could not connect to {address}: check the network")
    }
}

fn cut(host: &str) -> String {
    tr!(es: "se cortó la conexión con {host}", en: "the connection to {host} was cut")
}

/// Opens the connection, sends the request and returns the answer with its body still to be read,
/// with the sender that keeps the connection while the body is read.
async fn open(
    tls: &TlsConnector,
    host: &str,
    address: &str,
    request: Request<Full<Bytes>>,
) -> Result<(SendRequest<Full<Bytes>>, Response<Incoming>)> {
    let mut sender = connect(tls, host, address).await?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| fail(cut(host)))?;
    Ok((sender, response))
}

fn health_of_jig(status: u16, body: &[u8]) -> bool {
    status == 200
        && serde_json::from_slice::<Value>(body).is_ok_and(|v| v["result"]["status"] == "ok")
}

fn not_offered(op: &str) -> Value {
    let list = match op {
        "projects" => {
            msg!(es: ": mira la lista en su web", en: ": see the list on its website").get()
        }
        _ => "",
    };
    json!({"ok": false, "error": {"code": "Unsupported",
        "message": tr!(
            es: "este servidor no ofrece esta orden ({op}){list}",
            en: "this server does not offer this command ({op}){list}"),
        "details": {"reason": "op_not_offered", "op": op}}})
}

#[cfg(test)]
mod not_offered_tests {
    use super::{health_of_jig, not_offered};

    #[test]
    fn only_a_health_of_jig_turns_a_404_into_an_operation_not_offered() {
        assert!(health_of_jig(
            200,
            br#"{"ok":true,"result":{"status":"ok"}}"#
        ));
        assert!(!health_of_jig(200, b"<html>hola</html>"));
        assert!(!health_of_jig(
            404,
            br#"{"ok":true,"result":{"status":"ok"}}"#
        ));
        let said = not_offered("projects");
        let message = said["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("no ofrece esta orden") && message.contains("web"),
            "{said}"
        );
        let other = not_offered("log").to_string();
        assert!(
            !other.contains("web") && !other.contains("conexión"),
            "{other}"
        );
    }
}

/// What a refused handshake is told as.
fn tls_refused(host: &str, why: &str) -> String {
    if why.contains("UnknownIssuer") {
        format!(
            "el certificado de {host} lo firma una autoridad que este equipo no conoce: si el servidor usa su propia CA, indícala con --ca <archivo.pem> (en jig login) o con la variable JIG_CA_FILE (en jig login, jig clone y las demás órdenes)"
        )
    } else if why.contains("certificate") {
        format!("el certificado de {host} no es de confianza: comprueba la dirección")
    } else {
        format!("no se pudo abrir una conexión segura con {host}")
    }
}

#[cfg(test)]
mod tls_tests {
    #[test]
    fn an_unknown_issuer_names_both_ways_to_give_the_ca() {
        let said = super::tls_refused("h.test", "invalid peer certificate: UnknownIssuer");
        assert!(
            said.contains("--ca") && said.contains("JIG_CA_FILE"),
            "{said}"
        );
        let other = super::tls_refused("h.test", "invalid peer certificate: Expired");
        assert!(!other.contains("JIG_CA_FILE"), "{other}");
    }
}

/// Opens a connection to the server.
async fn connect(
    tls: &TlsConnector,
    host: &str,
    address: &str,
) -> Result<SendRequest<Full<Bytes>>> {
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| fail("nombre de servidor inválido"))?;
    let tcp = TcpStream::connect(address)
        .await
        .map_err(|e| fail(unreachable(host, address, &e)))?;
    let stream = tls
        .connect(name, tcp)
        .await
        .map_err(|e| fail(tls_refused(host, &e.to_string())))?;
    let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| fail(cut(host)))?;
    tokio::spawn(conn);
    Ok(sender)
}

/// The largest answer of an outbox that is read.
const OUTBOX_REPLY: usize = 4 * 1024 * 1024;

/// One request over `stream` and its answer, at most [`OUTBOX_REPLY`] bytes of it.
async fn over<S>(stream: S, request: Request<Full<Bytes>>) -> Result<(u16, Vec<u8>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let failed = || fail("se cortó la conexión con el buzón del trabajo");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| failed())?;
    tokio::spawn(conn);
    let response = sender.send_request(request).await.map_err(|_| failed())?;
    let status = response.status().as_u16();
    let body = http_body_util::Limited::new(response.into_body(), OUTBOX_REPLY)
        .collect()
        .await
        .map_err(|_| failed())?
        .to_bytes();
    Ok((status, body.to_vec()))
}

/// The addresses of an outbox, if this runner may connect to all of them.
async fn resolve(target: &crate::job::Target, local: bool) -> Result<Vec<SocketAddr>> {
    let found: Vec<SocketAddr> = tokio::net::lookup_host(target.address.as_str())
        .await
        .map_err(|_| fail("no se encuentra el buzón del trabajo"))?
        .collect();
    crate::job::check_addresses(target.tls, &found, local)?;
    Ok(found)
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

/// The most bytes a compressed answer may become: the only one asked compressed carries at most 2 MiB
/// of content, in base64.
const UNPACKED_MAX: usize = 16 * 1024 * 1024;
/// The largest window a compressed answer may make the decoder keep: 2^23, 8 MiB.
const WINDOW_LOG_MAX: u32 = 23;

/// The body of an answer as it was before `encoding` (its `Content-Encoding`), of at most `max`
/// bytes when it came compressed.
fn unpacked(host: &str, encoding: Option<&str>, body: Vec<u8>, max: usize) -> Result<Vec<u8>> {
    match encoding.map(str::trim) {
        None => return Ok(body),
        Some(e) if e.is_empty() || e.eq_ignore_ascii_case("identity") => return Ok(body),
        Some(e) if e.eq_ignore_ascii_case("zstd") => {}
        Some(other) => {
            let other: String = other.chars().take(40).collect();
            return Err(fail(tr!(
                es: "{host} respondió con una compresión que no se le pidió ({other})",
                en: "{host} answered with a compression that was not asked for ({other})")));
        }
    }
    let unreadable = |_: std::io::Error| {
        fail(tr!(
            es: "{host} respondió comprimido y no se puede leer",
            en: "{host} sent a compressed answer that cannot be read"))
    };
    let mut decoder = zstd::stream::read::Decoder::new(body.as_slice()).map_err(unreadable)?;
    decoder.window_log_max(WINDOW_LOG_MAX).map_err(unreadable)?;
    let mut plain = Vec::new();
    let mut part = vec![0u8; 64 * 1024];
    loop {
        let n = match decoder.read(&mut part) {
            Ok(0) => return Ok(plain),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unreadable(e)),
        };
        let size = plain.len() + n;
        if size > max {
            return Err(fail(tr!(
                es: "{host} respondió más de lo que se admite (más de {max} bytes sin comprimir)",
                en: "{host} answered more than is accepted (over {max} bytes uncompressed)")));
        }
        // Grown by hand: left to itself the vector could reserve twice `max`.
        if size > plain.capacity() {
            plain.reserve_exact((plain.capacity() * 2).clamp(size, max) - plain.len());
        }
        plain.extend_from_slice(&part[..n]);
    }
}

/// An answer over a kept connection.
struct Answer {
    status: u16,
    /// The `Jig-Tip` header.
    tip: Option<String>,
    /// The `Content-Encoding` header, all of them.
    encoding: Option<String>,
    body: Vec<u8>,
}

fn encoding_of(response: &Response<Incoming>) -> Option<String> {
    let all: Vec<_> = response
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// An open connection and the engine that drives it.
struct Kept {
    runtime: tokio::runtime::Runtime,
    sender: SendRequest<Full<Bytes>>,
}

/// The most connections kept between requests.
const KEPT: usize = 4;

impl Kept {
    fn open(tls: &TlsConnector, host: &str, address: &str, limit: Duration) -> Result<Kept> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
        let sender = runtime.block_on(async {
            tokio::time::timeout(limit, connect(tls, host, address))
                .await
                .map_err(|_| fail("tiempo agotado hablando con el servidor"))?
        })?;
        Ok(Kept { runtime, sender })
    }

    /// One request and its answer over this connection.
    fn send(
        &mut self,
        host: &str,
        request: Request<Full<Bytes>>,
        limit: Duration,
    ) -> Result<Answer> {
        let sender = &mut self.sender;
        self.runtime.block_on(async {
            let answered = async {
                sender.ready().await.map_err(|_| fail(cut(host)))?;
                let response = sender
                    .send_request(request)
                    .await
                    .map_err(|_| fail(cut(host)))?;
                let status = response.status().as_u16();
                let tip = tip_of(&response);
                let encoding = encoding_of(&response);
                let body = response
                    .into_body()
                    .collect()
                    .await
                    .map_err(|_| fail(cut(host)))?
                    .to_bytes();
                Ok(Answer {
                    status,
                    tip,
                    encoding,
                    body: body.to_vec(),
                })
            };
            tokio::time::timeout(limit, answered)
                .await
                .map_err(|_| fail("tiempo agotado hablando con el servidor"))?
        })
    }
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
    /// Sends neither token nor proof.
    anonymous: bool,
    /// Where the trunk tips the server announces are kept (the session's directory).
    tips: Option<PathBuf>,
    /// Connections left open by earlier requests, for the next ones.
    kept: std::sync::Mutex<Vec<Kept>>,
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
        let tls = jig_net::tls_connector(endpoint.ca_file.as_deref()).map_err(JigError::invalid)?;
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
            anonymous: false,
            tips: None,
            kept: Default::default(),
        })
    }

    /// Keeps the token file fresh with the session of `dir`.
    pub fn with_session(mut self, session: Session) -> Client {
        self.session = Some(session);
        self
    }

    /// Sends no token and no DPoP proof: what a public project lets anybody read.
    pub fn anonymous(mut self) -> Client {
        self.anonymous = true;
        self
    }

    pub fn is_anonymous(&self) -> bool {
        self.anonymous
    }

    /// The request with the token and its proof of `method` on `url`; unchanged for an anonymous one.
    fn signed(
        &self,
        request: hyper::http::request::Builder,
        method: &str,
        url: &str,
    ) -> Result<hyper::http::request::Builder> {
        if self.anonymous {
            return Ok(request);
        }
        let token = self.token()?;
        let proof = self.key.proof(method, url, Some(&token))?;
        Ok(request
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof))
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

    /// Refuses an outbox this runner may not reach (`job::check_addresses`), without connecting to it.
    pub(crate) fn check_outbox(&self, target: &crate::job::Target, local: bool) -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), resolve(target, local))
                .await
                .map_err(|_| fail("tiempo agotado buscando el buzón del trabajo"))?
                .map(drop)
        })
    }

    /// One request to the outbox of a job: its own token, and a proof of this runner's key over
    /// `url`. The server's token never goes there, redirects are not followed and no error says the
    /// address or the token.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn outbox_request(
        &self,
        target: &crate::job::Target,
        local: bool,
        method: &str,
        path: &str,
        url: &str,
        token: &str,
        body: Vec<u8>,
        limit: Duration,
    ) -> Result<(u16, Vec<u8>)> {
        let proof = self.key.proof(method, url, Some(token))?;
        let request = Request::builder()
            .method(method)
            .uri(format!("{}{path}", target.base))
            .header(header::HOST, target.authority.as_str())
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("dpop", proof)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT_LANGUAGE, jig_types::lang::current().code())
            .header(header::USER_AGENT, "jig")
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| fail("petición al buzón inválida"))?;
        let unreachable = || fail("no se pudo conectar con el buzón del trabajo");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
        runtime.block_on(async {
            tokio::time::timeout(limit, async {
                // The addresses checked are the ones connected to: the name is not asked again.
                let addresses = resolve(target, local).await?;
                let tcp = TcpStream::connect(addresses.as_slice())
                    .await
                    .map_err(|_| unreachable())?;
                if !target.tls {
                    return over(tcp, request).await;
                }
                let name = ServerName::try_from(target.host.clone()).map_err(|_| unreachable())?;
                let stream = self
                    .tls
                    .connect(name, tcp)
                    .await
                    .map_err(|_| unreachable())?;
                over(stream, request).await
            })
            .await
            .map_err(|_| fail("tiempo agotado hablando con el buzón del trabajo"))?
        })
    }

    /// A `GET` request of `path` with the token and its proof. The proof covers the path without its
    /// query (RFC 9449).
    fn get_request(&self, path: &str, extra: &[(&str, &str)]) -> Result<Request<Full<Bytes>>> {
        let bare = path.split('?').next().unwrap_or(path);
        let request = Request::get(path)
            .header(header::HOST, self.authority.as_str())
            .header(header::ACCEPT_LANGUAGE, jig_types::lang::current().code())
            .header(header::USER_AGENT, "jig");
        let mut request = self.signed(request, "GET", &format!("{}{bare}", self.endpoint.url))?;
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

    /// Replaces the token `refused` with a new one. `false`: this machine has no session to ask with.
    pub(crate) fn renew_rejected(&self, refused: &str) -> Result<bool> {
        let Some(session) = &self.session else {
            return Ok(false);
        };
        session.renew_rejected(&self.key, refused)?;
        Ok(true)
    }

    pub(crate) fn token(&self) -> Result<String> {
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
        let request = Request::get(path)
            .header(header::HOST, self.authority.as_str())
            .header(header::ACCEPT, "application/json")
            .header(header::ACCEPT_LANGUAGE, jig_types::lang::current().code())
            .header(header::USER_AGENT, "jig");
        let request = self
            .signed(request, "GET", &format!("{}{path}", self.endpoint.url))?
            .body(Full::new(Bytes::new()))
            .map_err(|e| fail(format!("petición inválida: {e}")))?;
        exchange(&self.tls, &self.host, &self.address, request, SLACK)
    }

    /// Sends one request with the id `id` and returns the HTTP status and the whole answer, the same
    /// object the local socket answers. `Err` means there is no answer: repeat with the same `id`.
    pub fn request(&self, id: &str, op: &str, args: Value) -> Result<(u16, Value)> {
        let path = format!("/v1/{op}");
        let limit = patience(op, &args);
        let mut body = json!({"id": id, "op": op, "args": args});
        jig_types::lang::stamp(&mut body);
        let body = body.to_string();
        let body = Bytes::from(body);
        // Signed each time it is sent: a proof is good once.
        let build = || {
            let request = Request::post(path.as_str())
                .header(header::HOST, self.authority.as_str())
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT_LANGUAGE, jig_types::lang::current().code())
                .header(header::USER_AGENT, "jig");
            // The contents a copy brings are the only bulk worth compressing.
            let request = match op {
                "trunk_blobs" => request.header(header::ACCEPT_ENCODING, "zstd"),
                _ => request,
            };
            self.signed(request, "POST", &format!("{}{path}", self.endpoint.url))?
                .body(Full::new(body.clone()))
                .map_err(|e| fail(format!("petición inválida: {e}")))
        };
        let Answer {
            status,
            tip,
            encoding,
            mut body,
        } = self.send_kept(&build, limit)?;
        self.note_tip(tip.as_deref());
        if op == "trunk_blobs" {
            body = unpacked(&self.authority, encoding.as_deref(), body, UNPACKED_MAX)?;
        }
        let bytes = body;
        // A 404 of a server that answers as jig is an operation it does not offer, not an outage.
        if status == 404
            && serde_json::from_slice::<Value>(&bytes).is_err()
            && (self.get("/v1/health")).is_ok_and(|(s, body)| health_of_jig(s, &body))
        {
            return Ok((status, not_offered(op)));
        }
        // A limit in front of the server may answer 429 in its own words.
        let parsed = serde_json::from_slice(&bytes).or_else(|e| match status {
            413 => Ok(Value::Null),
            429 => Ok(json!({"ok": false, "error": {"code": "Busy",
                "message": "demasiadas peticiones: espera y reintenta",
                "details": {"reason": "too_many", "retry_after_s": 5}}})),
            _ => Err(e),
        });
        let mut reply: Value = match parsed {
            Ok(reply) => reply,
            // A proxy that lets nobody in without credentials answers in its own words.
            Err(_) if self.anonymous && matches!(status, 401 | 403) => json!({
                "ok": false,
                "error": {"code": "Unauthenticated", "message": "no autenticado"},
            }),
            Err(_) => {
                return Err(fail(format!(
                    "{} respondió algo que no es de jig (código {status}): comprueba la dirección o inténtalo más tarde",
                    self.authority
                )));
            }
        };
        // Whoever answers 413 (a proxy in its own words too), the caller can tell and send less.
        if status == 413 {
            return Ok((
                status,
                json!({"ok": false, "error": {"code": "InvalidArgument",
                "message": "la petición supera el tamaño máximo",
                "details": {"reason": "body_too_large"}}}),
            ));
        }
        // A refusal made before the server read the request has no `id`: a server that did not
        // follow the header is translated here.
        if reply["id"].is_null()
            && reply["ok"] == false
            && let Some(said) = jig_types::refusal::said(&reply["error"])
        {
            reply["error"]["message"] = json!(said);
        }
        Ok((status, reply))
    }

    /// Sends over a kept connection, or a new one. One the server closed meanwhile is replaced:
    /// the request carries the same id, so it is not done twice.
    fn send_kept(
        &self,
        build: &dyn Fn() -> Result<Request<Full<Bytes>>>,
        limit: Duration,
    ) -> Result<Answer> {
        let kept = || self.kept.lock().unwrap_or_else(|e| e.into_inner()).pop();
        loop {
            let (mut connection, reused) = match kept() {
                Some(connection) => (connection, true),
                None => (
                    Kept::open(&self.tls, &self.host, &self.address, limit)?,
                    false,
                ),
            };
            match connection.send(&self.host, build()?, limit) {
                Ok(answer) => {
                    let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.len() < KEPT {
                        kept.push(connection);
                    }
                    return Ok(answer);
                }
                Err(_) if reused => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod unpacked_tests {
    use super::*;

    fn packed(plain: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(plain, 1).unwrap()
    }

    fn of(encoding: Option<&str>, body: Vec<u8>, max: usize) -> Result<Vec<u8>> {
        unpacked("h.test", encoding, body, max)
    }

    #[test]
    fn a_body_comes_out_as_it_was_compressed_or_not() {
        let plain: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
        for encoding in [None, Some("identity")] {
            assert_eq!(of(encoding, plain.clone(), 10).unwrap(), plain);
        }
        for encoding in ["zstd", "ZSTD", " zstd "] {
            let out = of(Some(encoding), packed(&plain), plain.len()).unwrap();
            assert_eq!(out, plain);
            assert!(out.capacity() <= plain.len(), "{}", out.capacity());
        }
    }

    #[test]
    fn a_bomb_is_refused_at_the_cap() {
        let bomb = packed(&vec![0u8; 64 * 1024 * 1024]);
        assert!(bomb.len() < 16 * 1024, "{}", bomb.len());
        let said = of(Some("zstd"), bomb, UNPACKED_MAX).unwrap_err().message;
        assert!(said.contains(&UNPACKED_MAX.to_string()), "{said}");
        assert!(of(Some("zstd"), packed(&[7; 1001]), 1000).is_err());
    }

    #[test]
    fn what_was_not_asked_for_or_is_broken_is_refused() {
        for encoding in ["gzip", "br", "zstd, gzip", "zstd, zstd"] {
            let said = of(Some(encoding), b"{}".to_vec(), 100).unwrap_err().message;
            assert!(said.contains(encoding), "{said}");
        }
        assert!(of(Some("zstd"), b"{}".to_vec(), 100).is_err());
        let mut short = packed(b"una respuesta que llega a medias, sin su final");
        short.truncate(short.len() - 4);
        assert!(of(Some("zstd"), short, 1000).is_err());
        // A window over the limit is refused before it is reserved.
        let mut wide = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        wide.window_log(WINDOW_LOG_MAX + 1).unwrap();
        wide.write_all(b"x").unwrap();
        assert!(of(Some("zstd"), wide.finish().unwrap(), 100).is_err());
    }

    /// The processor the client adds: `cargo test --release -p jig-runner --lib -- --ignored unpacking --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn unpacking_a_clone_of_105_mb() {
        fn sources(dir: &Path, out: &mut Vec<u8>) {
            let mut all: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
            all.sort_by_key(std::fs::DirEntry::path);
            for entry in all {
                if entry.path().is_dir() {
                    sources(&entry.path(), out);
                } else if entry.path().extension().is_some_and(|e| e == "rs") {
                    out.extend(std::fs::read(entry.path()).unwrap());
                }
            }
        }
        let mut text = Vec::new();
        sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join(".."), &mut text);
        // Pages of 2 MiB of content in base64, as `trunk_blobs` answers.
        const PAGE: usize = 2 * 1024 * 1024;
        let pages = 40;
        let round: Vec<u8> = text.iter().copied().cycle().take(pages * PAGE).collect();
        let replies: Vec<Vec<u8>> = round
            .chunks(PAGE)
            .map(|page| {
                json!({"ok": true, "result": {"blobs": [{
                    "data": base64::engine::general_purpose::STANDARD.encode(page)}]}})
                .to_string()
                .into_bytes()
            })
            .collect();
        let packs: Vec<Vec<u8>> = replies.iter().map(|r| packed(r)).collect();
        let (mut unpack, mut parse) = (Vec::new(), Vec::new());
        for _ in 0..7 {
            let bodies = packs.clone();
            let started = std::time::Instant::now();
            for body in bodies {
                std::hint::black_box(of(Some("zstd"), body, UNPACKED_MAX).unwrap());
            }
            unpack.push(started.elapsed());
            let started = std::time::Instant::now();
            for reply in &replies {
                std::hint::black_box(serde_json::from_slice::<Value>(reply).unwrap());
            }
            parse.push(started.elapsed());
        }
        unpack.sort();
        parse.sort();
        let size = |all: &[Vec<u8>]| all.iter().map(Vec::len).sum::<usize>() / 1_000_000;
        println!(
            "source {} MB; {} MB plain, {} MB packed; unpack {:?}, JSON parse of the same {:?}",
            text.len() / 1_000_000,
            size(&replies),
            size(&packs),
            unpack[3],
            parse[3]
        );
    }
}

#[cfg(test)]
mod patience_tests {
    use super::*;

    #[test]
    fn a_large_upload_is_waited_for() {
        let of = |op: &str| patience(op, &json!({}));
        assert_eq!(of("status"), SLACK);
        assert_eq!(of("history_apply"), Duration::from_secs(600));
        assert!(of("git_bundle_apply") >= Duration::from_secs(1800));
        assert!(of("git_bundle") >= Duration::from_secs(1800));
    }
}
