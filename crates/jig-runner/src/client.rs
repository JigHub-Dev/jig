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
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use crate::remote::SILENT_LIMIT;
use crate::retry;
use crate::tips::{self, SseEvent, SseParser};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Time a request may take beyond what the server is asked to wait.
const SLACK: Duration = Duration::from_secs(60);

/// How long opening a connection may take: a network that leads nowhere is said at once. What goes
/// over an open connection (a big upload, a slow answer) keeps its own limit.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);

/// The `details.reason` of a request no connection could be opened for (not a byte of it left), or
/// of a request of [`ANSWERED_AT_ONCE`] that got nothing back in [`SILENT_LIMIT`].
pub(crate) const UNREACHABLE: &str = "unreachable";

/// The requests a server answers at once: none of them waits a turn or reads history. One with no
/// byte back in [`SILENT_LIMIT`] has a mute server, which is as good as none. Every request that is
/// not listed keeps its own limit: a loaded server may think long before its first byte.
const ANSWERED_AT_ONCE: [&str; 3] = ["/v1/ping", "/v1/tip", "/v1/health"];

fn answered_at_once(path: &str) -> bool {
    ANSWERED_AT_ONCE.contains(&path.split('?').next().unwrap_or(path))
}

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

fn late_answer() -> &'static str {
    msg!(es: "tiempo agotado hablando con el servidor: comprueba la red y repite", en: "timed out talking to the server: check the network and try again").get()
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
    let (mut sender, _) = connect(tls, host, address).await?;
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
        tr!(
            es: "el certificado de {host} lo firma una autoridad que este equipo no conoce: si el servidor usa su propia CA, indícala con --ca <archivo.pem> (en jig login) o con la variable JIG_CA_FILE (en jig login, jig clone y las demás órdenes)",
            en: "the certificate of {host} is signed by an authority this computer does not know: if the server uses its own CA, give it with --ca <file.pem> (in jig login) or with the JIG_CA_FILE variable (in jig login, jig clone and the other commands)")
    } else if why.contains("certificate") {
        tr!(
            es: "el certificado de {host} no es de confianza: comprueba la dirección y la fecha de este equipo",
            en: "the certificate of {host} is not trusted: check the address and the date of this computer")
    } else {
        tr!(
            es: "no se pudo abrir una conexión segura con {host}: comprueba que sea la dirección de un servidor de jig",
            en: "could not open a secure connection to {host}: check that it is the address of a jig server")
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

/// The socket under a connection. A server that turns a request down before reading its body answers
/// and closes, so writing the rest fails with the answer still to be read, and hyper would give up
/// on both. What can no longer be written is dropped: the reading says how it ended.
struct Heard {
    tcp: TcpStream,
    closed: bool,
}

impl AsyncRead for Heard {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Heard {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
        if !self.closed {
            match Pin::new(&mut self.tcp).poll_write(cx, buf) {
                Poll::Ready(Err(e))
                    if matches!(e.kind(), BrokenPipe | ConnectionReset | ConnectionAborted) =>
                {
                    self.closed = true;
                }
                other => return other,
            }
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// Opens a connection to the server: the sender, and a second handle of its socket to ask whether it
/// is still open.
async fn connect(
    tls: &TlsConnector,
    host: &str,
    address: &str,
) -> Result<(SendRequest<Full<Bytes>>, std::net::TcpStream)> {
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| fail("nombre de servidor inválido"))?;
    let tcp = TcpStream::connect(address)
        .await
        .map_err(|e| fail(unreachable(host, address, &e)))?;
    // A request is written whole: on a connection used again it must not wait to be sent.
    let _ = tcp.set_nodelay(true);
    let tcp = tcp.into_std()?;
    let probe = tcp.try_clone()?;
    let tcp = Heard {
        tcp: TcpStream::from_std(tcp)?,
        closed: false,
    };
    let stream = tls
        .connect(name, tcp)
        .await
        .map_err(|e| fail(tls_refused(host, &e.to_string())))?;
    let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| fail(cut(host)))?;
    tokio::spawn(conn);
    Ok((sender, probe))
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

fn tip_of(response: &Response<Incoming>) -> Option<String> {
    response
        .headers()
        .get(tips::TIP_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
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

/// Which connections serve which requests: the same name, address and trusted authorities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) host: String,
    pub(crate) address: String,
    pub(crate) ca_file: Option<PathBuf>,
}

/// An open connection and the engine that drives it.
struct Kept {
    runtime: tokio::runtime::Runtime,
    sender: SendRequest<Full<Bytes>>,
    probe: std::net::TcpStream,
}

/// Why a request got no answer over a connection.
struct Lost {
    error: JigError,
    /// Not a byte of the request left: it can be sent over another connection.
    unsent: bool,
    /// The wait ran out.
    late: bool,
}

/// The most idle connections of the whole process, whatever their servers: as many as the pages a
/// copy asks at once. Each one holds about five descriptors.
const KEPT: usize = 6;
/// How many of them stay once whoever asked is done: a server counts the open ones of each address.
const LEFT: usize = 2;
/// A connection idle for longer is not used again: the server closes it at 60 s (`idle_timeout_s`).
const REUSE_FOR: Duration = Duration::from_secs(30);
/// How often the idle connections are looked at, while there is one.
const REAP_EVERY: Duration = Duration::from_secs(1);
/// Whether a thread is doing that. Only changed with [`IDLE`] held.
static REAPING: AtomicBool = AtomicBool::new(false);

/// A connection with no request in it.
struct Parked {
    route: Route,
    since: (Instant, SystemTime),
    connection: Kept,
}

impl Parked {
    /// Both clocks: one of them stands still while the computer sleeps.
    fn usable(&self) -> bool {
        self.since.0.elapsed() < REUSE_FOR
            && self.since.1.elapsed().is_ok_and(|idle| idle < REUSE_FOR)
            && self.connection.open_still()
    }
}

/// The idle connections of this process: every client and operation takes from here, so a command
/// and the `jigd` that serves it pay for one handshake, not one for each request.
static IDLE: Mutex<Vec<Parked>> = Mutex::new(Vec::new());

fn idle() -> std::sync::MutexGuard<'static, Vec<Parked>> {
    IDLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The last connection of `route` that is still good; those that are not are closed.
fn take(route: &Route) -> Option<Kept> {
    let mut idle = idle();
    idle.retain(Parked::usable);
    let at = idle.iter().rposition(|p| &p.route == route)?;
    Some(idle.remove(at).connection)
}

fn park(route: &Route, connection: Kept) {
    let mut idle = idle();
    idle.retain(Parked::usable);
    // The one parked longest ago makes room: its server is the least likely to be asked again.
    if idle.len() >= KEPT {
        idle.remove(0);
    }
    idle.push(Parked {
        route: route.clone(),
        since: (Instant::now(), SystemTime::now()),
        connection,
    });
    if !REAPING.swap(true, Ordering::Relaxed) {
        let started = std::thread::Builder::new()
            .name("jig-idle".into())
            .spawn(reap);
        if started.is_err() {
            REAPING.store(false, Ordering::Relaxed);
        }
    }
}

/// Closes the idle connections past their time or closed by their server, also in a process that
/// asks nothing more (a `jigd` that has gone quiet). Ends when none is left.
fn reap() {
    loop {
        std::thread::sleep(REAP_EVERY);
        let mut idle = idle();
        idle.retain(Parked::usable);
        if idle.is_empty() {
            REAPING.store(false, Ordering::Relaxed);
            return;
        }
    }
}

/// Closes the idle connections of `route` but the `leave` used last.
fn trim(route: &Route, leave: usize) {
    let mut idle = idle();
    let mut spare = idle
        .iter()
        .filter(|p| &p.route == route)
        .count()
        .saturating_sub(leave);
    idle.retain(|p| {
        let goes = spare > 0 && &p.route == route;
        spare -= usize::from(goes);
        !goes
    });
}

/// One request and its answer over an idle connection of `route`, or a new one.
///
/// A connection the server closed meanwhile is replaced before anything is written. One that fails
/// with the request on its way may have delivered it: only a `GET` is sent again here, and the
/// caller decides about the rest.
fn over_kept(
    tls: &TlsConnector,
    route: &Route,
    build: &dyn Fn() -> Result<Request<Full<Bytes>>>,
    limit: Duration,
    mute_is_unreached: bool,
) -> Result<Answer> {
    let gave_up = |lost: Lost| match mute_is_unreached && lost.late {
        true => lost.error.with_details(json!({"reason": UNREACHABLE})),
        false => lost.error,
    };
    loop {
        let (mut connection, reused) = match take(route) {
            Some(connection) => (connection, true),
            None => {
                let limit = limit.min(CONNECT_LIMIT);
                let opened = Kept::open(tls, &route.host, &route.address, limit)
                    .map_err(|e| e.with_details(json!({"reason": UNREACHABLE})))?;
                (opened, false)
            }
        };
        let request = build()?;
        let reads = request.method() == hyper::Method::GET;
        match connection.send(&route.host, request, limit) {
            Ok(answer) => {
                park(route, connection);
                return Ok(answer);
            }
            Err(lost) if reused => {
                // Whatever broke this one has likely broken its neighbours.
                trim(route, 0);
                if lost.unsent || (reads && !lost.late) {
                    continue;
                }
                return Err(gave_up(lost));
            }
            Err(lost) => return Err(gave_up(lost)),
        }
    }
}

/// One HTTPS request of a kind and its whole answer, never `limit` without hearing from it.
pub(crate) fn exchange(
    tls: &TlsConnector,
    route: &Route,
    request: Request<Full<Bytes>>,
    limit: Duration,
) -> Result<(u16, Vec<u8>)> {
    let answer = over_kept(tls, route, &|| Ok(request.clone()), limit, false)?;
    Ok((answer.status, answer.body))
}

impl Kept {
    fn open(tls: &TlsConnector, host: &str, address: &str, limit: Duration) -> Result<Kept> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
        let (sender, probe) = runtime.block_on(async {
            tokio::time::timeout(limit, connect(tls, host, address))
                .await
                .map_err(|_| fail(late_answer()))?
        })?;
        Ok(Kept {
            runtime,
            sender,
            probe,
        })
    }

    /// Whether the server has not closed it: an idle connection has nothing to read.
    fn open_still(&self) -> bool {
        !self.sender.is_closed()
            && matches!(self.probe.peek(&mut [0]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    }

    /// One request and its answer over this connection. `limit` is how long the head may take, and
    /// then how long each next piece: an answer that keeps arriving is never cut.
    fn send(
        &mut self,
        host: &str,
        request: Request<Full<Bytes>>,
        limit: Duration,
    ) -> std::result::Result<Answer, Lost> {
        let sender = &mut self.sender;
        let lost = |unsent| Lost {
            error: fail(cut(host)),
            unsent,
            late: false,
        };
        let late = || Lost {
            error: fail(late_answer()),
            unsent: false,
            late: true,
        };
        self.runtime.block_on(async {
            let head = async {
                sender.ready().await.map_err(|_| lost(true))?;
                let response = sender
                    .try_send_request(request)
                    .await
                    .map_err(|mut e| lost(e.take_message().is_some()))?;
                Ok::<_, Lost>(response)
            };
            let response = tokio::time::timeout(limit, head)
                .await
                .map_err(|_| late())??;
            let status = response.status().as_u16();
            let tip = tip_of(&response);
            let encoding = encoding_of(&response);
            let mut incoming = response.into_body();
            let mut body = Vec::new();
            loop {
                let next = tokio::time::timeout(limit, incoming.frame())
                    .await
                    .map_err(|_| late())?;
                let Some(frame) = next else { break };
                if let Ok(data) = frame.map_err(|_| lost(false))?.into_data() {
                    body.extend_from_slice(&data);
                }
            }
            Ok::<_, Lost>(Answer {
                status,
                tip,
                encoding,
                body,
            })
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
    route: Route,
    tls: TlsConnector,
    pub key: Key,
    /// Renews the token file when this machine logged in by itself (`jig runner login`).
    session: Option<Session>,
    /// Sends neither token nor proof.
    anonymous: bool,
    /// Where the trunk tips the server announces are kept (the session's directory).
    tips: Option<PathBuf>,
}

impl Drop for Client {
    fn drop(&mut self) {
        trim(&self.route, LEFT);
    }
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
        let route = Route {
            host,
            address,
            ca_file: endpoint.ca_file.clone(),
        };
        let endpoint = Endpoint {
            url: url.to_string(),
            ..endpoint
        };
        Ok(Client {
            endpoint,
            authority,
            route,
            tls,
            key,
            session: None,
            anonymous: false,
            tips: None,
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
        let (answer, _) = self.renewing(
            || {
                let build = || self.get_request(path, &extra);
                // A caller that waits less than the silence says nothing about the server.
                let short = answered_at_once(path) && limit >= SILENT_LIMIT;
                over_kept(&self.tls, &self.route, &build, limit, short)
            },
            |answer| answer.status == 401,
        )?;
        self.note_tip(answer.tip.as_deref());
        Ok((answer.status, answer.body))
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
        self.renewing(
            || self.stream_once(path, &extra, idle, on_event),
            |status| *status == 401,
        )
        .map(|(status, _)| status)
    }

    fn stream_once(
        &self,
        path: &str,
        extra: &[(&str, &str)],
        idle: Duration,
        on_event: &mut dyn FnMut(SseEvent) -> bool,
    ) -> Result<u16> {
        let request = self.get_request(path, extra)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| fail(format!("no se pudo crear el motor: {e}")))?;
        runtime.block_on(async {
            let late = || {
                fail(
                    msg!(es: "el servidor dejó de responder", en: "the server stopped answering")
                        .get(),
                )
            };
            let (_sender, response) = tokio::time::timeout(
                idle,
                open(&self.tls, &self.route.host, &self.route.address, request),
            )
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
                let frame = frame.map_err(|_| fail(cut(&self.route.host)))?;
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

    /// Sends, and when the server turns down a token that had not expired, asks for another and sends
    /// again: once. A token another process had already replaced is tried first, so then one asked for
    /// here may still follow. `true` with the answer: a new token was turned down too.
    fn renewing<T>(
        &self,
        mut send: impl FnMut() -> Result<T>,
        refused: impl Fn(&T) -> bool,
    ) -> Result<(T, bool)> {
        let (mut asked, mut adopted) = (false, false);
        loop {
            let session = self.session.as_ref().filter(|_| !self.anonymous);
            let sent = session.and_then(|_| self.token().ok());
            let answer = send()?;
            if !refused(&answer) {
                return Ok((answer, false));
            }
            let (Some(session), Some(sent), false) = (session, sent, asked) else {
                return Ok((answer, asked));
            };
            match session.renew_rejected(&self.key, &sent) {
                Ok(true) => asked = true,
                Ok(false) if !adopted => adopted = true,
                Ok(false) => return Ok((answer, true)),
                // The issuer no longer takes this machine: that is what to say.
                Err(e) if e.details["reason"] == "login_revoked" => return Err(e),
                // It could not be asked: the server's refusal stands.
                Err(_) => return Ok((answer, adopted)),
            }
        }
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
        let build = || {
            let request = Request::get(path)
                .header(header::HOST, self.authority.as_str())
                .header(header::ACCEPT, "application/json")
                .header(header::ACCEPT_LANGUAGE, jig_types::lang::current().code())
                .header(header::USER_AGENT, "jig");
            self.signed(request, "GET", &format!("{}{path}", self.endpoint.url))?
                .body(Full::new(Bytes::new()))
                .map_err(|e| fail(format!("petición inválida: {e}")))
        };
        let (answer, _) = self.renewing(
            || {
                let at_once = answered_at_once(path);
                let limit = if at_once { SILENT_LIMIT } else { SLACK };
                over_kept(&self.tls, &self.route, &build, limit, at_once)
            },
            |answer| answer.status == 401,
        )?;
        Ok((answer.status, answer.body))
    }

    /// Sends one request with the id `id` and returns the HTTP status and the whole answer, the same
    /// object the local socket answers. `Err` means there is no answer: repeat with the same `id`.
    /// A token the server turns down before it expires is renewed and the request sent again with
    /// the same `id`, once.
    pub fn request(&self, id: &str, op: &str, args: Value) -> Result<(u16, Value)> {
        let ((status, mut reply), again) = self.renewing(
            || self.request_once(id, op, args.clone()),
            |(status, reply)| retry::token_rejected(*status, reply),
        )?;
        if again && retry::token_rejected(status, &reply) {
            let (authority, url) = (&self.authority, &self.endpoint.url);
            reply["error"]["message"] = json!(tr!(
                es: "{authority} rechazó el token y también uno recién renovado: no se insiste. Entra de nuevo con jig login {url}",
                en: "{authority} turned down the token and also a newly renewed one: not trying again. Sign in again with jig login {url}"));
        }
        Ok((status, reply))
    }

    fn request_once(&self, id: &str, op: &str, args: Value) -> Result<(u16, Value)> {
        let path = format!("/v1/{op}");
        let at_once = answered_at_once(&format!("/v1/{op}"));
        let limit = match at_once {
            true => SILENT_LIMIT,
            false => patience(op, &args),
        };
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
                "trunk_blobs" | "trunk_history" => request.header(header::ACCEPT_ENCODING, "zstd"),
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
        } = over_kept(&self.tls, &self.route, &build, limit, at_once)?;
        self.note_tip(tip.as_deref());
        if matches!(op, "trunk_blobs" | "trunk_history") {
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
mod reuse_tests {
    use super::*;
    use std::net::{TcpListener, TcpStream as Socket};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What the server does with its connections.
    #[derive(Clone, Copy, PartialEq)]
    enum Serves {
        /// Keeps them, as `jigd` does.
        Many,
        /// Says `Connection: close` and closes after one answer.
        OneAndSays,
        /// Closes after one answer without saying so.
        OneInSilence,
        /// Reads the second request of a connection and closes without answering it.
        LosesTheSecond,
        /// Turns down the token of its first requests: so many of them.
        RefusesTokens(usize),
        /// Turns a request down from its headers and closes, its body unread.
        RefusesUnread,
        /// Takes the request and never says anything.
        Silent,
    }

    #[derive(Default)]
    struct Seen {
        connections: AtomicUsize,
        requests: AtomicUsize,
        bodies: Mutex<Vec<String>>,
    }

    fn answer(tcp: Socket, config: Arc<rustls::ServerConfig>, serves: Serves, seen: &Seen) {
        // An answer held back to be sent with more would be thrown away by closing.
        tcp.set_nodelay(true).unwrap();
        let session = rustls::ServerConnection::new(config).unwrap();
        let mut stream = rustls::StreamOwned::new(session, tcp);
        for turn in 1.. {
            let mut head = Vec::new();
            let mut byte = [0u8];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |n| n.trim().parse().unwrap());
            let unread = serves == Serves::RefusesUnread;
            let mut body = vec![0u8; if unread { 0 } else { length }];
            stream.read_exact(&mut body).unwrap();
            let request = seen.requests.fetch_add(1, Ordering::SeqCst);
            let body = String::from_utf8(body).unwrap();
            seen.bodies.lock().unwrap().push(body);
            if serves == Serves::Silent {
                std::thread::sleep(Duration::from_secs(120));
                return;
            }
            if serves == Serves::LosesTheSecond && turn == 2 {
                return;
            }
            let refused = match serves {
                Serves::RefusesTokens(n) => request < n,
                _ => unread,
            };
            let (status, body) = match refused {
                true => (
                    "401 Unauthorized",
                    r#"{"ok":false,"error":{"code":"Unauthenticated","message":"no autenticado","details":{"reason":"unauthenticated"}}}"#,
                ),
                false => ("200 OK", r#"{"ok":true,"result":{}}"#),
            };
            let close = if serves == Serves::OneAndSays {
                "connection: close\r\n"
            } else {
                ""
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\n{close}\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
            if unread || matches!(serves, Serves::OneAndSays | Serves::OneInSilence) {
                return;
            }
        }
    }

    /// The idle connections are of the whole process: the tests that count them go one at a time.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A server over TLS, and what makes a client of it.
    fn server(serves: Serves) -> (impl Fn() -> Client, Arc<Seen>, tempfile::TempDir) {
        let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, certified.cert.pem()).unwrap();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certified.cert.der().clone()], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Seen::default());
        let counted = Arc::clone(&seen);
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                let (config, seen) = (Arc::clone(&config), Arc::clone(&counted));
                seen.connections.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || answer(tcp.unwrap(), config, serves, &seen));
            }
        });
        let token = dir.path().join("token");
        let client = move || {
            let endpoint = Endpoint {
                url: url.clone(),
                connect: None,
                ca_file: Some(ca.clone()),
                token_file: token.clone(),
            };
            Client::new(endpoint, Key::ephemeral().unwrap())
                .unwrap()
                .anonymous()
        };
        (client, seen, dir)
    }

    fn counts(seen: &Seen) -> (usize, usize) {
        (
            seen.connections.load(Ordering::SeqCst),
            seen.requests.load(Ordering::SeqCst),
        )
    }

    fn land(client: &Client) -> Result<(u16, Value)> {
        client.request(&random_id()?, "land", json!({}))
    }

    #[test]
    fn requests_and_the_clients_that_make_them_share_one_connection() {
        let _alone = alone();
        let (client, seen, _dir) = server(Serves::Many);
        let first = client();
        for _ in 0..3 {
            assert_eq!(land(&first).unwrap().0, 200);
        }
        drop(first);
        let next = client();
        assert_eq!(next.get_if("/v1/tip", None, SLACK).unwrap().0, 200);
        assert_eq!(next.get("/v1/health").unwrap().0, 200);
        assert_eq!(land(&next).unwrap().0, 200);
        assert_eq!(counts(&seen), (1, 6));
    }

    #[test]
    fn a_server_that_closes_after_each_answer_is_served_all_the_same() {
        let _alone = alone();
        for serves in [Serves::OneAndSays, Serves::OneInSilence] {
            let (client, seen, _dir) = server(serves);
            let client = client();
            for _ in 0..3 {
                assert_eq!(land(&client).unwrap().0, 200);
                // Its closing has arrived when the next request is made.
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(counts(&seen), (3, 3));
        }
    }

    #[test]
    fn a_server_that_takes_a_question_and_says_nothing_is_given_up_in_ten_seconds() {
        let _alone = alone();
        let (client, seen, dir) = server(Serves::Silent);
        let remote = crate::remote::Remote::of(client(), "https://mute.test", dir.path());
        let began = Instant::now();
        let error = remote.request("q1", "ping", &json!({})).unwrap_err();
        assert_eq!(error.details["reason"], UNREACHABLE);
        assert!(began.elapsed() < SILENT_LIMIT * 2, "{:?}", began.elapsed());
        // Remembered: the next one is not even sent.
        assert!(remote.request("q2", "ping", &json!({})).is_err());
        assert_eq!(counts(&seen), (1, 1));
    }

    #[test]
    fn a_write_lost_on_its_way_is_not_sent_again_by_the_connections() {
        let _alone = alone();
        let (client, seen, _dir) = server(Serves::LosesTheSecond);
        let client = client();
        assert_eq!(land(&client).unwrap().0, 200);
        assert!(land(&client).is_err());
        assert_eq!(counts(&seen), (1, 2));
    }

    /// An issuer that counts how often it is asked.
    struct Issuer(Arc<AtomicUsize>);

    impl crate::login::Http for Issuer {
        fn send(&self, _: &str, _: Option<(&str, &str)>) -> Result<(u16, Vec<u8>)> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let reply = json!({"access_token": token(n + 1), "refresh_token": "r"});
            Ok((200, reply.to_string().into_bytes()))
        }
    }

    /// A token far from expiring, the `n`th one.
    fn token(n: usize) -> String {
        format!("h.{}.{n}", b64(br#"{"exp":99999999999}"#))
    }

    /// `client` with a session in `dir`, and how often its issuer is asked.
    fn signed_in(client: Client, dir: &Path) -> (Client, Arc<AtomicUsize>) {
        let session = json!({"server": "https://s.test", "issuer": "https://i.test",
            "token_endpoint": "https://i.test/token", "ca_file": null, "client_id": "jig"});
        std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
        std::fs::write(dir.join("refresh"), "r").unwrap();
        std::fs::write(Session::token_file(dir), token(0)).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let session = Session::with_http(dir, Box::new(Issuer(Arc::clone(&asked))))
            .unwrap()
            .unwrap();
        let mut client = client.with_session(session);
        client.anonymous = false;
        (client, asked)
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "BSD throws away the unread answer when the reset arrives: it is asked again then"
    )]
    fn a_refusal_sent_while_the_body_goes_up_is_read_and_not_told_as_a_cut() {
        let _alone = alone();
        let (client, seen, _dir) = server(Serves::RefusesUnread);
        let client = client();
        let args = json!({"data": "x".repeat(8 << 20)});
        for n in 1..=20 {
            let answer = client.request(&format!("x-{n}"), "blob_put", args.clone());
            assert_eq!(answer.map(|a| a.0).map_err(|e| e.message), Ok(401), "{n}");
        }
        assert_eq!(counts(&seen), (20, 20));
    }

    #[test]
    fn a_token_turned_down_is_renewed_and_the_same_request_goes_again_once() {
        let (client, seen, dir) = server(Serves::RefusesTokens(1));
        let (client, asked) = signed_in(client(), dir.path());
        let (status, reply) = client.request("x-1", "land", json!({})).unwrap();
        assert_eq!((status, reply["ok"] == true), (200, true), "{reply}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1], "the same id and arguments");
    }

    #[test]
    fn a_new_token_turned_down_too_is_not_asked_for_again() {
        for (lang, said) in [
            (jig_types::lang::Lang::Es, "uno recién renovado"),
            (jig_types::lang::Lang::En, "a newly renewed one"),
        ] {
            let _lang = jig_types::lang::enter(Some(lang));
            let (client, seen, dir) = server(Serves::RefusesTokens(9));
            let (client, asked) = signed_in(client(), dir.path());
            let (status, reply) = client.request("x-2", "land", json!({})).unwrap();
            assert_eq!(status, 401);
            assert!(
                reply["error"]["message"].as_str().unwrap().contains(said),
                "{reply}"
            );
            assert_eq!(asked.load(Ordering::SeqCst), 1);
            assert_eq!(counts(&seen).1, 2);
        }
    }

    #[test]
    fn a_read_renews_a_token_turned_down_too() {
        let (client, seen, dir) = server(Serves::RefusesTokens(1));
        let (client, asked) = signed_in(client(), dir.path());
        assert_eq!(client.get("/v1/tip").unwrap().0, 200);
        assert_eq!((asked.load(Ordering::SeqCst), counts(&seen).1), (1, 2));
    }

    #[test]
    fn a_read_lost_on_a_used_connection_goes_over_a_new_one() {
        let _alone = alone();
        let (client, seen, _dir) = server(Serves::LosesTheSecond);
        let client = client();
        assert_eq!(client.get("/v1/health").unwrap().0, 200);
        assert_eq!(client.get("/v1/health").unwrap().0, 200);
        assert_eq!(counts(&seen), (2, 3));
    }

    #[test]
    fn the_process_keeps_few_idle_connections_and_closes_them_without_being_asked() {
        let _alone = alone();
        let servers: Vec<_> = (0..KEPT + 3).map(|_| server(Serves::Many)).collect();
        for (client, _, _) in &servers {
            assert_eq!(land(&client()).unwrap().0, 200);
        }
        assert!(idle().len() <= KEPT);
        // As if their time had passed; nothing else is asked from here on.
        for parked in idle().iter_mut() {
            parked.since.0 -= REUSE_FOR;
        }
        let started = Instant::now();
        while !idle().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "still open");
            std::thread::sleep(Duration::from_millis(50));
        }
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
