//! Talking to `jigd`: connection, retries with the same request id, auto-start.

use jig_fs::os::CommandExt;
use jig_fs::os::UnixStream;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use jig_runner::remote::{Remote, forget_local_reasons};
use jig_runner::retry;
use serde_json::{Value, json};

use crate::service::Turn;
use jig_types::lang::{self, Lang};
use jig_types::{msg, tr};

// lang:begin

/// The file that marks a jig home as the one of a server's clones, with the server's URL.
pub const SERVER_FILE: &str = "server.url";
/// After this long with nobody connected, the `jigd` of a server's clones stops.
pub(crate) const IDLE_EXIT_S: &str = jig_types::CLONE_IDLE_EXIT_S;
/// How many times a request is sent before giving up.
const ATTEMPTS: u32 = 6;
/// How long to wait for a freshly started `jigd` to listen.
const START_WAIT: Duration = Duration::from_secs(15);
/// How long to go on waiting once the `jigd` just started has failed.
const EXITED_WAIT: Duration = Duration::from_secs(2);

/// A connection target and the policy for starting the server.
pub struct Client {
    /// The socket path.
    pub socket: PathBuf,
    /// The jig home (passed to `jigd --home`).
    pub home: PathBuf,
    /// Start `jigd` when the socket does not answer.
    pub autostart: bool,
    /// Another machine's server, over HTTPS, instead of the socket (`--server`, `JIG_REMOTE`).
    pub remote: Option<Remote>,
    /// With `--server` written and served by the copy here: that server's session and address.
    pub upstream: Option<(PathBuf, String)>,
}

/// Why a request got no response from the server.
#[derive(Debug)]
pub struct Unavailable(pub String);

/// An attempt without an answer.
struct Failed {
    why: String,
    /// `why` in Spanish: what is written down about it must not depend on who asked.
    kept: String,
    /// The connection was open and was lost: a server that restarts.
    dropped: bool,
    /// The wait for the server was already made: asking again only repeats it.
    last: bool,
}

impl Failed {
    fn unreached(why: impl Fn() -> String) -> Failed {
        let (why, kept) = both(why);
        Failed {
            why,
            kept,
            dropped: false,
            last: false,
        }
    }

    fn dropped(why: impl Fn() -> String) -> Failed {
        Failed {
            dropped: true,
            ..Failed::unreached(why)
        }
    }
}

/// `text` as it is said now, and in Spanish.
pub(crate) fn both(text: impl Fn() -> String) -> (String, String) {
    let kept = {
        let _spanish = lang::enter(Some(Lang::Es));
        text()
    };
    (text(), kept)
}

/// A server's refusal of this machine's session, said with the server, the project and what to do.
fn readable(mut reply: Value, url: &str, project: Option<&str>) -> Value {
    let scope = reply["error"]["details"]["reason"] == "scope";
    // A scope of the project itself: not said whether it exists or the account does not reach it.
    let unreached = project.filter(|p| {
        // The server names the project as it is stored, which may be another casing of `p`.
        let prefix = format!("project:{p}:");
        scope
            && reply["error"]["details"]["needed"]
                .as_str()
                .and_then(|n| n.get(..prefix.len()))
                .is_some_and(|n| n.eq_ignore_ascii_case(&prefix))
    });
    if let Some(details) = reply.pointer_mut("/error/details") {
        forget_local_reasons(details);
    }
    let error = &reply["error"];
    if reply["ok"] == true || !(error["code"] == "Unauthenticated" || scope) {
        return reply;
    }
    let what = project.map_or_else(String::new, |p| tr!(es: " en {p}", en: " in {p}"));
    let message = tr!(es: "{url} no deja a esta máquina trabajar{what} ({}): la sesión caducó, se revocó o no tiene permiso. Entra de nuevo con jig login {url} y repite; nada de lo tuyo se ha borrado", en: "{url} does not let this machine work{what} ({}): the session expired, was revoked or has no permission. Sign in again with jig login {url} and retry; nothing of yours was deleted",
        error["message"].as_str().unwrap_or(msg!(es: "no autenticado", en: "not authenticated").get())
    );
    let message = match unreached {
        Some(p) => {
            tr!(es: "no existe el proyecto {p} en {} o tu cuenta no tiene acceso; si es nuevo, créalo antes en la web", en: "project {p} does not exist at {} or your account has no access; if it is new, create it on the web first",
                url.trim_start_matches("https://")
            )
        }
        None => message,
    };
    // Which of the two refusals it was, as data: the message alone says it only in words.
    let cause = if scope { "scope" } else { "unauthenticated" };
    reply["error"] = json!({"code": "Forbidden", "message": message,
        "details": {"reason": "access", "cause": cause}});
    reply
}

