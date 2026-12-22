//! The HTTPS/HTTP2 transport: the same JSON messages as the socket, one per `POST /v1/<op>`, and the
//! event diary as server-sent events on `GET /v1/events`. Authentication is per request (token and,
//! when the issuer asks, a DPoP proof), so a connection may serve many clients.

use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::channel::Channel;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

use super::audit::Access;
use super::auth::{Authenticator, Credentials, Principal};
use super::config::{Cidr, NetConfig, PublicLimits};
use super::jwt::Denied;
use super::limit::{Gate, PerIdentity, Refused, ip_key};
use super::policy::{self, Refusal};
use super::scope::{self, Class, Where};
use crate::events::Leave;
use crate::server::Server;

/// The largest request body, the same as a line of the socket.
pub(crate) const MAX_BODY: usize = 4 * 1024 * 1024;
/// The largest body of a request without a token: the reads it may ask are a few arguments.
const ANON_MAX_BODY: usize = 64 * 1024;
const TLS_HANDSHAKE: Duration = Duration::from_secs(10);
const HEADER_READ: Duration = Duration::from_secs(10);

pub(super) type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, Infallible>;

/// State every connection shares.
pub(crate) struct Shared {
    pub server: Arc<Server>,
    pub cfg: NetConfig,
    pub auth: Authenticator,
    pub access: Access,
    /// The places of requests without a token: their own, so that a stranger who sends bodies slowly
    /// takes none from who is logged in.
    pub anon_in_flight: Arc<Semaphore>,
    pub clock: fn() -> u64,
    /// The shared places of requests with a token, of the reads among them and of the event streams.
    pub requests: Gate,
    pub reads: Gate,
    pub streams: Gate,
    /// What the identities of `[[net.limits.identity]]` hold of their own places.
    pub own_requests: PerIdentity,
    pub own_streams: PerIdentity,
    /// What the people of one organization hold together.
    pub org_requests: PerIdentity,
    pub org_streams: PerIdentity,
    /// The open connections of each address.
    pub connections: PerIdentity,
    /// The requests without a token each address holds.
    pub ips: PerIdentity,
    /// How often event streams are opened, by person and by address.
    pub opens: super::limit::Rate,
    /// When each identity was last written down in a diary as following every project.
    pub follows: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// What anonymous readers have spent (P11).
    pub limiter: super::limit::Limiter,
}

/// Milliseconds since the epoch.
pub(crate) fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Activity of one connection, so an idle one can be closed.
pub(super) struct ConnState {
    /// The address of the socket.
    peer: Option<std::net::IpAddr>,
    started: Instant,
    active: AtomicUsize,
    last_ms: AtomicU64,
}

impl ConnState {
    /// Whether the request carries no credentials at all: that is an anonymous read, which gets only
    /// what a public project offers. A request with a bad token is not anonymous: it is refused.
    pub(super) fn is_anonymous(&self, headers: &HeaderMap) -> bool {
        !headers.contains_key(header::AUTHORIZATION) && !headers.contains_key("dpop")
    }

    /// The address the limits charge: that of the socket, unless it is a trusted proxy's.
    pub(super) fn client_ip(&self, headers: &HeaderMap, trusted: &[Cidr]) -> std::net::IpAddr {
        client_ip(self.peer, headers, trusted)
    }

    /// The address a request with a token is counted under: none when it comes from a trusted
    /// address speaking for itself (a service next to `jigd`, which carries the tokens of many).
    pub(super) fn origin(&self, headers: &HeaderMap, trusted: &[Cidr]) -> Option<std::net::IpAddr> {
        origin(self.peer, headers, trusted)
    }

    fn touch(&self) {
        self.last_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let now = self.started.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.last_ms.load(Ordering::Relaxed)))
    }

    pub(super) fn guard(self: &Arc<Self>) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        self.touch();
        ActiveGuard(Arc::clone(self))
    }
}

