//! The listeners: TLS, timeouts, the caps of HTTP/1 and HTTP/2, idle connections and the routes of the
//! runners. A program adds its own routes with a [`Mount`] on the same port; the reserved ones are answered
//! here before the mount is asked, so nothing can shadow them.

// lang:file

use jig_fs::os::AsFd;
use jig_types::lang::{Lang, Text};
use jig_types::{msg, tr};
use std::any::Any;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use jig_types::JigError;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Semaphore, watch};
use tokio_rustls::TlsAcceptor;

use crate::auth::{Authenticator, Credentials, Principal};
use crate::jwt::Denied;
use crate::runner::{self, RunnerHost, RunnerId};
use crate::scope::{self, At};

/// The language of what is refused before the body of a request is read: the first of `es` and `en`
/// that `Accept-Language` lists, else English.
pub fn asked_lang(headers: &HeaderMap) -> Lang {
    headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.split(',').find_map(|one| {
                let tag = one.split([';', '-']).next().unwrap_or("").trim();
                Lang::parse(&tag.to_ascii_lowercase())
            })
        })
        .unwrap_or(Lang::En)
}

/// `text` as it is said in `lang`. What is written down is asked in [`Lang::Es`].
pub fn said_in<T>(lang: Lang, text: impl FnOnce() -> T) -> T {
    let _asked = jig_types::lang::enter(Some(lang));
    text()
}

/// The largest body of a runner's request.
const MAX_BODY: usize = 4 * 1024 * 1024;
const TLS_HANDSHAKE: Duration = Duration::from_secs(10);
const HEADER_READ: Duration = Duration::from_secs(10);

pub type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, Infallible>;

/// A block of addresses, `10.0.0.0/8` or `::1/128`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    len: u32,
}

impl Cidr {
    pub fn parse(text: &str) -> Option<Cidr> {
        let (addr, len) = match text.split_once('/') {
            Some((a, l)) => (a, Some(l)),
            None => (text, None),
        };
        let addr: IpAddr = addr.parse().ok()?;
        let bits = if addr.is_ipv4() { 32 } else { 128 };
        let len = match len {
            Some(l) => l.parse().ok()?,
            None => bits,
        };
        // A block of everything would let any client write its own address.
        (1..=bits).contains(&len).then_some(Cidr { addr, len })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (u32::from(a) ^ u32::from(b)) >> (32 - self.len) == 0,
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                (u128::from(a) ^ u128::from(b)) >> (128 - self.len) == 0
            }
            _ => false,
        }
    }
}

/// What counts as one address: an IPv4 address, or an IPv6 /64 (one machine holds all of it).
pub fn ip_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => format!("ip:{v4}"),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("ip:{:x}:{:x}:{:x}:{:x}/64", s[0], s[1], s[2], s[3])
        }
    }
}