/// The line of one request to `jigd`, in the language of this client.
fn request_line(id: &str, op: &str, args: &Value) -> String {
    let mut request = json!({"id": id, "op": op, "args": args});
    jig_types::lang::stamp(&mut request);
    format!("{request}\n")
}

/// A new request id, unique per invocation.
pub fn new_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "jig-{}-{nanos:x}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

impl Client {
    /// Sends one request (retrying with the same `id`) and returns the response object.
    pub fn call(&self, id: &str, op: &str, args: Value) -> Result<Value, Unavailable> {
        let Some((dir, url)) = &self.upstream else {
            return self.call_here(id, op, args);
        };
        // What the copy of this machine cannot do, for having only a copy or none of that project,
        // is asked of the server that `--server` names.
        let here = args["project"]
            .as_str()
            .is_none_or(|p| crate::clone_cmd::cloned(dir, Some(p)));
        if here {
            let reply = self.call_here(id, op, args.clone())?;
            if reply["error"]["details"]["reason"] != "server_only" {
                return Ok(reply);
            }
        }
        let remote = Remote::open(dir, url).map_err(|e| Unavailable(e.message))?;
        let server = Client {
            socket: self.socket.clone(),
            home: self.home.clone(),
            autostart: false,
            remote: Some(remote),
            upstream: None,
        };
        server.call_here(id, op, args)
    }

    fn call_here(&self, id: &str, op: &str, args: Value) -> Result<Value, Unavailable> {
        if let Some(remote) = &self.remote {
            // Working folders are on this machine: a server never makes one for a remote client.
            if matches!(op, "start" | "child") {
                let project = args["project"]
                    .as_str()
                    .unwrap_or(msg!(es: "<proyecto>", en: "<project>").get());
                return Err(Unavailable(
                    tr!(es: "{op} trabaja en una carpeta de este equipo: clona antes el proyecto con jig clone {}/{project} y repite este comando", en: "{op} works on a folder of this computer: clone the project first with jig clone {}/{project} and run this command again",
                        remote.url()
                    ),
                ));
            }
            let project = args["project"].as_str();
            return match remote.request(id, op, &args) {
                Ok(reply) => Ok(readable(reply, remote.url(), project)),
                Err(e) if e.details["reason"] == "login_revoked" => Ok(readable(
                    json!({"ok": false, "error": {"code": "Unauthenticated", "message": e.message}}),
                    remote.url(),
                    project,
                )),
                Err(e) => Err(Unavailable(
                    tr!(es: "no hay respuesta de {}: {}. Esto necesita conexión: vuelve a intentarlo cuando la haya", en: "no answer from {}: {}. This needs a connection: try again when you have one",
                        remote.url(),
                        e.message
                    ),
                )),
            };
        }
        let line = request_line(id, op, &args);
        let mut attempt = 0u32;
        // Set once `jigd` shows it is restarting: then it is waited for much longer.
        let mut wait = retry::Wait::default();
        loop {
            attempt += 1;
            let mut grace = None;
            let mut last = false;
            let (outcome, hint, restarting) = match self.try_once(&line) {
                Ok(response) => match retry::shutting_down(&response) {
                    Some(hint) => {
                        grace = retry::grace(&response);
                        (Ok(response), Some(hint), true)
                    }
                    None => {
                        // The server is there: hand over the stumbles it could not see (see `cuts_local`).
                        crate::cuts_local::flush(self);
                        return Ok(response);
                    }
                },
                Err(e) => {
                    last = e.last;
                    (Err((e.why, e.kept)), None, e.dropped)
                }
            };
            if restarting && let Some(budget) = wait.restarting(grace) {
                let word = msg!(es: "Esperando", en: "Waiting").get();
                crate::err(&crate::style::head(
                    crate::style::good(word),
                    &tr!(es: "jigd se está reiniciando: se repite la petición hasta {} s (JIG_RETRY_S)", en: "jigd is restarting: the request is repeated for up to {} s (JIG_RETRY_S)",
                        budget.as_secs()
                    ),
                ));
            }
            let (pause, more) = match wait.until() {
                Some(until) => {
                    let pause = retry::pause(attempt, hint);
                    (pause, Instant::now() + pause < until)
                }
                None => (
                    jig_runner::remote::pause_after(op, attempt),
                    attempt < jig_runner::remote::attempts_of(op).min(ATTEMPTS),
                ),
            };
            // During a restart the server's own budget rules.
            if !more || (last && wait.until().is_none()) {
                return outcome.map_err(|(why, kept)| {
                    crate::cuts_local::record(&self.home, op, &args, "Unavailable", &kept);
                    Unavailable(why)
                });
            }
            std::thread::sleep(pause);
        }
    }

    /// One attempt, no retries and no bookkeeping: for what the client sends about itself.
    pub fn call_once(&self, id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.try_once(&request_line(id, op, &args))
            .map_err(|e| e.why)
    }

