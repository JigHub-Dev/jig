//! What the server says about new changes without keeping a connection open (`docs/PROTOCOLO.md`, «Avisos
//! de cambios nuevos»): the `Jig-Tip` header of every answer about a project, and the cheap conditional
//! read `GET /v1/tip`.

// lang:file

use jig_types::lang::Lang;
use jig_types::{msg, tr};
use std::sync::Arc;

use bytes::Bytes;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Response, StatusCode};
use jig_types::{ErrorCode, JigError};
use serde_json::{Value, json};

use super::auth::Principal;
use super::http::{Audit, Body, Shared, body_of, json_reply, refuse, said_in};
use super::policy::Refusal;
use super::scope::{self, Class, Where};
use crate::project::Project;
use crate::server::Server;

/// The header: `Jig-Tip: <project> <trunk> @N`.
const HEADER: &str = "jig-tip";
/// The most changes one answer lists (the newest), and the most paths of each.
const MAX_CHANGES: u64 = 200;
const MAX_PATHS: usize = 200;

/// The header value for the trunk `project` is.
pub(super) fn value_of(project: &Project) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{} {} @{}",
        project.base_name(),
        project.trunk(),
        project.store.tip().0
    ))
    .ok()
}

/// Whether `who` may be told anything about where `project` stands: the same check as `GET` on its
/// events.
pub(super) fn may_watch(who: &Principal, project: &str) -> bool {
    scope::permits(&who.scopes, Class::Read, "events", Where::Project(project))
}

/// Adds the header to an answer about `trunk` (`None`: `principal`) of `project`. The caller has
/// already checked [`may_watch`].
pub(super) fn stamp(
    server: &Server,
    project: &str,
    trunk: Option<&str>,
    reply: &mut Response<Body>,
) {
    let found = match trunk {
        Some(trunk) => server.trunk_project(project, trunk),
        None => server.project(project),
    };
    if let Ok(found) = found
        && !found.is_retired()
        && let Some(value) = value_of(&found)
    {
        reply
            .headers_mut()
            .insert(HeaderName::from_static(HEADER), value);
    }
}

/// The answer when a project or trunk cannot be had. The server's own message is not passed on: it
/// may name paths of its disk.
pub(super) fn unavailable(name: &str, trunk: Option<&str>, e: &JigError) -> Refusal {
    match (e.code, trunk) {
        (ErrorCode::NotFound, Some(trunk)) => Refusal::new(
            404,
            "NotFound",
            tr!(
                es: "el tronco {trunk} no existe en {name}",
                en: "trunk {trunk} does not exist in {name}"),
        )
        .with_details(json!({"reason": "no_trunk"})),
        (ErrorCode::NotFound, None) => Refusal::new(
            404,
            "NotFound",
            tr!(es: "el proyecto {name} no existe", en: "project {name} does not exist"),
        )
        .with_details(json!({"reason": "no_project"})),
        (ErrorCode::InvalidArgument, _) => {
            Refusal::invalid(msg!(es: "nombre de tronco no válido", en: "invalid trunk name").get())
                .with_details(json!({"reason": "invalid_trunk"}))
        }
        _ => Refusal::new(
            500,
            "Internal",
            tr!(
                es: "el proyecto {name} no está disponible",
                en: "project {name} is not available"),
        )
        .with_details(json!({"reason": "project_unavailable"})),
    }
}

/// The changes after `since`, oldest first; `None` when the trunk cannot be read.
fn changes_after(project: &Project, since: u64, tip: u64) -> Option<(Vec<Value>, bool)> {
    if since >= tip {
        return Some((Vec::new(), false));
    }
    let lo = (since + 1).max((tip + 1).saturating_sub(MAX_CHANGES));
    let records = project.store.records(lo..=tip).ok()?;
    let changes = records
        .iter()
        .map(|r| {
            let paths: Vec<&str> = r
                .changes
                .iter()
                .take(MAX_PATHS)
                .map(|c| c.path.as_str())
                .collect();
            json!({
                "tx": r.id.0,
                "agent": r.author.agent,
                "human": r.author.human,
                "motive": r.motive,
                "paths": paths,
                "files": r.changes.len(),
            })
        })
        .collect();
    Some((changes, lo > since + 1))
}