/// A trusted proxy appends to `X-Forwarded-For` the address it saw: only that last one is read, from
/// the last header of that name. What a client wrote itself sits before it.
pub(super) fn client_ip(
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
    trusted: &[Cidr],
) -> std::net::IpAddr {
    let peer = peer.unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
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

pub(super) fn origin(
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
    trusted: &[Cidr],
) -> Option<std::net::IpAddr> {
    let itself = peer.is_some_and(|p| trusted.iter().any(|c| c.contains(p)))
        && !headers.contains_key("x-forwarded-for");
    (!itself).then(|| client_ip(peer, headers, trusted))
}

pub(super) struct ActiveGuard(Arc<ConnState>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

pub(super) fn body_of(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).boxed_unsync()
}

fn builder(status: u16) -> hyper::http::response::Builder {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
}

pub(super) fn json_reply(status: u16, value: &Value) -> Response<Body> {
    let mut response = builder(status)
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

pub(super) fn refuse(refusal: &Refusal, id: Value) -> Response<Body> {
    json_reply(refusal.status, &refusal.to_response(id))
}

pub(super) fn unauthenticated(algs: &str) -> Response<Body> {
    let refusal = Refusal::new(401, "Unauthenticated", "no autenticado");
    let mut response = refuse(&refusal, Value::Null);
    let headers = response.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&format!("DPoP algs=\"{algs}\"")) {
        headers.append(header::WWW_AUTHENTICATE, v);
    }
    headers.append(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// Everything about one request that the audit needs.
pub(super) struct Audit<'a> {
    pub(super) who: Option<&'a Principal>,
    /// A read without a token (P11).
    pub(super) anonymous: bool,
    pub(super) op: &'a str,
    pub(super) project: Option<&'a str>,
    pub(super) folder: Option<&'a str>,
    pub(super) result: &'a str,
    pub(super) status: u16,
    pub(super) reason: Option<&'a str>,
    pub(super) stream: bool,
}

impl Shared {
    pub(super) fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    /// Writes the access record and, for an identified caller, the `access` event of the project's
    /// diary (not for a plain `events` read: that would wake the next read with its own trace).
    pub(super) fn audit(&self, a: Audit<'_>) {
        self.audit_from(a, None);
    }

    /// [`Shared::audit`] of a request nobody signed, so that one `address` cannot fill the record.
    pub(super) fn audit_from(&self, a: Audit<'_>, address: Option<&str>) {
        let now = self.now_ms();
        let mut record = json!({
            "time_unix_ms": now,
            "sub": a.who.map(|w| w.sub.as_str()),
            "human": a.who.and_then(|w| w.human.as_deref()),
            "issuer": a.who.map(|w| w.issuer.as_str()),
            "jti": a.who.map(|w| w.jti.as_str()),
            "client_id": a.who.and_then(|w| w.client_id.as_deref()),
            "act": a.who.and_then(|w| w.act.clone()),
            "op": a.op,
            "project": a.project,
            "folder": a.folder,
            "result": a.result,
            "status": a.status,
        });
        if let Some(reason) = a.reason {
            record["reason"] = json!(reason);
        }
        if a.stream {
            record["stream"] = json!(true);
        }
        if a.anonymous {
            record["anonymous"] = json!(true);
        }
        self.access.append(&record, address);
        // Only for who may change the project: naming one in a request is not enough to write there.
        // And never for a request meant for another project than the one now under that name.
        if let (Some(who), Some(project)) = (a.who, a.project)
            && scope::writes_on(&who.scopes, project)
            && a.result != "ProjectMismatch"
            && a.op != "tip"
            && (a.op != "events" || a.stream)
            && let Ok(project) = self.server.project(project)
        {
            project.emit(
                "access",
                json!({
                    "sub": who.sub,
                    "human": who.human,
                    "op": a.op,
                    "project": project.name,
                    "tronco": null,
                    "result": a.result,
                    "act": who.act,
                    "time": now,
                }),
            );
        }
    }

    pub(super) fn algs_hint(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        for issuer in &self.cfg.issuers {
            for alg in &issuer.dpop_algs {
                if !names.contains(&alg.name()) {
                    names.push(alg.name());
                }
            }
        }
        names.join(" ")
    }

    /// The answer to bad credentials; the reason goes to the log.
    fn denied(
        &self,
        method: &str,
        path: &str,
        reason: &str,
        address: Option<&str>,
    ) -> Response<Body> {
        let said = format!("{method} {}: {}", brief(path), brief(reason));
        let record = Audit {
            who: None,
            op: "",
            project: None,
            folder: None,
            result: "Unauthenticated",
            status: 401,
            reason: Some(&said),
            stream: false,
            anonymous: false,
        };
        self.audit_from(record, address);
        unauthenticated(&self.algs_hint())
    }

    /// For `jig health`: how this identity compares with the `[[net.limits.identity]]` entries.
    fn seen(&self, who: &Principal) {
        self.cfg.limits.observe(
            &mut crate::util::lock(&self.server.net_seen),
            (&who.issuer, &who.iss),
            who.client_id.as_deref(),
            &who.sub,
        );
    }

    /// Validates the credentials of a request and uses up its proof, whatever is later refused of
    /// it. `Err` is the answer to send.
    fn authenticate(
        &self,
        conn: &ConnState,
        headers: &HeaderMap,
        method: &str,
        path: &str,
    ) -> Result<Principal, Response<Body>> {
        let htu = format!("{}{}", self.cfg.public_url, path);
        let mut authorizations = headers.get_all(header::AUTHORIZATION).iter();
        let first = authorizations.next();
        let extra = authorizations.next().is_some();
        let dpop: Vec<&str> = headers
            .get_all("dpop")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let address = conn.origin(headers, &self.cfg.trusted_proxies).map(ip_key);
        let from = address.as_deref();
        if extra {
            let why = "más de una cabecera Authorization";
            return Err(self.denied(method, path, why, from));
        }
        let creds = Credentials {
            authorization: first.and_then(|v| v.to_str().ok()),
            dpop: &dpop,
            method,
            htu: &htu,
        };
        let (who, unspent) = self
            .auth
            .verify(&creds, self.now_ms())
            .map_err(|reason| self.denied(method, path, &reason.0, from))?;
        let Some(unspent) = unspent else {
            self.seen(&who);
            return Ok(who);
        };
        let listed = self
            .cfg
            .limits
            .lists_client(&who.issuer, who.client_id.as_deref());
        match self.auth.spend(&unspent, from, listed, || self.now_ms()) {
            Ok(()) => {
                self.seen(&who);
                Ok(who)
            }
            // Good credentials, but no room in the DPoP memory: not a 401, which would make the
            // client log in again.
            Err(Denied(reason, Some(busy))) => {
                if busy.record {
                    self.audit(Audit {
                        who: Some(&who),
                        op: "",
                        project: None,
                        folder: None,
                        result: "TooBusy",
                        status: 429,
                        reason: Some(&format!("{method} {}: {reason}", brief(path))),
                        stream: false,
                        anonymous: false,
                    });
                }
                let why = "demasiadas pruebas DPoP recientes; espera y reintenta";
                Err(too_busy("dpop_proofs", why, busy.after_s, Value::Null))
            }
            Err(reason) => Err(self.denied(method, path, &reason.0, from)),
        }
    }
}

/// A text a client chose, short enough to be written down.
fn brief(text: &str) -> String {
    crate::events::cut(text.to_string(), 256)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_params(query: Option<&str>) -> Vec<(String, String)> {
    query
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

async fn handle(sh: Arc<Shared>, conn: Arc<ConnState>, req: Request<Incoming>) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    match (&parts.method, path.as_str()) {
        (&Method::GET, "/v1/health") => {
            json_reply(200, &json!({"ok": true, "result": {"status": "ok"}}))
        }
        // Public on purpose (P16 §6.1): where to log in, before there is any token.
        (&Method::GET, "/v1/auth-info") => match &sh.cfg.login_issuer {
            Some(issuer) => json_reply(200, &json!({"issuer": issuer})),
            None => refuse(
                &Refusal::new(404, "NotFound", "este servidor no dice dónde entrar"),
                Value::Null,
            ),
        },
        (&Method::GET, "/v1/events") => sse(sh, conn, parts, path).await,
        (&Method::GET, "/v1/tip") => match sh.authenticate(&conn, &parts.headers, "GET", &path) {
            Ok(who) => {
                let params = query_params(parts.uri.query());
                let inm = parts.headers.get(header::IF_NONE_MATCH).cloned();
                let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
                super::tip::serve(sh, who, params, inm, address.map(ip_key)).await
            }
            Err(response) => response,
        },
        (&Method::POST, p) if op_of(p).is_some() => {
            let op = op_of(p).unwrap_or_default().to_string();
            api(sh, conn, parts, body, path, op).await
        }
        (_, p) if p.starts_with("/v1/") => {
            let mut response = refuse(
                &Refusal::new(405, "InvalidArgument", "método no permitido"),
                Value::Null,
            );
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST, GET"));
            *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
            response
        }
        _ => refuse(
            &Refusal::new(404, "NotFound", "ruta desconocida"),
            Value::Null,
        ),
    }
}

fn op_of(path: &str) -> Option<&str> {
    path.strip_prefix("/v1/")
        .filter(|op| !op.is_empty() && !op.contains('/'))
}

/// Reads the JSON body of a `POST /v1/<op>` within the size and time limits, holding one of `places`
/// while the request runs (none for an identity with places of its own). `Err` is the answer to send.
pub(super) async fn read_request(
    sh: &Shared,
    parts: &hyper::http::request::Parts,
    body: Incoming,
    who: Option<&Principal>,
    route_op: &str,
    places: Option<&Arc<Semaphore>>,
    from: Option<&str>,
) -> Result<(Value, Option<tokio::sync::OwnedSemaphorePermit>), Response<Body>> {
    let declared_len = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    let too_big = || {
        let record = Audit {
            who,
            op: route_op,
            project: None,
            folder: None,
            result: "InvalidArgument",
            status: 413,
            reason: Some("cuerpo demasiado grande"),
            stream: false,
            anonymous: who.is_none(),
        };
        sh.audit_from(record, from);
        refuse(
            &Refusal::new(
                413,
                "InvalidArgument",
                "la petición supera el tamaño máximo",
            ),
            Value::Null,
        )
    };
    let (max_body, time_limit) = if who.is_some() {
        (MAX_BODY, sh.cfg.request_timeout)
    } else {
        (ANON_MAX_BODY, sh.cfg.request_timeout.min(HEADER_READ))
    };
    if declared_len.is_some_and(|len| len > max_body) {
        return Err(too_big());
    }
    let permit = match places.map(|p| Arc::clone(p).try_acquire_owned()) {
        None => None,
        Some(Ok(permit)) => Some(permit),
        Some(Err(_)) => {
            return Err(too_busy(
                "requests",
                "demasiadas peticiones a la vez",
                RETRY_REQUEST_S,
                Value::Null,
            ));
        }
    };
    let collected = tokio::time::timeout(time_limit, Limited::new(body, max_body).collect()).await;
    let bytes = match collected {
        Err(_) => {
            return Err(refuse(
                &Refusal::new(408, "InvalidArgument", "el cuerpo tardó demasiado"),
                Value::Null,
            ));
        }
        Ok(Err(e)) if e.downcast_ref::<LengthLimitError>().is_some() => return Err(too_big()),
        Ok(Err(_)) => {
            return Err(refuse(
                &Refusal::invalid("no se pudo leer el cuerpo"),
                Value::Null,
            ));
        }
        Ok(Ok(collected)) => collected.to_bytes(),
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok((v, permit)),
        Err(e) => Err(refuse(
            &Refusal::invalid(format!("JSON inválido: {e}")),
            Value::Null,
        )),
    }
}

/// The event streams one person, and one address, may open in a minute.
const STREAM_OPENS_PER_PERSON: u32 = 60;
const STREAM_OPENS_PER_ADDRESS: u32 = 240;

/// The 429 for who opens streams too often; the identities with places of their own are not counted.
pub(super) fn open_rate(
    sh: &Shared,
    who: &Principal,
    address: Option<&str>,
) -> Result<(), Response<Body>> {
    let limits = &sh.cfg.limits;
    if limits
        .exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub)
        .is_some()
    {
        return Ok(());
    }
    let now = sh.now_ms();
    let mut taken = sh.opens.take(person_of(who), STREAM_OPENS_PER_PERSON, now);
    if let Some(address) = address
        && taken.is_ok()
    {
        taken = sh
            .opens
            .take(address.to_string(), STREAM_OPENS_PER_ADDRESS, now);
    }
    taken.map_err(|after_s| {
        let why = "demasiados flujos abiertos en poco tiempo";
        busy_reply(
            sh,
            who,
            "events",
            ("stream_rate", why, after_s),
            Value::Null,
        )
    })
}

/// How often an event stream with nothing new looks whether its token is still good.
const RECHECK_MS: u64 = 500;

/// When to come back after a cap: a request ends soon, a stream takes longer.
pub(super) const RETRY_REQUEST_S: u64 = 1;
const RETRY_STREAM_S: u64 = 10;

/// 429 for a cap on what is held at once: `TooBusy`, with `Retry-After`.
pub(super) fn too_busy(reason: &str, why: &str, after_s: u64, id: Value) -> Response<Body> {
    let refusal = Refusal::new(429, "TooBusy", why)
        .with_details(json!({"reason": reason, "retry_after_s": after_s}));
    let mut response = refuse(&refusal, id);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(after_s));
    response
}

/// The organization a token acts for, if it says so.
pub(super) fn org_of(who: &Principal) -> Option<String> {
    let id = who.responsible.as_deref()?;
    (who.responsible_kind.as_deref() == Some("org")).then(|| format!("{}\no\n{id}", who.iss))
}

/// Takes a place among those of the caller's organization, if it has one and a cap; or the 429.
fn org_place(
    sh: &Shared,
    who: &Principal,
    op: &str,
    stream: bool,
) -> Result<Option<super::limit::Held>, Response<Body>> {
    let limits = &sh.cfg.limits;
    let exempt = limits.exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let (places, most, reason, why, after_s) = if stream {
        (
            &sh.org_streams,
            exempt.map_or(Some(limits.per_org_streams), |e| e.per_org_streams),
            "org_streams",
            "tu organización tiene demasiados flujos abiertos",
            RETRY_STREAM_S,
        )
    } else {
        (
            &sh.org_requests,
            exempt.map_or(Some(limits.per_org_requests), |e| e.per_org_requests),
            "org_requests",
            "tu organización tiene demasiadas peticiones a la vez",
            RETRY_REQUEST_S,
        )
    };
    let Some((org, most)) = org_of(who).zip(most) else {
        return Ok(None);
    };
    match places.take(org, most) {
        Some(held) => Ok(Some(held)),
        None => Err(busy_reply(sh, who, op, (reason, why, after_s), Value::Null)),
    }
}

/// Whom the shared places are counted for: the person behind the token, so that all their agents
/// hold one share, or the identity itself when the token names nobody.
pub(super) fn person_of(who: &Principal) -> String {
    match who.human.as_deref().or(who.responsible.as_deref()) {
        Some(person) => format!("{}\np\n{person}", who.iss),
        None => format!("{}\ns\n{}", who.iss, who.sub),
    }
}

/// The key of the places of an exception.
pub(super) fn own_key(who: &Principal) -> String {
    format!(
        "{}\n{}\n{}",
        who.iss,
        who.client_id.as_deref().unwrap_or(""),
        who.sub
    )
}

/// The answer to a [`Gate`] that did not let someone in: `full` and `person` are the `reason` and the
/// message of each case.
fn cap_of(
    refused: Refused,
    full: (&'static str, &'static str),
    person: (&'static str, &'static str),
    after_s: u64,
) -> (&'static str, &'static str, u64) {
    let (reason, why) = match refused {
        Refused::Full => full,
        Refused::Person => person,
        Refused::Address => ("ip", "demasiado a la vez desde esta dirección"),
    };
    (reason, why, after_s)
}

fn busy_reply(
    sh: &Shared,
    who: &Principal,
    op: &str,
    (reason, why, after_s): (&str, &str, u64),
    id: Value,
) -> Response<Body> {
    sh.audit(Audit {
        who: Some(who),
        op,
        project: None,
        folder: None,
        result: "TooBusy",
        status: 429,
        reason: Some(why),
        stream: op == "events",
        anonymous: false,
    });
    too_busy(reason, why, after_s, id)
}

/// A place held while serving: one of an exception's own, or a shared one. Dropping it frees it.
pub(super) type Place = (
    Option<super::limit::Held>,
    Option<super::limit::Pass>,
    Option<super::limit::Held>,
);

/// Takes a place among the requests, or among the streams when `stream`, counted for the person and,
/// outside the exceptions, for `address`; or the 429 to answer.
pub(super) fn take_place(
    sh: &Shared,
    who: &Principal,
    op: &str,
    stream: bool,
    address: Option<String>,
) -> Result<Place, Response<Body>> {
    let (own, shared, after_s) = if stream {
        (&sh.own_streams, &sh.streams, RETRY_STREAM_S)
    } else {
        (&sh.own_requests, &sh.requests, RETRY_REQUEST_S)
    };
    let (full, person, mine) = if stream {
        (
            ("streams", "demasiados flujos abiertos"),
            ("identity_streams", "tienes demasiados flujos abiertos"),
            "esta identidad tiene demasiados flujos abiertos",
        )
    } else {
        (
            ("requests", "demasiadas peticiones a la vez"),
            ("identity_requests", "tienes demasiadas peticiones a la vez"),
            "esta identidad tiene demasiadas peticiones a la vez",
        )
    };
    let exempt = sh
        .cfg
        .limits
        .exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let org = org_place(sh, who, op, stream)?;
    match exempt {
        Some(e) => {
            let most = if stream { e.streams } else { e.requests };
            match own.take(own_key(who), most) {
                Some(held) => Ok((Some(held), None, org)),
                None => Err(busy_reply(
                    sh,
                    who,
                    op,
                    (person.0, mine, after_s),
                    Value::Null,
                )),
            }
        }
        None => match shared.enter(person_of(who), address) {
            Ok(pass) => Ok((None, Some(pass), org)),
            Err(refused) => {
                let cap = cap_of(refused, full, person, after_s);
                Err(busy_reply(sh, who, op, cap, Value::Null))
            }
        },
    }
}

/// `POST /v1/<op>`: authenticate, read the body, check the scope, ask the server, answer.
async fn api(
    sh: Arc<Shared>,
    conn: Arc<ConnState>,
    parts: hyper::http::request::Parts,
    body: Incoming,
    path: String,
    route_op: String,
) -> Response<Body> {
    if conn.is_anonymous(&parts.headers) {
        return super::anonymous::serve(sh, conn, parts, body, route_op).await;
    }
    let who = match sh.authenticate(&conn, &parts.headers, "POST", &path) {
        Ok(who) => who,
        Err(response) => return response,
    };
    let limits = &sh.cfg.limits;
    let exempt = limits.exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let own = exempt.is_some();
    // Held until the answer is ready: a place of its own, or one of the shared ones.
    let (_own, _shared) = match exempt {
        Some(e) => {
            let Some(held) = sh.own_requests.take(own_key(&who), e.requests) else {
                let why = "esta identidad tiene demasiadas peticiones a la vez";
                let cap = ("identity_requests", why, RETRY_REQUEST_S);
                return busy_reply(&sh, &who, &route_op, cap, Value::Null);
            };
            (Some(held), None)
        }
        None => {
            let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
            match sh.requests.enter(person_of(&who), address.map(ip_key)) {
                Ok(pass) => (None, Some(pass)),
                Err(refused) => {
                    let cap = cap_of(
                        refused,
                        ("requests", "demasiadas peticiones a la vez"),
                        ("identity_requests", "tienes demasiadas peticiones a la vez"),
                        RETRY_REQUEST_S,
                    );
                    return busy_reply(&sh, &who, &route_op, cap, Value::Null);
                }
            }
        }
    };
    let _org = match org_place(&sh, &who, &route_op, false) {
        Ok(held) => held,
        Err(response) => return response,
    };
    let (body, _) = match read_request(&sh, &parts, body, Some(&who), &route_op, None, None).await {
        Ok(read) => read,
        Err(response) => return response,
    };
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let mut prepared = match policy::prepare(sh.cfg.approvers, &who, &route_op, body) {
        Ok(p) => p,
        Err(refusal) => {
            sh.audit(Audit {
                who: Some(&who),
                op: &route_op,
                project: None,
                folder: None,
                result: refusal.code,
                status: refusal.status,
                reason: Some(&refusal.message),
                stream: false,
                anonymous: false,
            });
            return refuse(&refusal, id);
        }
    };
    // Whatever the scopes, a server that only hosts has no folder to act on over the network (the
    // local socket is not asked).
    if sh.server.hosts_only() && policy::needs_server_files(&prepared.op, &prepared.request["args"])
    {
        let why =
            "este servidor no guarda copias de trabajo: usa jig clone y trabaja en tu máquina";
        let refusal = Refusal::new(422, "Unsupported", why)
            .with_details(json!({"reason": "no_server_folders"}));
        sh.audit(Audit {
            who: Some(&who),
            op: &prepared.op,
            project: prepared.project.as_deref(),
            folder: prepared.folder.as_deref(),
            result: refusal.code,
            status: refusal.status,
            reason: Some(why),
            stream: false,
            anonymous: false,
        });
        return refuse(&refusal, id);
    }
    let class = scope::class_of_request(&prepared.op, &prepared.request["args"]);
    let _reading = if class == Some(Class::Read) && !own {
        match sh.reads.enter(person_of(&who), None) {
            Ok(pass) => Some(pass),
            Err(refused) => {
                let cap = cap_of(
                    refused,
                    ("reads", "demasiadas lecturas a la vez"),
                    ("identity_requests", "tienes demasiadas lecturas a la vez"),
                    RETRY_REQUEST_S,
                );
                return busy_reply(&sh, &who, &prepared.op, cap, id);
            }
        }
    } else {
        None
    };
    // The person pays for the heavy reads: by what they ask before, by what comes back after. An
    // exception pays only if it was given a budget of its own.
    let payer = match exempt {
        Some(e) => e.read_units_per_min.map(|n| (own_key(&who), n)),
        None => Some((person_of(&who), limits.read_units_per_min)),
    }
    .filter(|_| class == Some(Class::Read));
    let cost = scope::read_cost(&prepared.op, &prepared.request["args"]);
    if let Some((payer, units)) = &payer
        && cost > 0
    {
        let budget = PublicLimits {
            rate_per_min: *units,
            burst: *units,
            subnet_factor: 1,
            max_response_bytes: 0,
        };
        if let Err(wait_s) =
            sh.limiter
                .take_person(&budget, &format!("member\n{payer}"), cost, sh.now_ms())
        {
            let why = "has gastado tu presupuesto de lecturas costosas; espera y reintenta";
            sh.audit(Audit {
                who: Some(&who),
                op: &prepared.op,
                project: prepared.project.as_deref(),
                folder: prepared.folder.as_deref(),
                result: "Busy",
                status: 429,
                reason: Some(why),
                stream: false,
                anonymous: false,
            });
            let refusal = Refusal::new(429, "Busy", why)
                .with_details(json!({"reason": "read_budget", "retry_after_s": wait_s}));
            let mut response = refuse(&refusal, id);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(wait_s));
            return response;
        }
    }
    let request_args = json!({
        "inline": prepared.request["args"]["inline"],
        "offset": prepared.request["args"]["offset"],
    });
    // What one identity may own, for the server to check when it creates a project.
    if prepared.request["args"]["quota_capped"] == true {
        let (projects, gb) = match exempt {
            Some(e) => (e.projects_per_identity, e.projects_quota_gb),
            None => (limits.projects_per_identity, limits.projects_quota_gb),
        };
        let bytes = |gb: u64| gb.saturating_mul(1 << 30);
        prepared.request["args"]["owner_caps"] = json!({
            "projects": projects,
            "bytes": bytes(gb),
            "org_projects": limits.projects_per_org,
            "org_bytes": bytes(limits.projects_per_org_quota_gb),
            "total_projects": limits.projects_total,
            "total_bytes": bytes(limits.projects_total_quota_gb),
        });
    }
    let server = Arc::clone(&sh.server);
    let mut request = prepared.request.clone();
    if prepared.op == "project_copy" {
        // Copies are capped per person, from the validated token; a service speaking for itself
        // (no person in the token) has the cap of its `[[net.limits.identity]]`.
        let own_cap = exempt
            .filter(|_| who.human.is_none() && who.responsible.is_none())
            .map(|e| e.copies);
        request["caller"]["copy"] = serde_json::json!({"key": person_of(&who), "cap": own_cap});
    }
    let leave = parts.extensions.get::<Leave>().cloned().unwrap_or_default();
    let mut response = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        crate::net::hold::wait(&server);
        leave.during(|| server.handle_value(request))
    })
    .await
    .unwrap_or_else(|_| {
        Refusal::new(500, "Internal", "error interno al atender la petición").to_response(id)
    });
    policy::finish(&prepared, &who, &mut response);
    if let Some(error) = response.get_mut("error") {
        sh.server.scrub(error);
    }
    let ok = response.get("ok").and_then(Value::as_bool) == Some(true);
    let code = response
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("Internal")
        .to_string();
    let status = if ok { 200 } else { policy::status_of(&code) };
    sh.audit(Audit {
        who: Some(&who),
        op: &prepared.op,
        project: prepared.project.as_deref(),
        folder: prepared.folder.as_deref(),
        result: if ok { "ok" } else { &code },
        status,
        reason: None,
        stream: false,
        anonymous: false,
    });
    let mut reply = json_reply(status, &response);
    if let Some((payer, _)) = &payer {
        // By what was worked on, not only by what comes back: the whole file a `cat` read, and
        // every file a diff described.
        let worked = |key: &str| response["result"][key].as_u64().unwrap_or(0);
        let read = match prepared.op.as_str() {
            "cat" if scope::read_cost("cat", &request_args) > 0 => worked("size") >> 16,
            "diff" => worked("matching") / 20,
            _ => 0,
        };
        let weight = (reply.body().size_hint().exact().unwrap_or(0) >> 16).max(read);
        sh.limiter.charge_person(
            &format!("member\n{payer}"),
            weight.min(u64::from(u32::MAX)) as u32,
        );
    }
    if ok && policy::immutable(&prepared) {
        let tag = super::jwt::sha256(
            response
                .get("result")
                .map_or(String::new(), Value::to_string)
                .as_bytes(),
        );
        let etag = format!(
            "\"{}\"",
            tag.iter()
                .take(16)
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        let headers = reply.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, immutable"),
        );
        if let Ok(v) = HeaderValue::from_str(&etag) {
            headers.insert(header::ETAG, v.clone());
            let matches = parts
                .headers
                .get(header::IF_NONE_MATCH)
                .is_some_and(|inm| inm.as_bytes() == etag.as_bytes());
            if matches {
                *reply.body_mut() = body_of(Bytes::new());
                *reply.status_mut() = StatusCode::NOT_MODIFIED;
            }
        }
    }
    // Every answer about a project says where its trunk is, for whoever may read it.
    if let Some(name) = prepared.project.as_deref()
        && super::tip::may_watch(&who, name)
    {
        let trunk = prepared
            .request
            .pointer("/args/trunk")
            .and_then(Value::as_str);
        super::tip::stamp(&sh.server, name, trunk, &mut reply);
    }
    reply
}

