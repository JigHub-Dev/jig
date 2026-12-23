//! Reading without a token (P11, option A of the petition): what a stranger may ask of a project that
//! an administrator declared public.
//!
//! Read-only by construction: the operations are a closed list (`scope::anonymous_cost`), never a
//! class, so a new write operation cannot become anonymous by being added to `read`. A project that
//! is not public, or does not exist, answers exactly as a missing credential does. Answers drop what
//! belongs to the swarm (working folders, review notes, approvals, the agent tree, server paths).
//! Every request spends units from a per-address bucket; an expensive read spends many.

use std::sync::Arc;

use bytes::Bytes;
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};
use jig_net::serve::Conn;
use serde_json::{Value, json};

use super::http::{
    Audit, Body, RETRY_REQUEST_S, Shared, body_of, json_reply, read_request, refuse, too_busy,
    unauthenticated,
};
use super::limit::ip_key;
use super::policy::{self, Refusal};

/// `POST /v1/<op>` with no credentials.
pub(super) async fn serve(
    sh: Arc<Shared>,
    conn: Conn,
    parts: hyper::http::request::Parts,
    body: Incoming,
    route_op: String,
) -> Response<Body> {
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
        return deny("operación que no es anónima", None);
    }
    // Accounts are free and so is sending no token: one address holds only so many at once. A request
    // with a valid token never gets here, so a proxied web with its identity is not counted.
    let Some(_mine) = sh.ips.take(ip_key(ip), sh.cfg.limits.per_ip_public) else {
        let why = "demasiadas peticiones sin cuenta a la vez desde esta dirección";
        let record = Audit {
            who: None,
            anonymous: true,
            op: &route_op,
            project: None,
            folder: None,
            result: "TooBusy",
            status: 429,
            reason: Some(why),
            stream: false,
        };
        sh.audit_from(record, Some(&from));
        return too_busy("ip", why, RETRY_REQUEST_S, Value::Null);
    };
    let places = Some(&sh.anon_in_flight);
    let read = read_request(&sh, &parts, body, None, &route_op, places, Some(&from)).await;
    let (body, _permit) = match read {
        Ok(read) => read,
        Err(response) => return response,
    };
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let is_public = |name: &str| sh.server.project(name).is_ok_and(|p| p.is_public());
    let (prepared, cost) = match policy::prepare_anonymous(&route_op, body, &is_public) {
        Ok(ready) => ready,
        Err(refusal) if refusal.status == 401 => {
            return deny("proyecto no público, inexistente o argumento privado", None);
        }
        Err(refusal) => return refuse(&refusal, id),
    };
    if let Err(wait_s) = sh.limiter.take(&sh.cfg.public, ip, cost, sh.now_ms()) {
        let record = Audit {
            who: None,
            anonymous: true,
            op: &prepared.op,
            project: prepared.project.as_deref(),
            folder: None,
            result: "Busy",
            status: 429,
            reason: Some("límite de uso de lecturas sin cuenta"),
            stream: false,
        };
        sh.audit_from(record, Some(&from));
        let refusal = Refusal::new(
            429,
            "Busy",
            "demasiadas lecturas sin cuenta; espera y reintenta",
        )
        .with_details(json!({"reason": "rate_limit", "retry_after_s": wait_s}));
        let mut response = refuse(&refusal, id);
        if let Ok(v) = HeaderValue::from_str(&wait_s.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return response;
    }
    let server = Arc::clone(&sh.server);
    let request = prepared.request.clone();
    let mut response = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        crate::net::hold::wait(&server);
        server.handle_value(request)
    })
    .await
    .unwrap_or_else(|_| {
        Refusal::new(500, "Internal", "error interno al atender la petición").to_response(id)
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
    if ok && prepared.op == "projects" && none_public {
        return deny("ningún proyecto público", None);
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
        who: None,
        anonymous: true,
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
        reason: too_big.then_some("respuesta más grande que el tope de lecturas sin cuenta"),
        stream: false,
    });
    if too_big {
        let refusal = Refusal::new(
            413,
            "InvalidArgument",
            "la respuesta supera el tope de las lecturas sin cuenta; pide un tramo más corto",
        )
        .with_details(
            json!({"reason": "response_too_big", "max_bytes": sh.cfg.public.max_response_bytes}),
        );
        return refuse(&refusal, response.get("id").cloned().unwrap_or(Value::Null));
    }
    let mut reply = json_reply(status, &response);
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
        // Nothing of the answer depends on who asks, so a shared cache may keep it.
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, immutable"),
        );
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
