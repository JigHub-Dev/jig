//! Talking to `jigd`: connection, retries with the same request id, auto-start.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use jig_runner::remote::{Remote, forget_local_reasons};
use serde_json::{Value, json};

/// The file that marks a jig home as the one of a server's clones, with the server's URL.
pub const SERVER_FILE: &str = "server.url";
/// After this long with nobody connected, the `jigd` of a server's clones stops.
const IDLE_EXIT_S: &str = "900";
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
}

/// Why a request got no response from the server.
#[derive(Debug)]
pub struct Unavailable(pub String);

/// A server's refusal of this machine's session, said with the server, the project and what to do.
fn readable(mut reply: Value, url: &str, project: Option<&str>) -> Value {
    let scope = reply["error"]["details"]["reason"] == "scope";
    // A scope of the project itself: not said whether it exists or the account does not reach it.
    let unreached = project.filter(|p| {
        scope
            && reply["error"]["details"]["needed"]
                .as_str()
                .is_some_and(|n| n.starts_with(&format!("project:{p}:")))
    });
    if let Some(details) = reply.pointer_mut("/error/details") {
        forget_local_reasons(details);
    }
    let error = &reply["error"];
    if reply["ok"] == true || !(error["code"] == "Unauthenticated" || scope) {
        return reply;
    }
    let what = project.map_or_else(String::new, |p| format!(" en {p}"));
    let message = format!(
        "{url} no deja a esta máquina trabajar{what} ({}): la sesión caducó, se revocó o no tiene permiso. Entra de nuevo con jig login {url} y repite; nada de lo tuyo se ha borrado",
        error["message"].as_str().unwrap_or("no autenticado")
    );
    let message = match unreached {
        Some(p) => format!(
            "no existe el proyecto {p} en {} o tu cuenta no tiene acceso; si es nuevo, créalo antes en la web",
            url.trim_start_matches("https://")
        ),
        None => message,
    };
    reply["error"] =
        json!({"code": "Forbidden", "message": message, "details": {"reason": "access"}});
    reply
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
        if let Some(remote) = &self.remote {
            // Working folders are on this machine: a server never makes one for a remote client.
            if matches!(op, "start" | "child") {
                let project = args["project"].as_str().unwrap_or("<proyecto>");
                return Err(Unavailable(format!(
                    "{op} trabaja en una carpeta de este equipo: clona antes el proyecto con jig clone {}/{project} y repite este comando",
                    remote.url()
                )));
            }
            let project = args["project"].as_str();
            return match remote.request_renewing(id, op, &args) {
                Ok(reply) => Ok(readable(reply, remote.url(), project)),
                Err(e) if e.details["reason"] == "login_revoked" => Ok(readable(
                    json!({"ok": false, "error": {"code": "Unauthenticated", "message": e.message}}),
                    remote.url(),
                    project,
                )),
                Err(e) => Err(Unavailable(format!(
                    "no hay respuesta de {}: {}. Vuelve a intentarlo cuando haya conexión",
                    remote.url(),
                    e.message
                ))),
            };
        }
        let line = format!("{}\n", json!({"id": id, "op": op, "args": &args}));
        let mut last = String::from("sin respuesta");
        let attempts = jig_runner::remote::attempts_of(op).min(ATTEMPTS);
        for attempt in 0..attempts {
            match self.try_once(&line) {
                Ok(response) => {
                    // The server is there: hand over the stumbles it could not see (see `cuts_local`).
                    crate::cuts_local::flush(self);
                    return Ok(response);
                }
                Err(e) => last = e,
            }
            if attempt + 1 < attempts {
                std::thread::sleep(jig_runner::remote::pause_after(op, attempt + 1));
            }
        }
        crate::cuts_local::record(&self.home, op, &args, "Unavailable", &last);
        Err(Unavailable(last))
    }

    /// One attempt, no retries and no bookkeeping: for what the client sends about itself.
    pub fn call_once(&self, id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.try_once(&format!("{}\n", json!({"id": id, "op": op, "args": args})))
    }

    fn try_once(&self, line: &str) -> Result<Value, String> {
        let stream = self.connect()?;
        // `&UnixStream` writes and reads: one descriptor for the connection, not two.
        let mut writer = &stream;
        writer
            .write_all(line.as_bytes())
            .map_err(|e| format!("no se pudo enviar la petición: {e}"))?;
        let mut reply = String::new();
        let n = BufReader::new(&stream)
            .read_line(&mut reply)
            .map_err(|e| format!("se perdió la conexión: {e}"))?;
        if n == 0 {
            return Err("jigd cerró la conexión sin responder".into());
        }
        let response: Value =
            serde_json::from_str(&reply).map_err(|e| format!("respuesta ilegible: {e}"))?;
        // A refusal at the door (too many connections) has no request id: try again shortly.
        if response["id"].is_null() && response["error"]["code"] == "Busy" {
            return Err(response["error"]["message"]
                .as_str()
                .unwrap_or("jigd está ocupado")
                .to_string());
        }
        Ok(response)
    }

    fn connect(&self) -> Result<UnixStream, String> {
        // Here, so that no command can leave it out.
        if !crate::discover::known_home(&self.home) {
            return Err(crate::discover::unknown_home(&self.home));
        }
        jig_fs::check_socket_len(&self.socket)?;
        jig_fs::trusted_socket(&self.socket).map_err(|e| e.to_string())?;
        match jig_fs::connect_socket(&self.socket) {
            Ok(s) => Ok(s),
            Err(first) => {
                if !self.autostart {
                    return Err(format!(
                        "jigd no responde en {} ({first})",
                        self.socket.display()
                    ));
                }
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
                                return Err(self.not_started(&e));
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
        format!(
            "jigd no arrancó en {} ({error}). {said} Detalle en {}",
            self.socket.display(),
            log.display()
        )
    }

    fn start_server(&self) -> Result<std::process::Child, String> {
        std::fs::create_dir_all(&self.home).map_err(|e| e.to_string())?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.join("jigd.err"))
            .map_err(|e| e.to_string())?;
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
            .map_err(|e| format!("no se pudo iniciar jigd ({}): {e}", jigd_path().display()))
    }
}

/// Where the `jigd` binary is: `JIG_JIGD`, next to `jig`, or on `PATH`.
fn jigd_path() -> PathBuf {
    if let Some(p) = std::env::var_os("JIG_JIGD").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize)
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("jigd");
        if sibling.is_file() {
            return sibling;
        }
    }
    Path::new("jigd").to_path_buf()
}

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
    }
}
