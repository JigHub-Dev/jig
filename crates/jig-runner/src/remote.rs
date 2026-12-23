//! Someone else's `jigd`, over HTTPS (P16 §4.6): the session `jig login` saved and the requests made with
//! it. The same operations and the same JSON as the local socket; only the transport differs. `jig` uses it
//! for `--server`, and the local `jigd` for the projects cloned from a server.
//!
//! A machine keeps `<home>/remotes/<host>/`: `dpop.key`, `session.json`, `refresh` and `token`, readable
//! only by their owner. That directory is also the jig home of the server's clones: their replicas,
//! working folders and `jigd`, apart from this machine's own projects. `JIG_TOKEN_FILE` uses a token issued some other way (bound to `dpop.key`) and
//! `JIG_CA_FILE` trusts a private certificate authority.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jig_types::{ErrorCode, JigError, Result};
use serde_json::Value;

use crate::client::{Client, Endpoint, Key};
use crate::login::Session;
use crate::tips::SseEvent;

/// How many times a request is sent before giving up.
const ATTEMPTS: u32 = 6;

/// `https://host[:port]` out of what a person typed.
pub fn server_url(text: &str) -> Result<String> {
    let url = text.trim().trim_end_matches('/');
    let authority = url.strip_prefix("https://").unwrap_or_default();
    if authority.is_empty()
        || authority.starts_with('.')
        || authority.contains(['/', '@', '?', '#'])
    {
        let hint = if url.is_empty() || url.contains("://") {
            String::new()
        } else {
            format!(" (¿querías decir https://{url}?)")
        };
        return Err(JigError::invalid(format!(
            "{text}: la URL del servidor es https://servidor[:puerto], sin ruta{hint}"
        )));
    }
    Ok(url.to_string())
}

/// Removes from the `details` of another machine's error the reasons only this machine may give: what
/// is decided here (asking to trust commands, working offline, keeping a request) never follows from
/// what a server says they are.
pub fn forget_local_reasons(details: &mut Value) {
    if matches!(
        details["reason"].as_str(),
        Some("access" | "offline" | "login_revoked" | "untrusted_commands")
    ) && let Some(map) = details.as_object_mut()
    {
        map.remove("reason");
    }
}

/// Where the session with the server of `url` (as [`server_url`] gives it) is kept.
pub fn session_dir(home: &Path, url: &str) -> PathBuf {
    home.join("remotes")
        .join(url.trim_start_matches("https://"))
}

/// The key of this machine for that server.
pub fn key_file(dir: &Path) -> PathBuf {
    dir.join("dpop.key")
}

/// A server this machine can talk to.
pub struct Remote {
    client: Client,
    url: String,
    dir: PathBuf,
    /// The token was already renewed because it lacked a scope.
    renewed: AtomicBool,
}

/// Sends the request `id`; when the server refuses it because the token lacks a scope (a project made
/// after the token was issued), renews the token and repeats it with the same `id`. `renewed` lets
/// this happen once only, and a `renew` that answers `false` leaves the refusal as it is.
fn renewing_once(
    renewed: &AtomicBool,
    id: &str,
    send: &mut dyn FnMut(&str) -> Result<Value>,
    renew: &mut dyn FnMut() -> bool,
) -> Result<Value> {
    let reply = send(id)?;
    let lacks_scope = reply["ok"] != true
        && reply["error"]["code"] == "Forbidden"
        && reply["error"]["details"]["reason"] == "scope";
    if !lacks_scope || renewed.swap(true, Ordering::SeqCst) || !renew() {
        return Ok(reply);
    }
    send(id)
}

