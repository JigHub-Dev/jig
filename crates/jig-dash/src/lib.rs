#![forbid(unsafe_code)]
//! The people's board of jig (contract F5 §2): a local web page served from `127.0.0.1` only.
//!
//! The server side is plain `std` (threads, no async runtime). The data comes from the jig server
//! through the [`Backend`] trait, so this crate knows nothing about the store; the page is one HTML
//! file with its own CSS and JS, embedded in the binary.

// lang:file

mod guard;
mod http;
mod state;

use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use jig_types::lang::{self, Lang};
use jig_types::{JigError, msg};
use serde_json::{Value, json};

pub use guard::{Rejection, check_headers, check_post};
pub use http::{Request, Response};
pub use state::{build_state, random_hex};

/// The page, with `__NONCE__` where the per-response nonce goes and `__LANG__` where its language does.
const PAGE: &str = include_str!("page.html");
/// Connections served at once; the next one is answered `503`.
const MAX_CONNECTIONS: usize = 32;

/// What the board needs from the jig server.
pub trait Backend: Send + Sync + 'static {
    /// Runs a protocol operation (`projects`, `log`, `folders`, `approvals`, `approve`, ...).
    fn call(&self, op: &str, args: Value) -> Result<Value, JigError>;
    /// The jig home directory (activity log, backups, token).
    fn home(&self) -> &Path;
    /// Process id and start time (ms since the epoch) of the server.
    fn server_info(&self) -> (u32, u64);
}

/// A running board.
pub struct Dash {
    port: u16,
}

