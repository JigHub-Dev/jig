//! The HTTPS/HTTP2 transport: the same JSON messages as the socket, one per `POST /v1/<op>`, and the
//! event diary as server-sent events on `GET /v1/events`. Authentication is per request (token and,
//! when the issuer asks, a DPoP proof), so a connection may serve many clients.

// lang:file

use jig_types::lang::{Lang, Text};
use jig_types::{msg, tr};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::channel::Channel;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::audit::Access;
use super::auth::{Authenticator, Credentials, Principal};
use super::config::{NetConfig, PublicLimits};
use super::jwt::Denied;
use super::limit::{Gate, Pass, PerIdentity, Refused, ip_key};
use super::policy::{self, Refusal};
use super::scope::{self, Class, Where};
use crate::events::Leave;
use crate::server::Server;
pub(super) use jig_net::auth::person_of;
use jig_net::serve::{ClientGone, Conn, Mount, Observed, Permit, Sending};

/// The largest request body, the same as a line of the socket.
pub(crate) const MAX_BODY: usize = 4 * 1024 * 1024;
/// The largest body of a request without a token: the reads it may ask are a few arguments.
const ANON_MAX_BODY: usize = 64 * 1024;
const HEADER_READ: Duration = Duration::from_secs(10);

pub(super) use jig_net::serve::{
    Body, asked_lang, body_of, json_reply, said_in, too_busy, unauthenticated,
};
#[cfg(test)]
pub(super) use jig_net::serve::{client_ip, origin};