/// A trusted proxy appends to `X-Forwarded-For` the address it saw: only that last one is read, from
/// the last header of that name. What a client wrote itself sits before it.
pub fn client_ip(peer: Option<IpAddr>, headers: &HeaderMap, trusted: &[Cidr]) -> IpAddr {
    let peer = peer.unwrap_or(IpAddr::from([0, 0, 0, 0]));
    if !trusted.iter().any(|c| c.contains(peer)) {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(peer)
}

/// The address a request with a token is counted under: none when it comes from a trusted address
/// speaking for itself (a service next to the server, which carries the tokens of many).
pub fn origin(peer: Option<IpAddr>, headers: &HeaderMap, trusted: &[Cidr]) -> Option<IpAddr> {
    let itself = peer.is_some_and(|p| trusted.iter().any(|c| c.contains(p)))
        && !headers.contains_key("x-forwarded-for");
    (!itself).then(|| client_ip(peer, headers, trusted))
}

/// The connection a request came on.
#[derive(Debug, Clone, Copy)]
pub struct Conn {
    /// The address of the socket.
    pub peer: Option<IpAddr>,
}

impl Conn {
    /// Whether the request carries no credentials at all. A request with a bad token is not anonymous:
    /// it is refused.
    pub fn is_anonymous(&self, headers: &HeaderMap) -> bool {
        !headers.contains_key(header::AUTHORIZATION) && !headers.contains_key("dpop")
    }

    /// The address the limits charge: that of the socket, unless it is a trusted proxy's.
    pub fn client_ip(&self, headers: &HeaderMap, trusted: &[Cidr]) -> IpAddr {
        client_ip(self.peer, headers, trusted)
    }

    /// See [`origin`].
    pub fn origin(&self, headers: &HeaderMap, trusted: &[Cidr]) -> Option<IpAddr> {
        origin(self.peer, headers, trusted)
    }
}

/// Set in the extensions of every request: `true` once the client is gone, for waits that should end then.
#[derive(Debug, Clone, Default)]
pub struct ClientGone(pub Arc<AtomicBool>);

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Set in the extensions of every request: the big answers of its connection that have not left yet.
/// They may take as long as they take while they move; a connection that stalls with one of them
/// is closed, which drops what it holds. The same goes for bytes taken from hyper that have not
/// reached the socket (the TLS buffer).
#[derive(Clone, Default)]
pub struct Sending(Arc<SendState>);

#[derive(Default)]
struct SendState {
    /// What the connection has written to its socket.
    written: AtomicU64,
    /// Something was written and no flush has finished since.
    unflushed: AtomicBool,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    /// Each one not sent yet.
    alive: Vec<Weak<()>>,
    /// When the window began, and what had been written then.
    mark: Option<(Instant, u64)>,
    /// The window and least bytes of the last one, which also rule what is left to flush.
    last: Option<(Duration, u64)>,
}

/// The bytes of one of them and what they hold, until the last of them is sent or dropped.
struct Timed<H> {
    bytes: Vec<u8>,
    _sending: Arc<()>,
    _held: H,
}

impl<H> AsRef<[u8]> for Timed<H> {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Sending {
    /// `bytes` as a body that holds `held` until they are sent: at least `min` of them, or of what
    /// else the connection carries, in each `window`.
    pub fn body(
        &self,
        bytes: Vec<u8>,
        window: Duration,
        min: u64,
        held: impl Send + 'static,
    ) -> Body {
        let alive = Arc::new(());
        {
            let mut all = self.held();
            all.alive.push(Arc::downgrade(&alive));
            all.last = Some((window, min));
        }
        let bytes = Bytes::from_owner(Timed {
            bytes,
            _sending: alive,
            _held: held,
        });
        UnsyncBoxBody::new(Full::new(bytes))
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.0.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether one is still leaving.
    fn pending(&self) -> bool {
        let mut held = self.held();
        held.alive.retain(|alive| alive.strong_count() > 0);
        !held.alive.is_empty()
    }

    /// Whether something written may still be in this process.
    fn unflushed(&self) -> bool {
        self.0.unflushed.load(Ordering::Relaxed)
    }

    /// Whether a whole window has passed with something yet to leave and too little written. With
    /// no window of its own, what is left to flush gets `idle` to move.
    fn stalled(&self, idle: Duration) -> bool {
        if !self.pending() && !self.unflushed() {
            self.held().mark = None;
            return false;
        }
        let written = self.0.written.load(Ordering::Relaxed);
        let mut held = self.held();
        let (window, min) = held.last.unwrap_or((idle, 1));
        match held.mark {
            Some((since, at)) if since.elapsed() >= window => {
                held.mark = Some((Instant::now(), written));
                written - at < min
            }
            Some(_) => false,
            None => {
                held.mark = Some((Instant::now(), written));
                false
            }
        }
    }
}

/// A stream that counts what it takes to write.
struct Counted<S> {
    inner: S,
    sending: Sending,
}

impl<S> Counted<S> {
    fn count(&self, n: usize) {
        self.sending
            .0
            .written
            .fetch_add(n as u64, Ordering::Relaxed);
        if n > 0 {
            self.sending.0.unflushed.store(true, Ordering::Relaxed);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let done = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &done {
            self.count(*n);
        }
        done
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let done = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &done {
            self.count(*n);
        }
        done
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let done = Pin::new(&mut self.inner).poll_flush(cx);
        if let Poll::Ready(Ok(())) = &done {
            self.sending.0.unflushed.store(false, Ordering::Relaxed);
        }
        done
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// What a mount holds for as long as a connection lasts.
pub struct Permit(#[allow(dead_code)] Option<Box<dyn Any + Send>>);

impl Permit {
    pub fn none() -> Permit {
        Permit(None)
    }

    pub fn holding(held: impl Any + Send) -> Permit {
        Permit(Some(Box::new(held)))
    }
}

/// A request of a reserved route, answered: for the access record of the program.
pub struct Observed<'a> {
    pub who: Option<&'a Principal>,
    /// The operation; empty when the request was refused before its body was read.
    pub op: &'a str,
    pub status: u16,
    /// `ok` or the error code.
    pub result: &'a str,
    pub reason: Option<&'a str>,
    /// The key of the address it came from, when it is counted by address.
    pub address: Option<&'a str>,
}

/// The routes a program adds to the listener.
pub trait Mount: Send + Sync + 'static {
    /// `None`: the connection is closed before TLS (a cap by address).
    fn admit(&self, _peer: IpAddr) -> Option<Permit> {
        Some(Permit::none())
    }

    /// The paths it serves: a path, a prefix as `x/*`, or `*` for every path that is not reserved.
    /// [`serve`] fails when one names a reserved path or a prefix that holds one.
    fn paths(&self) -> &[&str] {
        &[]
    }

    /// Only called for a path that is not reserved and is among [`Mount::paths`].
    fn route<'a>(
        &'a self,
        conn: &'a Conn,
        req: Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Response<Body>> + Send + 'a>>;

    /// Every reserved request answered.
    fn observed(&self, _what: Observed<'_>) {}

    /// Whether the issuer's list of clients names this one: the DPoP memory keeps room for those.
    fn listed(&self, _who: &Principal) -> bool {
        false
    }
}

/// A mount with no routes of its own.
pub struct NoMount;

impl Mount for NoMount {
    fn route<'a>(
        &'a self,
        _conn: &'a Conn,
        req: Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Response<Body>> + Send + 'a>> {
        let asked = asked_lang(req.headers());
        Box::pin(async move { not_found(asked) })
    }
}

/// What the listeners need, in plain values: each program reads its own configuration and translates it.
#[derive(Debug, Clone)]
pub struct ListenConfig {
    /// HTTPS, or plain HTTP on loopback when there is no certificate.
    pub listen: Option<SocketAddr>,
    /// Plain HTTP for a proxy.
    pub listen_http: Option<SocketAddr>,
    /// Certificate and key, PEM.
    pub tls: Option<(PathBuf, PathBuf)>,
    pub trusted_proxies: Vec<Cidr>,
    /// What clients call this server: the DPoP proofs sign it.
    pub public_url: String,
    pub max_connections: usize,
    pub max_header_bytes: u32,
    pub max_concurrent_streams: u32,
    pub idle_timeout: Duration,
    /// How long the body of a request may take.
    pub request_timeout: Duration,
    /// Runner requests in flight, all together and for one runner.
    pub runner_requests: usize,
    pub per_runner_requests: usize,
    /// Threads for work that blocks, the mount's included.
    pub blocking_threads: usize,
}

/// The listeners that are running.
pub struct NetHandle {
    listen: Option<SocketAddr>,
    listen_http: Option<SocketAddr>,
    stop: watch::Sender<Option<Duration>>,
}

impl NetHandle {
    /// Where `listen` and `listen_http` ended up (useful when the port was 0).
    pub fn addrs(&self) -> (Option<SocketAddr>, Option<SocketAddr>) {
        (self.listen, self.listen_http)
    }

    /// Stops accepting and gives what is being served `drain` to end. Dropping the handle stops nothing.
    pub fn shutdown(self, drain: Duration) {
        let _ = self.stop.send(Some(drain));
    }
}

/// Waits for [`NetHandle::shutdown`] and returns its `drain`; forever if the handle was dropped.
async fn stopped(mut stop: watch::Receiver<Option<Duration>>) -> Duration {
    loop {
        if let Some(drain) = *stop.borrow() {
            return drain;
        }
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

struct Core<H> {
    cfg: ListenConfig,
    auth: Arc<Authenticator>,
    host: Arc<H>,
    mount: Arc<dyn Mount>,
    requests: Arc<Semaphore>,
    per_runner: Mutex<HashMap<String, usize>>,
}

/// The paths answered here, whatever a mount says.
fn reserved(method: Option<&Method>, path: &str) -> bool {
    // Only the plain `GET`: a program may serve `health` as an operation.
    if path == "/v1/health" {
        return method.is_none_or(|m| m == Method::GET);
    }
    path.strip_prefix("/v1/")
        .is_some_and(|op| runner::OPERATIONS.contains(&op))
}

fn check_paths(paths: &[&str]) -> Result<(), JigError> {
    for path in paths {
        let shadows = match path.strip_suffix('*') {
            Some("") => false,
            Some(prefix) => std::iter::once("health")
                .chain(runner::OPERATIONS)
                .any(|op| format!("/v1/{op}").starts_with(prefix)),
            None => *path != "/v1/health" && reserved(None, path),
        };
        if shadows {
            return Err(JigError::invalid(tr!(
                    es: "una ruta montada pisa una reservada: {path}",
                    en: "a mounted route overlaps a reserved one: {path}"
            )));
        }
    }
    Ok(())
}

fn mounted(paths: &[&str], path: &str) -> bool {
    paths.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => path.starts_with(prefix),
        None => *p == path,
    })
}

fn tls_acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor, JigError> {
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        JigError::invalid(tr!(
            es: "configuración de red inválida: {what}: {e}",
            en: "invalid network configuration: {what}: {e}"))
    };
    let certs = CertificateDer::pem_file_iter(cert)
        .map_err(|e| fail(&tr!(es: "no se pudo leer {}", en: "could not read {}", cert.display()), &e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| fail(&tr!(es: "certificado ilegible en {}", en: "unreadable certificate in {}", cert.display()), &e))?;
    if certs.is_empty() {
        return Err(fail(
            &tr!(es: "{} no trae ningún certificado", en: "{} has no certificate", cert.display()),
            &msg!(es: "vacío", en: "empty").get(),
        ));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| {
        fail(
            &tr!(es: "no se pudo leer la clave {}", en: "could not read the key {}", key.display()),
            &e,
        )
    })?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| fail(msg!(es: "versiones de TLS", en: "TLS versions").get(), &e))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| fail(msg!(es: "certificado y clave no coinciden", en: "certificate and key do not match").get(), &e))?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn bind(addr: SocketAddr, what: &str) -> Result<TcpListener, JigError> {
    let fail = |e: std::io::Error| {
        JigError::invalid(tr!(
            es: "no se pudo escuchar en {what} {addr}: {e}",
            en: "could not listen on {what} {addr}: {e}"))
    };
    let listener = TcpListener::bind(addr).map_err(fail)?;
    listener.set_nonblocking(true).map_err(fail)?;
    Ok(listener)
}

/// Starts the listeners in their own threads. Everything that can be wrong with the configuration (a
/// certificate that does not match, an address in use, a mount over a reserved path) is an error here,
/// before any client is served.
pub fn serve<H: RunnerHost>(
    cfg: ListenConfig,
    auth: Arc<Authenticator>,
    host: Arc<H>,
    mount: Arc<dyn Mount>,
) -> Result<NetHandle, JigError> {
    check_paths(mount.paths())?;
    let acceptor = cfg
        .tls
        .as_ref()
        .map(|(cert, key)| tls_acceptor(cert, key))
        .transpose()?;
    let listen = cfg.listen.map(|a| bind(a, "listen")).transpose()?;
    let listen_http = cfg
        .listen_http
        .map(|a| bind(a, "listen_http"))
        .transpose()?;
    let (stop, stopping) = watch::channel(None);
    let handle = NetHandle {
        listen: listen.as_ref().and_then(|l| l.local_addr().ok()),
        listen_http: listen_http.as_ref().and_then(|l| l.local_addr().ok()),
        stop,
    };
    let connections = Arc::new(Semaphore::new(cfg.max_connections));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(cfg.blocking_threads.max(1))
        .thread_name("jig-net")
        .enable_all()
        .build()
        .map_err(|e| {
            JigError::internal(tr!(
            es: "no se pudo crear el motor de red: {e}",
            en: "could not create the network runtime: {e}"))
        })?;
    let core = Arc::new(Core {
        requests: Arc::new(Semaphore::new(cfg.runner_requests)),
        per_runner: Mutex::new(HashMap::new()),
        cfg,
        auth,
        host,
        mount,
    });
    std::thread::Builder::new()
        .name("jig-net-main".into())
        .spawn(move || {
            let drain = runtime.block_on(async move {
                for (listener, tls) in [(listen, acceptor), (listen_http, None)] {
                    let Some(listener) = listener else { continue };
                    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                        continue;
                    };
                    let accepting =
                        accept_loop(Arc::clone(&core), listener, tls, Arc::clone(&connections));
                    let stopping = stopping.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            () = accepting => {}
                            _ = stopped(stopping) => {}
                        }
                    });
                }
                let drain = stopped(stopping).await;
                tokio::time::sleep(drain).await;
                drain
            });
            runtime.shutdown_timeout(drain);
        })
        .map_err(|e| {
            JigError::internal(
                tr!(es: "no se pudo arrancar la red: {e}", en: "could not start the network: {e}"),
            )
        })?;
    Ok(handle)
}