impl Dash {
    /// The port the board listens on (on `127.0.0.1` only).
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Starts the board on `127.0.0.1:port` (0 picks a free port). The listener thread lives as long as the process.
/// The board speaks the language in force here, that of who started it, unless a request says another.
pub fn start(backend: Arc<dyn Backend>, port: u16, token: String) -> std::io::Result<Dash> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
    let port = listener.local_addr()?.port();
    let active = Arc::new(AtomicUsize::new(0));
    let token: Arc<str> = Arc::from(token);
    let board = lang::current();
    std::thread::Builder::new()
        .name("jig-dash".into())
        .spawn(move || {
            let _board = lang::enter(Some(board));
            for stream in listener.incoming().flatten() {
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    let mut stream = stream;
                    http::write_response(
                        &mut stream,
                        &Response::text(
                            503,
                            msg!(es: "demasiadas conexiones", en: "too many connections").get(),
                        ),
                    );
                    continue;
                }
                let (backend, token, active_done) = (
                    Arc::clone(&backend),
                    Arc::clone(&token),
                    Arc::clone(&active),
                );
                let spawned = std::thread::Builder::new().spawn(move || {
                    let _board = lang::enter(Some(board));
                    handle(stream, port, &*backend, &token);
                    active_done.fetch_sub(1, Ordering::SeqCst);
                });
                if spawned.is_err() {
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
        })?;
    Ok(Dash { port })
}

fn handle(mut stream: TcpStream, port: u16, backend: &dyn Backend, token: &str) {
    let response = match http::read_request(&mut stream) {
        Ok(request) => route(&request, port, backend, token),
        Err(response) => response,
    };
    http::write_response(&mut stream, &response);
}

/// Answers one request (the whole policy of the board lives here and in [`guard`]).
pub fn route(request: &Request, port: u16, backend: &dyn Backend, token: &str) -> Response {
    // The `lang` of the protocol, here in the address: the server's answers follow it too.
    let _asked = lang::enter(request.param("lang").and_then(Lang::parse));
    if let Err(rejection) = check_headers(request, port) {
        return rejection.response();
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => page(),
        // For monitors: no token and no detail (only the verdict), on the loopback address like the rest.
        ("GET", "/healthz") => healthz(backend),
        ("GET", "/api/state") => {
            // The state names projects, motives, paths and commands: it needs the token like a
            // decision does (the page has it from the address `jig dash` opened), so another process
            // or user on this machine cannot read it, nor make the board spend CPU for nothing.
            match request.header("x-jig-token") {
                Some(given) if !token.is_empty() && http::constant_time_eq(given, token) => {}
                _ => return Response::text(401, msg!(es: "falta el token del tablero: abre «jig dash»", en: "the board token is missing: open “jig dash”").get()),
            }
            let value = build_state(backend, request.param("project"));
            Response::json(200, &value)
        }
        ("GET", path) if path.starts_with("/api/tx/") => {
            // The card of one change (contract F6 §2): agent-written text, so it needs the token too.
            match request.header("x-jig-token") {
                Some(given) if !token.is_empty() && http::constant_time_eq(given, token) => {}
                _ => return Response::text(401, msg!(es: "falta el token del tablero: abre «jig dash»", en: "the board token is missing: open “jig dash”").get()),
            }
            let Ok(tx) = path["/api/tx/".len()..].parse::<u64>() else {
                return Response::text(
                    400,
                    msg!(es: "cambio inválido", en: "invalid change").get(),
                );
            };
            let project = match request.param("project").filter(|p| !p.is_empty()) {
                Some(p) => p.to_string(),
                None => {
                    return Response::text(
                        400,
                        msg!(es: "falta el proyecto", en: "the project is missing").get(),
                    );
                }
            };
            match backend.call("show", serde_json::json!({"project": project, "tx": tx})) {
                Ok(mut card) => {
                    state::read_stored(&mut card);
                    Response::json(200, &card)
                }
                Err(e) if e.code == jig_types::ErrorCode::NotFound => Response::text(
                    404,
                    msg!(es: "ese cambio no existe", en: "that change does not exist").get(),
                ),
                Err(_) => Response::text(
                    503,
                    msg!(es: "jigd no pudo dar la ficha", en: "jigd could not give the card").get(),
                ),
            }
        }
        ("POST", "/api/approve") | ("POST", "/api/reject") => {
            if let Err(rejection) = check_post(request, port, token) {
                return rejection.response();
            }
            decide(request, backend)
        }
        (_, "/" | "/healthz" | "/api/state" | "/api/approve" | "/api/reject") => Response::text(
            405,
            msg!(es: "método no permitido", en: "method not allowed").get(),
        ),
        _ => Response::text(404, msg!(es: "no existe", en: "not found").get()),
    }
}

/// `GET /healthz`, for monitors, without a token: it says no more than that the server answers. 200
/// `{"status":"ok"}`, or 503 `{"status":"crit"}` when the server judges itself critical (a project
/// that did not open, a full disk) or cannot answer. Warnings, counts and details are `jig health`.
fn healthz(backend: &dyn Backend) -> Response {
    let critical = backend
        .call("health", serde_json::json!({}))
        .map_or(true, |h| h["status"].as_str().unwrap_or("crit") == "crit");
    let (code, status) = if critical { (503, "crit") } else { (200, "ok") };
    Response::json(code, &serde_json::json!({"status": status}))
}

fn page() -> Response {
    let nonce = nonce();
    let csp = format!(
        "default-src 'none'; style-src 'nonce-{nonce}'; script-src 'nonce-{nonce}'; connect-src 'self'; img-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8",
        headers: vec![("Content-Security-Policy", csp)],
        body: PAGE
            .replace("__NONCE__", &nonce)
            .replace("__LANG__", lang::current().code())
            .into_bytes(),
    }
}

/// A fresh random value for the content security policy of one response.
fn nonce() -> String {
    state::random_hex(12)
}

/// `POST /api/approve` and `/api/reject`: forwards the person's decision to the server.
fn decide(request: &Request, backend: &dyn Backend) -> Response {
    let body: Value = match serde_json::from_slice(&request.body) {
        Ok(v) => v,
        Err(_) => {
            return Response::text(
                400,
                msg!(es: "cuerpo JSON no válido", en: "invalid JSON body").get(),
            );
        }
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::trim);
    let (Some(project), Some(id)) = (text("project"), text("id")) else {
        return Response::text(
            400,
            msg!(es: "faltan project e id", en: "project and id are missing").get(),
        );
    };
    let by = clean_name(text("by").unwrap_or(""));
    let (op, mut args) = if request.path == "/api/approve" {
        ("approve", json!({"project": project, "id": id, "by": by}))
    } else {
        let reason = text("reason").unwrap_or("");
        (
            "reject",
            json!({"project": project, "id": id, "by": by, "reason": reason}),
        )
    };
    args["via"] = json!("dash");
    match backend.call(op, args) {
        Ok(result) => Response::json(200, &json!({"ok": true, "result": result})),
        Err(e) => Response::json(200, &json!({"ok": false, "error": e})),
    }
}

/// The name a person typed in the board: 40 printable characters at most; `tablero` when empty.
fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(jig_types::limits::BY_MAX)
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        "tablero".into()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    impl Backend for Fake {
        fn call(&self, op: &str, _args: Value) -> Result<Value, JigError> {
            match op {
                "projects" => Ok(json!({"projects": ["demo"]})),
                "log" => Ok(json!({"tip": 1, "records": []})),
                "folders" => Ok(json!({"folders": []})),
                "approvals" => Ok(json!({"approvals": []})),
                "health" => Ok(
                    json!({"status": "warn", "problems": [{"level": "warn", "text": "secreto-de-prueba"}]}),
                ),
                _ => Err(JigError::invalid("no")),
            }
        }

        fn home(&self) -> &Path {
            Path::new("/nonexistent-jig-home")
        }

        fn server_info(&self) -> (u32, u64) {
            (1, 0)
        }
    }

