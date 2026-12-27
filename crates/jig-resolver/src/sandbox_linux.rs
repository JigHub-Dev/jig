//! The resolver's sandbox on Linux (what `sandbox-exec` is on macOS).
//!
//! Two backends, tried in this order, and **no third option**: when none is permitted the resolver is not
//! run (the caller turns [`permit`] giving `None` into an error). bubblewrap is required; Landlock alone
//! is used only when the owner of the machine sets `[resolver] allow_landlock_only` in `jigd.toml`.
//!
//! 1. **bubblewrap** (`bwrap`): a mount namespace with the whole filesystem read-only, the package (and the
//!    other `writable` directories) writable, the paths in `deny_read` hidden (an empty tmpfs or
//!    `/dev/null` over them), a network namespace with no network unless asked for, and the server's
//!    socket hidden. It is the full equivalent of the macOS profile.
//! 2. **Landlock + seccomp** (kernel 5.13 or later with Landlock enabled): Landlock confines writes to
//!    `writable` and reads to everything but `deny_read`; a seccomp filter refuses IP sockets (and
//!    `io_uring`, which could open them) when the network is off. Weaker than bubblewrap in one way:
//!    this backend does not isolate Unix sockets: the command can connect to the server's, and only the
//!    server refusing requests whose peer descends from a resolver (`SO_PEERCRED` plus the process tree)
//!    protects it.
//!
//! `JIG_SANDBOX_BACKEND=bwrap|landlock` forces one (for tests); a forced backend that does not work
//! means no sandbox, and forcing Landlock does not replace the owner's setting.

// lang:file

use jig_types::tr;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use crate::exec::SandboxSpec;

/// What confines the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// The `bwrap` executable at this path.
    Bwrap(PathBuf),
    /// Landlock of this ABI version, plus seccomp for the network.
    Landlock(u32),
}

impl Backend {
    /// Short name for reports (`bwrap`, `landlock`).
    pub fn name(&self) -> &'static str {
        match self {
            Backend::Bwrap(_) => "bwrap",
            Backend::Landlock(_) => "landlock",
        }
    }
}

/// The backend that works on this machine, probed once.
pub fn backend() -> Option<&'static Backend> {
    static BACKEND: OnceLock<Option<Backend>> = OnceLock::new();
    BACKEND
        .get_or_init(|| {
            let forced = std::env::var("JIG_SANDBOX_BACKEND").unwrap_or_default();
            match forced.as_str() {
                "bwrap" => probe_bwrap(),
                "landlock" => probe_landlock(),
                _ => probe_bwrap().or_else(probe_landlock),
            }
        })
        .as_ref()
}

/// The backend a resolver may run under: bubblewrap, or Landlock alone only if the owner allows it.
pub fn permit(found: Option<&Backend>, allow_landlock_only: bool) -> Option<&Backend> {
    found.filter(|b| matches!(b, Backend::Bwrap(_)) || allow_landlock_only)
}

/// What to warn about when a resolver runs under `backend`.
pub fn warning(backend: &Backend) -> Option<&'static str> {
    matches!(backend, Backend::Landlock(_)).then_some(crate::exec::LANDLOCK_ONLY_WARNING)
}

/// Why no resolver can run, in words for the person who has to fix it.
pub fn unavailable_reason() -> String {
    tr!(es: "Linux: el resolutor necesita bubblewrap. Instálalo (apt install bubblewrap; en Ubuntu 24.04 hace falta \
     además que el kernel permita a bwrap crear espacios de nombres de usuario sin privilegios). Solo si \
     aceptas un aislamiento más débil, pon allow_landlock_only = true en [resolver] de jigd.toml y reinicia \
     jigd (ver docs/LINUX.md).", en: "Linux: the resolver needs bubblewrap. Install it (apt install bubblewrap; on Ubuntu 24.04 the \
     kernel must also let bwrap create unprivileged user namespaces). Only if you accept a weaker \
     sandbox, set allow_landlock_only = true in [resolver] of jigd.toml and restart jigd (see \
     docs/LINUX.md).")
}

fn find_bwrap() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    bwrap_candidates(&path).into_iter().find(|p| p.is_file())
}

/// Where `bwrap` is looked for. An empty or relative `PATH` entry would take it from whatever
/// directory the server is in, so only absolute ones count, then the usual places.
fn bwrap_candidates(path: &OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .chain(["/usr/bin", "/usr/local/bin", "/bin"].map(PathBuf::from))
        .map(|d| d.join("bwrap"))
        .collect()
}

/// bubblewrap is only useful if it can really start a sandbox here (user namespaces may be off).
fn probe_bwrap() -> Option<Backend> {
    let bwrap = find_bwrap()?;
    let ok = Command::new(&bwrap)
        .args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--unshare-net",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(Backend::Bwrap(bwrap))
}

fn probe_landlock() -> Option<Backend> {
    jig_fs::landlock_abi().map(Backend::Landlock)
}