/// `GET /v1/tip?project=…&trunk=…&since=N`. Without `since` it carries `ETag: "tip-N"` and answers
/// 304 to the matching `If-None-Match`. It writes no `access` event: it would wake every event stream.
pub(super) async fn serve(
    sh: Arc<Shared>,
    who: Principal,
    params: Vec<(String, String)>,
    if_none_match: Option<HeaderValue>,
    address: Option<String>,
    asked: Lang,
) -> Response<Body> {
    // A `GET` has no body to say its language: every refusal here follows the header.
    let param = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };
    let audit = |result: &str, status: u16, project: Option<&str>| {
        sh.audit(Audit {
            who: Some(&who),
            op: "tip",
            project,
            folder: None,
            result,
            status,
            reason: None,
            stream: false,
            anonymous: false,
        });
    };
    let Some(name) = param("project") else {
        audit("InvalidArgument", 400, None);
        let why = msg!(es: "falta el parámetro project", en: "the project parameter is missing");
        return refuse(
            &Refusal::invalid(said_in(asked, || why.get()))
                .with_details(json!({"reason": "missing_argument", "argument": "project"})),
            Value::Null,
        );
    };
    let at = Where::Project(name);
    let since = match param("since").map(str::parse::<u64>) {
        Some(Err(_)) => {
            audit("InvalidArgument", 400, None);
            let why = msg!(es: "since debe ser un número", en: "since must be a number");
            return refuse(
                &Refusal::invalid(said_in(asked, || why.get()))
                    .with_details(json!({"reason": "invalid_since"})),
                Value::Null,
            );
        }
        since => since.and_then(Result::ok),
    };
    // The list of changes is the log's, so it needs that too.
    if !may_watch(&who, name)
        || (since.is_some() && !scope::permits(&who.scopes, Class::Read, "log", at))
    {
        // Without the project: its diary must not hear of who was turned away.
        audit("Forbidden", 403, None);
        let needed = scope::needed(Class::Read, at);
        let why = said_in(asked, || {
            tr!(
                es: "el token no tiene el alcance {needed}",
                en: "the token does not have the {needed} scope")
        });
        return refuse(
            &Refusal::new(403, "Forbidden", why)
                .with_details(json!({"reason": "scope", "needed": needed})),
            Value::Null,
        );
    }
    let taken = said_in(asked, || {
        super::http::take_place(&sh, &who, "tip", false, address)
    });
    let _place = match taken {
        Ok(place) => place,
        Err(response) => return response,
    };
    // A read like any other: it counts among the reads too.
    let exempt = sh
        .cfg
        .limits
        .exempt_of(&who.issuer, who.client_id.as_deref(), &who.sub);
    let _reading = match exempt {
        Some(_) => None,
        None => match sh.reads.enter(super::http::person_of(&who), None) {
            Ok(pass) => Some(pass),
            Err(_) => {
                audit("TooBusy", 429, None);
                let why = msg!(es: "demasiadas lecturas a la vez", en: "too many reads at once");
                return super::http::too_busy(
                    "reads",
                    said_in(asked, || why.get()),
                    super::http::RETRY_REQUEST_S,
                    Value::Null,
                );
            }
        },
    };
    let found = match param("trunk") {
        Some(trunk) => sh.server.trunk_project(name, trunk),
        None => sh.server.project(name),
    };
    let project = match found {
        Ok(p) if !p.is_retired() => p,
        Ok(_) => {
            audit("NotFound", 404, Some(name));
            let why = said_in(
                asked,
                || tr!(es: "el proyecto {name} no existe", en: "project {name} does not exist"),
            );
            let refusal =
                Refusal::new(404, "NotFound", why).with_details(json!({"reason": "no_project"}));
            return refuse(&refusal, Value::Null);
        }
        Err(e) => {
            let refusal = said_in(asked, || unavailable(name, param("trunk"), &e));
            audit(refusal.code, refusal.status, Some(name));
            return refuse(&refusal, Value::Null);
        }
    };
    let tip = project.store.tip().0;
    let etag = format!("\"tip-{tip}\"");
    let unchanged = since.is_none()
        && if_none_match
            .as_ref()
            .is_some_and(|inm| inm.as_bytes() == etag.as_bytes());
    let mut reply = if unchanged {
        let mut reply = json_reply(200, &Value::Null);
        *reply.body_mut() = body_of(Bytes::new());
        *reply.status_mut() = StatusCode::NOT_MODIFIED;
        reply
    } else {
        let mut result = json!({
            "project": project.base_name(),
            "trunk": project.trunk(),
            "tip": tip,
        });
        if let Some(since) = since {
            let reader = Arc::clone(&project);
            let Ok(Some((changes, truncated))) =
                tokio::task::spawn_blocking(move || changes_after(&reader, since, tip)).await
            else {
                let why = msg!(es: "error interno al leer el tronco", en: "internal error while reading trunk");
                return refuse(
                    &Refusal::new(500, "Internal", said_in(asked, || why.get()))
                        .with_details(json!({"reason": "trunk_unreadable"})),
                    Value::Null,
                );
            };
            result["changes"] = Value::Array(changes);
            result["truncated"] = json!(truncated);
        }
        json_reply(200, &json!({"ok": true, "result": result}))
    };
    let headers = reply.headers_mut();
    if since.is_none()
        && let Ok(v) = HeaderValue::from_str(&etag)
    {
        headers.insert(header::ETAG, v);
    }
    if let Some(v) = value_of(&project) {
        headers.insert(HeaderName::from_static(HEADER), v);
    }
    audit("ok", reply.status().as_u16(), Some(name));
    reply
}
