//! `jig service install|uninstall|status|print`: runs `jigd` as a service of the machine.
//!
//! macOS: a LaunchAgent (`~/Library/LaunchAgents/<label>.plist`, label `dev.jig.jigd` by default) with
//! `RunAtLoad` and `KeepAlive`, loaded with `launchctl bootstrap gui/<uid>`.
//! Linux: a systemd unit, of the user (`~/.config/systemd/user/jigd.service`, with `--linger` it also
//! starts at boot without a login) or of the system (`--system`, `/etc/systemd/system/jigd.service`,
//! run as `--run-as USER`), with `Restart=always`.
//!
//! The service writes its output to `<home>/jigd.out` and `<home>/jigd.err`, the files the manual
//! start and the client's auto-start already use. The unit text is built by pure functions
//! ([`render_plist`], [`render_unit`]) so it can be checked without touching the machine.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{App, EXIT_OTHER, EXIT_USAGE, err, out, style};
use jig_types::{msg, tr};

// lang:begin

/// Label of the LaunchAgent and name of the systemd unit when `--label` is not given.
pub const DEFAULT_MAC_LABEL: &str = "dev.jig.jigd";
/// See [`DEFAULT_MAC_LABEL`].
pub const DEFAULT_LINUX_UNIT: &str = "jigd";
/// How long `install` waits for the service to answer.
const START_WAIT: Duration = Duration::from_secs(20);
/// How long to wait for the job booted out to be gone (the plist gives `jigd` 45 s to end).
const STOP_WAIT: Duration = Duration::from_secs(60);
/// How many times `launchctl bootstrap` is tried while launchd answers error 5.
const BOOTSTRAP_TRIES: u32 = 6;
/// How long a command waits for the `jigd` of an installed service before giving up
/// (`JIG_SERVICE_WAIT_S` changes it).
const SERVICE_WAIT: Duration = Duration::from_secs(30);
/// The longest a command waits while `jig service` (or another command starting `jigd`) works.
const BUSY_WAIT: Duration = Duration::from_secs(180);
/// The file of the home locked while the service is changed or a `jigd` is started on demand.
const LOCK_FILE: &str = "service.lock";

/// The options of `jig service`.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct ServiceOpts {
    /// `--label`: LaunchAgent label or systemd unit name.
    pub label: Option<String>,
    /// `--system`: a system unit (Linux) instead of a user one.
    pub system: bool,
    /// `--work`: folder of the working folders (default `JIG_WORK` or `~/jig-work`).
    pub work: Option<String>,
    /// `--bin`: path of `jigd` (default: next to `jig`).
    pub bin: Option<String>,
    /// `--dash`: also turn the board on at this port (it serves `/healthz`).
    pub dash: Option<u16>,
    /// `--no-start`: write the file but neither load nor start it.
    pub no_start: bool,
    /// `--takeover`: stop a `jigd` that serves this home and is not the service's.
    pub takeover: bool,
    /// `--unit-dir`: where to write the file (default: the system's place for it).
    pub unit_dir: Option<String>,
    /// `--linger`: let the user unit start at boot without a login (`loginctl enable-linger`).
    pub linger: bool,
    /// `--run-as`: the user a system unit runs as (default: the current one).
    pub run_as: Option<String>,
}

/// Everything the unit text depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// Label or unit name.
    pub label: String,
    /// The `jigd` binary.
    pub bin: PathBuf,
    /// The jig home.
    pub home: PathBuf,
    /// The folder of the working folders.
    pub work: PathBuf,
    /// The board's port, when it is on.
    pub dash: Option<u16>,
    /// `PATH` of the server (the commands of the projects run with it).
    pub path_env: String,
    /// `LANG`, when set.
    pub lang: Option<String>,
    /// The user's home directory (the working directory of the service).
    pub user_home: PathBuf,
    /// The user a system unit runs as.
    pub run_as: Option<String>,
    /// A system unit (as opposed to a user one).
    pub system: bool,
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn args_of(spec: &Spec) -> Vec<String> {
    let mut a = vec![
        spec.bin.to_string_lossy().into_owned(),
        "--home".into(),
        spec.home.to_string_lossy().into_owned(),
        "--work".into(),
        spec.work.to_string_lossy().into_owned(),
    ];
    if let Some(p) = spec.dash {
        a.push("--dash".into());
        a.push(p.to_string());
    }
    a
}

/// Open files the service may hold. launchd gives a service 256, and a server for many agents at once ran
/// out of them ("Too many open files"); `jigd` also raises its own soft limit up to this at start.
pub const NOFILE_LIMIT: u32 = 10_240;

/// The LaunchAgent property list.
pub fn render_plist(spec: &Spec) -> String {
    let args: String = args_of(spec)
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml(a)))
        .collect();
    let lang = spec.lang.as_deref().map_or(String::new(), |l| {
        format!(
            "        <key>LANG</key>\n        <string>{}</string>\n",
            xml(l)
        )
    });
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>WorkingDirectory</key>
    <string>{cwd}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
{lang}    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ExitTimeOut</key>
    <integer>45</integer>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{nofile}</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{nofile}</integer>
    </dict>
    <key>StandardOutPath</key>
    <string>{out}</string>
    <key>StandardErrorPath</key>
    <string>{err}</string>
</dict>
</plist>
"#,
        label = xml(&spec.label),
        nofile = NOFILE_LIMIT,
        cwd = xml(&spec.user_home.to_string_lossy()),
        path = xml(&spec.path_env),
        out = xml(&spec.home.join("jigd.out").to_string_lossy()),
        err = xml(&spec.home.join("jigd.err").to_string_lossy()),
    )
}

/// A word of a systemd command line: quoted when it has spaces or quotes, `%` doubled.
fn sd_word(s: &str) -> String {
    let s = s.replace('%', "%%");
    if s.is_empty() || s.contains([' ', '\t', '"', '\'', '\\']) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

/// The systemd unit.
pub fn render_unit(spec: &Spec) -> String {
    let exec: Vec<String> = args_of(spec).iter().map(|a| sd_word(a)).collect();
    let user = match (&spec.run_as, spec.system) {
        (Some(u), true) => format!("User={u}\n"),
        _ => String::new(),
    };
    let lang = spec.lang.as_deref().map_or(String::new(), |l| {
        format!("Environment={}\n", sd_word(&format!("LANG={l}")))
    });
    format!(
        "[Unit]
Description=jig server (jigd)
Documentation=https://github.com/jighub-dev/jig

[Service]
Type=simple
{user}ExecStart={exec}
WorkingDirectory={cwd}
Environment={path}
{lang}Restart=always
RestartSec=5
KillSignal=SIGTERM
TimeoutStopSec=45
LimitNOFILE={nofile}
StandardOutput=append:{out}
StandardError=append:{err}

[Install]
WantedBy={wanted}
",
        exec = exec.join(" "),
        nofile = NOFILE_LIMIT,
        cwd = sd_word(&spec.user_home.to_string_lossy()),
        path = sd_word(&format!("PATH={}", spec.path_env)),
        out = spec.home.join("jigd.out").display(),
        err = spec.home.join("jigd.err").display(),
        wanted = if spec.system {
            "multi-user.target"
        } else {
            "default.target"
        },
    )
}

fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 100
        && l.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@'))
}