/// The most a socket keeps without having sent it: with the system's own buffer a slow reader is
/// seen to move only every few megabytes.
const UNSENT_MAX: u32 = 128 * 1024;

/// Accepts connections on `listener` forever; a connection beyond the cap is closed at once.
async fn accept_loop<H: RunnerHost>(
    core: Arc<Core<H>>,
    listener: tokio::net::TcpListener,
    tls: Option<TlsAcceptor>,
    connections: Arc<Semaphore>,
) {
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok((tcp, addr)) => (tcp, Some(addr.ip())),
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let held = match peer {
            None => Permit::none(),
            Some(ip) => match core.mount.admit(ip) {
                Some(held) => held,
                None => {
                    drop(tcp);
                    continue;
                }
            },
        };
        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
            drop(tcp);
            continue;
        };
        let _ = tcp.set_nodelay(true);
        jig_fs::keep_little_unsent(tcp.as_fd(), UNSENT_MAX);
        let (core, tls) = (Arc::clone(&core), tls.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let _held = held;
            match tls {
                Some(acceptor) => {
                    let Ok(Ok(stream)) =
                        tokio::time::timeout(TLS_HANDSHAKE, acceptor.accept(tcp)).await
                    else {
                        return;
                    };
                    serve_connection(core, stream, Conn { peer }).await;
                }
                None => serve_connection(core, tcp, Conn { peer }).await,
            }
        });
    }
}

