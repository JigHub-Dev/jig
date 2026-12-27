//! Reading without a token (P11, option A of the petition): what a stranger may ask of a project that
//! an administrator declared public.
//!
//! Read-only by construction: the operations are a closed list (`scope::anonymous_cost`), never a
//! class, so a new write operation cannot become anonymous by being added to `read`. A project that
//! is not public, or does not exist, answers exactly as a missing credential does. Answers drop what
//! belongs to the swarm (working folders, review notes, approvals, the agent tree, server paths).
//! Every request spends units from a per-address bucket; an expensive read spends many.
//!
//! A valid token without the scope of a public project reads it the same way (`serve_outsider`),
//! charged to the person instead of the address.

// lang:file

use jig_types::msg;
use std::net::IpAddr;
use std::sync::Arc;

use bytes::Bytes;
use hyper::body::{Body as _, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};
use jig_net::serve::Conn;
use serde_json::{Value, json};

use super::auth::Principal;
use super::config::PublicLimits;
use super::http::{
    Audit, Body, RETRY_REQUEST_S, Shared, asked_lang, body_of, json_reply, person_of, read_request,
    refuse, said_in, too_busy, unauthenticated,
};
use super::limit::{Refused, ip_key};
use super::policy::{self, Refusal};

/// `POST /v1/<op>` with no credentials.
pub(super) async fn serve(
    sh: Arc<Shared>,
    conn: Conn,
    parts: hyper::http::request::Parts,
    body: Incoming,
    route_op: String,
) -> Response<Body> {
    // What is refused before the body is read is said as the header asks.
    let asked = asked_lang(&parts.headers);
    let ip = conn.client_ip(&parts.headers, &sh.cfg.trusted_proxies);
    let from = ip_key(ip);
    let deny = |reason: &str, project: Option<&str>| {
        let record = Audit {
            who: None,
            anonymous: true,
            op: &route_op,
            project,
            folder: None,
            result: "Unauthenticated",
            status: 401,
            reason: Some(reason),
            stream: false,
        };
        sh.audit_from(record, Some(&from));
        unauthenticated(&sh.auth.algs_hint())
    };
    // An operation that is not on the list never reads the body.
    if super::scope::anonymous_cost(&route_op, &json!({})).is_none() {
        let why = msg!(es: "operación que no es anónima", en: "operation that is not anonymous");
        return said_in(asked, || deny(why.es, None));
    }
    // Turned off for the whole server: the answer of a private project, whatever is asked.
    if !sh.cfg.public_reads {
        let why = msg!(
            es: "las lecturas de proyectos públicos están apagadas en este servidor",
            en: "reads of public projects are turned off on this server"
        );
        return said_in(asked, || deny(why.es, None));
    }
    // Accounts are free and so is sending no token: one address holds only so many at once. A request
    // with a valid token never gets here, so a proxied web with its identity is not counted.
    let Some(_mine) = sh.ips.take(ip_key(ip), sh.cfg.limits.per_ip_public) else {
        let why = msg!(
            es: "demasiadas peticiones sin cuenta a la vez desde esta dirección",
            en: "too many requests without an account at once from this address"
        );
        let record = Audit {
            who: None,
            anonymous: true,
            op: &route_op,
            project: None,
            folder: None,
            result: "TooBusy",
            status: 429,
            reason: Some(why.es),
            stream: false,
        };
        sh.audit_from(record, Some(&from));
        let why = said_in(asked, || why.get());
        return too_busy("ip", why, RETRY_REQUEST_S, Value::Null);
    };
    let places = Some(&sh.anon_in_flight);
    let read = read_request(&sh, &parts, body, None, &route_op, places, Some(&from)).await;
    let (body, _permit) = match read {
        Ok(read) => read,
        Err(response) => return response,
    };
    let mut body = body;
    if let Some(args) = body.get_mut("args") {
        sh.server
            .canonical_project_for(args, |p| sh.server.project(p).is_ok_and(|p| p.is_public()));
    }
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let is_public = |name: &str| sh.server.project(name).is_ok_and(|p| p.is_public());
    // What is refused here is said in the language asked for; dropped before the await.
    // "Not authenticated" reads the same whether it was decided before or after the body: what the body
    // asks for, else what the header asks for (English when neither says).
    let unknown_lang = jig_types::lang::of_request(&body).unwrap_or(asked);
    let said_in = jig_types::lang::enter(jig_types::lang::of_request(&body));
    let (prepared, cost) = match policy::prepare_anonymous(&route_op, body, &is_public) {
        Ok(ready) => ready,
        Err(refusal) if refusal.status == 401 => {
            let _unknown = jig_types::lang::enter(Some(unknown_lang));
            return deny(
                msg!(
                    es: "proyecto no público, inexistente o argumento privado",
                    en: "project not public, missing, or private argument"
                )
                .es,
                None,
            );
        }
        Err(refusal) => return refuse(&refusal, id),
    };
    // The bulk reads of a copy also spend the budget of heavy reads (`read_units_per_min`), counted by
    // address: there is nobody to count them for.
    let bulk = prepared
        .op
        .starts_with("trunk_")
        .then(|| (format!("anonymous\n{}", ip_key(ip)), copy_budget(&sh)));
    let spent = sh
        .limiter
        .take(&sh.cfg.public, ip, cost, sh.now_ms())
        .map_err(|wait_s| (wait_s, "rate_limit"))
        .and_then(|()| match &bulk {
            Some((key, budget)) => sh
                .limiter
                .take_person(budget, key, cost, sh.now_ms())
                .map_err(|wait_s| (wait_s, "read_budget")),
            None => Ok(()),
        });
    if let Err((wait_s, why)) = spent {
        let record = Audit {
            who: None,
            anonymous: true,
            op: &prepared.op,
            project: prepared.project.as_deref(),
            folder: None,
            result: "Busy",
            status: 429,
            reason: Some(
                msg!(
                    es: "límite de uso de lecturas sin cuenta",
                    en: "usage limit of reads without an account"
                )
                .es,
            ),
            stream: false,
        };
        sh.audit_from(record, Some(&from));
        let refusal = Refusal::new(
            429,
            "Busy",
            msg!(
                es: "demasiadas lecturas sin cuenta; espera y reintenta",
                en: "too many reads without an account; wait and retry"
            )
            .get(),
        )
        .with_details(json!({"reason": why, "retry_after_s": wait_s}));
        let mut response = refuse(&refusal, id);
        if let Ok(v) = HeaderValue::from_str(&wait_s.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return response;
    }
    drop(said_in);
    let reply = answer(&sh, &parts, prepared, None, id).await;
    // And by what came back, 1 per 64 KiB, as a member's reads do.
    if let Some((key, _)) = &bulk {
        sh.limiter.charge_person(key, weight_of(&reply));
    }
    reply
}

/// The budget of heavy reads, for who is not a member.
fn copy_budget(sh: &Shared) -> PublicLimits {
    let units = sh.cfg.limits.read_units_per_min;
    PublicLimits {
        rate_per_min: units,
        burst: units,
        subnet_factor: 1,
        max_response_bytes: 0,
    }
}

/// What an answer weighs in units: 1 per 64 KiB.
fn weight_of(reply: &Response<Body>) -> u32 {
    let weight = reply.body().size_hint().exact().unwrap_or(0) >> 16;
    weight.min(u64::from(u32::MAX)) as u32
}

/// The reason written in the record for a read made with a token that has no scope on the project.
/// Such a read leaves nothing in the project's diary: an outsider writes nothing there.
pub(super) const OUTSIDER: &str = msg!(
    es: "lectura de un proyecto público sin alcance",
    en: "read of a public project without a scope"
)
.es;

/// A request with a valid token that its scopes refused: if the project is public, the token reads it
/// as a stranger would, with the same list, answers and caps, charged to the person behind it. It
/// takes a place of the heavy reads like any read of a token, unless the identity has its own (`own`).
/// `address` (`None` for an identity with its own places, or a service next to `jigd`) has its own
/// caps too, so that many accounts behind one address do not add up.
/// `None`: it is not such a read, and the refusal stands (the same for a private project and for one
/// that does not exist).
pub(super) async fn serve_outsider(
    sh: &Shared,
    parts: &hyper::http::request::Parts,
    who: &Principal,
    own: bool,
    address: Option<IpAddr>,
    route_op: &str,
    body: Value,
) -> Option<Response<Body>> {
    if !sh.cfg.public_reads {
        return None;
    }
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let lang = jig_types::lang::of_request(&body);
    let is_public = |name: &str| sh.server.project(name).is_ok_and(|p| p.is_public());
    let (prepared, cost) = policy::prepare_anonymous(route_op, body, &is_public).ok()?;
    // Dropped before the await below: the language is the thread's.
    let said_in = jig_types::lang::enter(lang);
    let _address = match address {
        Some(ip) => {
            let most = sh.cfg.limits.per_ip_outsider_reads;
            let Some(held) = sh.ips.take(ip_key(ip), most) else {
                let why = msg!(
                    es: "demasiadas lecturas de proyectos públicos a la vez desde esta dirección",
                    en: "too many reads of public projects at once from this address"
                )
                .get();
                sh.audit(Audit {
                    who: Some(who),
                    anonymous: false,
                    op: &prepared.op,
                    project: prepared.project.as_deref(),
                    folder: None,
                    result: "TooBusy",
                    status: 429,
                    reason: Some(OUTSIDER),
                    stream: false,
                });
                return Some(too_busy("ip", why, RETRY_REQUEST_S, id));
            };
            Some(held)
        }
        None => None,
    };
    // The copy's reads are counted for the account and, with the anonymous ones, for the address.
    let bulk: Vec<String> = if prepared.op.starts_with("trunk_") {
        [
            Some(format!("outsider\n{}", person_of(who))),
            address.map(|ip| format!("anonymous\n{}", ip_key(ip))),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else {
        Vec::new()
    };
    let spent = sh
        .limiter
        .take_outsider(
            &sh.cfg.public,
            &person_of(who),
            address.map(|ip| (ip, sh.cfg.limits.per_ip_outsider_units)),
            cost,
            sh.now_ms(),
        )
        .and_then(|()| {
            bulk.iter().try_for_each(|key| {
                sh.limiter
                    .take_person(&copy_budget(sh), key, cost, sh.now_ms())
            })
        });
    if let Err(wait_s) = spent {
        sh.audit(Audit {
            who: Some(who),
            anonymous: false,
            op: &prepared.op,
            project: prepared.project.as_deref(),
            folder: None,
            result: "Busy",
            status: 429,
            reason: Some(OUTSIDER),
            stream: false,
        });
        let refusal = Refusal::new(
            429,
            "Busy",
            msg!(
                es: "demasiadas lecturas de proyectos públicos sin alcance; espera y reintenta",
                en: "too many reads of public projects without a scope; wait and retry"
            )
            .get(),
        )
        .with_details(json!({"reason": "rate_limit", "retry_after_s": wait_s}));
        let mut response = refuse(&refusal, id);
        if let Ok(v) = HeaderValue::from_str(&wait_s.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return Some(response);
    }
    let _reading = if own {
        None
    } else {
        match sh.reads.enter(person_of(who), None) {
            Ok(pass) => Some(pass),
            Err(refused) => {
                let (reason, why) = match refused {
                    Refused::Person => ("identity_requests", msg!(es: "tienes demasiadas lecturas a la vez", en: "you have too many reads at once").get()),
                    _ => ("reads", msg!(es: "demasiadas lecturas a la vez", en: "too many reads at once").get()),
                };
                sh.audit(Audit {
                    who: Some(who),
                    anonymous: false,
                    op: &prepared.op,
                    project: prepared.project.as_deref(),
                    folder: None,
                    result: "TooBusy",
                    status: 429,
                    reason: Some(OUTSIDER),
                    stream: false,
                });
                return Some(too_busy(reason, why, RETRY_REQUEST_S, id));
            }
        }
    };
    drop(said_in);
    let reply = answer(sh, parts, prepared, Some(who), id).await;
    for key in &bulk {
        sh.limiter.charge_person(key, weight_of(&reply));
    }
    Some(reply)
}

/// Runs a public read and shapes its answer. `who` is the token holder without a scope, or `None`.
async fn answer(
    sh: &Shared,
    parts: &hyper::http::request::Parts,
    prepared: policy::Prepared,
    who: Option<&Principal>,
    id: Value,
) -> Response<Body> {
    let is_public = |name: &str| sh.server.project(name).is_ok_and(|p| p.is_public());
    let server = Arc::clone(&sh.server);
    let request = prepared.request.clone();
    let lang = jig_types::lang::of_request(&request);
    let shown = sh.cfg.public_reads_include_private;
    let mut response = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        crate::net::hold::wait(&server);
        crate::read::with_private_paths_shown(shown, || server.handle_value(request))
    })
    .await
    .unwrap_or_else(|_| {
        let _lang = jig_types::lang::enter(lang);
        Refusal::new(
            500,
            "Internal",
            msg!(
                es: "error interno al atender la petición",
                en: "internal error while serving the request"
            )
            .get(),
        )
        .to_response(id)
    });
    policy::finish_anonymous(&prepared, &is_public, &mut response);
    if let Some(error) = response.get_mut("error") {
        sh.server.scrub(error);
    }
    if let Some(result) = response.get_mut("result") {
        sh.server.scrub_result(&prepared.op, result);
    }
    let ok = response.get("ok").and_then(Value::as_bool) == Some(true);
    // Public access is turned on project by project: with none public there is nothing to list, and
    // the answer is the one to a missing token, like everywhere else.
    let none_public = response
        .pointer("/result/projects")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    if ok && prepared.op == "projects" && none_public && who.is_none() {
        sh.audit(Audit {
            who: None,
            anonymous: true,
            op: &prepared.op,
            project: None,
            folder: None,
            result: "Unauthenticated",
            status: 401,
            reason: Some(msg!(es: "ningún proyecto público", en: "no public project").es),
            stream: false,
        });
        // As every other "not authenticated": the body's language, else the header's.
        let _lang = jig_types::lang::enter(Some(lang.unwrap_or(asked_lang(&parts.headers))));
        return unauthenticated(&sh.auth.algs_hint());
    }
    let code = response
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("Internal")
        .to_string();
    let mut status = if ok { 200 } else { policy::status_of(&code) };
    let text = response.to_string();
    let too_big = text.len() > sh.cfg.public.max_response_bytes;
    if too_big {
        status = 413;
    }
    sh.audit(Audit {
        who,
        anonymous: who.is_none(),
        op: &prepared.op,
        project: prepared.project.as_deref(),
        folder: None,
        result: if too_big {
            "InvalidArgument"
        } else if ok {
            "ok"
        } else {
            &code
        },
        status,
        reason: match who {
            Some(_) => Some(OUTSIDER),
            None => too_big.then_some(
                msg!(
                    es: "respuesta más grande que el tope de lecturas sin cuenta",
                    en: "response over the limit of reads without an account"
                )
                .es,
            ),
        },
        stream: false,
    });
    if too_big {
        let _lang = jig_types::lang::enter(lang);
        let refusal = Refusal::new(
            413,
            "InvalidArgument",
            msg!(
                es: "la respuesta supera el tope de las lecturas sin cuenta; pide un tramo más corto",
                en: "the response is over the limit for reads without an account; ask for a shorter range"
            ).get(),
        )
        .with_details(
            json!({"reason": "response_too_big", "max_bytes": sh.cfg.public.max_response_bytes}),
        );
        return refuse(&refusal, response.get("id").cloned().unwrap_or(Value::Null));
    }
    let mut reply = json_reply(status, &response);
    // With hidden paths the answer about a fixed `@N` changes when the tip's `jig.toml` does.
    let hides = |name: &str| {
        sh.server
            .project(name)
            .and_then(|p| p.hidden(&[]))
            .map_or(true, |h| !h.is_empty())
    };
    if ok && policy::immutable(&prepared) && !prepared.project.as_deref().is_some_and(hides) {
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
        // Nothing of the answer depends on who asks, so a shared cache may keep it; one asked with
        // credentials stays in the caller's own.
        let cache = match who {
            Some(_) => "private, immutable",
            None => "public, immutable",
        };
        reply
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        if let Ok(v) = HeaderValue::from_str(&etag) {
            reply.headers_mut().insert(header::ETAG, v);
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
    reply
}