    fn try_once(&self, line: &str) -> Result<Value, Failed> {
        let stream = self.connect()?;
        // `&UnixStream` writes and reads: one descriptor for the connection, not two.
        let mut writer = &stream;
        writer
            .write_all(line.as_bytes())
            .map_err(|e| Failed::dropped(|| tr!(es: "no se pudo enviar la petición: {e}", en: "could not send the request: {e}")))?;
        let mut reply = String::new();
        let n = BufReader::new(&stream).read_line(&mut reply).map_err(|e| {
            Failed::dropped(
                || tr!(es: "se perdió la conexión: {e}", en: "the connection was lost: {e}"),
            )
        })?;
        if n == 0 {
            return Err(Failed::dropped(|| {
                msg!(es: "jigd cerró la conexión sin responder", en: "jigd closed the connection without answering").get().into()
            }));
        }
        // Half a line is what a server that ended while answering leaves.
        let response: Value = serde_json::from_str(&reply).map_err(|e| {
            Failed::dropped(|| tr!(es: "respuesta ilegible: {e}", en: "unreadable answer: {e}"))
        })?;
        // A refusal at the door (too many connections) has no request id: try again shortly.
        if response["id"].is_null() && response["error"]["code"] == "Busy" {
            return Err(Failed::unreached(|| {
                response["error"]["message"]
                    .as_str()
                    .unwrap_or(msg!(es: "jigd está ocupado", en: "jigd is busy").get())
                    .to_string()
            }));
        }
        Ok(response)
    }

