//! Confining a child process with Landlock and seccomp (Linux), for the resolver's sandbox when
//! bubblewrap is not available (see `jig-resolver`'s `sandbox_linux`). This is `unsafe` code, so it lives
//! here, the only crate allowed to have it.

use std::os::fd::RawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What to confine a command to.
#[derive(Debug, Default, Clone)]
pub struct Confine {
    /// Directories the command may write (and read, whatever `deny_read` says).
    pub writable: Vec<PathBuf>,
    /// Paths the command may not read.
    pub deny_read: Vec<PathBuf>,
    /// Directories the command may read although `deny_read` hides what holds them.
    pub allow_read: Vec<PathBuf>,
    /// Whether IP networking is refused (a seccomp filter on `socket`).
    pub no_ip: bool,
}

const LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const LANDLOCK_ADD_RULE: libc::c_long = 445;
const LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_TRUNCATE: u64 = 1 << 14;

/// The Landlock ABI version of this kernel, `None` when Landlock is not usable.
pub fn landlock_abi() -> Option<u32> {
    // SAFETY: with a null attribute and the VERSION flag the call only returns the ABI version.
    let abi = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    (abi >= 1).then_some(abi as u32)
}

/// Every filesystem right the ABI `abi` knows, up to the ones this module uses (no ioctl rights).
fn handled_fs(abi: u32) -> u64 {
    let mut rights = (1u64 << 13) - 1; // EXECUTE .. MAKE_SYM (bits 0..=12)
    if abi >= 2 {
        rights |= 1 << 13; // REFER
    }
    if abi >= 3 {
        rights |= FS_TRUNCATE;
    }
    rights
}

fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// The paths the command may not read, as real paths of things that exist (the rest cannot be read anyway).
fn existing(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = paths.iter().filter_map(|p| canonical(p)).collect();
    out.sort();
    out.dedup();
    out
}

/// Makes `cmd` run confined as `confine` says: Landlock for the filesystem (ABI `abi`), seccomp for the network.
///
/// Everything that needs memory (opening the directories, building the rules) is done here, before the
/// fork; the child only makes system calls. The opened directories are closed when `cmd` is dropped.
pub fn confine_command(cmd: &mut Command, confine: &Confine, abi: u32) {
    let plan = landlock_plan(confine, abi);
    // SAFETY: the closure runs in the forked child before `exec` and only makes system calls with
    // data prepared in advance (see `apply`).
    unsafe {
        cmd.pre_exec(move || apply(&plan));
    }
}

/// A sandbox prepared before `fork`: opened directories and rights, so the code that runs between `fork`
/// and `exec` does nothing but system calls.
struct LandlockPlan {
    abi: u32,
    handled: u64,
    /// `(descriptor opened with O_PATH, rights)`.
    rules: Vec<(RawFd, u64)>,
    no_ip: bool,
}

impl Drop for LandlockPlan {
    fn drop(&mut self) {
        for (fd, _) in &self.rules {
            // SAFETY: the descriptors were opened by `open_path` and are closed once, here.
            unsafe { libc::close(*fd) };
        }
    }
}

fn open_path(path: &Path) -> Option<RawFd> {
    let mut bytes = path.as_os_str().to_os_string().into_vec();
    bytes.push(0);
    // SAFETY: `bytes` is NUL-terminated and outlives the call.
    let fd = unsafe { libc::open(bytes.as_ptr().cast(), libc::O_PATH | libc::O_CLOEXEC) };
    (fd >= 0).then_some(fd)
}

/// Directories to grant whole (reading and running) and directories to grant only for listing, so that
/// everything but the `denied` paths can be read. Landlock only adds permissions, so "everything except"
/// is built by granting the siblings along the way to each denied path.
fn read_grants(root: &Path, denied: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    fn expand(dir: &Path, denied: &[PathBuf], full: &mut Vec<PathBuf>, list: &mut Vec<PathBuf>) {
        list.push(dir.to_path_buf());
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            // A rule opens what a link points to, which may be a denied path; a link needs none,
            // since the kernel checks the rules of where it leads.
            if denied.contains(&child) || entry.file_type().is_ok_and(|t| t.is_symlink()) {
                continue;
            }
            if denied.iter().any(|d| d.starts_with(&child)) {
                expand(&child, denied, full, list);
            } else {
                full.push(child);
            }
        }
    }
    let (mut full, mut list) = (Vec::new(), Vec::new());
    if denied.iter().any(|d| d.starts_with(root)) {
        expand(root, denied, &mut full, &mut list);
    } else {
        full.push(root.to_path_buf());
    }
    (full, list)
}

/// Prepares the Landlock and seccomp restrictions for `spec` (call it before `fork`).
fn landlock_plan(spec: &Confine, abi: u32) -> LandlockPlan {
    let handled = handled_fs(abi);
    let mut rules: Vec<(RawFd, u64)> = Vec::new();
    let mut grant = |path: &Path, rights: u64| {
        if let Some(fd) = open_path(path) {
            rules.push((fd, rights));
        }
    };
    let denied: Vec<PathBuf> = existing(&spec.deny_read)
        .into_iter()
        // A denied place the command may write anyway stays readable (as in the macOS profile).
        .filter(|d| !existing(&spec.writable).iter().any(|w| d.starts_with(w)))
        .collect();
    let (mut full, mut list) = read_grants(Path::new("/"), &denied);
    for dir in existing(&spec.allow_read) {
        if !denied.contains(&dir) {
            let inside = read_grants(&dir, &denied);
            full.extend(inside.0);
            list.extend(inside.1);
        }
    }
    for p in &full {
        grant(p, FS_EXECUTE | FS_READ_FILE | FS_READ_DIR);
    }
    for p in &list {
        grant(p, FS_READ_DIR);
    }
    for w in existing(&spec.writable) {
        grant(&w, handled);
    }
    for dev in ["/dev/null", "/dev/tty"] {
        grant(
            Path::new(dev),
            FS_READ_FILE | FS_WRITE_FILE | (handled & FS_TRUNCATE),
        );
    }
    LandlockPlan {
        abi,
        handled,
        rules,
        no_ip: spec.no_ip,
    }
}