/// Activity of one connection, so an idle one can be closed.
struct ConnState {
    started: Instant,
    active: AtomicUsize,
    last_ms: AtomicU64,
}

impl ConnState {
    fn touch(&self) {
        self.last_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let now = self.started.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.last_ms.load(Ordering::Relaxed)))
    }

    fn guard(self: &Arc<Self>) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        self.touch();
        ActiveGuard(Arc::clone(self))
    }
}

struct ActiveGuard(Arc<ConnState>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

/// A response body that keeps its connection busy until it is done with: an event stream is not idle.
struct Busy {
    inner: Body,
    _active: ActiveGuard,
}

impl HttpBody for Busy {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Serves one accepted connection (already past TLS if there is any) until it ends or idles out.
async fn serve_connection<H: RunnerHost, IO>(core: Arc<Core<H>>, io: IO, conn: Conn)
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let state = Arc::new(ConnState {
        started: Instant::now(),
        active: AtomicUsize::new(0),
        last_ms: AtomicU64::new(0),
    });
    let sending = Sending::default();
    let io = TokioIo::new(Counted {
        inner: io,
        sending: sending.clone(),
    });
    let service = {
        let core = Arc::clone(&core);
        let state = Arc::clone(&state);
        let sending = sending.clone();
        service_fn(move |req| {
            let (core, state) = (Arc::clone(&core), Arc::clone(&state));
            let sending = sending.clone();
            async move {
                let _active = state.guard();
                // In a task of its own: a client that goes away drops this future and not the
                // handler, so whatever place the handler holds stays held until the work it left on a
                // blocking thread ends. Every place thus counts work. A wait that should end with the
                // client watches `ClientGone`.
                let gone = ClientGone::default();
                let _gone = SetOnDrop(Arc::clone(&gone.0));
                let mut req: Request<Incoming> = req;
                req.extensions_mut().insert(gone);
                req.extensions_mut().insert(sending);
                let asked = asked_lang(req.headers());
                let served = tokio::spawn(handle(core, conn, req)).await;
                let response = served.unwrap_or_else(|_| {
                    let why = msg!(
                        es: "error interno al atender la petición",
                        en: "internal error while serving the request"
                    );
                    let details = json!({"reason": "internal_error"});
                    let why = said_in(asked, || why.get());
                    error_reply(500, "Internal", why, details, Value::Null)
                });
                let busy = state.guard();
                Ok::<_, Infallible>(response.map(|inner| Busy {
                    inner,
                    _active: busy,
                }))
            }
        })
    };
    let mut server = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    server
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ)
        .max_buf_size(core.cfg.max_header_bytes as usize + 8192);
    server
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(core.cfg.max_concurrent_streams)
        .max_header_list_size(core.cfg.max_header_bytes)
        .keep_alive_interval(Some(Duration::from_secs(30)))
        .keep_alive_timeout(Duration::from_secs(20));
    let connection = server.serve_connection(io, service);
    tokio::pin!(connection);
    let idle = core.cfg.idle_timeout;
    let tick = (idle / 2).clamp(Duration::from_millis(50), Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = &mut connection => return,
            () = tokio::time::sleep(tick) => {
                if sending.stalled(idle)
                    || !sending.pending()
                        && !sending.unflushed()
                        && state.active.load(Ordering::SeqCst) == 0
                        && state.idle_for() >= idle
                {
                    return;
                }
            }
        }
    }
}

