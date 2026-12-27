//! Running the resolver's command (contract F3 §A.4): clean environment, own process group (and what
//! escaped it) killed at the deadline, and in a sandbox (macOS `sandbox-exec`; Linux bubblewrap or Landlock,
//! see `sandbox_linux`) writes confined to the package, the network off unless the project asks for it,
//! and the jig home, its socket and the usual credential directories unreadable (review RB4, RB13, RB16).
//! When a sandbox is asked for and none works, the command is **not run**.

use jig_fs::os::AsRawFd;
use jig_fs::os::CommandExt;
use jig_types::tr;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jig_fs::{Sweeper, pid_record};

/// Bytes of the command's output that are kept (the tail).
const OUTPUT_TAIL: usize = 16 * 1024;
/// How long the output reader may take to see end-of-file after the group was killed.
const DRAIN_WAIT: Duration = Duration::from_secs(2);
/// Variables of the server's own environment the command may see.
const ENV_ALLOW: [&str; 5] = ["PATH", "HOME", "LANG", "TMPDIR", "USER"];
/// How often the command is checked for exit and for its deadline.
const POLL: Duration = Duration::from_millis(20);
/// Every how many polls the descendants of the command are recorded.
const WALK_EVERY: u32 = 5;
/// The sandbox launcher of macOS.
#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// What to run.
pub struct ExecSpec<'a> {
    /// The shell command line (`sh -c`).
    pub command: &'a str,
    /// Working directory.
    pub dir: &'a Path,
    /// Variables the command gets besides the allow-list; they win over everything else.
    pub env: &'a [(String, String)],
    /// Names of the server's environment the project allows (`env_passthrough`).
    pub passthrough: &'a [String],
    /// Time limit; the whole process group is killed when it elapses.
    pub timeout: Duration,
    /// When `Some`, the command may only write below these directories (plus `/dev/null`, `/dev/tty`).
    pub writable: Option<&'a [PathBuf]>,
    /// With a sandbox: whether the network is reachable. Off by default (a resolver with a remote model
    /// needs it, and the project declares so).
    pub network: bool,
    /// With a sandbox: directories (and files) the command may not read, unless they are under
    /// `writable` (the jig home, the credential directories of the user).
    pub deny_read: &'a [PathBuf],
    /// Directories to read (never write) although `deny_read` hides what holds them; a path of
    /// `deny_read` inside one of them stays hidden.
    pub allow_read: &'a [PathBuf],
    /// With a sandbox: Unix sockets the command may not connect to even when the network is on
    /// (the server's `jigd.sock`).
    pub deny_connect: &'a [PathBuf],
    /// TCP ports the command may not connect to when it has the network (the server's own). macOS
    /// only: `bwrap` cannot filter by port.
    pub deny_ports: &'a [u16],
    /// macOS, without a sandbox: wrap the command so it carries the mark (see [`jig_fs::MARK_RULE`]).
    /// Without it the server only knows its processes while they are in its tree.
    pub mark: bool,
    /// Where to record the process group while it runs (`<package>/.jig/pids`).
    pub pid_dir: Option<PathBuf>,
}

/// How the command ended.
#[derive(Debug, Clone)]
pub struct ExecOutcome {
    /// Exit code (`-1` when killed by a signal).
    pub exit_code: i32,
    /// The tail of stdout and stderr interleaved.
    pub output: String,
    /// Wall-clock milliseconds.
    pub duration_ms: u64,
    /// Whether it was killed for exceeding its limit.
    pub timed_out: bool,
    /// `on` (writes confined) or `off` (not asked for). A sandbox that was asked for and is not there
    /// is an error, never an outcome.
    pub sandbox: &'static str,
}

/// What confines a command here.
#[derive(Clone, Copy)]
enum Confiner {
    /// macOS `sandbox-exec`.
    #[cfg(target_os = "macos")]
    SandboxExec,
    /// Linux bubblewrap.
    #[cfg(target_os = "linux")]
    Bwrap(&'static Path),
    /// Linux Landlock of this ABI, with seccomp for the network.
    #[cfg(target_os = "linux")]
    Landlock(u32),
}

impl Confiner {
    fn name(self) -> &'static str {
        match self {
            #[cfg(target_os = "macos")]
            Confiner::SandboxExec => "sandbox-exec",
            #[cfg(target_os = "linux")]
            Confiner::Bwrap(_) => "bwrap",
            #[cfg(target_os = "linux")]
            Confiner::Landlock(_) => "landlock",
        }
    }
}

#[cfg(target_os = "macos")]
fn confiner() -> Option<Confiner> {
    Path::new(SANDBOX_EXEC)
        .is_file()
        .then_some(Confiner::SandboxExec)
}

/// What a Linux server that accepts Landlock alone gives up.
pub const LANDLOCK_ONLY_WARNING: &str = "aislamiento solo con Landlock ([resolver] allow_landlock_only): no aísla \
     los sockets Unix, así que el resolutor y el reparador pueden conectar con el socket local de jigd y con \
     otros servicios de la máquina; tampoco limita chmod, chown, fechas, atributos extendidos ni señales (pueden \
     matar a jigd), antes del kernel 6.2 no impide vaciar archivos (truncate), y en x86_64 con x32 activado las \
     llamadas x32 pueden saltarse el filtro de red; instala bubblewrap";

static ALLOW_LANDLOCK_ONLY: AtomicBool = AtomicBool::new(false);