/// State every connection shares.
pub(crate) struct Shared {
    pub server: Arc<Server>,
    pub cfg: NetConfig,
    /// Shared with the runner routes: one memory of proofs.
    pub auth: Arc<Authenticator>,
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

pub(super) fn refuse(refusal: &Refusal, id: Value) -> Response<Body> {
    json_reply(refusal.status, &refusal.to_response(id))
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
            && a.reason != Some(super::anonymous::OUTSIDER)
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
        unauthenticated(&self.auth.algs_hint())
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
        conn: &Conn,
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
        // What is sent back follows the header; what is written down stays in Spanish.
        let asked = asked_lang(headers);
        if extra {
            let why = msg!(
                es: "más de una cabecera Authorization",
                en: "more than one Authorization header"
            )
            .get();
            return Err(said_in(asked, || self.denied(method, path, why, from)));
        }
        let creds = Credentials {
            authorization: first.and_then(|v| v.to_str().ok()),
            dpop: &dpop,
            method,
            htu: &htu,
        };
        let (mut who, unspent) = self
            .auth
            .verify(&creds, self.now_ms())
            .map_err(|reason| said_in(asked, || self.denied(method, path, &reason.0, from)))?;
        self.server.canonical_scopes(&mut who.scopes, None);
        let Some(unspent) = unspent else {
            self.seen(&who);
            return Ok(who);
        };
        let listed = self
            .cfg
            .limits
            .lists_client(&who.issuer, who.client_id.as_deref());
        let most = self.cfg.dpop_most(&who);
        match self
            .auth
            .spend_up_to(&unspent, from, listed, most, || self.now_ms())
        {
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
                let why = msg!(
                    es: "demasiadas pruebas DPoP recientes; espera y reintenta",
                    en: "too many recent DPoP proofs; wait and retry"
                );
                let why = said_in(asked, || why.get());
                Err(too_busy("dpop_proofs", why, busy.after_s, Value::Null))
            }
            Err(reason) => Err(said_in(asked, || {
                self.denied(method, path, &reason.0, from)
            })),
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

async fn handle(sh: Arc<Shared>, conn: Conn, req: Request<Incoming>) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    // Nothing here has read a body: its refusals are said as the header asks.
    let asked = asked_lang(&parts.headers);
    match (&parts.method, path.as_str()) {
        // Public on purpose (P16 §6.1): where to log in, before there is any token.
        (&Method::GET, "/v1/auth-info") => match &sh.cfg.login_issuer {
            Some(issuer) => json_reply(200, &json!({"issuer": issuer})),
            None => said_in(asked, || {
                let why = msg!(
                    es: "este servidor no dice dónde entrar",
                    en: "this server does not say where to sign in"
                );
                let refusal = Refusal::new(404, "NotFound", why.get())
                    .with_details(json!({"reason": "no_login_issuer"}));
                refuse(&refusal, Value::Null)
            }),
        },
        (&Method::GET, "/v1/events") => sse(sh, conn, parts, path).await,
        (&Method::GET, "/v1/tip") => match sh.authenticate(&conn, &parts.headers, "GET", &path) {
            Ok(who) => {
                let mut params = query_params(parts.uri.query());
                sh.server
                    .canonical_params_for(&mut params, |p| scope::knows(&who.scopes, p));
                let inm = parts.headers.get(header::IF_NONE_MATCH).cloned();
                let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
                super::tip::serve(sh, who, params, inm, address.map(ip_key), asked).await
            }
            Err(response) => response,
        },
        (&Method::POST, p) if op_of(p).is_some() => {
            let op = op_of(p).unwrap_or_default().to_string();
            api(sh, conn, parts, body, path, op).await
        }
        (_, p) if p.starts_with("/v1/") => {
            let why = msg!(es: "método no permitido", en: "method not allowed");
            let refusal = Refusal::new(405, "InvalidArgument", said_in(asked, || why.get()))
                .with_details(json!({"reason": "method_not_allowed"}));
            let mut response = refuse(&refusal, Value::Null);
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST, GET"));
            *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
            response
        }
        _ => {
            let why = msg!(es: "ruta desconocida", en: "unknown route");
            let refusal = Refusal::new(404, "NotFound", said_in(asked, || why.get()))
                .with_details(json!({"reason": "unknown_route"}));
            refuse(&refusal, Value::Null)
        }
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
    // The body is not read yet, or could not be: these are said as the header asks.
    let asked = asked_lang(&parts.headers);
    let early = |status: u16, reason: &str, why: Text| {
        let refusal = Refusal::new(status, "InvalidArgument", said_in(asked, || why.get()))
            .with_details(json!({"reason": reason}));
        refuse(&refusal, Value::Null)
    };
    let too_big = || {
        let record = Audit {
            who,
            op: route_op,
            project: None,
            folder: None,
            result: "InvalidArgument",
            status: 413,
            reason: Some(msg!(es: "cuerpo demasiado grande", en: "body too large").es),
            stream: false,
            anonymous: who.is_none(),
        };
        sh.audit_from(record, from);
        early(
            413,
            "body_too_large",
            msg!(
                es: "la petición supera el tamaño máximo",
                en: "the request is over the size limit"
            ),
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
            let why = msg!(es: "demasiadas peticiones a la vez", en: "too many requests at once");
            return Err(too_busy(
                "requests",
                said_in(asked, || why.get()),
                RETRY_REQUEST_S,
                Value::Null,
            ));
        }
    };
    let collected = tokio::time::timeout(time_limit, Limited::new(body, max_body).collect()).await;
    let bytes = match collected {
        Err(_) => {
            return Err(early(
                408,
                "body_timeout",
                msg!(es: "el cuerpo tardó demasiado", en: "the body took too long"),
            ));
        }
        Ok(Err(e)) if e.downcast_ref::<LengthLimitError>().is_some() => return Err(too_big()),
        Ok(Err(_)) => {
            return Err(early(
                400,
                "body_unreadable",
                msg!(es: "no se pudo leer el cuerpo", en: "could not read the body"),
            ));
        }
        Ok(Ok(collected)) => collected.to_bytes(),
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok((v, permit)),
        Err(e) => {
            let why = said_in(
                asked,
                || tr!(es: "JSON inválido: {e}", en: "invalid JSON: {e}"),
            );
            let refusal = Refusal::invalid(why).with_details(json!({"reason": "invalid_json"}));
            Err(refuse(&refusal, Value::Null))
        }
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
        let why = msg!(
            es: "demasiados flujos abiertos en poco tiempo",
            en: "too many streams opened in a short time"
        );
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

/// What closes an open stream when the server stops. It has no `id`: the cursor stays.
pub(crate) const SHUTTING_DOWN_FRAME: &[u8] =
    b"retry: 3000\nevent: shutting_down\ndata: {\"reason\":\"shutting_down\",\"retry_after_s\":2}\n\n";

/// When to come back after a cap: a request ends soon, a stream takes longer.
pub(super) const RETRY_REQUEST_S: u64 = 1;
const RETRY_STREAM_S: u64 = 10;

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
            msg!(
                es: "tu organización tiene demasiados flujos abiertos",
                en: "your organization has too many open streams"
            ),
            RETRY_STREAM_S,
        )
    } else {
        (
            &sh.org_requests,
            exempt.map_or(Some(limits.per_org_requests), |e| e.per_org_requests),
            "org_requests",
            msg!(
                es: "tu organización tiene demasiadas peticiones a la vez",
                en: "your organization has too many requests at once"
            ),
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
    full: (&'static str, Text),
    person: (&'static str, Text),
    after_s: u64,
) -> (&'static str, Text, u64) {
    let (reason, why) = match refused {
        Refused::Full => full,
        Refused::Person => person,
        Refused::Address => (
            "ip",
            msg!(
                es: "demasiado a la vez desde esta dirección",
                en: "too much at once from this address"
            ),
        ),
    };
    (reason, why, after_s)
}

fn busy_reply(
    sh: &Shared,
    who: &Principal,
    op: &str,
    (reason, why, after_s): (&str, Text, u64),
    id: Value,
) -> Response<Body> {
    sh.audit(Audit {
        who: Some(who),
        op,
        project: None,
        folder: None,
        result: "TooBusy",
        status: 429,
        reason: Some(why.es),
        stream: op == "events",
        anonymous: false,
    });
    too_busy(reason, why.get(), after_s, id)
}

/// One of the places of the heavy reads, for the person of the token. `Err` is the answer to send.
pub(super) fn read_place(
    sh: &Shared,
    who: &Principal,
    op: &str,
    id: &Value,
) -> Result<Pass, Response<Body>> {
    sh.reads.enter(person_of(who), None).map_err(|refused| {
        let cap = cap_of(
            refused,
            ("reads", msg!(es: "demasiadas lecturas a la vez", en: "too many reads at once")),
            ("identity_requests", msg!(es: "tienes demasiadas lecturas a la vez", en: "you have too many reads at once")),
            RETRY_REQUEST_S,
        );
        busy_reply(sh, who, op, cap, id.clone())
    })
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
            (
                "streams",
                msg!(es: "demasiados flujos abiertos", en: "too many open streams"),
            ),
            (
                "identity_streams",
                msg!(es: "tienes demasiados flujos abiertos", en: "you have too many open streams"),
            ),
            msg!(
                es: "esta identidad tiene demasiados flujos abiertos",
                en: "this identity has too many open streams"
            ),
        )
    } else {
        (
            (
                "requests",
                msg!(es: "demasiadas peticiones a la vez", en: "too many requests at once"),
            ),
            (
                "identity_requests",
                msg!(
                    es: "tienes demasiadas peticiones a la vez",
                    en: "you have too many requests at once"
                ),
            ),
            msg!(
                es: "esta identidad tiene demasiadas peticiones a la vez",
                en: "this identity has too many requests at once"
            ),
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
    conn: Conn,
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
    // Until the body is read, a refusal is said as the header asks.
    let early = jig_types::lang::enter(Some(asked_lang(&parts.headers)));
    let limits = &sh.cfg.limits;
    let exempt = limits.exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let own = exempt.is_some();
    // Held until the answer is ready: a place of its own, or one of the shared ones.
    let (_own, _shared) = match exempt {
        Some(e) => {
            let Some(held) = sh.own_requests.take(own_key(&who), e.requests) else {
                let why = msg!(
                    es: "esta identidad tiene demasiadas peticiones a la vez",
                    en: "this identity has too many requests at once"
                );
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
                        (
                            "requests",
                            msg!(es: "demasiadas peticiones a la vez", en: "too many requests at once"),
                        ),
                        (
                            "identity_requests",
                            msg!(
                                es: "tienes demasiadas peticiones a la vez",
                                en: "you have too many requests at once"
                            ),
                        ),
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
    drop(early);
    let (mut body, _) =
        match read_request(&sh, &parts, body, Some(&who), &route_op, None, None).await {
            Ok(read) => read,
            Err(response) => return response,
        };
    let mut who = who;
    if let Some(args) = body.get_mut("args") {
        sh.server.canonical_project_for(args, |p| {
            scope::knows(&who.scopes, p)
                || sh.cfg.public_reads && sh.server.project(p).is_ok_and(|p| p.is_public())
        });
        let asked = args.get("project").and_then(Value::as_str);
        sh.server.canonical_scopes(&mut who.scopes, asked);
    }
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    // Kept only for the reads a public project offers to anyone.
    let public_body = scope::anonymous_cost(&route_op, &Value::Null)
        .is_some()
        .then(|| body.clone());
    // Also what is refused before the server sees it is said in the language asked for.
    let lang = jig_types::lang::of_request(&body);
    let checked = {
        let _lang = jig_types::lang::enter(lang);
        policy::prepare(sh.cfg.approvers, &who, &route_op, body)
    };
    let mut prepared = match checked {
        Ok(p) => p,
        Err(refusal) => {
            if refusal.details["reason"] == "scope"
                && let Some(body) = public_body
                && let Some(response) = super::anonymous::serve_outsider(
                    &sh,
                    &parts,
                    &who,
                    own,
                    conn.origin(&parts.headers, &sh.cfg.trusted_proxies)
                        .filter(|_| !own),
                    &route_op,
                    body,
                )
                .await
            {
                return response;
            }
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
        let why = msg!(
            es: "este servidor no guarda copias de trabajo: usa jig clone y trabaja en tu máquina",
            en: "this server keeps no working copies: use jig clone and work on your machine"
        );
        let said = {
            let _lang = jig_types::lang::enter(lang);
            why.get()
        };
        let refusal = Refusal::new(422, "Unsupported", said)
            .with_details(json!({"reason": "no_server_folders"}));
        sh.audit(Audit {
            who: Some(&who),
            op: &prepared.op,
            project: prepared.project.as_deref(),
            folder: prepared.folder.as_deref(),
            result: refusal.code,
            status: refusal.status,
            reason: Some(why.es),
            stream: false,
            anonymous: false,
        });
        return refuse(&refusal, id);
    }
    let class = scope::class_of_request(&prepared.op, &prepared.request["args"]);
    let _reading = if class == Some(Class::Read) && !own {
        let taken = {
            let _lang = jig_types::lang::enter(lang);
            read_place(&sh, &who, &prepared.op, &id)
        };
        match taken {
            Ok(pass) => Some(pass),
            Err(response) => return response,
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
            let why = msg!(
                es: "has gastado tu presupuesto de lecturas costosas; espera y reintenta",
                en: "you have spent your budget of expensive reads; wait and retry"
            );
            sh.audit(Audit {
                who: Some(&who),
                op: &prepared.op,
                project: prepared.project.as_deref(),
                folder: prepared.folder.as_deref(),
                result: "Busy",
                status: 429,
                reason: Some(why.es),
                stream: false,
                anonymous: false,
            });
            let said = {
                let _lang = jig_types::lang::enter(lang);
                why.get()
            };
            let refusal = Refusal::new(429, "Busy", said)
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
    // The body may have taken longer than the token. Parts of an upload stay as they arrived: only
    // what applies a write needs a token that is still good.
    let uploads = matches!(
        prepared.op.as_str(),
        "blob_put" | "git_bundle_put" | "history_put" | "history_pack"
    );
    if class != Some(Class::Read)
        && !uploads
        && let Some(reason) = super::all_events::lapsed(&sh, &who)
    {
        let _lang = jig_types::lang::enter(lang);
        let error = crate::writer::lapsed(reason);
        sh.audit(Audit {
            who: Some(&who),
            op: &prepared.op,
            project: prepared.project.as_deref(),
            folder: prepared.folder.as_deref(),
            result: "Unauthenticated",
            status: 401,
            reason: Some(&error.message),
            stream: false,
            anonymous: false,
        });
        let refusal =
            Refusal::new(401, "Unauthenticated", &error.message).with_details(error.details);
        return refuse(&refusal, id);
    }
    // A wait for events ends at the latest when the token does.
    let mut wait_cut = false;
    if prepared.op == "events" {
        let until_ms = sh.auth.good_until(&who).saturating_mul(1000);
        let left_ms = until_ms.saturating_sub(sh.now_ms());
        let asked = prepared.request["args"]["wait_ms"].as_u64();
        if asked.is_some_and(|ms| ms > left_ms) {
            prepared.request["args"]["wait_ms"] = json!(left_ms);
            wait_cut = true;
        }
    }
    let waited = prepared.op == "events" && prepared.request["args"]["wait_ms"].is_u64();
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
    // The reads of a copy are capped per person too.
    if prepared.op.starts_with("trunk_") {
        request["caller"]["reads"] = serde_json::json!(person_of(&who));
    }
    // A pending upload of a new project is counted like a copy: per person.
    if matches!(
        prepared.op.as_str(),
        "git_bundle_put"
            | "git_bundle_apply"
            | "history_missing"
            | "history_put"
            | "history_pack"
            | "history_apply"
            | "push_apply"
    ) {
        request["caller"]["upload"] = serde_json::json!(person_of(&who));
    }
    let gone = parts
        .extensions
        .get::<ClientGone>()
        .cloned()
        .unwrap_or_default();
    let leave = Leave::from_flag(gone.0);
    let sending = parts
        .extensions
        .get::<Sending>()
        .cloned()
        .unwrap_or_default();
    let (shared, token) = (Arc::clone(&sh), who.clone());
    let (mut response, piece) = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        crate::net::hold::wait(&server);
        let check = move || super::all_events::lapsed(&shared, &token);
        crate::answer::collect(|| {
            crate::writer::with_token(check, || leave.during(|| server.handle_value(request)))
        })
    })
    .await
    .unwrap_or_else(|_| {
        let _lang = jig_types::lang::enter(lang);
        let refused = Refusal::new(
            500,
            "Internal",
            msg!(
                es: "error interno al atender la petición",
                en: "internal error while serving the request"
            )
            .get(),
        );
        (refused.to_response(id), None)
    });
    // With public reads off, a public project is not named to who has no permission on it.
    if !sh.cfg.public_reads
        && prepared.op == "projects"
        && let Some(list) = response
            .pointer_mut("/result/public")
            .and_then(Value::as_array_mut)
    {
        list.retain(|p| p.as_str().is_some_and(|p| scope::can_read(&who.scopes, p)));
    }
    policy::finish(&prepared, &who, &mut response);
    let is_public =
        |name: &str| sh.cfg.public_reads && sh.server.project(name).is_ok_and(|p| p.is_public());
    policy::hide_private_origin(&prepared.op, &who, &is_public, &mut response);
    // What a wait found after the token stopped being good is not delivered: the same cursor asks
    // for it again with a new one.
    let lapsed = waited
        .then(|| super::all_events::lapsed(&sh, &who))
        .flatten();
    if let Some(result) = response.get_mut("result").and_then(Value::as_object_mut) {
        if let Some(reason) = lapsed {
            result.insert("events".into(), json!([]));
            result.insert("cursor".into(), prepared.request["args"]["after"].clone());
            result.insert("more".into(), json!(true));
            result.insert("reauth".into(), json!(reason));
        } else if wait_cut
            && result
                .get("events")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        {
            result.insert("reauth".into(), json!("token_expired"));
        }
    }
    if let Some(error) = response.get_mut("error") {
        sh.server.scrub(error);
    }
    if let Some(result) = response.get_mut("result") {
        sh.server.scrub_result(&prepared.op, result);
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
    let empty = Value::Null;
    let mut reply = json_reply(status, if piece.is_some() { &empty } else { &response });
    if let Some(piece) = piece {
        // The place is held until the bytes have left, and the connection is closed if they stall.
        let body = response.to_string().into_bytes();
        let (window, min) = sh.server.send_pace();
        *reply.body_mut() = sending.body(body, window, min, piece);
    }
    if status == 503
        && let Some(wait_s) = response["error"]["details"]["retry_after_s"].as_u64()
    {
        reply
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(wait_s));
    }
    if let Some((payer, _)) = &payer {
        // By what was worked on, not only by what comes back: the whole file a `cat` read, and
        // every file a diff described.
        let worked = |key: &str| response["result"][key].as_u64().unwrap_or(0);
        let read = match prepared.op.as_str() {
            "cat" if scope::read_cost("cat", &request_args) > 0 => worked("size") >> 16,
            "diff" => worked("matching") / 20,
            "show" => response["result"]["diff"]["matching"].as_u64().unwrap_or(0) / 20,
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
    conn: Conn,
    parts: hyper::http::request::Parts,
    path: String,
) -> Response<Body> {
    let who = match sh.authenticate(&conn, &parts.headers, "GET", &path) {
        Ok(who) => who,
        Err(response) => return response,
    };
    let asked = asked_lang(&parts.headers);
    let mut params = query_params(parts.uri.query());
    sh.server
        .canonical_params_for(&mut params, |p| scope::knows(&who.scopes, p));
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
        let opened = said_in(asked, || {
            open_rate(&sh, &who, address.map(ip_key).as_deref())
        });
        if let Err(response) = opened {
            return response;
        }
        let address = address.map(ip_key);
        return super::all_events::serve(sh, conn, who, address, last, types, asked).await;
    }
    let denied = |status: u16,
                  code: &'static str,
                  details: Value,
                  message: &dyn Fn() -> String,
                  project: Option<&str>| {
        let kept = said_in(Lang::Es, message);
        sh.audit(Audit {
            who: Some(&who),
            op: "events",
            project,
            folder: None,
            result: code,
            status,
            reason: Some(&kept),
            stream: true,
            anonymous: false,
        });
        let refusal = Refusal::new(status, code, said_in(asked, message)).with_details(details);
        refuse(&refusal, Value::Null)
    };
    let Some(name) = param("project") else {
        return denied(
            400,
            "InvalidArgument",
            json!({"reason": "missing_argument", "argument": "project"}),
            &|| {
                msg!(es: "falta el parámetro project", en: "the project parameter is missing")
                    .get()
                    .to_string()
            },
            None,
        );
    };
    if !scope::permits(&who.scopes, Class::Read, "events", Where::Project(name)) {
        let why = said_in(asked, || {
            tr!(
                es: "el token no tiene el alcance {}",
                en: "the token does not have the {} scope", scope::needed(Class::Read, Where::Project(name)))
        });
        return refuse(
            &Refusal::new(403, "Forbidden", why)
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
            let refusal = || super::tip::unavailable(name, param("trunk"), &e);
            let found = refusal();
            let message = || refusal().message;
            return denied(
                found.status,
                found.code,
                found.details,
                &message,
                Some(name),
            );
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
            let message = || {
                msg!(
                    es: "el cursor no sirve: empieza sin Last-Event-ID y vuelve a leer el estado",
                    en: "the cursor is not valid: start without Last-Event-ID and read the state again"
                )
                .get()
                .to_string()
            };
            let details = json!({"reason": "cursor_unusable"});
            return denied(400, "InvalidArgument", details, &message, Some(name));
        }
        Some(cursor) => cursor,
        None => None,
    };
    // An open stream is not a request in flight: it is counted apart.
    let exempt = sh
        .cfg
        .limits
        .exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let org = match said_in(asked, || org_place(&sh, &who, "events", true)) {
        Ok(held) => held,
        Err(response) => return response,
    };
    let (mine, shared) = match exempt {
        Some(e) => {
            let Some(held) = sh.own_streams.take(own_key(&who), e.streams) else {
                let why = msg!(
                    es: "esta identidad tiene demasiados flujos abiertos",
                    en: "this identity has too many open streams"
                );
                let cap = ("identity_streams", why, RETRY_STREAM_S);
                return said_in(asked, || busy_reply(&sh, &who, "events", cap, Value::Null));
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
                        (
                            "streams",
                            msg!(es: "demasiados flujos abiertos", en: "too many open streams"),
                        ),
                        (
                            "identity_streams",
                            msg!(es: "tienes demasiados flujos abiertos", en: "you have too many open streams"),
                        ),
                        RETRY_STREAM_S,
                    );
                    return said_in(asked, || busy_reply(&sh, &who, "events", cap, Value::Null));
                }
            }
        }
    };
    let address = conn.origin(&parts.headers, &sh.cfg.trusted_proxies);
    let opened = said_in(asked, || {
        open_rate(&sh, &who, address.map(ip_key).as_deref())
    });
    if let Err(response) = opened {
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
    // The stream is gone when its body is dropped: the wait of the task ends then and frees its place.
    let leave = Leave::default();
    let gone = leave.on_drop();
    tokio::spawn(async move {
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
            // The stream ends with the server; the client connects again from its cursor.
            if sh.server.draining() {
                send!(Bytes::from_static(SHUTTING_DOWN_FRAME));
                return;
            }
            // Deleted, and perhaps made again under the same name: this diary is over.
            if project.is_retired() {
                send!(sse_event("reset", &gone_data("project_gone")));
                return;
            }
            // Short, so that a revoked token is seen without waiting for news.
            let left_ms = who.exp.saturating_mul(1000).saturating_sub(sh.now_ms());
            let wait = keepalive.min(RECHECK_MS).min(left_ms);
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
                        sh.server.scrub_kept(&mut event);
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
                    let mut data = crate::server::error_value(&e);
                    sh.server.scrub(&mut data);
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

/// What this program serves on the listeners of `jig_net`: everything but the runner routes and `health`.
pub(super) struct Routes(pub Arc<Shared>);

impl Mount for Routes {
    fn admit(&self, peer: std::net::IpAddr) -> Option<Permit> {
        let sh = &self.0;
        // A trusted proxy carries everybody's connections.
        if sh.cfg.trusted_proxies.iter().any(|c| c.contains(peer)) {
            return Some(Permit::none());
        }
        let most = sh.cfg.limits.per_ip_connections;
        sh.connections.take(ip_key(peer), most).map(Permit::holding)
    }

    fn paths(&self) -> &[&str] {
        &["*"]
    }

    fn route<'a>(
        &'a self,
        conn: &'a Conn,
        req: Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Response<Body>> + Send + 'a>> {
        Box::pin(handle(Arc::clone(&self.0), *conn, req))
    }

    fn observed(&self, what: Observed<'_>) {
        if let Some(who) = what.who {
            self.0.seen(who);
        }
        let record = Audit {
            who: what.who,
            op: what.op,
            project: None,
            folder: None,
            result: what.result,
            status: what.status,
            reason: what.reason,
            stream: false,
            anonymous: false,
        };
        self.0.audit_from(record, what.address);
    }

    fn listed(&self, who: &Principal) -> bool {
        self.0
            .cfg
            .limits
            .lists_client(&who.issuer, who.client_id.as_deref())
    }
}