/// The `id` is `<seq>.<epoch>`: the epoch says which diary the `seq` counts.
fn sse_frame(event: &Value, epoch: &str) -> Bytes {
    let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    Bytes::from(format!(
        "id: {seq}.{epoch}\nevent: {kind}\ndata: {event}\n\n"
    ))
}

fn sse_event(name: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

/// `GET /v1/events?project=…&trunk=…&types=a,b&after=<id>`: the diary as server-sent events. `id` is
/// `<seq>.<epoch>`, so a client that reconnects with `Last-Event-ID` continues without losing or repeating anything.
/// The stream ends with a `reauth` event when the token expires or is revoked.
async fn sse(
    sh: Arc<Shared>,
    conn: Arc<ConnState>,
    parts: hyper::http::request::Parts,
    path: String,
) -> Response<Body> {
    let who = match sh.authenticate(&conn, &parts.headers, "GET", &path) {
        Ok(who) => who,
        Err(response) => return response,
    };
    let params = query_params(parts.uri.query());
    let param = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };
    if param("all") == Some("1") {
        let last = parts
            .headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .or_else(|| param("after"))
            .map(str::to_string);
        let types = types_of(param("types"));
        let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
        if let Err(response) = open_rate(&sh, &who, address.map(ip_key).as_deref()) {
            return response;
        }
        return super::all_events::serve(sh, conn, who, address.map(ip_key), last, types).await;
    }
    let denied = |status: u16, code: &'static str, message: &str, project: Option<&str>| {
        sh.audit(Audit {
            who: Some(&who),
            op: "events",
            project,
            folder: None,
            result: code,
            status,
            reason: Some(message),
            stream: true,
            anonymous: false,
        });
        refuse(&Refusal::new(status, code, message), Value::Null)
    };
    let Some(name) = param("project") else {
        return denied(400, "InvalidArgument", "falta el parámetro project", None);
    };
    if !scope::permits(&who.scopes, Class::Read, "events", Where::Project(name)) {
        return refuse(
            &Refusal::new(
                403,
                "Forbidden",
                format!("el token no tiene el alcance {}", scope::needed(Class::Read, Where::Project(name))),
            )
            .with_details(json!({"reason": "scope", "needed": scope::needed(Class::Read, Where::Project(name))})),
            Value::Null,
        );
    }
    // Each trunk has its own diary, with its own `seq`.
    let found = match param("trunk") {
        Some(trunk) => sh.server.trunk_project(name, trunk),
        None => sh.server.project(name),
    };
    let project = match found {
        Ok(p) => p,
        Err(e) => {
            let refusal = super::tip::unavailable(name, param("trunk"), &e);
            return denied(refusal.status, refusal.code, &refusal.message, Some(name));
        }
    };
    // `<seq>.<epoch>`, as the frames give it: a number alone does not say of which diary.
    let given = parts
        .headers
        .get("last-event-id")
        .map(|v| v.to_str().unwrap_or("?").trim())
        .filter(|v| !v.is_empty())
        .or_else(|| param("after"));
    let cursor = match given.map(parse_id) {
        Some(None) => {
            let message = "el cursor no sirve: empieza sin Last-Event-ID y vuelve a leer el estado";
            sh.audit(Audit {
                who: Some(&who),
                op: "events",
                project: Some(name),
                folder: None,
                result: "InvalidArgument",
                status: 400,
                reason: Some(message),
                stream: true,
                anonymous: false,
            });
            return refuse(
                &Refusal::new(400, "InvalidArgument", message)
                    .with_details(json!({"reason": "cursor_unusable"})),
                Value::Null,
            );
        }
        Some(cursor) => cursor,
        None => None,
    };
    // An open stream is not a request in flight: it is counted apart.
    let exempt = sh
        .cfg
        .limits
        .exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let org = match org_place(&sh, &who, "events", true) {
        Ok(held) => held,
        Err(response) => return response,
    };
    let (mine, shared) = match exempt {
        Some(e) => {
            let Some(held) = sh.own_streams.take(own_key(&who), e.streams) else {
                let why = "esta identidad tiene demasiados flujos abiertos";
                let cap = ("identity_streams", why, RETRY_STREAM_S);
                return busy_reply(&sh, &who, "events", cap, Value::Null);
            };
            (Some(held), None)
        }
        None => {
            let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
            match sh.streams.enter(person_of(&who), address.map(ip_key)) {
                Ok(pass) => (None, Some(pass)),
                Err(refused) => {
                    let cap = cap_of(
                        refused,
                        ("streams", "demasiados flujos abiertos"),
                        ("identity_streams", "tienes demasiados flujos abiertos"),
                        RETRY_STREAM_S,
                    );
                    return busy_reply(&sh, &who, "events", cap, Value::Null);
                }
            }
        }
    };
    let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
    if let Err(response) = open_rate(&sh, &who, address.map(ip_key).as_deref()) {
        return response;
    }
    let types = types_of(param("types"));
    let tip = super::tip::value_of(&project);
    sh.audit(Audit {
        who: Some(&who),
        op: "events",
        project: Some(name),
        folder: None,
        result: "ok",
        status: 200,
        reason: None,
        stream: true,
        anonymous: false,
    });
    // One frame waiting at most, so that little is already on its way when the token is revoked.
    let (mut tx, channel) = Channel::<Bytes>::new(1);
    let keepalive = sh.cfg.sse_keepalive.as_millis() as u64;
    let guard = conn.guard();
    // The stream is gone when its body is dropped: the wait of the task ends then and frees its place.
    let leave = Leave::default();
    let gone = leave.on_drop();
    tokio::spawn(async move {
        let _guard = guard;
        let _mine = mine;
        let _shared = shared;
        let _org = org;
        macro_rules! send {
            ($bytes:expr) => {
                if tx.send(Frame::data($bytes)).await.is_err() {
                    return;
                }
            };
        }
        send!(Bytes::from_static(b"retry: 3000\n\n"));
        let p = Arc::clone(&project);
        let Ok((epoch, head)) = tokio::task::spawn_blocking(move || {
            let log = p.events();
            (log.epoch().to_string(), log.head_for_reader())
        })
        .await
        else {
            return;
        };
        let gone_data = |reason: &str| {
            json!({"type": "reset", "reason": reason,
                   "project": project.base_name(), "trunk": project.trunk()})
        };
        let mut after = match cursor {
            // Another diary than the one the `seq` was counted in.
            Some((_, was)) if was != epoch => {
                let mut data = gone_data("diary_replaced");
                data["head"] = json!(head);
                send!(Bytes::from(format!(
                    "id: {head}.{epoch}\nevent: reset\ndata: {data}\n\n"
                )));
                head
            }
            Some((seq, _)) => seq,
            None => head,
        };
        let mut sent_at = Instant::now();
        loop {
            if let Some(why) = super::all_events::closed(&sh, &who) {
                send!(super::all_events::reauth(why));
                return;
            }
            // Deleted, and perhaps made again under the same name: this diary is over.
            if project.is_retired() {
                send!(sse_event("reset", &gone_data("project_gone")));
                return;
            }
            // Short, so that a revoked token is seen without waiting for news.
            let wait = keepalive.min(RECHECK_MS);
            let p = Arc::clone(&project);
            let waiting = leave.clone();
            let page = tokio::task::spawn_blocking(move || {
                waiting.during(|| p.events_op(Some(after), Some(200), Some(wait)))
            })
            .await;
            if leave.left() {
                return;
            }
            match page {
                Ok(Ok(page)) => {
                    for event in page
                        .get("events")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let mut event = event.clone();
                        policy::redact_event(&who.scopes, &mut event);
                        let wanted = types.as_ref().is_none_or(|set| {
                            event
                                .get("type")
                                .and_then(Value::as_str)
                                .is_some_and(|t| set.contains(t))
                        });
                        if wanted {
                            if let Some(why) = super::all_events::closed(&sh, &who) {
                                send!(super::all_events::reauth(why));
                                return;
                            }
                            if project.is_retired() {
                                send!(sse_event("reset", &gone_data("project_gone")));
                                return;
                            }
                            send!(sse_frame(&event, &epoch));
                            sent_at = Instant::now();
                        }
                    }
                    after = page.get("cursor").and_then(Value::as_u64).unwrap_or(after);
                    if sent_at.elapsed() >= Duration::from_millis(keepalive) {
                        send!(Bytes::from_static(b": keepalive\n\n"));
                        sent_at = Instant::now();
                    }
                }
                Ok(Err(e)) => {
                    let data = json!({"code": e.code, "message": e.message, "details": e.details});
                    send!(sse_event("error", &data));
                    return;
                }
                Err(_) => return,
            }
        }
    });
    let mut response = Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(
            channel
                .map_frame(move |frame| {
                    let _ = &gone;
                    frame
                })
                .boxed_unsync(),
        )
        .expect("a valid response");
    if let Some(v) = tip {
        response.headers_mut().insert("jig-tip", v);
    }
    response
}