async fn handle<H: RunnerHost>(
    core: Arc<Core<H>>,
    conn: Conn,
    req: Request<Incoming>,
) -> Response<Body> {
    let path = req.uri().path().to_string();
    let asked = asked_lang(req.headers());
    if !reserved(Some(req.method()), &path) {
        if mounted(core.mount.paths(), &path) {
            return core.mount.route(&conn, req).await;
        }
        if path.starts_with("/v1/") {
            return method_not_allowed(asked);
        }
        return not_found(asked);
    }
    if path == "/v1/health" {
        return json_reply(200, &json!({"ok": true, "result": {"status": "ok"}}));
    }
    if req.method() != Method::POST {
        return method_not_allowed(asked);
    }
    runner_request(core, conn, req, path).await
}

/// One place of the runner requests of one runner.
struct Place<H> {
    core: Arc<Core<H>>,
    key: String,
    _all: tokio::sync::OwnedSemaphorePermit,
}

impl<H> Drop for Place<H> {
    fn drop(&mut self) {
        let mut held = self
            .core
            .per_runner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(n) = held.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                held.remove(&self.key);
            }
        }
    }
}

fn place<H>(core: &Arc<Core<H>>, who: &Principal) -> Option<Place<H>> {
    let all = Arc::clone(&core.requests).try_acquire_owned().ok()?;
    let key = format!("{}\n{}", who.iss, who.sub);
    let mut held = core.per_runner.lock().unwrap_or_else(|e| e.into_inner());
    let n = held.entry(key.clone()).or_insert(0);
    if *n >= core.cfg.per_runner_requests {
        return None;
    }
    *n += 1;
    drop(held);
    Some(Place {
        core: Arc::clone(core),
        key,
        _all: all,
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Validates the credentials of a request and uses up its proof. `Err` is the answer to send.
fn authenticate<H>(
    core: &Core<H>,
    headers: &HeaderMap,
    path: &str,
    address: Option<&str>,
) -> Result<Principal, Response<Body>> {
    let htu = format!("{}{}", core.cfg.public_url, path);
    let mut authorizations = headers.get_all(header::AUTHORIZATION).iter();
    let first = authorizations.next();
    let extra = authorizations.next().is_some();
    let dpop: Vec<&str> = headers
        .get_all("dpop")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    // The reason goes to the record; the client only learns that it is not authenticated.
    let denied = |reason: &str| {
        let said = format!("POST {path}: {}", brief(reason));
        core.mount.observed(Observed {
            who: None,
            op: "",
            status: 401,
            result: "Unauthenticated",
            reason: Some(&said),
            address,
        });
        said_in(asked_lang(headers), || {
            unauthenticated(&core.auth.algs_hint())
        })
    };
    if extra {
        return Err(denied(
            msg!(
                es: "más de una cabecera Authorization",
                en: "more than one Authorization header"
            )
            .get(),
        ));
    }
    let creds = Credentials {
        authorization: first.and_then(|v| v.to_str().ok()),
        dpop: &dpop,
        method: "POST",
        htu: &htu,
    };
    let (who, unspent) = core
        .auth
        .verify(&creds, now_ms())
        .map_err(|reason| denied(&reason.0))?;
    let Some(unspent) = unspent else {
        return Ok(who);
    };
    match core
        .auth
        .spend(&unspent, address, core.mount.listed(&who), now_ms)
    {
        Ok(()) => Ok(who),
        // Good credentials, but no room in the DPoP memory: not a 401, which would make the client
        // log in again.
        Err(Denied(reason, Some(busy))) => {
            if busy.record {
                core.mount.observed(Observed {
                    who: Some(&who),
                    op: "",
                    status: 429,
                    result: "TooBusy",
                    reason: Some(&format!("POST {path}: {reason}")),
                    address,
                });
            }
            let why = msg!(
                es: "demasiadas pruebas DPoP recientes; espera y reintenta",
                en: "too many recent DPoP proofs; wait and retry"
            );
            let why = said_in(asked_lang(headers), || why.get());
            Err(too_busy("dpop_proofs", why, busy.after_s, Value::Null))
        }
        Err(reason) => Err(denied(&reason.0)),
    }
}

/// `POST /v1/<op>` of a runner: authenticate, read the body, check the scope, ask the host, answer.
async fn runner_request<H: RunnerHost>(
    core: Arc<Core<H>>,
    conn: Conn,
    req: Request<Incoming>,
    path: String,
) -> Response<Body> {
    let op = path.trim_start_matches("/v1/").to_string();
    let (parts, body) = req.into_parts();
    let address = conn
        .origin(&parts.headers, &core.cfg.trusted_proxies)
        .map(ip_key);
    let who = match authenticate(&core, &parts.headers, &path, address.as_deref()) {
        Ok(who) => who,
        Err(response) => return response,
    };
    let record = |status: u16, result: &str, reason: Option<&str>| {
        core.mount.observed(Observed {
            who: Some(&who),
            op: &op,
            status,
            result,
            reason,
            address: address.as_deref(),
        });
    };
    let refuse = |status: u16, code: &str, why: &str, details: Value, id: Value| {
        record(status, code, Some(why));
        error_reply(status, code, why, details, id)
    };
    let asked = asked_lang(&parts.headers);
    let Some(_place) = place(&core, &who) else {
        let why = msg!(es: "demasiadas peticiones a la vez", en: "too many requests at once");
        record(429, "TooBusy", Some(why.es));
        return too_busy("requests", said_in(asked, || why.get()), 1, Value::Null);
    };
    let collected = tokio::time::timeout(
        core.cfg.request_timeout,
        Limited::new(body, MAX_BODY).collect(),
    )
    .await;
    // Refused before the body is read: said as the header asks, written down in Spanish.
    let early = |status: u16, reason: &str, why: Text| {
        record(status, "InvalidArgument", Some(why.es));
        let said = said_in(asked, || why.get());
        let details = json!({"reason": reason});
        error_reply(status, "InvalidArgument", said, details, Value::Null)
    };
    let bytes = match collected {
        Err(_) => {
            return early(
                408,
                "body_timeout",
                msg!(es: "el cuerpo tardó demasiado", en: "the body took too long"),
            );
        }
        Ok(Err(e)) if e.downcast_ref::<LengthLimitError>().is_some() => {
            return early(
                413,
                "body_too_large",
                msg!(
                    es: "la petición supera el tamaño máximo",
                    en: "the request is over the size limit"
                ),
            );
        }
        Ok(Err(_)) => {
            return early(
                400,
                "body_unreadable",
                msg!(es: "no se pudo leer el cuerpo", en: "could not read the body"),
            );
        }
        Ok(Ok(collected)) => collected.to_bytes(),
    };
    let request: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let why = || tr!(es: "JSON inválido: {e}", en: "invalid JSON: {e}");
            record(400, "InvalidArgument", Some(&said_in(Lang::Es, why)));
            let details = json!({"reason": "invalid_json"});
            let said = said_in(asked, why);
            return error_reply(400, "InvalidArgument", &said, details, Value::Null);
        }
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    // Dropped before the await below: the language is the thread's.
    let lang = jig_types::lang::of_request(&request);
    let said_in = jig_types::lang::enter(lang);
    let bad = |why: &str| refuse(400, "InvalidArgument", why, Value::Null, id.clone());
    if !request.is_object() {
        return bad(
            msg!(es: "el cuerpo debe ser un objeto JSON", en: "the body must be a JSON object")
                .get(),
        );
    }
    match request["op"].as_str() {
        None => return bad(msg!(es: "falta 'op'", en: "'op' is missing").get()),
        Some(said) if said != op => {
            return bad(&tr!(
                    es: "la operación del cuerpo ({said}) no es la de la ruta ({op})",
                    en: "the operation in the body ({said}) is not the route's ({op})"
            ));
        }
        Some(_) => {}
    }
    let args = match &request["args"] {
        Value::Null => json!({}),
        v if v.is_object() => v.clone(),
        _ => {
            return bad(
                msg!(es: "'args' debe ser un objeto", en: "'args' must be an object").get(),
            );
        }
    };
    if !scope::permits(&who.scopes, &["run", &op], At::Any) {
        let why = msg!(
            es: "el token no tiene el alcance all:run",
            en: "the token does not have the all:run scope"
        )
        .get();
        let details = json!({"reason": "scope", "needed": "all:run"});
        return refuse(403, "Forbidden", why, details, id.clone());
    }
    let runner = RunnerId {
        issuer: who.iss.clone(),
        sub: who.sub.clone(),
        jkt: who.jkt.clone(),
        group: who.group.clone(),
        name: who.runner_name.clone(),
        human: who.human.clone(),
        human_id: who.human_id.clone(),
        responsible: who.responsible.clone(),
        responsible_kind: who.responsible_kind.clone(),
        scopes: who.scopes.clone(),
    };
    let host = Arc::clone(&core.host);
    let (asked, said) = (op.clone(), id.clone());
    drop(said_in);
    let response = tokio::task::spawn_blocking(move || {
        let _lang = jig_types::lang::enter(lang);
        host.run(&runner, &asked, &args, &said)
    })
    .await
    .unwrap_or_else(|_| {
        let _lang = jig_types::lang::enter(lang);
        let why = msg!(
            es: "error interno al atender la petición",
            en: "internal error while serving the request"
        )
        .get();
        envelope_error(id, "Internal", why, Value::Null)
    });
    let ok = response["ok"].as_bool() == Some(true);
    let code = response
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("Internal");
    let status = if ok { 200 } else { status_of(code) };
    record(status, if ok { "ok" } else { code }, None);
    json_reply(status, &response)
}

/// A text a client chose, short enough to be written down.
fn brief(text: &str) -> String {
    text.chars().take(256).collect()
}

/// The HTTP status of an error code.
pub fn status_of(code: &str) -> u16 {
    match code {
        "InvalidArgument" => 400,
        "Unauthenticated" => 401,
        "Forbidden" => 403,
        "NotFound" => 404,
        "Conflict" | "Closed" | "ProjectMismatch" | "Clobber" | "Unlanded" => 409,
        "Gone" => 410,
        "CheckFailed" | "BlockedPath" | "CaseCollision" | "Unsupported" | "TrunkLimit" => 422,
        "Busy" => 429,
        "Unavailable" => 503,
        "QuotaExceeded" => 507,
        _ => 500,
    }
}

pub fn body_of(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).boxed_unsync()
}

pub fn json_reply(status: u16, value: &Value) -> Response<Body> {
    let mut response = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body_of(value.to_string()))
        .expect("a valid response");
    if status == 429 {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

fn envelope_error(id: Value, code: &str, message: &str, details: Value) -> Value {
    json!({"id": id, "ok": false, "error": {"code": code, "message": message, "details": details}})
}

/// An error in the shape of every answer.
pub fn error_reply(
    status: u16,
    code: &str,
    message: &str,
    details: Value,
    id: Value,
) -> Response<Body> {
    json_reply(status, &envelope_error(id, code, message, details))
}

/// 429 for a cap on what is held at once: `TooBusy`, with `Retry-After`.
pub fn too_busy(reason: &str, why: &str, after_s: u64, id: Value) -> Response<Body> {
    let details = json!({"reason": reason, "retry_after_s": after_s});
    let mut response = error_reply(429, "TooBusy", why, details, id);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(after_s));
    response
}

/// The 401 of bad or missing credentials, naming the schemes that are taken.
pub fn unauthenticated(algs: &str) -> Response<Body> {
    let why = msg!(es: "no autenticado", en: "not authenticated").get();
    let details = json!({"reason": "unauthenticated"});
    let mut response = error_reply(401, "Unauthenticated", why, details, Value::Null);
    let headers = response.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&format!("DPoP algs=\"{algs}\"")) {
        headers.append(header::WWW_AUTHENTICATE, v);
    }
    headers.append(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn method_not_allowed(asked: Lang) -> Response<Body> {
    let why = msg!(es: "método no permitido", en: "method not allowed");
    let why = said_in(asked, || why.get());
    let details = json!({"reason": "method_not_allowed"});
    let mut response = error_reply(405, "InvalidArgument", why, details, Value::Null);
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST, GET"));
    response
}

fn not_found(asked: Lang) -> Response<Body> {
    let why = msg!(es: "ruta desconocida", en: "unknown route");
    error_reply(
        404,
        "NotFound",
        said_in(asked, || why.get()),
        json!({"reason": "unknown_route"}),
        Value::Null,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_picks_the_language_and_english_is_the_default() {
        let asked = |value: Option<&'static str>| {
            let mut headers = HeaderMap::new();
            if let Some(v) = value {
                headers.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static(v));
            }
            asked_lang(&headers)
        };
        for es in ["es", "es-ES,es;q=0.9,en", "fr, ES;q=0.5"] {
            assert_eq!(asked(Some(es)), Lang::Es, "{es}");
        }
        for en in ["en", "en-US,es;q=0.9", "fr", "*", ""] {
            assert_eq!(asked(Some(en)), Lang::En, "{en}");
        }
        assert_eq!(asked(None), Lang::En);
    }

    #[test]
    fn a_mount_cannot_take_a_reserved_path() {
        for bad in ["/v1/runner_claim", "/v1/*", "/v1/job*", "/*", "/v1/health*"] {
            assert!(check_paths(&[bad]).is_err(), "{bad}");
        }
        // `health` by name is the operation of a `POST`; the plain `GET` stays here.
        for good in ["*", "/v1/health", "/v1/tip", "/v1/log", "/web/*"] {
            assert!(check_paths(&[good]).is_ok(), "{good}");
        }
        assert!(reserved(Some(&Method::GET), "/v1/health"));
        assert!(!reserved(Some(&Method::POST), "/v1/health"));
        assert!(reserved(Some(&Method::GET), "/v1/blob_get"));
    }
}