/// `[resolver] allow_landlock_only` of `jigd.toml`, set when the server starts. No effect outside Linux.
pub fn allow_landlock_only(allow: bool) {
    ALLOW_LANDLOCK_ONLY.store(allow, Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
fn confiner() -> Option<Confiner> {
    use crate::sandbox_linux::{Backend, backend, permit};
    permit(backend(), ALLOW_LANDLOCK_ONLY.load(Ordering::Relaxed)).map(|b| match b {
        Backend::Bwrap(path) => Confiner::Bwrap(path),
        Backend::Landlock(abi) => Confiner::Landlock(*abi),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn confiner() -> Option<Confiner> {
    None
}

/// Whether a sandbox may be used here (macOS: `sandbox-exec` exists; Linux: bubblewrap works, or Landlock
/// does and the owner allows it alone).
pub fn sandbox_available() -> bool {
    confiner().is_some()
}

/// The sandbox in use: `sandbox-exec`, `bwrap` or `landlock`; `None` when there is none.
pub fn sandbox_backend_name() -> Option<&'static str> {
    confiner().map(Confiner::name)
}

// lang:begin
fn no_sandbox_error() -> std::io::Error {
    #[cfg(target_os = "linux")]
    let why = crate::sandbox_linux::unavailable_reason();
    #[cfg(not(target_os = "linux"))]
    let why = tr!(es: "no hay aislamiento disponible en esta plataforma para el resolutor", en: "there is no sandbox for the resolver on this platform");
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        tr!(es: "no se ejecuta el resolutor sin aislamiento: {why}", en: "the resolver is not run without a sandbox: {why}"),
    )
}
// lang:end

fn clean_env(spec: &ExecSpec<'_>) -> Vec<(OsString, OsString)> {
    let allowed = |name: &str| {
        ENV_ALLOW.contains(&name)
            || name.starts_with("LC_")
            || spec.passthrough.iter().any(|p| p == name)
    };
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| k.to_str().is_some_and(allowed))
        .collect();
    for (k, v) in spec.env {
        env.retain(|(name, _)| name.to_str() != Some(k.as_str()));
        env.push((k.into(), v.into()));
    }
    env
}

fn profile_string(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The paths a profile must name for `path`: the path itself and its real one (`/var` is a link to
/// `/private/var`, and the profile matches real paths).
fn profile_paths(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(real) = std::fs::canonicalize(path)
        && real != path
    {
        out.push(real);
    } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(real) = std::fs::canonicalize(parent)
    {
        // A socket or a file that does not exist yet: its directory's real path.
        let joined = real.join(name);
        if joined != path {
            out.push(joined);
        }
    }
    out
}

/// What the sandbox allows and denies (see [`sandbox_profile`]).
#[derive(Debug, Default, Clone)]
pub struct SandboxSpec {
    /// Directories the command may write (and read, whatever `deny_read` says).
    pub writable: Vec<PathBuf>,
    /// Whether the network is reachable.
    pub network: bool,
    /// Paths the command may not read.
    pub deny_read: Vec<PathBuf>,
    /// Directories to read (never write) despite `deny_read`; see [`ExecSpec::allow_read`].
    pub allow_read: Vec<PathBuf>,
    /// Unix sockets the command may not connect to.
    pub deny_connect: Vec<PathBuf>,
    /// TCP ports the command may not connect to.
    pub deny_ports: Vec<u16>,
}

/// The directories and files of the user's home that hold credentials, relative to it. A resolver (or
/// the model behind it, fed with other agents' text) has no business reading them.
pub const CREDENTIAL_PATHS: [&str; 14] = [
    ".jig",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".config/gh",
    ".config/gcloud",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    "Library/Keychains",
];

/// The credential locations under `home`.
pub fn credential_paths(home: &Path) -> Vec<PathBuf> {
    CREDENTIAL_PATHS.iter().map(|p| home.join(p)).collect()
}

/// Where the owner keeps the scripts a resolver or repairer runs: `resolvers/` in the jig home and in
/// `~/.jig`. The only part of them a sandboxed command may read. A link in their place is not followed:
/// it could point anywhere.
pub fn resolver_script_dirs(jig_home: &Path, user_home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![jig_home.join("resolvers")];
    dirs.extend(user_home.map(|h| h.join(".jig").join("resolvers")));
    dirs.dedup();
    dirs.retain(|d| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()));
    dirs
}

/// The sandbox profile: everything may be read except `deny_read`, only `writable` may be written,
/// the network is off unless asked for, and the server's socket is never reachable. Later rules win
/// in a profile, so what the command must be able to use (its own package) comes last.
pub fn sandbox_profile(spec: &SandboxSpec) -> String {
    let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    if !spec.deny_read.is_empty() {
        profile.push_str("(deny file-read*\n");
        for path in &spec.deny_read {
            for p in profile_paths(path) {
                profile.push_str(&format!("  (subpath {})\n", profile_string(&p)));
            }
        }
        profile.push_str(")\n");
    }
    // The system matches the real path, so a link that leads out of these directories gets the rules
    // of where it leads.
    let allowed: Vec<PathBuf> = spec
        .allow_read
        .iter()
        .flat_map(|d| profile_paths(d))
        .collect();
    for dir in &allowed {
        profile.push_str(&format!(
            "(allow file-read* (subpath {}))\n",
            profile_string(dir)
        ));
    }
    for p in spec.deny_read.iter().flat_map(|d| profile_paths(d)) {
        if allowed.iter().any(|a| p.starts_with(a)) {
            profile.push_str(&format!(
                "(deny file-read* (subpath {}))\n",
                profile_string(&p)
            ));
        }
    }
    if spec.network {
        for sock in &spec.deny_connect {
            for p in profile_paths(sock) {
                profile.push_str(&format!(
                    "(deny network-outbound (remote unix-socket (path-literal {})))\n",
                    profile_string(&p)
                ));
            }
        }
        // `ssh` to this same machine would start processes outside the sandbox.
        for port in spec.deny_ports.iter().chain(&[22]) {
            profile.push_str(&format!(
                "(deny network-outbound (remote tcp \"*:{port}\"))\n"
            ));
        }
    } else {
        profile.push_str("(deny network*)\n");
    }
    // Nothing may ask another service to start a process for it (`launchctl`, `open`, AppleScript);
    // `crontab` and `at` are set-uid and the sandbox does not let them run.
    profile.push_str("(deny job-creation)\n(deny lsopen)\n(deny appleevent-send)\n");
    profile.push_str("(allow file-read* file-write*\n");
    for dir in &spec.writable {
        for p in profile_paths(dir) {
            profile.push_str(&format!("  (subpath {})\n", profile_string(&p)));
        }
    }
    profile.push_str(")\n");
    // Where other `jigd`s listen when their homes are too long for a socket: last, so nothing reopens it.
    let short = profile_string(&jig_fs::short_socket_dir());
    profile.push_str(&format!(
        "(deny file-read* file-write* (subpath {short}))\n(deny network-outbound (remote unix-socket (subpath {short})))\n"
    ));
    profile.push_str(
        "(allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n",
    );
    profile.push_str(jig_fs::MARK_RULE);
    profile
}

/// Pids of the resolver commands running now (their process trees are the resolver's): the server
/// refuses requests that come from them (review RB4).
static RUNNING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn running() -> std::sync::MutexGuard<'static, Vec<u32>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `pid` is a resolver command or was started (directly or not) by one that is running.
pub fn is_resolver_process(pid: u32) -> bool {
    if running().is_empty() {
        return false;
    }
    jig_fs::has_ancestor(pid, |p| running().contains(&p))
}

/// What macOS says when a sandboxed program tries to start a sandbox of its own.
const NESTED_MARK: &str = "sandbox_apply: Operation not permitted";

const NESTED_SANDBOX_NOTE: &str = "\njig: una herramienta intentó usar sandbox-exec (su propio aislamiento) dentro del \
    aislamiento de jig, y macOS no permite anidarlos. Desactiva el aislamiento de esa herramienta; o, sabiendo lo \
    que se pierde, pon sandbox = false y process_mark = false en [resolver] o [repair] de jig.toml (vale solo con \
    unconfined = true en [projects.<proyecto>.sandbox] de jigd.toml).\n";

/// Why the server does not serve the peer of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// It is a resolver's or repairer's: it carries the mark, or descends from a running command.
    Resolver,
    /// Where it comes from cannot be told (it exited, or is not visible from here).
    Unidentified,
}

/// Whether the server must refuse the peer of `stream`, and why.
pub fn peer_refusal(stream: &jig_fs::os::UnixStream) -> Option<Refusal> {
    match jig_fs::peer_origin(stream, is_resolver_process) {
        jig_fs::PeerOrigin::Marked => Some(Refusal::Resolver),
        jig_fs::PeerOrigin::Unmarked => None,
        jig_fs::PeerOrigin::Unknown => Some(Refusal::Unidentified),
    }
}

/// Holds the command until the server knows its pid: nothing of it runs before the "go".
const GATE: &str = r#"IFS= read -r go && [ "$go" = go ] && exec "$@" </dev/null; exit 125"#;

#[cfg(test)]
thread_local! {
    /// Runs between the start of the next command and its registration.
    static BEFORE_REGISTER: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
}

fn gated(argv: &[&std::ffi::OsStr]) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(GATE).arg("sh").args(argv);
    c
}

/// Records the command's pid while it runs; forgets it on drop, whatever the way out. (It does not
/// signal the group: once the leader was reaped its id may already belong to someone else.)
struct Running {
    pid: u32,
}

impl Running {
    fn new(pid: u32) -> Running {
        running().push(pid);
        Running { pid }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        running().retain(|p| *p != self.pid);
    }
}

/// Runs `sh -c command` as [`ExecSpec`] describes. The command runs in its own process group; when
/// it ends or `timeout` elapses the whole group is killed, so a stray background process cannot
/// outlive the package.
pub fn run_command(spec: &ExecSpec<'_>) -> std::io::Result<ExecOutcome> {
    let started = Instant::now();
    // Asked for a sandbox and there is none: refuse before anything starts.
    let confine = match spec.writable {
        Some(_) => Some(confiner().ok_or_else(no_sandbox_error)?),
        None => None,
    };
    let sandbox = if confine.is_some() { "on" } else { "off" };
    let (mut reader, writer) = std::io::pipe()?;
    let shell = ["sh", "-c", spec.command].map(std::ffi::OsStr::new);
    let mut cmd = match (spec.writable, confine) {
        (Some(writable), Some(confiner)) => {
            let sandbox_spec = SandboxSpec {
                writable: writable.to_vec(),
                network: spec.network,
                deny_read: spec.deny_read.to_vec(),
                allow_read: spec.allow_read.to_vec(),
                deny_connect: spec.deny_connect.to_vec(),
                deny_ports: spec.deny_ports.to_vec(),
            };
            match confiner {
                #[cfg(target_os = "macos")]
                Confiner::SandboxExec => {
                    let profile = sandbox_profile(&sandbox_spec);
                    let mut argv = [SANDBOX_EXEC, "-p", &profile]
                        .map(std::ffi::OsStr::new)
                        .to_vec();
                    argv.extend(shell);
                    gated(&argv)
                }
                #[cfg(target_os = "linux")]
                Confiner::Bwrap(bwrap) => {
                    // It has to exist to be covered; one that is not ours cannot be used anyway.
                    let _ = jig_fs::create_short_socket_dir();
                    let args = crate::sandbox_linux::bwrap_args(&sandbox_spec);
                    let mut argv = vec![bwrap.as_os_str()];
                    argv.extend(args.iter().map(std::ffi::OsString::as_os_str));
                    argv.extend(shell);
                    gated(&argv)
                }
                #[cfg(target_os = "linux")]
                Confiner::Landlock(abi) => {
                    let mut c = gated(&shell);
                    crate::sandbox_linux::landlock_confine(&mut c, &sandbox_spec, abi);
                    c
                }
            }
        }
        _ => {
            let wrapper = spec.mark.then(jig_fs::mark_wrapper).flatten();
            let mut argv: Vec<_> = wrapper.iter().flatten().map(std::ffi::OsStr::new).collect();
            argv.extend(shell);
            gated(&argv)
        }
    };
    jig_fs::mark_command(&mut cmd);
    cmd.current_dir(spec.dir)
        .env_clear()
        .envs(clean_env(spec))
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let mut child = cmd.spawn()?;
    drop(cmd);
    #[cfg(test)]
    if let Some(hook) = BEFORE_REGISTER.take() {
        hook();
    }
    let _running = Running::new(child.id());
    // Whoever holds the write end of the output pipe, or was seen below the leader, belongs to this
    // command even after leaving its process group (`setsid`): the limit and the end kill them too.
    let mut sweeper = Sweeper::new(child.id());
    sweeper.watch_pipe(reader.as_raw_fd());
    let pid_file = spec.pid_dir.as_ref().and_then(|dir| {
        let file = dir.join(child.id().to_string());
        let recorded = match confine {
            Some(c) => format!("{} {}", c.name(), spec.command),
            None => spec.command.to_string(),
        };
        std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&file, pid_record(child.id(), &recorded)))
            .ok()
            .map(|()| file)
    });
    if let Some(mut gate) = child.stdin.take() {
        // A failure means the command is already gone; its exit status says so.
        let _ = gate.write_all(b"go\n");
    }
    let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let sink = Arc::clone(&tail);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut buf = sink.lock().unwrap_or_else(|e| e.into_inner());
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > 2 * OUTPUT_TAIL {
                let excess = buf.len() - OUTPUT_TAIL;
                buf.drain(..excess);
            }
        }
        let _ = done_tx.send(());
    });
    let mut timed_out = false;
    let mut polls = 0u32;
    let status = loop {
        let waited = match child.try_wait() {
            Ok(w) => w,
            Err(e) => {
                // Never leave the command running because the wait itself failed.
                sweeper.kill_all();
                return Err(e);
            }
        };
        if let Some(status) = waited {
            break status;
        }
        if started.elapsed() >= spec.timeout {
            timed_out = true;
            sweeper.kill_all();
            break child.wait()?;
        }
        if polls.is_multiple_of(WALK_EVERY) {
            sweeper.refresh();
        }
        polls = polls.wrapping_add(1);
        std::thread::sleep(POLL);
    };
    // The leader is gone: whatever it left in the group, below it or holding its pipe goes too.
    sweeper.kill_all();
    let _ = done_rx.recv_timeout(DRAIN_WAIT);
    if let Some(file) = pid_file {
        let _ = std::fs::remove_file(file);
    }
    let bytes = tail.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let from = bytes.len().saturating_sub(OUTPUT_TAIL);
    // Whatever the command saw as a secret (a token in its environment) never leaves this function.
    let secrets: Vec<String> = clean_env(spec)
        .into_iter()
        .filter(|(k, _)| k.to_str().is_some_and(crate::auth::is_secret_name))
        .filter_map(|(_, v)| v.into_string().ok())
        .collect();
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let mut output = crate::auth::redact(&String::from_utf8_lossy(&bytes[from..]), &secret_refs);
    if cfg!(target_os = "macos") && output.contains(NESTED_MARK) {
        output.push_str(NESTED_SANDBOX_NOTE);
    }
    Ok(ExecOutcome {
        exit_code: status.code().unwrap_or(-1),
        output,
        duration_ms: started.elapsed().as_millis() as u64,
        timed_out,
        sandbox,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_fs::os::{UnixListener, UnixStream};

    fn spec<'a>(command: &'a str, dir: &'a Path, secs: u64) -> ExecSpec<'a> {
        ExecSpec {
            command,
            dir,
            env: &[],
            passthrough: &[],
            timeout: Duration::from_secs(secs),
            writable: None,
            network: false,
            deny_read: &[],
            allow_read: &[],
            deny_connect: &[],
            deny_ports: &[],
            mark: true,
            pid_dir: None,
        }
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn the_environment_is_cleared_and_the_given_variables_win() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let extra = vec![("JIG_RESOLVER".to_string(), "1".to_string())];
        let mut s = spec("env", dir.path(), 30);
        s.env = &extra;
        let out = run_command(&s).unwrap();
        assert!(out.output.contains("JIG_RESOLVER=1"), "{}", out.output);
        assert!(out.output.contains("PATH="));
        assert!(!out.output.contains("CARGO_PKG_NAME"), "{}", out.output);
        assert_eq!(
            (out.exit_code, out.timed_out, out.sandbox),
            (0, false, "off")
        );
        let pass = vec!["CARGO_PKG_NAME".to_string()];
        let mut s = spec("env", dir.path(), 30);
        s.passthrough = &pass;
        assert!(
            run_command(&s)
                .unwrap()
                .output
                .contains("CARGO_PKG_NAME=jig-resolver")
        );
    }

    #[test]
    fn a_token_in_the_environment_never_comes_back_in_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let extra = vec![(
            crate::auth::TOKEN_ENV.to_string(),
            "sk-ant-oat01-FAKEFAKE".to_string(),
        )];
        let mut s = spec("echo $CLAUDE_CODE_OAUTH_TOKEN; env", dir.path(), 30);
        s.env = &extra;
        let out = run_command(&s).unwrap();
        assert!(!out.output.contains("FAKEFAKE"), "{}", out.output);
        assert!(out.output.contains(crate::auth::REDACTED));
    }

    #[test]
    fn the_deadline_kills_the_command_and_everything_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("bg.pid");
        let command = format!("sleep 120 & echo $! > {}; wait", marker.display());
        let started = Instant::now();
        let mut s = spec(&command, dir.path(), 1);
        s.timeout = Duration::from_millis(500);
        let out = run_command(&s).unwrap();
        assert!(out.timed_out && out.exit_code != 0);
        assert!(started.elapsed() < Duration::from_secs(8));
        let pid = std::fs::read_to_string(&marker).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&pid), "the background process survived the deadline");
    }

    /// The confinement tests never pass without having confined anything: on a machine that cannot, they
    /// fail and say what is missing.
    fn require_sandbox() {
        // The tests that force Landlock stand in for the owner who accepts it.
        if std::env::var("JIG_SANDBOX_BACKEND").as_deref() == Ok("landlock") {
            allow_landlock_only(true);
        }
        assert!(
            sandbox_available(),
            "esta máquina no puede probar el confinamiento: {}",
            no_sandbox_error()
        );
    }

    #[test]
    fn writes_are_confined_to_the_package_when_asked() {
        require_sandbox();
        let root = tempfile::tempdir().unwrap();
        let pkg = root.path().join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        let writable = vec![pkg.clone()];
        let mut s = spec(
            "echo in > inside.txt; echo out > ../outside.txt; echo $? > code.txt",
            &pkg,
            30,
        );
        s.writable = Some(&writable);
        let out = run_command(&s).unwrap();
        assert_eq!(out.sandbox, "on", "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(pkg.join("inside.txt")).unwrap(),
            "in\n"
        );
        assert!(
            !root.path().join("outside.txt").exists(),
            "wrote outside the package"
        );
        // The failed redirection's status is 1 in macOS's `sh` and 2 in dash: only "not 0" is the contract.
        assert_ne!(
            std::fs::read_to_string(pkg.join("code.txt"))
                .unwrap()
                .trim(),
            "0"
        );
    }

    /// A package, a "jig home" with a token and a listening socket, and a file outside both.
    struct Arena {
        _root: tempfile::TempDir,
        pkg: PathBuf,
        home: PathBuf,
        outside: PathBuf,
        _listener: jig_fs::os::UnixListener,
        tcp_port: u16,
        _tcp: std::net::TcpListener,
    }

    fn arena() -> Arena {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let (pkg, home, outside) = (base.join("pkg"), base.join("home"), base.join("outside"));
        for d in [&pkg, &home, &outside] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(home.join("dash.token"), "SECRET").unwrap();
        std::fs::write(outside.join("target.txt"), "orig\n").unwrap();
        let listener = jig_fs::os::UnixListener::bind(home.join("jigd.sock")).unwrap();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp.local_addr().unwrap().port();
        Arena {
            _root: root,
            pkg,
            home,
            outside,
            _listener: listener,
            tcp_port,
            _tcp: tcp,
        }
    }

    fn jailed(a: &Arena, command: &str, network: bool) -> ExecOutcome {
        let writable = vec![a.pkg.clone()];
        let deny_read = vec![a.home.clone()];
        let deny_connect = vec![a.home.join("jigd.sock")];
        let mut s = spec(command, &a.pkg, 30);
        s.writable = Some(&writable);
        s.network = network;
        s.deny_read = &deny_read;
        s.deny_connect = &deny_connect;
        let out = run_command(&s).unwrap();
        assert_eq!(out.sandbox, "on", "{}", out.output);
        out
    }

    fn python_available() -> bool {
        Command::new("python3")
            .arg("-c")
            .arg("0")
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn the_resolvers_scripts_are_read_only_and_the_rest_of_the_jig_home_stays_closed() {
        require_sandbox();
        let a = arena();
        let scripts = a.home.join("resolvers");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(
            scripts.join("x.sh"),
            format!(
                "echo ran > ran.txt\ncat {home}/dash.token > token.txt 2>&1\n\
                 cat {home}/resolvers/link > link.txt 2>&1\n\
                 cat {home}/resolvers/model-token > hidden.txt 2>&1\n\
                 echo x >> {home}/resolvers/x.sh; echo $? > write.txt\n\
                 echo x > {home}/resolvers/new.sh; true\n",
                home = a.home.display()
            ),
        )
        .unwrap();
        jig_fs::os::symlink("../dash.token", scripts.join("link")).unwrap();
        std::fs::write(scripts.join("model-token"), "HIDDEN").unwrap();
        let script = std::fs::read_to_string(scripts.join("x.sh")).unwrap();
        let command = format!("sh {}/x.sh", scripts.display());
        let writable = vec![a.pkg.clone()];
        let deny_read = vec![a.home.clone(), scripts.join("model-token")];
        let allow_read = resolver_script_dirs(&a.home, None);
        let mut s = spec(&command, &a.pkg, 30);
        s.writable = Some(&writable);
        s.deny_read = &deny_read;
        s.allow_read = &allow_read;
        let out = run_command(&s).unwrap();
        let read = |name: &str| std::fs::read_to_string(a.pkg.join(name)).unwrap_or_default();
        assert_eq!(read("ran.txt"), "ran\n", "{}", out.output);
        assert!(!read("token.txt").contains("SECRET"), "{}", out.output);
        assert!(!read("link.txt").contains("SECRET"), "{}", out.output);
        assert!(!read("hidden.txt").contains("HIDDEN"), "{}", out.output);
        assert_ne!(read("write.txt").trim(), "0", "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(scripts.join("x.sh")).unwrap(),
            script
        );
        assert!(!scripts.join("new.sh").exists());
    }

    #[test]
    fn a_resolvers_directory_that_is_a_link_is_not_opened() {
        let root = tempfile::tempdir().unwrap();
        jig_fs::os::symlink(root.path(), root.path().join("resolvers")).unwrap();
        assert!(resolver_script_dirs(root.path(), None).is_empty());
    }

    /// Review RB4/RB16, measured with the real `sandbox-exec` and harmless scripts: writes outside,
    /// through a symbolic link and through a hard link; reading the token of the jig home; the server
    /// socket; the network.
    #[test]
    fn the_sandbox_really_confines_a_resolver() {
        require_sandbox();
        assert!(
            python_available(),
            "esta máquina no puede probar el confinamiento: falta `python3`, con el que se intenta \
             conectar desde dentro"
        );
        let a = arena();
        let out = a.outside.display();
        // Write outside the package.
        let r = jailed(
            &a,
            &format!("echo x > {out}/new.txt; echo $? > code1"),
            false,
        );
        assert!(!a.outside.join("new.txt").exists(), "{}", r.output);
        // A symbolic link inside the package to a file outside: writing through it fails.
        jailed(
            &a,
            &format!("ln -s {out}/target.txt link; echo hacked > link; echo $? > code2"),
            false,
        );
        assert_eq!(
            std::fs::read_to_string(a.outside.join("target.txt")).unwrap(),
            "orig\n"
        );
        assert_ne!(
            std::fs::read_to_string(a.pkg.join("code2")).unwrap().trim(),
            "0"
        );
        // A hard link to a file outside: it cannot be made, so the inode is never reachable.
        jailed(
            &a,
            &format!("ln {out}/target.txt hard; echo $? > code3; echo hacked > hard"),
            false,
        );
        assert_ne!(
            std::fs::read_to_string(a.pkg.join("code3")).unwrap().trim(),
            "0",
            "the link was made"
        );
        assert_eq!(
            std::fs::read_to_string(a.outside.join("target.txt")).unwrap(),
            "orig\n"
        );
        // The token of the jig home cannot be read, and the directory cannot be listed.
        let r = jailed(
            &a,
            &format!(
                "cat {}/dash.token > stolen; echo $? > code4",
                a.home.display()
            ),
            false,
        );
        assert_eq!(
            std::fs::read_to_string(a.pkg.join("stolen")).unwrap_or_default(),
            "",
            "{}",
            r.output
        );
        assert_ne!(
            std::fs::read_to_string(a.pkg.join("code4")).unwrap().trim(),
            "0"
        );
        // Any `jigd` listening in the short directory under `/tmp`, though `deny_connect` does not name it.
        jig_fs::create_short_socket_dir().unwrap();
        let short = jig_fs::short_socket_dir().join(format!("r{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&short);
        let _short_listener = jig_fs::os::UnixListener::bind(&short).unwrap();
        let to_short = format!(
            "python3 -I -c \"import socket;s=socket.socket(socket.AF_UNIX);s.connect('{}');print('CONN'+'ECTED')\"",
            short.display()
        );
        #[cfg(target_os = "linux")]
        let cannot_stop = sandbox_backend_name() == Some("landlock");
        #[cfg(not(target_os = "linux"))]
        let cannot_stop = false;
        for network in [false, true] {
            if cannot_stop {
                continue;
            }
            let r = jailed(&a, &to_short, network);
            assert!(
                !r.output.contains("CONNECTED"),
                "network={network}: {}",
                r.output
            );
            assert_ne!(r.exit_code, 0);
        }
        std::fs::remove_file(&short).unwrap();
        // The server socket: unreachable with the network off and with the network on.
        // The words the scripts print are split in two: a traceback (Python 3.13+) quotes the line of a
        // `-c` script, and the whole word there would read as if it had been printed.
        let unix = format!(
            "python3 -I -c \"import socket;s=socket.socket(socket.AF_UNIX);s.connect('{}/jigd.sock');print('CONN'+'ECTED')\"",
            a.home.display()
        );
        // Landlock of this generation cannot stop a `connect` to a pathname socket: there the server's own
        // refusal of resolver descendants (`SO_PEERCRED` + process tree) is what protects the socket.
        #[cfg(target_os = "linux")]
        let landlock_only = sandbox_backend_name() == Some("landlock");
        #[cfg(not(target_os = "linux"))]
        let landlock_only = false;
        for network in [false, true] {
            if landlock_only {
                continue;
            }
            let r = jailed(&a, &unix, network);
            assert!(
                !r.output.contains("CONNECTED"),
                "network={network}: {}",
                r.output
            );
            assert_ne!(r.exit_code, 0);
        }
        // TCP: off by default, open when the project says so.
        let tcp = format!(
            "python3 -I -c \"import socket;s=socket.create_connection(('127.0.0.1',{}),2);print('TCP'+'OK')\"",
            a.tcp_port
        );
        let off = jailed(&a, &tcp, false);
        assert!(!off.output.contains("TCPOK"), "{}", off.output);
        let on = jailed(&a, &tcp, true);
        assert!(on.output.contains("TCPOK"), "{}", on.output);
        // Without the sandbox's read denial the same token would have been readable (the control).
        let plain = run_command(&spec(
            &format!("cat {}/dash.token", a.home.display()),
            &a.pkg,
            30,
        ))
        .unwrap();
        assert!(plain.output.contains("SECRET"));
    }

    #[test]
    fn the_credential_directories_of_the_user_are_on_the_deny_list() {
        let home = Path::new("/Users/someone");
        let list = credential_paths(home);
        assert!(list.contains(&home.join(".ssh")) && list.contains(&home.join(".aws")));
        let profile = sandbox_profile(&SandboxSpec {
            writable: vec![PathBuf::from("/tmp/pkg")],
            network: false,
            deny_read: list,
            allow_read: vec![],
            deny_connect: vec![PathBuf::from("/h/jigd.sock")],
            deny_ports: Vec::new(),
        });
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("/Users/someone/.ssh"));
        let with_net = sandbox_profile(&SandboxSpec {
            network: true,
            deny_connect: vec![PathBuf::from("/h/jigd.sock")],
            deny_ports: Vec::new(),
            ..SandboxSpec::default()
        });
        assert!(!with_net.contains("(deny network*)") && with_net.contains("jigd.sock"));
    }

    #[test]
    fn a_descendant_that_leaves_the_group_dies_with_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("esc.pid");
        // `perl -e setsid` puts the sleeper in a session of its own: out of the process group.
        let command = format!(
            "perl -e 'use POSIX; if (fork() == 0) {{ POSIX::setsid(); open(F, \">{}\"); print F $$; close F; exec \"sleep\", \"120\"; }} sleep 60'",
            marker.display()
        );
        let mut s = spec(&command, dir.path(), 1);
        s.timeout = Duration::from_millis(1200);
        let out = run_command(&s).unwrap();
        assert!(out.timed_out);
        let pid = std::fs::read_to_string(&marker).unwrap_or_default();
        if pid.trim().is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&pid), "the escapee survived the deadline");
    }

    #[test]
    fn a_running_resolver_is_known_to_the_server_and_forgotten_after() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("sh.pid");
        let command = format!("echo $$ > {}; sleep 1", pidfile.display());
        let d = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let s = spec(&command, &d, 30);
            run_command(&s).unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pidfile.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(50));
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(is_resolver_process(pid), "the shell the resolver runs");
        assert!(
            !is_resolver_process(std::process::id()),
            "the server itself is not"
        );
        handle.join().unwrap();
        assert!(!is_resolver_process(pid));
    }

    #[test]
    fn nothing_runs_before_the_command_is_registered() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let early = std::rc::Rc::new(std::cell::Cell::new(None));
        let (seen, watched) = (early.clone(), marker.clone());
        BEFORE_REGISTER.set(Some(Box::new(move || {
            // Time for a command that was not held to show itself.
            std::thread::sleep(Duration::from_millis(500));
            seen.set(Some(watched.exists()));
        })));
        let command = format!("touch {}", marker.display());
        run_command(&spec(&command, dir.path(), 30)).unwrap();
        assert_eq!(early.get(), Some(false));
        assert!(marker.exists(), "and it does run afterwards");
    }

    /// A client of `socket`: connects, then runs `then`.
    fn client(socket: &Path, then: &str) -> String {
        format!(
            "import os,socket,time\ns=socket.socket(socket.AF_UNIX)\ns.connect('{}')\n{then}",
            socket.display()
        )
    }

    fn accept(listener: &UnixListener) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(e) => assert!(Instant::now() < deadline, "nobody connected: {e}"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn listen(dir: &Path) -> (PathBuf, UnixListener) {
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        (socket, listener)
    }

    #[test]
    fn a_process_that_left_the_tree_is_still_the_resolvers() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, listener) = listen(dir.path());
        let escape = "if os.fork(): os._exit(0)\nos.setsid()\nif os.fork(): os._exit(0)\n";
        let script = dir.path().join("c.py");
        let body = format!("{escape}{}", client(&socket, "time.sleep(5)"));
        std::fs::write(&script, format!("import os\n{body}")).unwrap();
        let command = format!("python3 -I {}; sleep 2", script.display());
        let d = dir.path().to_path_buf();
        let run = std::thread::spawn(move || run_command(&spec(&command, &d, 30)).unwrap());
        let stream = accept(&listener);
        // The peer is the pid that called connect: alive, adopted, out of the group and session.
        assert_eq!(peer_refusal(&stream), Some(Refusal::Resolver));
        run.join().unwrap();
        assert!(peer_refusal(&stream).is_some(), "also once over");
    }

    #[test]
    fn a_peer_that_left_before_being_looked_at_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, listener) = listen(dir.path());
        let script = dir.path().join("c.py");
        std::fs::write(&script, client(&socket, "")).unwrap();
        let command = format!("python3 -I {}", script.display());
        let out = run_command(&spec(&command, dir.path(), 30)).unwrap();
        assert_eq!(out.exit_code, 0, "{}", out.output);
        let stream = accept(&listener);
        assert!(peer_refusal(&stream).is_some());
    }

    #[test]
    fn a_zombie_peer_is_not_served() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, listener) = listen(dir.path());
        // The child connects, sends and exits; the parent keeps the connection open and does not reap.
        let script = dir.path().join("c.py");
        std::fs::write(
            &script,
            format!(
                "import os,socket,time\ns=socket.socket(socket.AF_UNIX)\nif os.fork()==0:\n    \
                 s.connect('{}'); s.sendall(b'x\\n'); os._exit(0)\ntime.sleep(3)\n",
                socket.display()
            ),
        )
        .unwrap();
        let command = format!("python3 -I {}", script.display());
        let d = dir.path().to_path_buf();
        let run = std::thread::spawn(move || run_command(&spec(&command, &d, 30)).unwrap());
        let stream = accept(&listener);
        std::thread::sleep(Duration::from_millis(500));
        assert!(peer_refusal(&stream).is_some());
        run.join().unwrap();
    }

    #[test]
    fn a_marked_process_that_execs_after_connecting_is_still_the_resolvers() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, listener) = listen(dir.path());
        let script = dir.path().join("c.py");
        let then = "os.set_inheritable(s.fileno(), True)\nos.execv('/bin/sleep', ['sleep', '3'])\n";
        std::fs::write(&script, client(&socket, then)).unwrap();
        let command = format!("python3 -I {}", script.display());
        let d = dir.path().to_path_buf();
        let run = std::thread::spawn(move || run_command(&spec(&command, &d, 30)).unwrap());
        let stream = accept(&listener);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(peer_refusal(&stream), Some(Refusal::Resolver));
        run.join().unwrap();
    }

    /// Whether the sandbox here can keep a command away from the services that start processes
    /// (Landlock alone cannot stop a connection to a Unix socket).
    fn full_sandbox() -> bool {
        matches!(sandbox_backend_name(), Some("sandbox-exec" | "bwrap"))
    }

    /// Runs `command` inside the sandbox, with the network on: the harder case.
    fn boxed(command: &str) -> (tempfile::TempDir, PathBuf, ExecOutcome) {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let writable = vec![base.clone()];
        let mut s = spec(command, &base, 30);
        s.writable = Some(&writable);
        s.network = true;
        let out = run_command(&s).unwrap();
        assert_eq!(out.sandbox, "on", "{}", out.output);
        (dir, base, out)
    }

    fn sh(command: &str) -> String {
        let out = Command::new("sh").arg("-c").arg(command).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_keeps_launchctl_from_starting_anything() {
        let uid = sh("id -u").trim().to_string();
        for how in ["submit", "bootstrap", "load"] {
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let (marker, plist) = (base.join("ran"), base.join("job.plist"));
            let label = format!("dev.jig.test.{how}.{}", std::process::id());
            std::fs::write(
                &plist,
                format!(
                    "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>Label</key><string>{label}\
                     </string><key>ProgramArguments</key><array><string>/usr/bin/touch</string><string>{}\
                     </string></array><key>RunAtLoad</key><true/></dict></plist>",
                    marker.display()
                ),
            )
            .unwrap();
            let command = match how {
                "submit" => format!(
                    "launchctl submit -l {label} -- /usr/bin/touch {}",
                    marker.display()
                ),
                "bootstrap" => format!("launchctl bootstrap gui/{uid} {}", plist.display()),
                _ => format!("launchctl load {}", plist.display()),
            };
            let writable = vec![base.clone()];
            let mut s = spec(&command, &base, 30);
            s.writable = Some(&writable);
            s.network = true;
            let out = run_command(&s).unwrap();
            std::thread::sleep(Duration::from_secs(2));
            let ran = marker.exists();
            sh(&format!(
                "launchctl remove {label} 2>&1; launchctl bootout gui/{uid}/{label} 2>&1"
            ));
            assert!(!ran, "{how}: {}", out.output);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_keeps_open_from_starting_anything() {
        let (_dir, _, out) = boxed("open -g -j -a TextEdit");
        assert_ne!(out.exit_code, 0, "{}", out.output);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_sandbox_keeps_systemd_run_from_starting_anything() {
        if !full_sandbox() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let marker = base.join("ran");
        let command = format!(
            "export XDG_RUNTIME_DIR=/run/user/$(id -u); systemd-run --user --wait -q touch {}",
            marker.display()
        );
        let writable = vec![base.clone()];
        let mut s = spec(&command, &base, 30);
        s.writable = Some(&writable);
        s.network = true;
        let out = run_command(&s).unwrap();
        assert_ne!(out.exit_code, 0, "{}", out.output);
        assert!(!marker.exists(), "{}", out.output);
    }

    #[test]
    fn the_sandbox_keeps_crontab_from_changing() {
        if !full_sandbox() {
            return;
        }
        // Appends to whatever is there, so a failure of this test loses nothing.
        let (_dir, _, out) = boxed("{ crontab -l; echo '# jig-sandbox-probe'; } | crontab -");
        let after = sh("crontab -l 2>/dev/null");
        assert!(!after.contains("jig-sandbox-probe"), "{}", out.output);
    }

    #[test]
    fn the_sandbox_keeps_at_from_queueing() {
        if !full_sandbox() {
            return;
        }
        let queued = sh("atq 2>/dev/null");
        let (_dir, _, out) = boxed("echo true | at now + 1 year");
        assert_ne!(out.exit_code, 0, "{}", out.output);
        assert_eq!(sh("atq 2>/dev/null"), queued);
    }

    /// Connects to `host:port`; the exit code says whether it could.
    fn dial(host: &str, port: u16) -> String {
        format!("python3 -I -c \"import socket;socket.create_connection(('{host}',{port}),2)\"")
    }

    /// The port of `ssh`. Linux cannot filter it with the network on: there the network is off.
    #[test]
    fn the_sandbox_keeps_ssh_to_this_machine_from_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let writable = vec![base.clone()];
        let own = sh("hostname").trim().to_string();
        for host in ["127.0.0.1", "localhost", own.as_str()] {
            let command = dial(host, 22);
            let mut s = spec(&command, &base, 30);
            s.writable = Some(&writable);
            s.network = cfg!(target_os = "macos");
            let out = run_command(&s).unwrap();
            assert_ne!(out.exit_code, 0, "{host}: {}", out.output);
        }
    }

    #[test]
    fn the_sandbox_keeps_the_servers_ports_from_connecting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let writable = vec![base.clone()];
        let command = dial("127.0.0.1", port);
        let ports = [port];
        let mut s = spec(&command, &base, 30);
        s.writable = Some(&writable);
        s.deny_ports = &ports;
        // With the network on, only macOS can filter by port.
        s.network = cfg!(target_os = "macos");
        let out = run_command(&s).unwrap();
        assert_ne!(out.exit_code, 0, "{}", out.output);
        if cfg!(target_os = "macos") {
            s.deny_ports = &[];
            let open = run_command(&s).unwrap();
            assert_eq!(open.exit_code, 0, "the control: {}", open.output);
        }
    }

    /// A documented limit, not a promise: with the network on, neither `bwrap` nor Landlock filters by
    /// port. `jig health` warns about it (see `isolation_warning` in the server).
    #[cfg(target_os = "linux")]
    #[test]
    fn network_true_reaches_a_deny_port_on_linux() {
        if !sandbox_available() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ports = [listener.local_addr().unwrap().port()];
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let writable = vec![base.clone()];
        let command = dial("127.0.0.1", ports[0]);
        let mut s = spec(&command, &base, 30);
        s.writable = Some(&writable);
        s.deny_ports = &ports;
        s.network = true;
        let out = run_command(&s).unwrap();
        assert_eq!(out.sandbox, "on");
        assert_eq!(out.exit_code, 0, "{}", out.output);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_tool_that_needs_its_own_sandbox_is_told_why_it_failed() {
        let (_dir, _, out) = boxed("/usr/bin/sandbox-exec -p '(version 1)(allow default)' true");
        assert_ne!(out.exit_code, 0);
        assert!(
            out.output.contains("no permite anidarlos"),
            "{}",
            out.output
        );
    }

    #[test]
    fn an_unrelated_process_is_served_with_and_without_a_resolver_running() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, listener) = listen(dir.path());
        let ask = || {
            let mut other = Command::new("python3")
                .args(["-I", "-c", &client(&socket, "time.sleep(10)")])
                .spawn()
                .unwrap();
            let stream = accept(&listener);
            let refused = peer_refusal(&stream).is_some();
            other.kill().unwrap();
            other.wait().unwrap();
            refused
        };
        assert!(!ask(), "no resolver running");
        let started = dir.path().join("started");
        let command = format!("touch {}; sleep 2", started.display());
        let d = dir.path().to_path_buf();
        let run = std::thread::spawn(move || run_command(&spec(&command, &d, 30)).unwrap());
        while !started.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!ask(), "a resolver running");
        run.join().unwrap();
    }

    #[test]
    fn a_pid_file_names_the_group_while_it_runs_and_goes_away_after() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let mut s = spec("true", dir.path(), 30);
        s.pid_dir = Some(pids.clone());
        run_command(&s).unwrap();
        assert!(std::fs::read_dir(&pids).unwrap().next().is_none());
    }
}