/// The `seq` of a per-project cursor and, when it says it, the epoch of the diary.
fn parse_id(text: &str) -> Option<(u64, String)> {
    let (seq, epoch) = text.split_once('.')?;
    if epoch.is_empty() || !epoch.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((seq.parse().ok()?, epoch.to_string()))
}

/// The `types=a,b` filter of an event stream.
fn types_of(param: Option<&str>) -> Option<HashSet<String>> {
    param.map(|t| {
        t.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    })
}

/// Serves one accepted connection (already past TLS if there is any) until it ends or idles out.
async fn serve_connection<IO>(sh: Arc<Shared>, io: IO, peer: Option<std::net::IpAddr>)
where
    IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let state = Arc::new(ConnState {
        peer,
        started: Instant::now(),
        active: AtomicUsize::new(0),
        last_ms: AtomicU64::new(0),
    });
    let service = {
        let sh = Arc::clone(&sh);
        let state = Arc::clone(&state);
        service_fn(move |req| {
            let (sh, state) = (Arc::clone(&sh), Arc::clone(&state));
            async move {
                let _active = state.guard();
                // In a task of its own: a client that goes away drops this future and not the
                // handler, so whatever place the handler holds stays held until the work it left on a
                // blocking thread ends. Every place (per person, address, exception) thus counts work.
                // The one exception is a wait for events, which ends as soon as this is dropped.
                let leave = Leave::default();
                let _gone = leave.on_drop();
                let mut req = req;
                req.extensions_mut().insert(leave);
                let served = tokio::spawn(handle(sh, Arc::clone(&state), req)).await;
                Ok::<_, Infallible>(served.unwrap_or_else(|_| {
                    let refusal =
                        Refusal::new(500, "Internal", "error interno al atender la petición");
                    refuse(&refusal, Value::Null)
                }))
            }
        })
    };
    let mut server = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    server
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ)
        .max_buf_size(sh.cfg.max_header_bytes as usize + 8192);
    server
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(sh.cfg.max_concurrent_streams)
        .max_header_list_size(sh.cfg.max_header_bytes)
        .keep_alive_interval(Some(Duration::from_secs(30)))
        .keep_alive_timeout(Duration::from_secs(20));
    let connection = server.serve_connection(io, service);
    tokio::pin!(connection);
    let idle = sh.cfg.idle_timeout;
    let tick = (idle / 2).max(Duration::from_millis(50));
    loop {
        tokio::select! {
            _ = &mut connection => return,
            () = tokio::time::sleep(tick) => {
                if state.active.load(Ordering::SeqCst) == 0 && state.idle_for() >= idle {
                    return;
                }
            }
        }
    }
}

/// Accepts connections on `listener` forever; a connection beyond the cap is closed at once.
pub(crate) async fn accept_loop(
    sh: Arc<Shared>,
    listener: TcpListener,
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
        // A trusted proxy carries everybody's connections.
        let from = peer.filter(|ip| !sh.cfg.trusted_proxies.iter().any(|c| c.contains(*ip)));
        let held = match from {
            None => None,
            Some(ip) => {
                let most = sh.cfg.limits.per_ip_connections;
                let Some(held) = sh.connections.take(ip_key(ip), most) else {
                    drop(tcp);
                    continue;
                };
                Some(held)
            }
        };
        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
            drop(tcp);
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let (sh, tls) = (Arc::clone(&sh), tls.clone());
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
                    serve_connection(sh, TokioIo::new(stream), peer).await;
                }
                None => serve_connection(sh, TokioIo::new(tcp), peer).await,
            }
        });
    }
}
