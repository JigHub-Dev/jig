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

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{App, EXIT_OTHER, EXIT_USAGE, err, out};

/// Label of the LaunchAgent and name of the systemd unit when `--label` is not given.
pub const DEFAULT_MAC_LABEL: &str = "dev.jig.jigd";
/// See [`DEFAULT_MAC_LABEL`].
pub const DEFAULT_LINUX_UNIT: &str = "jigd";
/// How long `install` waits for the service to answer.
const START_WAIT: Duration = Duration::from_secs(20);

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
Documentation=https://github.com/commonriskpro/jig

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
        Err(e) => Err(format!("no se pudo ejecutar {program}: {e}")),
    }
}

/// The pid of the `jigd` that answers on `socket`, when one does (a short, single attempt).
pub fn ping(socket: &Path) -> Option<u32> {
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
    let v: Value = serde_json::from_str(&reply).ok()?;
    v["result"]["pid"].as_u64().map(|p| p as u32)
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
            .or_else(|| cmd_out("id", &["-un"]));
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
            .ok_or("HOME no está definido")?;
        let label = opts.label.clone().unwrap_or_else(|| {
            if mac {
                DEFAULT_MAC_LABEL
            } else {
                DEFAULT_LINUX_UNIT
            }
            .to_string()
        });
        if !valid_label(&label) {
            return Err(format!(
                "--label «{label}» no vale: usa letras, dígitos, punto, guion y guion bajo"
            ));
        }
        let bin = match &opts.bin {
            Some(b) => PathBuf::from(b),
            None => std::env::current_exe()
                .ok()
                .and_then(|e| e.canonicalize().ok())
                .and_then(|e| e.parent().map(|d| d.join("jigd")))
                .ok_or("no encuentro jigd junto a jig: usa --bin <ruta>")?,
        };
        let bin = bin
            .canonicalize()
            .map_err(|_| format!("{} no existe (--bin <ruta de jigd>)", bin.display()))?;
        if !bin.is_file() {
            return Err(format!("{} no es un archivo", bin.display()));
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
            return Err("--system no existe en macOS: un LaunchDaemon necesita root y jigd debe correr como tu usuario; usa el LaunchAgent (sin --system)".into());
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
        let spec = match self.service_spec(opts) {
            Ok(s) => s,
            Err(m) => {
                err(&format!("Error: {m}\n"));
                return EXIT_USAGE;
            }
        };
        let path = match self.unit_path(&spec, opts) {
            Ok(p) => p,
            Err(m) => {
                err(&format!("Error: {m}\n"));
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
                self.service_done(result)
            }
            "uninstall" => {
                let result = if mac {
                    self.uninstall_mac(&spec, &path)
                } else {
                    self.uninstall_linux(&spec, &path, opts)
                };
                self.service_done(result)
            }
            _ => self.status_cmd(&spec, &path, opts),
        }
    }

    /// Restarts `jigd` when `jig service` (with its default name) is what runs the one of this home:
    /// its file names this binary and this home, and the service manager has it. `None` otherwise.
    pub(crate) fn restart_managed(&self, jigd: &Path) -> Result<Option<String>, String> {
        let opts = ServiceOpts {
            bin: Some(jigd.to_string_lossy().into_owned()),
            ..ServiceOpts::default()
        };
        let spec = self.service_spec(&opts)?;
        let path = self.unit_path(&spec, &opts)?;
        let Ok(unit) = std::fs::read_to_string(&path) else {
            return Ok(None);
        };
        let names = |p: &Path| {
            let p = p.to_string_lossy();
            unit.contains(p.as_ref()) || unit.contains(&xml(&p))
        };
        if !names(&spec.bin) || !names(&spec.home) {
            return Ok(None);
        }
        if cfg!(target_os = "macos") {
            let uid = uid().ok_or("no pude averiguar el uid (id -u)")?;
            if launchctl_state(&uid, &spec.label).is_none() {
                return Ok(None);
            }
            let target = format!("{}/{}", launchd_domain(&uid, &spec.label), spec.label);
            run_ctl("launchctl", &["kickstart", "-k", &target])?;
        } else {
            let file = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if self.systemctl(&spec, &["is-active", &file]).is_err() {
                return Ok(None);
            }
            self.systemctl(&spec, &["restart", &file])?;
        }
        Ok(Some(spec.label))
    }

    fn service_done(&self, result: Result<String, String>) -> u8 {
        match result {
            Ok(text) => {
                if self.cli.json {
                    out(&format!("{}\n", json!({"ok": true, "message": text})));
                } else {
                    out(&format!("{text}\n"));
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
                    err(&format!("Error: {m}\n"));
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
            return Err(format!(
                "ya hay un jigd (pid {pid}) sirviendo {} que no es de este servicio. Para que el servicio tome el relevo repite con --takeover (le manda TERM: jigd se recupera solo al arrancar; los agentes reintentan), o usa --no-start para dejar solo el archivo.",
                spec.home.display()
            ));
        }
        run_ctl("kill", &["-TERM", &pid.to_string()])
            .map_err(|m| format!("no pude detener el jigd {pid}: {m}"))?;
        if !wait_for_silence(&socket, Duration::from_secs(45)) {
            return Err(format!("el jigd {pid} no se detuvo en 45 s; no sigo"));
        }
        Ok(Some(format!("jigd {pid} detenido (--takeover)")))
    }

    fn install_mac(&self, spec: &Spec, path: &Path, opts: &ServiceOpts) -> Result<String, String> {
        let uid = uid().ok_or("no pude averiguar el uid (id -u)")?;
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
        .map_err(|e| format!("no pude escribir {}: {e}", path.display()))?;
        run_ctl("plutil", &["-lint", &path.to_string_lossy()])?;
        notes.push(format!("LaunchAgent escrito: {}", path.display()));
        if opts.no_start {
            notes.push(format!(
                "No se cargó (--no-start). Para arrancarlo: launchctl bootstrap gui/{uid} {}",
                path.display()
            ));
            return Ok(notes.join("\n"));
        }
        let domain = launchd_domain(&uid, &spec.label);
        if launchctl_state(&uid, &spec.label).is_some() {
            let _ = run_ctl(
                "launchctl",
                &["bootout", &format!("{domain}/{}", spec.label)],
            );
            // Booting out a loaded service stops it; wait until its socket is gone before reloading.
            wait_for_silence(&jig_fs::socket_path(&spec.home), Duration::from_secs(30));
        }
        run_ctl(
            "launchctl",
            &["bootstrap", &domain, &path.to_string_lossy()],
        )
        .map_err(|m| format!("launchctl bootstrap falló: {m}"))?;
        let _ = run_ctl(
            "launchctl",
            &["enable", &format!("{domain}/{}", spec.label)],
        );
        match wait_for_ping(&jig_fs::socket_path(&spec.home), START_WAIT) {
            Some(pid) => notes.push(format!(
                "Servicio {} en marcha: jigd pid {pid} (launchd lo reinicia si cae y lo arranca al iniciar sesión). Logs: {}/jigd.out y jigd.err",
                spec.label,
                spec.home.display()
            )),
            None => {
                return Err(format!(
                    "el servicio se cargó pero jigd no responde tras {} s. Últimas líneas de jigd.err:\n{}",
                    START_WAIT.as_secs(),
                    err_tail(&spec.home)
                ));
            }
        }
        Ok(notes.join("\n"))
    }

    fn uninstall_mac(&self, spec: &Spec, path: &Path) -> Result<String, String> {
        let uid = uid().ok_or("no pude averiguar el uid (id -u)")?;
        let mut notes = Vec::new();
        if launchctl_state(&uid, &spec.label).is_some() {
            let domain = launchd_domain(&uid, &spec.label);
            run_ctl(
                "launchctl",
                &["bootout", &format!("{domain}/{}", spec.label)],
            )
            .map_err(|m| format!("launchctl bootout falló: {m}"))?;
            wait_for_silence(&jig_fs::socket_path(&spec.home), Duration::from_secs(30));
            notes.push(format!(
                "Servicio {} descargado (jigd detenido)",
                spec.label
            ));
        }
        match std::fs::remove_file(path) {
            Ok(()) => notes.push(format!("Borrado {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                notes.push(format!("{} no existía", path.display()));
            }
            Err(e) => return Err(format!("no pude borrar {}: {e}", path.display())),
        }
        notes.push(
            "Los datos del hogar no se tocaron. Para arrancar jigd a mano: cd ~ && nohup ~/.jig/bin/jigd --home ~/.jig --work ~/jig-work > ~/.jig/jigd.out 2>&1 &".into(),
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
            return Err(format!(
                "una unidad de sistema se escribe en {}: repite con sudo (sudo {} service install --system ...) o usa la unidad de usuario (sin --system, y --linger para que arranque al iniciar la máquina)",
                path.display(),
                std::env::current_exe().map_or("jig".into(), |e| e.display().to_string())
            ));
        }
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
        let home_existed = spec.home.exists();
        std::fs::create_dir_all(&spec.home).map_err(|e| e.to_string())?;
        if spec.system
            && !home_existed
            && let Some(user) = &spec.run_as
        {
            // Created by root for a server that runs as `user`: it must be able to write there.
            run_ctl("chown", &[user, &spec.home.to_string_lossy()])?;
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
        .map_err(|e| format!("no pude escribir {}: {e}", path.display()))?;
        notes.push(format!("Unidad escrita: {}", path.display()));
        if custom_dir {
            notes.push(
                "Carpeta de unidades distinta de la de systemd (--unit-dir): no se recargó ni se arrancó."
                    .into(),
            );
            return Ok(notes.join("\n"));
        }
        self.systemctl(spec, &["daemon-reload"])?;
        if opts.linger && !spec.system {
            let user = spec.run_as.clone().unwrap_or_default();
            run_ctl("loginctl", &["enable-linger", &user])
                .map_err(|m| format!("loginctl enable-linger falló: {m}"))?;
            notes.push("Linger activado: arrancará al iniciar la máquina sin sesión.".into());
        }
        if opts.no_start {
            self.systemctl(spec, &["enable", &unit])?;
            notes.push(format!(
                "Habilitada pero no arrancada (--no-start): systemctl{} start {unit}",
                if spec.system { "" } else { " --user" }
            ));
            return Ok(notes.join("\n"));
        }
        self.systemctl(spec, &["enable", &unit])?;
        // `restart`, not `start`: an already running service picks up a changed unit.
        self.systemctl(spec, &["restart", &unit])
            .map_err(|m| format!("systemctl restart falló: {m}"))?;
        match wait_for_ping(&jig_fs::socket_path(&spec.home), START_WAIT) {
            Some(pid) => notes.push(format!(
                "Servicio {unit} en marcha: jigd pid {pid} (systemd lo reinicia si cae). Logs: {}/jigd.out y jigd.err, o journalctl{} -u {unit}",
                spec.home.display(),
                if spec.system { "" } else { " --user" }
            )),
            None => {
                return Err(format!(
                    "la unidad arrancó pero jigd no responde tras {} s. Últimas líneas de jigd.err:\n{}",
                    START_WAIT.as_secs(),
                    err_tail(&spec.home)
                ));
            }
        }
        if !spec.system && !opts.linger {
            notes.push(
                "Sin --linger la unidad de usuario solo corre mientras haya una sesión abierta."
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
        if opts.unit_dir.is_none() {
            let _ = self.systemctl(spec, &["disable", "--now", &unit]);
            notes.push(format!("Unidad {unit} detenida y deshabilitada"));
        }
        match std::fs::remove_file(path) {
            Ok(()) => notes.push(format!("Borrado {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                notes.push(format!("{} no existía", path.display()));
            }
            Err(e) => return Err(format!("no pude borrar {}: {e}", path.display())),
        }
        if opts.unit_dir.is_none() {
            let _ = self.systemctl(spec, &["daemon-reload"]);
        }
        notes.push("Los datos del hogar no se tocaron.".into());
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
            let mut text = format!(
                "Servicio {} ({manager}): {}\n  archivo: {} ({})\n",
                spec.label,
                if ok {
                    "EN MARCHA"
                } else {
                    "NO está en marcha como servicio"
                },
                path.display(),
                if installed { "existe" } else { "no existe" },
            );
            text.push_str(&format!("  {manager}: {detail}\n"));
            text.push_str(&match answering {
                Some(pid) => format!("  jigd responde en {} (pid {pid})\n", socket.display()),
                None => format!("  jigd no responde en {}\n", socket.display()),
            });
            if answering.is_some() && !running {
                text.push_str(
                    "  Ojo: el jigd que responde no es el del servicio (se arrancó a mano).\n",
                );
            }
            if !installed {
                text.push_str("  Para instalarlo: jig service install\n");
            }
            out(&text);
        }
        if ok { 0 } else { 1 }
    }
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