    fn get(path: &str) -> Request {
        Request {
            method: "GET".into(),
            path: path.into(),
            query: Vec::new(),
            headers: [("host".to_string(), "127.0.0.1:9".to_string())].into(),
            body: Vec::new(),
        }
    }

    #[test]
    fn the_page_carries_a_fresh_nonce_and_a_strict_policy() {
        let a = route(&get("/"), 9, &Fake, "t");
        let b = route(&get("/"), 9, &Fake, "t");
        let body = String::from_utf8(a.body).unwrap();
        assert!(!body.contains("__NONCE__"));
        assert!(body.contains("<html lang=\"es\">"));
        let mut english = get("/");
        english.query.push(("lang".into(), "en".into()));
        let english = String::from_utf8(route(&english, 9, &Fake, "t").body).unwrap();
        assert!(english.contains("<html lang=\"en\">"));
        let csp = &a
            .headers
            .iter()
            .find(|(k, _)| *k == "Content-Security-Policy")
            .unwrap()
            .1;
        assert!(csp.starts_with("default-src 'none'"));
        assert!(csp.contains("frame-ancestors 'none'"));
        assert_ne!(csp, &b.headers[0].1, "each response has its own nonce");
        assert!(
            !body.contains("innerHTML"),
            "page text must never enter as HTML"
        );
    }

    #[test]
    fn healthz_says_only_that_the_server_answers() {
        let r = route(&get("/healthz"), 9, &Fake, "t");
        assert_eq!(r.status, 200);
        let body = String::from_utf8(r.body).unwrap();
        // The server has a warning with a text: neither it nor its count is said.
        assert_eq!(body, r#"{"status":"ok"}"#);
        let mut post = get("/healthz");
        post.method = "POST".into();
        assert_eq!(route(&post, 9, &Fake, "t").status, 405);
    }

    fn with_token(mut r: Request) -> Request {
        r.headers.insert("x-jig-token".into(), "t".into());
        r
    }

    #[test]
    fn the_state_needs_the_token() {
        assert_eq!(route(&get("/api/state"), 9, &Fake, "t").status, 401);
        let mut wrong = get("/api/state");
        wrong.headers.insert("x-jig-token".into(), "x".into());
        assert_eq!(route(&wrong, 9, &Fake, "t").status, 401);
        assert_eq!(
            route(&with_token(get("/api/state")), 9, &Fake, "t").status,
            200
        );
        assert_eq!(
            route(&with_token(get("/api/state")), 9, &Fake, "").status,
            401,
            "no token set: closed"
        );
    }

    #[test]
    fn state_degrades_without_data_and_unknown_routes_fail() {
        let state: Value =
            serde_json::from_slice(&route(&with_token(get("/api/state")), 9, &Fake, "t").body)
                .unwrap();
        assert_eq!(state["ok"], true);
        assert_eq!(state["trunk"]["tip"], 1);
        assert!(state["changes"].as_array().unwrap().is_empty());
        assert!(state["batches"].is_null() && state["resolver"].is_null());
        assert_eq!(route(&get("/nada"), 9, &Fake, "t").status, 404);
        assert_eq!(route(&get("/api/approve"), 9, &Fake, "t").status, 405);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(""), "tablero");
        assert_eq!(clean_name("  Ana \n"), "Ana");
        assert_eq!(clean_name(&"x".repeat(100)).chars().count(), 40);
    }
}