/// `struct landlock_path_beneath_attr` (packed: 8 + 4 bytes).
#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "x86_64")]
const NR_SOCKET: u32 = 41;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;
#[cfg(target_arch = "aarch64")]
const NR_SOCKET: u32 = 198;

const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;

/// The seccomp program that keeps IP networking out: `socket` only for `AF_UNIX` and `AF_NETLINK`,
/// `io_uring_*` (425..=427 on every 64-bit architecture) refused. Another architecture's syscall table is
/// refused outright.
fn no_ip_filter() -> [SockFilter; 15] {
    const LD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const RET: u16 = 0x06; // BPF_RET | BPF_K
    let i = |code, jt, jf, k| SockFilter { code, jt, jf, k };
    [
        i(LD, 0, 0, 4),                                        // 0: arch
        i(JEQ, 0, 12, AUDIT_ARCH),                             // 1: not ours -> 14 (kill)
        i(LD, 0, 0, 0),                                        // 2: syscall number
        i(JEQ, 4, 0, NR_SOCKET),                               // 3: socket -> 8
        i(JEQ, 8, 0, 425),                                     // 4: io_uring_setup -> 13
        i(JEQ, 7, 0, 426),                                     // 5: io_uring_enter -> 13
        i(JEQ, 6, 0, 427),                                     // 6: io_uring_register -> 13
        i(RET, 0, 0, SECCOMP_RET_ALLOW),                       // 7
        i(LD, 0, 0, 16),                                       // 8: socket domain
        i(JEQ, 2, 0, libc::AF_UNIX as u32),                    // 9: -> 12
        i(JEQ, 1, 0, libc::AF_NETLINK as u32),                 // 10: -> 12
        i(RET, 0, 0, SECCOMP_RET_ERRNO | libc::EACCES as u32), // 11
        i(RET, 0, 0, SECCOMP_RET_ALLOW),                       // 12
        i(RET, 0, 0, SECCOMP_RET_ERRNO | libc::EPERM as u32),  // 13
        i(RET, 0, 0, SECCOMP_RET_KILL_PROCESS),                // 14
    ]
}

/// Applies the plan to the calling process. Meant for `pre_exec`: only system calls, no allocation.
///
/// # Safety
/// Must run in the child between `fork` and `exec`, where only async-signal-safe calls are allowed.
unsafe fn apply(plan: &LandlockPlan) -> std::io::Result<()> {
    // SAFETY (whole body): plain system calls with pointers to locals that outlive each call.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let attr: [u64; 2] = [plan.handled, 0];
        let size = if plan.abi >= 4 { 16usize } else { 8usize };
        let ruleset = libc::syscall(LANDLOCK_CREATE_RULESET, attr.as_ptr(), size, 0u32);
        if ruleset < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ruleset = ruleset as RawFd;
        for (fd, rights) in &plan.rules {
            // A rule on a file may only carry the rights that make sense for a file.
            let mut st: libc::stat = std::mem::zeroed();
            let is_dir =
                libc::fstat(*fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            let rights = if is_dir {
                *rights & plan.handled
            } else {
                *rights & plan.handled & (FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE)
            };
            if rights == 0 {
                continue;
            }
            let rule = PathBeneath {
                allowed_access: rights,
                parent_fd: *fd,
            };
            let rc = libc::syscall(
                LANDLOCK_ADD_RULE,
                ruleset,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule as *const PathBeneath,
                0u32,
            );
            if rc != 0 {
                let e = std::io::Error::last_os_error();
                libc::close(ruleset);
                return Err(e);
            }
        }
        let rc = libc::syscall(LANDLOCK_RESTRICT_SELF, ruleset, 0u32);
        let err = std::io::Error::last_os_error();
        libc::close(ruleset);
        if rc != 0 {
            return Err(err);
        }
        if plan.no_ip {
            let filter = no_ip_filter();
            let prog = SockFprog {
                len: filter.len() as u16,
                filter: filter.as_ptr(),
            };
            if libc::prctl(libc::PR_SET_SECCOMP, 2, &prog as *const SockFprog, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_read_grants_leave_out_exactly_the_denied_paths() {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir_all(base.join("a/secret")).unwrap();
        std::fs::create_dir_all(base.join("a/open")).unwrap();
        std::fs::create_dir_all(base.join("b")).unwrap();
        std::os::unix::fs::symlink("secret", base.join("a/link")).unwrap();
        let (full, list) = read_grants(Path::new("/"), &[base.join("a/secret")]);
        assert!(full.contains(&base.join("a/open")));
        assert!(full.contains(&base.join("b")));
        assert!(!full.contains(&base.join("a/link")));
        assert!(!full.iter().any(|p| p.starts_with(base.join("a/secret"))));
        assert!(list.contains(&base.join("a")) && list.contains(&PathBuf::from("/")));
    }

    #[test]
    fn the_seccomp_program_is_well_formed() {
        let f = no_ip_filter();
        // Every jump lands inside the program, forward.
        for (at, ins) in f.iter().enumerate() {
            if ins.code == 0x15 {
                assert!(at + 1 + (ins.jt as usize) < f.len());
                assert!(at + 1 + (ins.jf as usize) < f.len());
            }
        }
        assert_eq!(f[14].k, SECCOMP_RET_KILL_PROCESS);
    }
}
