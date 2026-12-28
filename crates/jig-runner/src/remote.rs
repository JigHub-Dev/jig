//! Someone else's `jigd`, over HTTPS (P16 §4.6): the session `jig login` saved and the requests made with
//! it. The same operations and the same JSON as the local socket; only the transport differs. `jig` uses it
//! for `--server`, and the local `jigd` for the projects cloned from a server.
//!
//! A machine keeps `<home>/remotes/<host>/`: `dpop.key`, `session.json`, `refresh` and `token`, readable
//! only by their owner. That directory is also the jig home of the server's clones: their replicas,
//! working folders and `jigd`, apart from this machine's own projects. `JIG_TOKEN_FILE` uses a token issued some other way (bound to `dpop.key`) and
//! `JIG_CA_FILE` trusts a private certificate authority.

// lang:file

use jig_types::tr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError, Result};
use serde_json::Value;

use crate::client::{Client, Endpoint, Key};
use crate::login::Session;
use crate::retry;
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
            tr!(es: " (¿querías decir https://{url}?)", en: " (did you mean https://{url}?)")
        };
        return Err(JigError::invalid(tr!(
                es: "{text}: la URL del servidor es https://servidor[:puerto], sin ruta{hint}",
                en: "{text}: the server URL is https://server[:port], without a path{hint}"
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

/// Where the session with the server of `url` (as [`server_url`] gives it) is kept. A `home` that is
/// already that directory, as the one of a folder of its clone is, is used as it is.
pub fn session_dir(home: &Path, url: &str) -> PathBuf {
    let host = url.trim_start_matches("https://");
    let of_that_server = home
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(host))
        && home
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "remotes");
    if of_that_server {
        return home.to_path_buf();
    }
    home.join("remotes").join(host)
}

/// The key of this machine for that server.
pub fn key_file(dir: &Path) -> PathBuf {
    dir.join("dpop.key")
}

/// Whether this machine presents a token to the server of the session directory `dir`: it logged in,
/// or `JIG_TOKEN_FILE` names one.
pub fn has_session(dir: &Path) -> bool {
    set("JIG_TOKEN_FILE").is_some() || dir.join("session.json").is_file()
}

/// A server this machine can talk to.
pub struct Remote {
    client: Client,
    url: String,
    dir: PathBuf,
}

/// A token is not renewed for a refused scope of the same project more often than this.
const SCOPE_RENEW_EVERY: Duration = Duration::from_secs(30);

/// The server refused because the token does not reach what was asked: a project made or an access
/// given after the token was issued, or a real refusal.
fn lacks_scope(reply: &Value) -> bool {
    reply["ok"] != true
        && reply["error"]["code"] == "Forbidden"
        && reply["error"]["details"]["reason"] == "scope"
}

/// Whether the token may be renewed for a refusal about `project`, and notes that it is. The note is
/// a file of the session, so that it holds for every process of this machine.
fn may_renew(dir: &Path, project: &str) -> bool {
    let name: String = project
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let note = dir.join(format!("scope-renewed.{}", name.to_ascii_lowercase()));
    let recent = std::fs::metadata(&note)
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < SCOPE_RENEW_EVERY));
    !recent && std::fs::write(&note, "").is_ok()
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
                    tr!(
                        es: "esta máquina no ha entrado en {url}: jig login {url}",
                        en: "this machine has not signed in to {url}: jig login {url}"),
                )
                .with_details(serde_json::json!({
                    "reason": "not_signed_in", "next": format!("jig login {url}")
                }))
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
        })
    }

    /// Like [`Remote::open`], but without a session it reads as anybody does, sending no token: only
    /// what a public project offers. Creates nothing on disk.
    pub fn open_reader(dir: &Path, url: &str) -> Result<Remote> {
        if has_session(dir) {
            return Remote::open(dir, url);
        }
        let url = server_url(url)?;
        let client = Client::new(
            Endpoint {
                url: url.clone(),
                connect: None,
                ca_file: set("JIG_CA_FILE"),
                token_file: Session::token_file(dir),
            },
            Key::ephemeral()?,
        )?
        .anonymous();
        Ok(Remote {
            client,
            url,
            dir: dir.to_path_buf(),
        })
    }

    pub fn is_anonymous(&self) -> bool {
        self.client.is_anonymous()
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

    /// The whole answer to one request, repeated with the same `id` while there is none or the server is
    /// busy: whatever entered the first time is answered again, not done again. A server that says it
    /// is stopping is waited for much longer (see [`crate::retry`]). An anonymous `429` is
    /// answered as it is: its budget comes back after the time it says, not by asking again. So is
    /// the first answer of an apply that waits its turn (`apply_busy`): the caller says so and asks
    /// again. After a lost answer it is this very request that may be applying, and it stays here.
    /// A refusal for a scope the token lacks renews it and repeats the request, once (see
    /// [`SCOPE_RENEW_EVERY`]).
    pub fn request(&self, id: &str, op: &str, args: &Value) -> Result<Value> {
        let mut attempt = 0u32;
        let mut wait = retry::Wait::default();
        let mut renewals = 0;
        let mut widened = false;
        loop {
            attempt += 1;
            let mut hint = None;
            let mut grace = None;
            let sent = self.client.token().ok();
            let last = match self.client.request(id, op, args.clone()) {
                Ok((status, reply)) => {
                    // Only this request goes again: what was uploaded before it stays on the server.
                    if retry::token_expired(&reply)
                        && renewals < retry::MAX_RENEWALS
                        && sent
                            .as_deref()
                            .is_some_and(|t| self.client.renew_rejected(t).unwrap_or(false))
                    {
                        renewals += 1;
                        continue;
                    }
                    if lacks_scope(&reply)
                        && !widened
                        && !self.is_anonymous()
                        && may_renew(&self.dir, args["project"].as_str().unwrap_or(""))
                        && sent
                            .as_deref()
                            .is_some_and(|t| self.client.renew_rejected(t).unwrap_or(false))
                    {
                        widened = true;
                        continue;
                    }
                    hint = retry::shutting_down(&reply);
                    grace = retry::grace(&reply);
                    let turn = attempt == 1 && reply["error"]["details"]["reason"] == "apply_busy";
                    if hint.is_none() && (status != 429 || self.is_anonymous() || turn) {
                        return Ok(reply);
                    }
                    Ok(reply)
                }
                Err(e) if e.details["reason"] == "login_revoked" => return Err(e),
                Err(e) => Err(e),
            };
            if hint.is_some() {
                wait.restarting(grace);
            }
            let (pause, more) = match wait.until() {
                Some(until) => {
                    let pause = retry::pause(attempt, hint);
                    (pause, Instant::now() + pause < until)
                }
                None => (pause_after(op, attempt), attempt < attempts_of(op)),
            };
            if !more {
                return last;
            }
            std::thread::sleep(pause);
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_home_of_a_server_is_its_session_directory_and_nothing_nests_in_it() {
        let home = Path::new("/h/remotes/a.dev:7443");
        assert_eq!(session_dir(Path::new("/h"), "https://a.dev:7443"), home);
        assert_eq!(session_dir(home, "https://a.dev:7443"), home);
        assert_eq!(session_dir(home, "https://A.dev:7443"), home);
        // Another port or server is another session, as before.
        for other in ["a.dev", "b.dev"] {
            let url = format!("https://{other}");
            assert_eq!(session_dir(home, &url), home.join("remotes").join(other));
        }
        // Only under `remotes`: a home that happens to be named like a server is a home.
        let named = Path::new("/h/a.dev");
        assert_eq!(
            session_dir(named, "https://a.dev"),
            named.join("remotes/a.dev")
        );
    }

    #[test]
    fn a_reader_without_a_session_is_anonymous_and_writes_nothing() {
        if set("JIG_TOKEN_FILE").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let remote = Remote::open_reader(dir.path(), "https://a.dev").unwrap();
        assert!(remote.is_anonymous());
        assert!(!has_session(dir.path()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(Remote::open(dir.path(), "https://a.dev").is_err());
    }

    #[test]
    fn an_upload_that_gets_no_answer_is_tried_a_few_times_further_apart() {
        assert_eq!(attempts_of("git_bundle_apply"), 3);
        assert_eq!(attempts_of("status"), ATTEMPTS);
        assert!(pause_after("git_bundle_apply", 2) > pause_after("git_bundle_apply", 1));
        assert!(pause_after("git_bundle_apply", 1) >= Duration::from_secs(1));
    }

    #[test]
    fn a_token_is_not_renewed_again_at_once_for_the_same_project() {
        let dir = tempfile::tempdir().unwrap();
        assert!(may_renew(dir.path(), "Demo"));
        assert!(!may_renew(dir.path(), "demo"));
        assert!(may_renew(dir.path(), "otro"));
        assert!(may_renew(dir.path(), ""));
    }

    #[test]
    fn only_a_refused_scope_renews() {
        let refusal = |reason: &str| json!({"ok": false, "error": {"code": "Forbidden", "details": {"reason": reason}}});
        assert!(lacks_scope(&refusal("scope")));
        for reason in ["trunk_scope", "frozen", "no_folders"] {
            assert!(!lacks_scope(&refusal(reason)), "{reason}");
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