fn path_with_defaults(home: &Path) -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    // Only directories that exist, once each, and none of the session-private ones a harness puts
    // in front of `PATH` (a service outlives the session that installed it).
    let mut parts: Vec<String> = Vec::new();
    for p in current.split(':') {
        if !p.is_empty()
            && !p.contains("/.claude/")
            && Path::new(p).is_dir()
            && !parts.iter().any(|q| q == p)
        {
            parts.push(p.to_string());
        }
    }
    let extra = [
        home.join(".cargo/bin").to_string_lossy().into_owned(),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ];
    for e in extra {
        if !parts.contains(&e) {
            parts.push(e);
        }
    }
    parts.join(":")
}

fn cmd_out(program: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(program)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Runs a control command; `Ok(stdout)` or `Err(stderr or stdout)`.
fn run_ctl(program: &str, args: &[&str]) -> Result<String, String> {
    match Command::new(program).args(args).output() {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Ok(o) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stderr),
                String::from_utf8_lossy(&o.stdout)
            );
            Err(text.trim().to_string())
        }
        Err(e) => {
            Err(tr!(es: "no se pudo ejecutar {program}: {e}", en: "could not run {program}: {e}"))
        }
    }
}

/// The pid of the `jigd` that answers on `socket`, when one does (a short, single attempt).
pub fn ping(socket: &Path) -> Option<u32> {
    running(socket)?["pid"].as_u64().map(|p| p as u32)
}

/// What the `jigd` that answers on `socket` says of itself: its `pid`, `version` and `built_from`.
pub(crate) fn running(socket: &Path) -> Option<Value> {
    let stream = jig_fs::connect_socket(socket).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .ok()?;
    let mut writer = stream.try_clone().ok()?;
    writer
        .write_all(b"{\"id\":\"jig-service-ping\",\"op\":\"ping\",\"args\":{}}\n")
        .ok()?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok()?;
    let mut v: Value = serde_json::from_str(&reply).ok()?;
    let result = v["result"].take();
    result.is_object().then_some(result)
}