/// The real paths of those of `paths` that exist (the rest cannot be read, written or connected to anyway).
fn existing(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The arguments of `bwrap` for `spec`, before the command (`-- sh -c ...`). Pure, so it can be tested
/// without bubblewrap.
pub fn bwrap_args(spec: &SandboxSpec) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let mut push = |items: &[&OsString]| a.extend(items.iter().map(|s| (*s).clone()));
    let os = |s: &str| OsString::from(s);
    push(&[&os("--ro-bind"), &os("/"), &os("/")]);
    push(&[&os("--dev"), &os("/dev")]);
    if !spec.network {
        push(&[&os("--unshare-net")]);
    }
    // No `--die-with-parent`: if the server is killed, `bwrap` must stay alive as the leader of the group, as
    // `sandbox-exec` does on macOS, so that the next start finds it by its pid file and kills the group
    // (`reap_leftovers`); with it the leader dies, a grandchild is left behind and nothing can tell its group.
    let denied = existing(&spec.deny_read);
    for path in &denied {
        if path.is_dir() {
            push(&[&os("--tmpfs"), &path.clone().into_os_string()]);
        } else {
            push(&[
                &os("--ro-bind"),
                &os("/dev/null"),
                &path.clone().into_os_string(),
            ]);
        }
    }
    // Back into view, read-only, what `allow_read` names; then hidden again what is denied inside it.
    for dir in existing(&spec.allow_read) {
        let d = dir.clone().into_os_string();
        push(&[&os("--ro-bind"), &d, &d]);
        for path in denied.iter().filter(|p| p.starts_with(&dir)) {
            let p = path.clone().into_os_string();
            if path.is_dir() {
                push(&[&os("--tmpfs"), &p]);
            } else {
                push(&[&os("--ro-bind"), &os("/dev/null"), &p]);
            }
        }
    }
    // The sockets through which another service would start processes on the command's behalf: the
    // user's and the system's buses, `systemd`, `cron`, and on WSL the way into Windows.
    for dir in [
        "/run/user",
        "/run/dbus",
        "/run/systemd",
        "/run/WSL",
        "/mnt/wslg",
        "/var/spool/cron",
    ] {
        if let Ok(dir) = std::fs::canonicalize(dir)
            && dir.is_dir()
        {
            push(&[&os("--tmpfs"), &dir.into_os_string()]);
        }
    }
    for dir in existing(&spec.writable) {
        let d = dir.into_os_string();
        push(&[&os("--bind"), &d, &d]);
    }
    // Where other `jigd`s listen when their homes are too long for a socket: an empty one of its own,
    // after the writable binds so that none reopens it.
    let short = jig_fs::short_socket_dir();
    if short.is_dir() {
        push(&[
            &os("--perms"),
            &os("0700"),
            &os("--tmpfs"),
            &short.clone().into_os_string(),
        ]);
    }
    if spec.network {
        // Whatever of the sockets is still visible (not under a hidden directory) is covered by /dev/null.
        for sock in existing(&spec.deny_connect) {
            if !sock.starts_with(&short) && !denied.iter().any(|d| sock.starts_with(d)) {
                push(&[&os("--ro-bind"), &os("/dev/null"), &sock.into_os_string()]);
            }
        }
    }
    push(&[&os("--")]);
    a
}

/// Confines `cmd` with Landlock and seccomp as `spec` says (the Landlock backend).
pub fn landlock_confine(cmd: &mut Command, spec: &SandboxSpec, abi: u32) {
    jig_fs::confine_command(
        cmd,
        &jig_fs::Confine {
            writable: spec.writable.clone(),
            deny_read: spec.deny_read.clone(),
            allow_read: spec.allow_read.clone(),
            no_ip: !spec.network,
        },
        abi,
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_relative_path_entry_is_ignored_for_bwrap() {
        let found = super::bwrap_candidates(std::ffi::OsStr::new(".::foo/:/opt/bin"));
        assert!(found.iter().all(|p| p.is_absolute()), "{found:?}");
        assert_eq!(found[0], std::path::Path::new("/opt/bin/bwrap"));
    }

    use super::*;
    fn args(spec: &SandboxSpec) -> Vec<String> {
        bwrap_args(spec)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn bwrap_confines_writes_hides_the_denied_and_cuts_the_network() {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let (pkg, home) = (base.join("pkg"), base.join("home"));
        std::fs::create_dir(&pkg).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("dash.token"), "x").unwrap();
        let spec = SandboxSpec {
            writable: vec![pkg.clone()],
            network: false,
            deny_read: vec![home.clone(), base.join("missing")],
            allow_read: vec![],
            deny_connect: vec![home.join("jigd.sock")],
            deny_ports: Vec::new(),
        };
        let a = args(&spec);
        assert_eq!(&a[..3], ["--ro-bind", "/", "/"]);
        assert!(a.contains(&"--unshare-net".to_string()));
        assert!(
            a.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == home.to_string_lossy())
        );
        assert!(!a.iter().any(|s| s.contains("missing")), "{a:?}");
        let p = pkg.to_string_lossy().into_owned();
        assert!(
            a.windows(3)
                .any(|w| w[0] == "--bind" && w[1] == p && w[2] == p)
        );
        assert_eq!(a.last().unwrap(), "--");

        let with_net = args(&SandboxSpec {
            network: true,
            writable: vec![pkg],
            deny_read: vec![],
            allow_read: vec![],
            deny_connect: vec![base.join("sock")],
            deny_ports: Vec::new(),
        });
        assert!(!with_net.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn without_bwrap_the_resolver_is_refused() {
        assert_eq!(permit(Some(&Backend::Landlock(3)), false), None);
        assert_eq!(permit(None, false), None);
        assert_eq!(permit(None, true), None);
        assert!(unavailable_reason().contains("apt install bubblewrap"));
        let bwrap = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
        assert_eq!(permit(Some(&bwrap), false), Some(&bwrap));
        assert_eq!(warning(&bwrap), None);
    }

    #[test]
    fn the_opt_in_allows_landlock_alone_with_a_warning() {
        let landlock = Backend::Landlock(3);
        assert_eq!(permit(Some(&landlock), true), Some(&landlock));
        assert!(warning(&landlock).is_some_and(|w| w.contains("jigd")));
    }
}
