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
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError, Result};
use serde_json::Value;

use crate::client::{Client, Endpoint, Key, UNREACHABLE};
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
    let host = dir_name(url.trim_start_matches("https://"), cfg!(windows));
    let host = host.as_ref();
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

/// `host[:port]` as the name of a directory. NTFS takes a `:` for something else; `+` is in no host.
fn dir_name(host: &str, windows: bool) -> std::borrow::Cow<'_, str> {
    match windows {
        true => host.replace(':', "+").into(),
        false => host.into(),
    }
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

/// How long a request a server answers at once may go without a byte before the server is taken
/// for mute.
pub const SILENT_LIMIT: Duration = Duration::from_secs(10);
/// How long a server no connection could be opened to is not tried again by what only reads.
const UNREACHED_FOR: Duration = Duration::from_secs(30);
/// How long after an answer a failed connection is taken for a blip, and tried again as usual.
const ANSWERED_FOR: Duration = Duration::from_secs(30);

/// What this process last heard of a server.
#[derive(Default)]
struct Reach {
    unreached: Option<(Instant, JigError)>,
    answered: Option<Instant>,
}

/// By the server's address.
static REACH: Mutex<BTreeMap<String, Reach>> = Mutex::new(BTreeMap::new());

fn reach() -> MutexGuard<'static, BTreeMap<String, Reach>> {
    REACH.lock().unwrap_or_else(|e| e.into_inner())
}

/// What only reads (and `start` asks nothing else): tried once when there is no connection, and not
/// at all right after one that failed. Anything that writes is always sent.
fn only_reads(op: &str) -> bool {
    matches!(
        op,
        "ping"
            | "trunk_tree"
            | "trunk_records"
            | "trunk_blobs"
            | "trunk_history"
            | "log"
            | "show"
            | "diff"
            | "cat"
            | "tree"
            | "blame"
            | "why"
            | "trunks"
            | "markers"
            | "runs"
            | "verify_status"
            | "presence"
    )
}

/// The failure of `url` a moment ago, when it is not worth asking again yet.
fn still_unreached(url: &str) -> Option<JigError> {
    let reach = reach();
    let (at, error) = reach.get(url)?.unreached.as_ref()?;
    (at.elapsed() < UNREACHED_FOR).then(|| error.clone())
}

/// Whether this process heard from the server a moment ago.
pub fn answered_lately(url: &str) -> bool {
    (reach().get(url))
        .and_then(|r| r.answered)
        .is_some_and(|at| at.elapsed() < ANSWERED_FOR)
}

fn note_answer(url: &str) {
    let mut reach = reach();
    let of = reach.entry(url.to_string()).or_default();
    of.unreached = None;
    of.answered = Some(Instant::now());
}

fn note_unreached(url: &str, error: &JigError) {
    let mut reach = reach();
    let of = reach.entry(url.to_string()).or_default();
    of.unreached = Some((Instant::now(), error.clone()));
    of.answered = None;
}

/// Forgets which servers could not be reached: a person asks to try again (`jig sync`).
pub fn forget_unreachable() {
    for of in reach().values_mut() {
        of.unreached = None;
    }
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

    /// A remote over a client made by a test.
    #[cfg(test)]
    pub(crate) fn of(client: Client, url: &str, dir: &Path) -> Remote {
        Remote {
            client,
            url: url.to_string(),
            dir: dir.to_path_buf(),
        }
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
        if let Some(error) = still_unreached(&self.url) {
            return Err(error);
        }
        let got = self.client.get_if(path, etag, limit);
        match &got {
            Ok(_) => note_answer(&self.url),
            Err(e) if e.details["reason"] == UNREACHABLE => note_unreached(&self.url, e),
            Err(_) => {}
        }
        got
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
    ///
    /// What only reads is tried once while no connection can be opened, and for [`UNREACHED_FOR`]
    /// after that it fails without trying; any answer of the server ends it.
    pub fn request(&self, id: &str, op: &str, args: &Value) -> Result<Value> {
        let reads = only_reads(op);
        if reads && let Some(error) = still_unreached(&self.url) {
            return Err(error);
        }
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
                    note_answer(&self.url);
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
            let unreached = (last.as_ref().err())
                .filter(|e| e.details["reason"] == UNREACHABLE && wait.until().is_none());
            if let Some(error) = unreached
                && (!more || (reads && !answered_lately(&self.url)))
            {
                note_unreached(&self.url, error);
                return last;
            }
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

    #[test]
    fn a_port_is_not_written_with_a_colon_in_a_directory_of_windows() {
        assert_eq!(dir_name("a.dev:7443", true), "a.dev+7443");
        assert_eq!(dir_name("a.dev:7443", false), "a.dev:7443");
    }

    use super::*;

    #[test]
    fn a_server_that_could_not_be_reached_is_let_be_until_it_answers_or_is_forgotten() {
        let url = "https://unreached.test";
        let error = JigError::new(ErrorCode::Io, "no route");
        assert!(still_unreached(url).is_none());
        note_unreached(url, &error);
        assert_eq!(still_unreached(url).unwrap().message, "no route");
        note_answer(url);
        assert!(still_unreached(url).is_none() && answered_lately(url));
        note_unreached(url, &error);
        assert!(!answered_lately(url));
        forget_unreachable();
        assert!(still_unreached(url).is_none());
        assert!(only_reads("trunk_records") && !only_reads("land") && !only_reads("blob_put"));
    }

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