fn set(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl Remote {
    /// The server of `url` with the session saved in `dir` (see [`session_dir`]).
    pub fn open(dir: &Path, url: &str) -> Result<Remote> {
        let url = server_url(url)?;
        let given = set("JIG_TOKEN_FILE");
        let session = match given {
            Some(_) => None,
            None => Some(Session::open(dir)?.ok_or_else(|| {
                JigError::new(
                    ErrorCode::Forbidden,
                    format!("esta máquina no ha entrado en {url}: jig login {url}"),
                )
            })?),
        };
        let ca_file =
            set("JIG_CA_FILE").or_else(|| session.as_ref().and_then(|s| s.login().ca_file.clone()));
        let token_file = given.unwrap_or_else(|| Session::token_file(dir));
        let mut client = Client::new(
            Endpoint {
                url: url.clone(),
                connect: None,
                ca_file,
                token_file,
            },
            Key::load_or_create(&key_file(dir))?,
        )?
        .keeping_tips(dir);
        if let Some(session) = session {
            client = client.with_session(session);
        }
        Ok(Remote {
            client,
            url,
            dir: dir.to_path_buf(),
            renewed: AtomicBool::new(false),
        })
    }

    /// The session's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A conditional `GET` (see [`Client::get_if`]).
    pub fn get_if(
        &self,
        path: &str,
        etag: Option<&str>,
        limit: Duration,
    ) -> Result<(u16, Vec<u8>)> {
        self.client.get_if(path, etag, limit)
    }

    /// Server-sent events (see [`Client::stream`]).
    pub fn stream(
        &self,
        path: &str,
        last_event_id: Option<&str>,
        idle: Duration,
        on_event: &mut dyn FnMut(SseEvent) -> bool,
    ) -> Result<u16> {
        self.client.stream(path, last_event_id, idle, on_event)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// An authenticated `GET` of `path` on this server: the HTTP status and the body.
    pub fn get(&self, path: &str) -> Result<(u16, Vec<u8>)> {
        self.client.get(path)
    }

    /// [`Remote::request`], renewing the token once in the life of this `Remote` if it lacks a scope.
    pub fn request_renewing(&self, id: &str, op: &str, args: &Value) -> Result<Value> {
        let sent = self.client.token().ok();
        renewing_once(
            &self.renewed,
            id,
            &mut |id| self.request(id, op, args),
            &mut || {
                sent.as_deref()
                    .is_some_and(|t| self.client.renew_rejected(t).unwrap_or(false))
            },
        )
    }

    /// The whole answer to one request, repeated with the same `id` while there is none or the server is
    /// busy: whatever entered the first time is answered again, not done again.
    pub fn request(&self, id: &str, op: &str, args: &Value) -> Result<Value> {
        let mut attempt = 0u32;
        let mut renewals = 0;
        loop {
            attempt += 1;
            let sent = self.client.token().ok();
            match self.client.request(id, op, args.clone()) {
                // Only this request goes again: what was uploaded before it stays on the server.
                Ok((_, reply))
                    if token_expired(&reply)
                        && renewals < MAX_RENEWALS
                        && sent
                            .as_deref()
                            .is_some_and(|t| self.client.renew_rejected(t).unwrap_or(false)) =>
                {
                    renewals += 1;
                    continue;
                }
                Ok((status, reply)) if status != 429 => return Ok(reply),
                Ok((_, reply)) if attempt >= attempts_of(op) => return Ok(reply),
                Ok(_) => {}
                Err(e) if attempt >= attempts_of(op) || e.details["reason"] == "login_revoked" => {
                    return Err(e);
                }
                Err(_) => {}
            }
            std::thread::sleep(pause_after(op, attempt));
        }
    }
}

/// How many times `op` is sent while it gets no answer. Applying an uploaded history may be what
/// took the server down: it is not insisted on.
pub fn attempts_of(op: &str) -> u32 {
    if op == "git_bundle_apply" {
        3
    } else {
        ATTEMPTS
    }
}

/// How long to wait after the attempt number `attempt` (from 1) of `op`.
pub fn pause_after(op: &str, attempt: u32) -> Duration {
    if op == "git_bundle_apply" {
        Duration::from_secs(2 * u64::from(attempt) * u64::from(attempt))
    } else {
        Duration::from_millis(150 * u64::from(attempt))
    }
}

/// Whether `reply` says the token expired before the write was applied: nothing entered, and the
/// same request goes again with a renewed one.
fn token_expired(reply: &Value) -> bool {
    reply["ok"] != true && reply["error"]["details"]["reason"] == "token_expired"
}

/// The most times one request renews an expired token: a server slower than a token lives would
/// otherwise be asked for ever.
const MAX_RENEWALS: u32 = 3;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_upload_that_gets_no_answer_is_tried_a_few_times_further_apart() {
        assert_eq!(attempts_of("git_bundle_apply"), 3);
        assert_eq!(attempts_of("status"), ATTEMPTS);
        assert!(pause_after("git_bundle_apply", 2) > pause_after("git_bundle_apply", 1));
        assert!(pause_after("git_bundle_apply", 1) >= Duration::from_secs(1));
    }

    /// A token source whose tokens have the scope from the number `good` on; records the ids sent.
    fn run(renewed: &AtomicBool, good: u32) -> (Value, Vec<String>, u32) {
        let token = std::cell::Cell::new(1u32);
        let mut ids = Vec::new();
        let reply = renewing_once(
            renewed,
            "req-1",
            &mut |id| {
                ids.push(id.to_string());
                Ok(if token.get() >= good {
                    json!({"ok": true})
                } else {
                    json!({"ok": false, "error": {"code": "Forbidden", "details": {"reason": "scope"}}})
                })
            },
            &mut || {
                token.set(token.get() + 1);
                true
            },
        )
        .unwrap();
        (reply, ids, token.get() - 1)
    }

    #[test]
    fn a_missing_scope_renews_once_and_repeats_the_same_id() {
        let renewed = AtomicBool::new(false);
        let (reply, ids, renewals) = run(&renewed, 2);
        assert_eq!(reply["ok"], true);
        assert_eq!(ids, ["req-1", "req-1"]);
        assert_eq!(renewals, 1);
        // The same command does not renew again.
        let (reply, ids, renewals) = run(&renewed, 2);
        assert_eq!(reply["error"]["details"]["reason"], "scope");
        assert_eq!((ids.len(), renewals), (1, 0));
    }

    #[test]
    fn a_second_refusal_is_answered_without_a_loop() {
        let (reply, ids, renewals) = run(&AtomicBool::new(false), 9);
        assert_eq!(reply["error"]["details"]["reason"], "scope");
        assert_eq!((ids.len(), renewals), (2, 1));
    }

    #[test]
    fn other_refusals_do_not_renew() {
        for reason in ["trunk_scope", "frozen", "no_folders"] {
            let mut sent = 0;
            renewing_once(
                &AtomicBool::new(false),
                "req-1",
                &mut |_| {
                    sent += 1;
                    Ok(json!({"ok": false, "error": {"code": "Forbidden", "details": {"reason": reason}}}))
                },
                &mut || panic!("{reason}"),
            )
            .unwrap();
            assert_eq!(sent, 1, "{reason}");
        }
    }

    #[test]
    fn a_server_url_is_https_and_has_no_path() {
        assert_eq!(
            server_url("https://jigd.local/").unwrap(),
            "https://jigd.local"
        );
        for bad in [
            "http://jigd.local",
            "jigd.local",
            "https://",
            "https://..",
            "https://a.dev/p",
            "https://u@a.dev",
        ] {
            assert!(server_url(bad).is_err(), "{bad}");
        }
        assert_eq!(
            session_dir(Path::new("/h"), "https://a.dev:7443"),
            Path::new("/h/remotes/a.dev:7443")
        );
    }
}