    fn connect(&self) -> Result<UnixStream, Failed> {
        // Here, so that no command can leave it out.
        if !crate::discover::known_home(&self.home) {
            return Err(Failed::unreached(|| {
                crate::discover::unknown_home(&self.home)
            }));
        }
        jig_fs::check_socket_len(&self.socket)
            .map_err(|why| Failed::unreached(move || why.clone()))?;
        // Before connecting: what stops is started again below.
        if self.autostart {
            crate::stale::replace_older(self);
        }
        jig_fs::trusted_socket(&self.socket).map_err(|e| Failed::unreached(|| e.to_string()))?;
        match jig_fs::connect_socket(&self.socket) {
            Ok(s) => Ok(s),
            Err(first) => {
                if !self.autostart {
                    return Err(Failed::unreached(|| {
                        tr!(es: "jigd no responde en {} ({first})", en: "jigd does not answer at {} ({first})",
                            self.socket.display()
                        )
                    }));
                }
                // Nor over a restore cut short: before anything is written in the home.
                if jig_store::check_unfinished_restore(&self.home).is_err() {
                    let (why, kept) = both(|| {
                        jig_store::check_unfinished_restore(&self.home)
                            .err()
                            .map(|e| e.message)
                            .unwrap_or_default()
                    });
                    return Err(Failed {
                        why,
                        kept,
                        dropped: false,
                        last: true,
                    });
                }
                // Not while `jig service` works, nor over the service of this home.
                let reach = || jig_fs::connect_socket(&self.socket).ok();
                let _starting = match crate::service::turn_to_start(&self.home, &self.socket, reach)
                {
                    Turn::Reached(s) => return Ok(s),
                    Turn::Start(lock) => lock,
                    Turn::Refused(why, kept) => {
                        return Err(Failed {
                            why,
                            kept,
                            dropped: false,
                            last: true,
                        });
                    }
                };
                let mut server = self.start_server()?;
                let started = Instant::now();
                let mut gone: Option<Instant> = None;
                loop {
                    match jig_fs::connect_socket(&self.socket) {
                        Ok(s) => return Ok(s),
                        Err(e) => {
                            // It may have lost the race to another `jigd`, which needs a moment.
                            if gone.is_none()
                                && server
                                    .try_wait()
                                    .is_ok_and(|s| s.is_some_and(|s| !s.success()))
                            {
                                gone = Some(Instant::now());
                            }
                            if started.elapsed() > START_WAIT
                                || gone.is_some_and(|t| t.elapsed() > EXITED_WAIT)
                            {
                                return Err(Failed::unreached(|| self.not_started(&e)));
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
        }
    }

    /// Why the `jigd` just started is not listening: what it said last, and where to read the rest.
    fn not_started(&self, error: &std::io::Error) -> String {
        let log = self.home.join("jigd.err");
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let said = said.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
        // The new one found the home taken: a `jigd` lives that does not answer.
        // What `jigd` wrote of a full disk, or the system's own words.
        let full = both(|| jig_types::JigError::disk_full().message).1;
        if said.contains(&full) || said.contains("(os error 28)") {
            // lang:begin
            return tr!(es: "no queda sitio en el disco de {}: jigd no pudo arrancar. No se ha perdido nada: libera espacio y repite", en: "the disk of {} is full: jigd could not start. Nothing was lost: free some space and try again", self.home.display());
            // lang:end
        }
        // lang:end
        if said.contains("ya hay un jigd usando") {
            // lang:begin
            return tr!(es: "el servidor no responde en su socket {} ({error}), aunque hay un jigd vivo usando {}. Siguiente paso: espera unos segundos y repite; si sigue igual, termina ese proceso jigd (jig service status) y repite", en: "the server does not answer on its socket {} ({error}), although a jigd is alive using {}. Next step: wait a few seconds and retry; if it goes on, end that jigd process (jig service status) and retry",
                self.socket.display(),
                self.home.display()
            );
        }
        tr!(es: "jigd no arrancó en {} ({error}). {said} Detalle en {}", en: "jigd did not start at {} ({error}). {said} Details in {}",
            self.socket.display(),
            log.display()
        )
    }

    fn start_server(&self) -> Result<std::process::Child, Failed> {
        let said = |why: String| Failed::unreached(move || why.clone());
        let failed = |e: std::io::Error| said(jig_types::JigError::from(e).message);
        jig_fs::check_home_mount(&self.home).map_err(said)?;
        std::fs::create_dir_all(&self.home).map_err(failed)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.join("jigd.err"))
            .map_err(failed)?;
        // The server outlives this client and serves every agent: it gets a clean environment, not
        // this agent's (whose secrets the project commands it runs would then see).
        let kept: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| {
                k.to_str().is_some_and(|k| {
                    [
                        "PATH",
                        "HOME",
                        "LANG",
                        "TMPDIR",
                        "USER",
                        "JIG_WORK",
                        "JIG_DIE_WITH_PID",
                    ]
                    .contains(&k)
                        || k.starts_with("LC_")
                        || (cfg!(windows) && WINDOWS_ENV.iter().any(|w| k.eq_ignore_ascii_case(w)))
                })
            })
            .collect();
        let mut command = Command::new(jigd_path());
        command.env_clear().envs(kept);
        // The home of a server's clones: its folders live inside, and nothing keeps it running.
        if self.home.join(SERVER_FILE).is_file() {
            for name in ["JIG_TOKEN_FILE", "JIG_CA_FILE"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
            command
                .env_remove("JIG_WORK")
                .arg("--work")
                .arg(self.home.join("work"))
                .arg("--idle-exit")
                .arg(IDLE_EXIT_S);
        }
        command
            .arg("--home")
            .arg(&self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .map_err(|e| Failed::unreached(|| tr!(es: "no se pudo iniciar jigd ({}): {e}", en: "could not start jigd ({}): {e}", jigd_path().display())))
    }
}

/// What a program needs of its environment to run on Windows.
const WINDOWS_ENV: [&str; 10] = [
    "SystemRoot",
    "SystemDrive",
    "ComSpec",
    "PATHEXT",
    "USERPROFILE",
    "USERNAME",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

/// Where the `jigd` binary is: `JIG_JIGD`, next to `jig`, or on `PATH`.
pub(crate) fn jigd_path() -> PathBuf {
    if let Some(p) = std::env::var_os("JIG_JIGD").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe().and_then(jig_fs::canonicalize)
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(format!("jigd{}", std::env::consts::EXE_SUFFIX));
        if sibling.is_file() {
            return sibling;
        }
    }
    Path::new("jigd").to_path_buf()
}

// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_out_of_scope_is_not_said_to_exist_or_not() {
        let refusal = |needed: &str| {
            json!({"ok": false, "error": {"code": "Forbidden", "message": "m",
                   "details": {"reason": "scope", "needed": needed}}})
        };
        let said = readable(refusal("project:p:land"), "https://a.dev", Some("p"));
        assert_eq!(
            said["error"]["message"],
            "no existe el proyecto p en a.dev o tu cuenta no tiene acceso; si es nuevo, créalo antes en la web"
        );
        assert_eq!(said["error"]["code"], "Forbidden");
        // A scope of the whole server is not about the project.
        let other = readable(refusal("all:admin"), "https://a.dev", Some("p"));
        assert!(
            other["error"]["message"]
                .as_str()
                .unwrap()
                .contains("jig login")
        );
        assert_eq!(said["error"]["details"]["cause"], "scope");
        assert_eq!(other["error"]["details"]["cause"], "scope");
        assert_eq!(said["error"]["details"]["reason"], "access");
    }

    #[test]
    fn a_session_that_no_longer_counts_says_so_as_data() {
        let refusal = json!({"ok": false, "error": {"code": "Unauthenticated", "message": "m"}});
        let said = readable(refusal, "https://a.dev", Some("p"));
        assert_eq!(said["error"]["code"], "Forbidden");
        assert_eq!(said["error"]["details"]["reason"], "access");
        assert_eq!(said["error"]["details"]["cause"], "unauthenticated");
    }
}