fn wait_for_ping(socket: &Path, limit: Duration) -> Option<u32> {
    let started = Instant::now();
    loop {
        if let Some(pid) = ping(socket) {
            return Some(pid);
        }
        if started.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn wait_for_silence(socket: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    while ping(socket).is_some() {
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// The tail of `jigd.err`, to show why a service did not come up.
fn err_tail(home: &Path) -> String {
    let text = std::fs::read_to_string(home.join("jigd.err")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// The lock of `home`, taken now; `Ok(None)` when somebody else holds it.
fn try_home_lock(home: &Path) -> std::io::Result<Option<File>> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join(LOCK_FILE))?;
    Ok(jig_fs::try_lock_exclusive(&file)?.then_some(file))
}

/// Held by `jig service` while it changes the service of `home`: meanwhile no command starts a
/// `jigd` of its own.
fn service_lock(home: &Path) -> Result<File, String> {
    std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let started = Instant::now();
    loop {
        let taken = try_home_lock(home)
            .map_err(|e| tr!(es: "no pude tomar {}: {e}", en: "could not take {}: {e}", home.join(LOCK_FILE).display()))?;
        if let Some(lock) = taken {
            return Ok(lock);
        }
        if started.elapsed() >= STOP_WAIT {
            return Err(
                tr!(es: "otra orden de jig service (o un jigd arrancando) sigue en marcha en {}. Siguiente paso: espera unos segundos y repite", en: "another jig service command (or a jigd starting) is still running on {}. Next step: wait a few seconds and retry",
                    home.display()
                ),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The name of the service file among `dirs` that runs a `jigd` for `home`.
fn unit_serving(home: &Path, dirs: &[PathBuf], mac: bool) -> Option<String> {
    let file = unit_file(home, dirs, mac)?;
    file.file_stem().map(|s| s.to_string_lossy().into_owned())
}

/// The service file among `dirs` that runs a `jigd` for `home`.
fn unit_file(home: &Path, dirs: &[PathBuf], mac: bool) -> Option<PathBuf> {
    let mut homes = vec![std::path::absolute(home).unwrap_or_else(|_| home.to_path_buf())];
    if let Ok(real) = jig_fs::canonicalize(home) {
        homes.push(real);
    }
    let needles: Vec<String> = homes
        .iter()
        .map(|h| {
            let h = h.to_string_lossy();
            if mac {
                format!(
                    "<string>--home</string>\n        <string>{}</string>",
                    xml(&h)
                )
            } else {
                format!(" --home {} ", sd_word(&h))
            }
        })
        .collect();
    let extension = if mac { "plist" } else { "service" };
    for dir in dirs {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != extension) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if text.contains("jigd") && needles.iter().any(|n| text.contains(n.as_str())) {
                return Some(path);
            }
        }
    }
    None
}

/// Where the service files of this machine are.
fn unit_dirs() -> Vec<PathBuf> {
    let user = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        user.map(|h| h.join("Library/LaunchAgents"))
            .into_iter()
            .collect()
    } else {
        let mut dirs: Vec<PathBuf> = user
            .map(|h| h.join(".config/systemd/user"))
            .into_iter()
            .collect();
        dirs.push("/etc/systemd/system".into());
        dirs
    }
}

/// A service file of this machine that runs the `jigd` of a home.
struct Unit {
    /// LaunchAgent label or systemd unit name.
    label: String,
    path: PathBuf,
    /// A systemd unit of the system, not of the user.
    system: bool,
}

impl Unit {
    fn of(home: &Path) -> Option<Unit> {
        let path = unit_file(home, &unit_dirs(), cfg!(target_os = "macos"))?;
        let label = path.file_stem()?.to_string_lossy().into_owned();
        let system = path.starts_with("/etc/systemd/system");
        Some(Unit {
            label,
            path,
            system,
        })
    }

    fn file(&self) -> String {
        let name = self.path.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    fn systemctl(&self, args: &[&str]) -> Result<String, String> {
        let mut all: Vec<&str> = Vec::new();
        if !self.system {
            all.push("--user");
        }
        all.extend_from_slice(args);
        run_ctl("systemctl", &all)
    }

    /// The process the service manager runs for it; `None` when it has none.
    fn pid(&self) -> Option<u32> {
        if cfg!(target_os = "macos") {
            launchctl_state(&uid()?, &self.label)?.pid
        } else {
            let file = self.file();
            let said = self.systemctl(&["show", "-p", "MainPID", "--value", &file]);
            said.ok()?.parse().ok().filter(|p| *p != 0)
        }
    }

    /// The command that restarts it.
    fn restart_command(&self) -> String {
        if cfg!(target_os = "macos") {
            let uid = uid().unwrap_or_else(|| "$(id -u)".into());
            let domain = launchd_domain(&uid, &self.label);
            format!("launchctl kickstart -k {domain}/{}", self.label)
        } else if self.system {
            format!("sudo systemctl restart {}", self.file())
        } else {
            format!("systemctl --user restart {}", self.file())
        }
    }
}

/// How to restart the `jigd` with process id `pid` that serves `home`: the command of its service,
/// else ending the process, after which the next command starts the new one.
pub(crate) fn restart_hint(home: &Path, pid: u32) -> String {
    match Unit::of(home).filter(|u| !cfg!(windows) && u.pid() == Some(pid)) {
        Some(unit) => unit.restart_command(),
        None if cfg!(windows) => format!("taskkill /PID {pid} /F"),
        None => format!("kill {pid}"),
    }
}

/// Restarts the service that runs `jigd` for `home`, whatever its label: its file names this binary
/// and this home, and the service manager has it. `None` when there is no such service.
pub(crate) fn restart_managed(home: &Path, jigd: &Path) -> Result<Option<String>, String> {
    if cfg!(windows) {
        return Ok(None);
    }
    let Some(unit) = Unit::of(home) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&unit.path).unwrap_or_default();
    let real = jig_fs::canonicalize(jigd).unwrap_or_else(|_| jigd.to_path_buf());
    let named = [jigd, real.as_path()].iter().any(|p| {
        let p = p.to_string_lossy();
        text.contains(p.as_ref()) || text.contains(&xml(&p))
    });
    if !named {
        return Ok(None);
    }
    let _lock = service_lock(home)?;
    if cfg!(target_os = "macos") {
        let uid = uid().ok_or(
            msg!(es: "no pude averiguar el uid (id -u)", en: "could not find out the uid (id -u)")
                .get(),
        )?;
        if launchctl_state(&uid, &unit.label).is_none() {
            return Ok(None);
        }
        let target = format!("{}/{}", launchd_domain(&uid, &unit.label), unit.label);
        run_ctl("launchctl", &["kickstart", "-k", &target])?;
    } else {
        let file = unit.file();
        if unit.systemctl(&["is-active", &file]).is_err() {
            return Ok(None);
        }
        unit.systemctl(&["restart", &file])?;
    }
    Ok(Some(unit.label))
}

/// What a command that found nobody listening may do.
pub(crate) enum Turn<T> {
    /// Somebody listens now.
    Reached(T),
    /// Start `jigd`, keeping the lock (when it could be opened) until it answers.
    Start(Option<File>),
    /// Do not start one; why.
    Refused(String, String),
}

/// Waits while `jig service` works on `home`, and for the `jigd` of an installed service, so that
/// no command starts a loose one that would take the home from the service.
pub(crate) fn turn_to_start<T>(
    home: &Path,
    socket: &Path,
    reach: impl FnMut() -> Option<T>,
) -> Turn<T> {
    let limit = std::env::var("JIG_SERVICE_WAIT_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(SERVICE_WAIT, Duration::from_secs);
    let dirs = unit_dirs();
    let _ = std::fs::create_dir_all(home);
    let waited = wait_turn(
        reach,
        || try_home_lock(home),
        || unit_serving(home, &dirs, cfg!(target_os = "macos")),
        limit,
        BUSY_WAIT,
    );
    match waited {
        Ok(TurnOf::Reached(s)) => Turn::Reached(s),
        Ok(TurnOf::Start(lock)) => Turn::Start(lock),
        Err(Some(label)) => refused(|| {
            tr!(es: "el jigd de {home} lo lleva el servicio {label} y no responde en {socket}; no se arranca otro suelto. Siguiente paso: jig service status; para volver a cargarlo, jig service install{with} (si ya no quieres el servicio, jig service uninstall{with})", en: "the jigd of {home} is run by the service {label} and does not answer on {socket}; no separate one is started. Next step: jig service status; to load it again, jig service install{with} (if you no longer want the service, jig service uninstall{with})",
                home = home.display(),
                socket = socket.display(),
                with = if label == DEFAULT_MAC_LABEL || label == DEFAULT_LINUX_UNIT {
                    String::new()
                } else {
                    format!(" --label {label}")
                },
            )
        }),
        Err(None) => refused(|| {
            tr!(es: "otra orden de jig service (o un jigd arrancando) no termina en {}. Siguiente paso: espera y repite; detalle en jig service status", en: "another jig service command (or a jigd starting) does not finish on {}. Next step: wait and retry; details in jig service status",
                home.display()
            )
        }),
    }
}

/// A refusal to start, with what is kept of it in Spanish.
fn refused<T>(why: impl Fn() -> String) -> Turn<T> {
    let (why, kept) = crate::client::both(why);
    Turn::Refused(why, kept)
}

/// The waiting of [`turn_to_start`]. `lock` answers `None` while it is held elsewhere; `served`
/// names the installed service. `Err` carries that name when the service is what did not answer.
fn wait_turn<T, L>(
    mut reach: impl FnMut() -> Option<T>,
    mut lock: impl FnMut() -> std::io::Result<Option<L>>,
    mut served: impl FnMut() -> Option<String>,
    limit: Duration,
    busy: Duration,
) -> Result<TurnOf<T, L>, Option<String>> {
    let started = Instant::now();
    // The last time `jig service` was seen working: the service has `limit` from then.
    let mut quiet = Instant::now();
    loop {
        if let Some(s) = reach() {
            return Ok(TurnOf::Reached(s));
        }
        // A home that cannot be written (no lock to open) is not held by anybody.
        let (free, guard) = match lock() {
            Ok(Some(guard)) => (true, Some(guard)),
            Ok(None) => (false, None),
            Err(_) => (true, None),
        };
        if !free {
            quiet = Instant::now();
            if started.elapsed() >= busy {
                return Err(None);
            }
        } else {
            match served() {
                None => {
                    // Whoever held the lock may have left a server listening.
                    return Ok(match reach() {
                        Some(s) => TurnOf::Reached(s),
                        None => TurnOf::Start(guard),
                    });
                }
                Some(label) => {
                    // Not held while sleeping: `jig service` must be able to take it.
                    drop(guard);
                    if quiet.elapsed() >= limit || started.elapsed() >= busy {
                        return Err(Some(label));
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Polls `done` until it holds or `limit` passes.
fn wait_until(mut done: impl FnMut() -> bool, limit: Duration, pause: Duration) -> bool {
    let started = Instant::now();
    loop {
        if done() {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(pause);
    }
}

/// Runs `bootstrap` again while launchd answers error 5 (the previous job is not gone yet);
/// `settle` is given the number of the failed attempt.
fn bootstrap_retrying(
    mut bootstrap: impl FnMut() -> Result<(), String>,
    mut settle: impl FnMut(u32) -> Result<(), String>,
) -> Result<(), String> {
    let mut attempt = 1;
    loop {
        let Err(said) = bootstrap() else {
            return Ok(());
        };
        let transient = said.contains("Bootstrap failed: 5") || said.contains("Input/output error");
        if !transient || attempt == BOOTSTRAP_TRIES {
            return Err(
                tr!(es: "{said} (intentos: {attempt})", en: "{said} (attempts: {attempt})"),
            );
        }
        settle(attempt)?;
        attempt += 1;
    }
}

/// Boots the loaded job out and waits until launchd no longer has it and its process has ended:
/// `bootout` answers before that, and a `bootstrap` in between fails with error 5.
fn stop_job(uid: &str, label: &str, socket: &Path) -> Result<(), String> {
    let Some(before) = launchctl_state(uid, label) else {
        return Ok(());
    };
    let domain = launchd_domain(uid, label);
    let asked = run_ctl("launchctl", &["bootout", &format!("{domain}/{label}")]);
    let gone = wait_until(
        || {
            launchctl_state(uid, label).is_none()
                && !before.pid.is_some_and(jig_fs::process_alive)
                && ping(socket).is_none()
        },
        STOP_WAIT,
        Duration::from_millis(200),
    );
    if gone {
        return Ok(());
    }
    Err(
        tr!(es: "el servicio anterior {label} no terminó de parar en {} s{}{}. Siguiente paso: espera a que termine (launchctl print {domain}/{label}) y repite", en: "the previous service {label} did not finish stopping in {} s{}{}. Next step: wait for it to finish (launchctl print {domain}/{label}) and retry",
            STOP_WAIT.as_secs(),
            before
                .pid
                .map_or(String::new(), |p| format!(" (jigd pid {p})")),
            asked.err().map_or(String::new(), |e| format!(": {e}")),
        ),
    )
}

fn uid() -> Option<String> {
    cmd_out("id", &["-u"])
}

impl App {
    fn service_spec(&self, opts: &ServiceOpts) -> Result<Spec, String> {
        let mac = cfg!(target_os = "macos");
        let system = opts.system && !mac;
        // A system unit runs as another user than root: `--run-as`, else whoever called `sudo`, else
        // the current user. Its home (not root's, which `sudo` leaves in HOME) is where it works.
        let run_as = opts
            .run_as
            .clone()
            .or_else(|| {
                system
                    .then(|| {
                        std::env::var("SUDO_USER")
                            .ok()
                            .filter(|u| !u.is_empty() && u != "root")
                    })
                    .flatten()
            })
            // lang:end
            .or_else(|| cmd_out("id", &["-un"]));
        // lang:begin
        let from_passwd = || {
            let user = run_as.as_deref()?;
            let line = cmd_out("getent", &["passwd", user])?;
            line.split(':')
                .nth(5)
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
        };
        let user_home = if system { from_passwd() } else { None }
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .ok_or(msg!(es: "HOME no está definido", en: "HOME is not set").get())?;
        let label = opts.label.clone().unwrap_or_else(|| {
            if mac {
                DEFAULT_MAC_LABEL
            } else {
                DEFAULT_LINUX_UNIT
            }
            .to_string()
        });
        if !valid_label(&label) {
            return Err(
                tr!(es: "--label «{label}» no vale: usa letras, dígitos, punto, guion y guion bajo", en: "--label “{label}” is not valid: use letters, digits, dot, hyphen and underscore"
                ),
            );
        }
        let bin = match &opts.bin {
            Some(b) => PathBuf::from(b),
            None => std::env::current_exe()
                .ok()
                .and_then(|e| jig_fs::canonicalize(e).ok())
                .and_then(|e| e.parent().map(|d| d.join("jigd")))
                .ok_or(msg!(es: "no encuentro jigd junto a jig: usa --bin <ruta>", en: "jigd not found next to jig: use --bin <path>").get())?,
        };
        let bin = bin
            .canonicalize()
            .map_err(|_| tr!(es: "{} no existe (--bin <ruta de jigd>)", en: "{} does not exist (--bin <path to jigd>)", bin.display()))?;
        if !bin.is_file() {
            return Err(tr!(es: "{} no es un archivo", en: "{} is not a file", bin.display()));
        }
        let work = opts
            .work
            .clone()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("JIG_WORK")
                    .filter(|w| !w.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| user_home.join("jig-work"));
        let abs = |p: PathBuf| {
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().map_or(p.clone(), |d| d.join(&p))
            }
        };
        Ok(Spec {
            label,
            bin,
            home: abs(self.client.home.clone()),
            work: abs(work),
            dash: opts.dash,
            path_env: path_with_defaults(&user_home),
            lang: std::env::var("LANG").ok().filter(|l| !l.is_empty()),
            user_home,
            run_as,
            system,
        })
    }

    fn unit_path(&self, spec: &Spec, opts: &ServiceOpts) -> Result<PathBuf, String> {
        let mac = cfg!(target_os = "macos");
        if mac && opts.system {
            return Err(msg!(es: "--system no existe en macOS: un LaunchDaemon necesita root y jigd debe correr como tu usuario; usa el LaunchAgent (sin --system)", en: "--system does not exist on macOS: a LaunchDaemon needs root and jigd must run as your user; use the LaunchAgent (without --system)").get().into());
        }
        let dir = match (&opts.unit_dir, mac, spec.system) {
            (Some(d), _, _) => PathBuf::from(d),
            (None, true, _) => spec.user_home.join("Library/LaunchAgents"),
            (None, false, true) => PathBuf::from("/etc/systemd/system"),
            (None, false, false) => spec.user_home.join(".config/systemd/user"),
        };
        let file = if mac {
            format!("{}.plist", spec.label)
        } else if spec.label.ends_with(".service") {
            spec.label.clone()
        } else {
            format!("{}.service", spec.label)
        };
        Ok(dir.join(file))
    }

    /// `jig service ...`.
    pub(crate) fn service_cmd(&self, action: &str, opts: &ServiceOpts) -> u8 {
        if cfg!(windows) {
            let word = msg!(es: "Sin servicio", en: "No service").get();
            err(&style::head(
                style::bad(word),
                msg!(es: "en Windows jig no instala ninguno: jigd arranca solo con la primera orden que lo necesita", en: "jig installs none on Windows: jigd starts by itself with the first command that needs it").get(),
            ));
            return EXIT_USAGE;
        }
        let spec = match self.service_spec(opts) {
            Ok(s) => s,
            Err(m) => {
                err(&style::head(service_failed(), &m));
                return EXIT_USAGE;
            }
        };
        let path = match self.unit_path(&spec, opts) {
            Ok(p) => p,
            Err(m) => {
                err(&style::head(service_failed(), &m));
                return EXIT_USAGE;
            }
        };
        let mac = cfg!(target_os = "macos");
        match action {
            "print" => {
                out(&if mac {
                    render_plist(&spec)
                } else {
                    render_unit(&spec)
                });
                0
            }
            "install" => {
                let result = if mac {
                    self.install_mac(&spec, &path, opts)
                } else {
                    self.install_linux(&spec, &path, opts)
                };
                let word = msg!(es: "Servicio instalado", en: "Service installed").get();
                self.service_done(word, result)
            }
            "uninstall" => {
                let result = if mac {
                    self.uninstall_mac(&spec, &path)
                } else {
                    self.uninstall_linux(&spec, &path, opts)
                };
                let word = msg!(es: "Servicio quitado", en: "Service removed").get();
                self.service_done(word, result)
            }
            _ => self.status_cmd(&spec, &path, opts),
        }
    }

    fn service_done(&self, word: &str, result: Result<String, String>) -> u8 {
        match result {
            Ok(text) => {
                if self.cli.json {
                    out(&format!("{}\n", json!({"ok": true, "message": text})));
                } else {
                    let mut said = style::head(style::good(word), "");
                    for line in text.lines() {
                        said.push_str(&style::plain(line));
                    }
                    out(&said);
                }
                0
            }
            Err(m) => {
                if self.cli.json {
                    out(&format!(
                        "{}\n",
                        json!({"ok": false, "error": {"message": m}})
                    ));
                } else {
                    err(&style::head(service_failed(), &m));
                }
                EXIT_OTHER
            }
        }
    }

    /// Refuses (or, with `--takeover`, stops) a `jigd` that serves this home and is not the service's.
    fn clear_foreign_jigd(
        &self,
        spec: &Spec,
        managed_pid: Option<u32>,
        opts: &ServiceOpts,
    ) -> Result<Option<String>, String> {
        let socket = jig_fs::socket_path(&spec.home);
        let Some(pid) = ping(&socket) else {
            return Ok(None);
        };
        if Some(pid) == managed_pid {
            return Ok(None);
        }
        if !opts.takeover {
            return Err(
                tr!(es: "ya hay un jigd (pid {pid}) sirviendo {} que no es de este servicio. Para que el servicio tome el relevo repite con --takeover (le manda TERM: jigd se recupera solo al arrancar; los agentes reintentan), o usa --no-start para dejar solo el archivo.", en: "there is already a jigd (pid {pid}) serving {} that does not belong to this service. For the service to take over, run again with --takeover (it sends TERM: jigd recovers by itself on start; agents retry), or use --no-start to only leave the file.",
                    spec.home.display()
                ),
            );
        }
        run_ctl("kill", &["-TERM", &pid.to_string()]).map_err(
            |m| tr!(es: "no pude detener el jigd {pid}: {m}", en: "could not stop jigd {pid}: {m}"),
        )?;
        if !wait_for_silence(&socket, Duration::from_secs(45)) {
            return Err(
                tr!(es: "el jigd {pid} no se detuvo en 45 s; no sigo", en: "jigd {pid} did not stop in 45 s; not going on"),
            );
        }
        Ok(Some(
            tr!(es: "jigd {pid} detenido (--takeover)", en: "jigd {pid} stopped (--takeover)"),
        ))
    }

    fn install_mac(&self, spec: &Spec, path: &Path, opts: &ServiceOpts) -> Result<String, String> {
        let uid = uid().ok_or(
            msg!(es: "no pude averiguar el uid (id -u)", en: "could not find out the uid (id -u)")
                .get(),
        )?;
        jig_store::check_unfinished_restore(&spec.home).map_err(|e| e.message)?;
        let _lock = service_lock(&spec.home)?;
        let managed = launchctl_state(&uid, &spec.label).and_then(|s| s.pid);
        let mut notes = Vec::new();
        if !opts.no_start
            && let Some(n) = self.clear_foreign_jigd(spec, managed, opts)?
        {
            notes.push(n);
        }
        std::fs::create_dir_all(&spec.home).map_err(|e| e.to_string())?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        jig_fs::write_atomic(
            path,
            render_plist(spec).as_bytes(),
            jig_fs::WriteOptions {
                mode: 0o644,
                durable: true,
            },
        )
        .map_err(
            |e| tr!(es: "no pude escribir {}: {e}", en: "could not write {}: {e}", path.display()),
        )?;
        run_ctl("plutil", &["-lint", &path.to_string_lossy()])?;
        notes.push(
            tr!(es: "LaunchAgent escrito: {}", en: "LaunchAgent written: {}", path.display()),
        );
        if opts.no_start {
            notes.push(tr!(es: "No se cargó (--no-start). Para arrancarlo: launchctl bootstrap gui/{uid} {}", en: "Not loaded (--no-start). To start it: launchctl bootstrap gui/{uid} {}",
                path.display()
            ));
            return Ok(notes.join("\n"));
        }
        let domain = launchd_domain(&uid, &spec.label);
        let socket = jig_fs::socket_path(&spec.home);
        let target = format!("{domain}/{}", spec.label);
        stop_job(&uid, &spec.label, &socket)?;
        // Before loading: a disabled job makes `bootstrap` fail with error 5 too.
        let _ = run_ctl("launchctl", &["enable", &target]);
        bootstrap_retrying(
            || {
                run_ctl(
                    "launchctl",
                    &["bootstrap", &domain, &path.to_string_lossy()],
                )
                .map(drop)
            },
            |attempt| {
                std::thread::sleep(Duration::from_secs(attempt.into()));
                stop_job(&uid, &spec.label, &socket)
            },
        )
        .map_err(|m| {
            tr!(es: "launchctl bootstrap falló: {m}. El servicio quedó sin cargar y jig no arrancará un jigd suelto en su lugar. Siguiente paso: repite jig service install en unos segundos; si sigue igual, mira launchctl print {target} y {}/jigd.err", en: "launchctl bootstrap failed: {m}. The service was left unloaded and jig will not start a separate jigd in its place. Next step: run jig service install again in a few seconds; if it goes on, look at launchctl print {target} and {}/jigd.err",
                spec.home.display()
            )
        })?;
        match wait_for_ping(&jig_fs::socket_path(&spec.home), START_WAIT) {
            Some(pid) => notes.push(tr!(es: "Servicio {} en marcha: jigd pid {pid} (launchd lo reinicia si cae y lo arranca al iniciar sesión). Logs: {}/jigd.out y jigd.err", en: "Service {} running: jigd pid {pid} (launchd restarts it if it dies and starts it when you sign in). Logs: {}/jigd.out and jigd.err",
                spec.label,
                spec.home.display()
            )),
            None => {
                return Err(tr!(es: "el servicio se cargó pero jigd no responde tras {} s. Últimas líneas de jigd.err:\n{}", en: "the service was loaded but jigd does not answer after {} s. Last lines of jigd.err:\n{}",
                    START_WAIT.as_secs(),
                    err_tail(&spec.home)
                ));
            }
        }
        Ok(notes.join("\n"))
    }

    fn uninstall_mac(&self, spec: &Spec, path: &Path) -> Result<String, String> {
        let uid = uid().ok_or(
            msg!(es: "no pude averiguar el uid (id -u)", en: "could not find out the uid (id -u)")
                .get(),
        )?;
        let mut notes = Vec::new();
        let _lock = spec
            .home
            .is_dir()
            .then(|| service_lock(&spec.home))
            .transpose()?;
        if launchctl_state(&uid, &spec.label).is_some() {
            stop_job(&uid, &spec.label, &jig_fs::socket_path(&spec.home))?;
            notes.push(tr!(es: "Servicio {} descargado (jigd detenido)", en: "Service {} unloaded (jigd stopped)",
                spec.label
            ));
        }
        match std::fs::remove_file(path) {
            Ok(()) => notes.push(tr!(es: "Borrado {}", en: "Deleted {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                notes.push(tr!(es: "{} no existía", en: "{} did not exist", path.display()));
            }
            Err(e) => {
                return Err(
                    tr!(es: "no pude borrar {}: {e}", en: "could not delete {}: {e}", path.display()),
                );
            }
        }
        notes.push(
            msg!(es: "Los datos del hogar no se tocaron. Para arrancar jigd a mano: cd ~ && nohup ~/.jig/bin/jigd --home ~/.jig --work ~/jig-work > ~/.jig/jigd.out 2>&1 &", en: "The data of the home was not touched. To start jigd by hand: cd ~ && nohup ~/.jig/bin/jigd --home ~/.jig --work ~/jig-work > ~/.jig/jigd.out 2>&1 &").get().into(),
        );
        Ok(notes.join("\n"))
    }

    fn systemctl(&self, spec: &Spec, args: &[&str]) -> Result<String, String> {
        let mut all: Vec<&str> = Vec::new();
        if !spec.system {
            all.push("--user");
        }
        all.extend_from_slice(args);
        run_ctl("systemctl", &all)
    }

    fn install_linux(
        &self,
        spec: &Spec,
        path: &Path,
        opts: &ServiceOpts,
    ) -> Result<String, String> {
        let unit = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let custom_dir = opts.unit_dir.is_some();
        if spec.system && !custom_dir && cmd_out("id", &["-u"]).as_deref() != Some("0") {
            return Err(
                tr!(es: "una unidad de sistema se escribe en {}: repite con sudo (sudo {} service install --system ...) o usa la unidad de usuario (sin --system, y --linger para que arranque al iniciar la máquina)", en: "a system unit is written in {}: run again with sudo (sudo {} service install --system ...) or use the user unit (without --system, and --linger for it to start when the machine boots)",
                    path.display(),
                    std::env::current_exe().map_or("jig".into(), |e| e.display().to_string())
                ),
            );
        }
        let home_existed = spec.home.exists();
        jig_store::check_unfinished_restore(&spec.home).map_err(|e| e.message)?;
        let _lock = service_lock(&spec.home)?;
        let managed = self
            .systemctl(spec, &["show", &unit, "-p", "MainPID", "--value"])
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|p| *p != 0);
        let mut notes = Vec::new();
        if !opts.no_start
            && let Some(n) = self.clear_foreign_jigd(spec, managed, opts)?
        {
            notes.push(n);
        }
        std::fs::create_dir_all(&spec.home).map_err(|e| e.to_string())?;
        if spec.system
            && !home_existed
            && let Some(user) = &spec.run_as
        {
            // Created by root for a server that runs as `user`: it must be able to write there.
            run_ctl("chown", &[user, &spec.home.to_string_lossy()])?;
            let lock = spec.home.join(LOCK_FILE);
            run_ctl("chown", &[user, &lock.to_string_lossy()])?;
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        jig_fs::write_atomic(
            path,
            render_unit(spec).as_bytes(),
            jig_fs::WriteOptions {
                mode: 0o644,
                durable: true,
            },
        )
        .map_err(
            |e| tr!(es: "no pude escribir {}: {e}", en: "could not write {}: {e}", path.display()),
        )?;
        notes.push(tr!(es: "Unidad escrita: {}", en: "Unit written: {}", path.display()));
        if custom_dir {
            notes.push(
                msg!(es: "Carpeta de unidades distinta de la de systemd (--unit-dir): no se recargó ni se arrancó.", en: "Unit folder different from systemd’s (--unit-dir): not reloaded or started.").get()
                    .into(),
            );
            return Ok(notes.join("\n"));
        }
        self.systemctl(spec, &["daemon-reload"])?;
        if opts.linger && !spec.system {
            let user = spec.run_as.clone().unwrap_or_default();
            run_ctl("loginctl", &["enable-linger", &user])
                .map_err(|m| tr!(es: "loginctl enable-linger falló: {m}", en: "loginctl enable-linger failed: {m}"))?;
            notes.push(msg!(es: "Linger activado: arrancará al iniciar la máquina sin sesión.", en: "Linger enabled: it will start when the machine boots, without a session.").get().into());
        }
        if opts.no_start {
            self.systemctl(spec, &["enable", &unit])?;
            notes.push(tr!(es: "Habilitada pero no arrancada (--no-start): systemctl{} start {unit}", en: "Enabled but not started (--no-start): systemctl{} start {unit}",
                if spec.system { "" } else { " --user" }
            ));
            return Ok(notes.join("\n"));
        }
        self.systemctl(spec, &["enable", &unit])?;
        // `restart`, not `start`: an already running service picks up a changed unit.
        self.systemctl(spec, &["restart", &unit]).map_err(
            |m| tr!(es: "systemctl restart falló: {m}", en: "systemctl restart failed: {m}"),
        )?;
        match wait_for_ping(&jig_fs::socket_path(&spec.home), START_WAIT) {
            Some(pid) => notes.push(tr!(es: "Servicio {unit} en marcha: jigd pid {pid} (systemd lo reinicia si cae). Logs: {}/jigd.out y jigd.err, o journalctl{} -u {unit}", en: "Service {unit} running: jigd pid {pid} (systemd restarts it if it dies). Logs: {}/jigd.out and jigd.err, or journalctl{} -u {unit}",
                spec.home.display(),
                if spec.system { "" } else { " --user" }
            )),
            None => {
                return Err(tr!(es: "la unidad arrancó pero jigd no responde tras {} s. Últimas líneas de jigd.err:\n{}", en: "the unit started but jigd does not answer after {} s. Last lines of jigd.err:\n{}",
                    START_WAIT.as_secs(),
                    err_tail(&spec.home)
                ));
            }
        }
        if !spec.system && !opts.linger {
            notes.push(
                msg!(es: "Sin --linger la unidad de usuario solo corre mientras haya una sesión abierta.", en: "Without --linger the user unit only runs while there is an open session.").get()
                    .into(),
            );
        }
        Ok(notes.join("\n"))
    }

    fn uninstall_linux(
        &self,
        spec: &Spec,
        path: &Path,
        opts: &ServiceOpts,
    ) -> Result<String, String> {
        let unit = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut notes = Vec::new();
        let _lock = spec
            .home
            .is_dir()
            .then(|| service_lock(&spec.home))
            .transpose()?;
        if opts.unit_dir.is_none() {
            let _ = self.systemctl(spec, &["disable", "--now", &unit]);
            notes.push(tr!(es: "Unidad {unit} detenida y deshabilitada", en: "Unit {unit} stopped and disabled"));
        }
        match std::fs::remove_file(path) {
            Ok(()) => notes.push(tr!(es: "Borrado {}", en: "Deleted {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                notes.push(tr!(es: "{} no existía", en: "{} did not exist", path.display()));
            }
            Err(e) => {
                return Err(
                    tr!(es: "no pude borrar {}: {e}", en: "could not delete {}: {e}", path.display()),
                );
            }
        }
        if opts.unit_dir.is_none() {
            let _ = self.systemctl(spec, &["daemon-reload"]);
        }
        notes.push(msg!(es: "Los datos del hogar no se tocaron.", en: "The data of the home was not touched.").get().into());
        Ok(notes.join("\n"))
    }

    fn status_cmd(&self, spec: &Spec, path: &Path, opts: &ServiceOpts) -> u8 {
        let mac = cfg!(target_os = "macos");
        let installed = path.is_file();
        let socket = jig_fs::socket_path(&spec.home);
        let answering = ping(&socket);
        let (manager, running, detail) = if mac {
            let uid = uid().unwrap_or_default();
            match launchctl_state(&uid, &spec.label) {
                Some(s) => (
                    "launchd",
                    s.state.as_deref() == Some("running"),
                    json!({"loaded": true, "state": s.state, "pid": s.pid, "last_exit": s.last_exit, "runs": s.runs}),
                ),
                None => ("launchd", false, json!({"loaded": false})),
            }
        } else {
            let unit = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let show = self
                .systemctl(
                    spec,
                    &[
                        "show",
                        &unit,
                        "-p",
                        "ActiveState,SubState,MainPID,NRestarts,UnitFileState",
                    ],
                )
                .unwrap_or_default();
            let get = |k: &str| {
                show.lines()
                    .find_map(|l| l.strip_prefix(&format!("{k}=")))
                    .map(str::to_string)
            };
            let active = get("ActiveState");
            (
                "systemd",
                active.as_deref() == Some("active"),
                json!({"active": active, "sub": get("SubState"), "pid": get("MainPID").and_then(|p| p.parse::<u32>().ok()).filter(|p| *p != 0),
                    "restarts": get("NRestarts").and_then(|p| p.parse::<u64>().ok()), "enabled": get("UnitFileState")}),
            )
        };
        let _ = opts;
        let ok = installed && running && answering.is_some();
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": ok, "manager": manager, "label": spec.label, "file": path, "installed": installed,
                    "running": running, "answering_pid": answering, "detail": detail,
                    "home": spec.home})
            ));
        } else {
            let word = if ok {
                style::good(msg!(es: "Servicio en marcha", en: "Service running").get())
            } else {
                style::bad(msg!(es: "Servicio NO está en marcha", en: "Service NOT running").get())
            };
            let mut text = style::head(word, &format!("{} ({manager})", spec.label));
            text.push_str(&style::plain(&tr!(
                es: "archivo: {} ({})",
                en: "file: {} ({})",
                path.display(),
                if installed { msg!(es: "existe", en: "exists").get() } else { msg!(es: "no existe", en: "does not exist").get() }
            )));
            text.push_str(&style::detail(&format!("{manager}: {detail}")));
            text.push_str(&style::plain(&match answering {
                Some(pid) => tr!(es: "jigd responde en {} (pid {pid})", en: "jigd answers on {} (pid {pid})", socket.display()),
                None => tr!(es: "jigd no responde en {}", en: "jigd does not answer on {}", socket.display()),
            }));
            if answering.is_some() && !running {
                text.push_str(&style::plain(
                    msg!(es: "Ojo: el jigd que responde no es el del servicio (se arrancó a mano)", en: "Note: the jigd that answers is not the service’s (it was started by hand)").get(),
                ));
            }
            if !installed {
                text.push_str(&style::next("jig service install"));
            }
            out(&text);
        }
        if ok { 0 } else { 1 }
    }
}

fn service_failed() -> String {
    style::bad(msg!(es: "Falló el servicio", en: "Service failed").get())
}

fn launchd_domain(uid: &str, label: &str) -> String {
    let gui = format!("gui/{uid}");
    if run_ctl("launchctl", &["print", &gui]).is_ok() {
        gui
    } else {
        let _ = label;
        format!("user/{uid}")
    }
}

/// [`Turn`] with the lock of whatever type `wait_turn` was given.
enum TurnOf<T, L> {
    Reached(T),
    Start(Option<L>),
}

/// What `launchctl print` says of a loaded service.
#[derive(Debug)]
struct LaunchState {
    state: Option<String>,
    pid: Option<u32>,
    last_exit: Option<String>,
    runs: Option<u64>,
}

fn launchctl_state(uid: &str, label: &str) -> Option<LaunchState> {
    for domain in [format!("gui/{uid}"), format!("user/{uid}")] {
        if let Ok(text) = run_ctl("launchctl", &["print", &format!("{domain}/{label}")]) {
            return Some(parse_launchctl_print(&text));
        }
    }
    None
}

fn parse_launchctl_print(text: &str) -> LaunchState {
    let field = |key: &str| {
        text.lines()
            .map(str::trim)
            .find_map(|l| l.strip_prefix(&format!("{key} = ")))
            .map(str::to_string)
    };
    LaunchState {
        state: field("state"),
        pid: field("pid").and_then(|p| p.parse().ok()),
        last_exit: field("last exit code"),
        runs: field("runs").and_then(|p| p.parse().ok()),
    }
}

// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(system: bool) -> Spec {
        Spec {
            label: "dev.jig.test".into(),
            bin: "/Users/a b/.jig/bin/jigd".into(),
            home: "/Users/a/.jig".into(),
            work: "/Users/a/jig-work".into(),
            dash: Some(7878),
            path_env: "/usr/bin:/bin".into(),
            lang: Some("es_ES.UTF-8".into()),
            user_home: "/Users/a".into(),
            run_as: Some("a".into()),
            system,
        }
    }

    #[test]
    fn the_plist_restarts_the_server_and_names_its_logs() {
        let p = render_plist(&spec(false));
        for needle in [
            "<key>Label</key>\n    <string>dev.jig.test</string>",
            "<string>/Users/a b/.jig/bin/jigd</string>",
            "<string>--home</string>\n        <string>/Users/a/.jig</string>",
            "<string>--dash</string>\n        <string>7878</string>",
            "<key>RunAtLoad</key>\n    <true/>",
            "<key>KeepAlive</key>\n    <true/>",
            "<string>/Users/a/.jig/jigd.out</string>",
            "<string>/Users/a/.jig/jigd.err</string>",
            "<key>LANG</key>",
            "<key>SoftResourceLimits</key>\n    <dict>\n        <key>NumberOfFiles</key>\n        <integer>10240</integer>",
            "<key>HardResourceLimits</key>\n    <dict>\n        <key>NumberOfFiles</key>\n        <integer>10240</integer>",
        ] {
            assert!(p.contains(needle), "{needle}\n{p}");
        }
        let mut s = spec(false);
        s.dash = None;
        s.bin = "/x/<y>&z".into();
        let p = render_plist(&s);
        assert!(
            !p.contains("--dash") && p.contains("/x/&lt;y&gt;&amp;z"),
            "{p}"
        );
    }

    #[test]
    fn the_unit_restarts_always_and_quotes_what_needs_it() {
        let u = render_unit(&spec(false));
        assert!(u.contains("ExecStart=\"/Users/a b/.jig/bin/jigd\" --home /Users/a/.jig --work /Users/a/jig-work --dash 7878"), "{u}");
        assert!(
            u.contains("Restart=always") && u.contains("RestartSec=5"),
            "{u}"
        );
        assert!(
            u.contains("WantedBy=default.target") && !u.contains("User="),
            "{u}"
        );
        assert!(
            u.contains("StandardError=append:/Users/a/.jig/jigd.err"),
            "{u}"
        );
        assert!(u.contains("Environment=PATH=/usr/bin:/bin"), "{u}");
        assert!(u.contains("LimitNOFILE=10240\n"), "{u}");
        let u = render_unit(&spec(true));
        assert!(
            u.contains("User=a\n") && u.contains("WantedBy=multi-user.target"),
            "{u}"
        );
    }

    #[test]
    fn bootstrap_is_tried_again_only_while_launchd_says_5() {
        let io = || Err("Bootstrap failed: 5: Input/output error".to_string());
        let mut tried = 0;
        let mut settled = Vec::new();
        let done = bootstrap_retrying(
            || {
                tried += 1;
                if tried < 3 { io() } else { Ok(()) }
            },
            |n| {
                settled.push(n);
                Ok(())
            },
        );
        assert!(done.is_ok() && settled == [1, 2], "{done:?} {settled:?}");
        let mut tried = 0;
        let done = bootstrap_retrying(
            || {
                tried += 1;
                io()
            },
            |_| Ok(()),
        );
        assert!(done.is_err() && tried == BOOTSTRAP_TRIES, "{tried}");
        let mut tried = 0;
        let done = bootstrap_retrying(
            || {
                tried += 1;
                Err("Bootstrap failed: 125: Domain does not support it".to_string())
            },
            |_| Ok(()),
        );
        assert!(done.is_err() && tried == 1, "{tried}");
    }

    #[test]
    fn waiting_ends_when_done_or_at_the_limit() {
        let ms = Duration::from_millis(1);
        let mut looks = 0;
        assert!(wait_until(
            || {
                looks += 1;
                looks == 3
            },
            Duration::from_secs(5),
            ms
        ));
        assert!(!wait_until(|| false, 5 * ms, ms));
    }

    #[test]
    fn a_command_waits_for_jig_service_and_does_not_start_over_an_installed_one() {
        let ms = Duration::from_millis(1);
        let long = Duration::from_secs(30);
        // Nothing installed and nobody working: start.
        let turn = wait_turn(|| None::<()>, || Ok(Some(())), || None, long, long);
        assert!(matches!(turn, Ok(TurnOf::Start(Some(())))));
        // Held for two looks, then free with no service: start only then.
        let mut looks = 0;
        let turn = wait_turn(
            || None::<()>,
            || {
                looks += 1;
                Ok((looks > 2).then_some(()))
            },
            || None,
            long,
            long,
        );
        assert!(
            matches!(turn, Ok(TurnOf::Start(_))) && looks == 3,
            "{looks}"
        );
        // Installed and silent: never start.
        let named = || Some("dev.jig.jigd".to_string());
        let turn = wait_turn(|| None::<()>, || Ok(Some(())), named, ms, long);
        assert!(matches!(turn, Err(Some(l)) if l == "dev.jig.jigd"));
        // Installed and it comes up.
        let mut looks = 0;
        let turn = wait_turn(
            || {
                looks += 1;
                (looks == 3).then_some(())
            },
            || Ok(Some(())),
            named,
            long,
            long,
        );
        assert!(matches!(turn, Ok(TurnOf::Reached(()))));
    }

    #[test]
    fn a_home_with_a_service_is_told_from_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = [dir.path().to_path_buf()];
        std::fs::write(
            dir.path().join("dev.jig.test.plist"),
            render_plist(&spec(false)),
        )
        .unwrap();
        std::fs::write(dir.path().join("jigd.service"), render_unit(&spec(false))).unwrap();
        for (mac, label) in [(true, "dev.jig.test"), (false, "jigd")] {
            let found = unit_serving(Path::new("/Users/a/.jig"), &dirs, mac);
            assert_eq!(found.as_deref(), Some(label));
            assert_eq!(unit_serving(Path::new("/Users/a/.ji"), &dirs, mac), None);
            assert_eq!(
                unit_serving(Path::new("/Users/a/jig-work"), &dirs, mac),
                None
            );
        }
    }

    #[test]
    fn labels_are_checked_and_launchctl_output_is_read() {
        assert!(valid_label("dev.jig.jigd") && valid_label("jigd@home"));
        assert!(!valid_label("a b") && !valid_label("") && !valid_label("../x"));
        let s = parse_launchctl_print(
            "dev.jig.test = {\n\tstate = running\n\tpid = 4242\n\tlast exit code = (never exited)\n\truns = 3\n}",
        );
        assert_eq!(s.state.as_deref(), Some("running"));
        assert_eq!((s.pid, s.runs), (Some(4242), Some(3)));
    }
}
