//! Who is on the other end of a Unix socket, and whose descendant it is (review RB4): the server
//! refuses requests that come from a process the resolver started.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

/// The most parents a walk up the process tree follows.
const MAX_DEPTH: usize = 64;

/// The process id of the program connected to `stream` (macOS `LOCAL_PEERPID`); `None` when the
/// system does not say.
#[cfg(target_os = "macos")]
pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` and `len` are valid for the sizes passed; the call only writes the pid.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    (rc == 0 && pid > 0).then_some(pid as u32)
}

/// The process id of the program connected to `stream` (Linux `SO_PEERCRED`: the credentials the peer had
/// when it called `connect`, or the listener's when it called `listen`).
#[cfg(target_os = "linux")]
pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for the sizes passed; the call only writes the credentials.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0 && cred.pid > 0).then_some(cred.pid as u32)
}

/// Other platforms: unknown.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn peer_pid(_stream: &UnixStream) -> Option<u32> {
    None
}

/// The name of the system user connected to `stream` (the owner of the peer process, as the kernel
/// says: `getpeereid` on macOS, `SO_PEERCRED` on Linux); `None` when the system does not say or the
/// user has no name.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn peer_user(stream: &UnixStream) -> Option<String> {
    let uid = peer_uid(stream)?;
    user_name(uid)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: `uid` and `gid` are valid for writes; the call only fills them.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for the sizes passed; the call only writes the credentials.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn user_name(uid: libc::uid_t) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: `passwd` is plain data that `getpwuid_r` fills; `buf` is valid for `buf.len()` bytes and
    // outlives the use of the strings it holds, which are copied before it is dropped.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pwd.pw_name)
            .to_string_lossy()
            .into_owned();
        (!name.is_empty()).then_some(name)
    }
}

/// Other platforms: unknown.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn peer_user(_stream: &UnixStream) -> Option<String> {
    None
}

/// The parent of `pid`, `None` when it does not exist or has none worth following.
#[cfg(target_os = "macos")]
pub fn parent_pid(pid: u32) -> Option<u32> {
    // SAFETY: `info` is plain data that `proc_pidinfo` fills; the size passed is its size.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size && info.pbi_ppid > 1).then_some(info.pbi_ppid)
}

/// The parent of `pid` (`/proc/<pid>/stat`), `None` when it does not exist or has none worth following.
#[cfg(target_os = "linux")]
pub fn parent_pid(pid: u32) -> Option<u32> {
    crate::linux::stat(pid)
        .map(|s| s.ppid)
        .filter(|&ppid| ppid > 1)
}

/// Other platforms: unknown.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn parent_pid(_pid: u32) -> Option<u32> {
    None
}

/// Whether `pid`, or any of its ancestors, satisfies `is_root`.
pub fn has_ancestor(pid: u32, is_root: impl Fn(u32) -> bool) -> bool {
    let mut at = Some(pid);
    for _ in 0..MAX_DEPTH {
        let Some(p) = at else {
            return false;
        };
        if is_root(p) {
            return true;
        }
        at = parent_pid(p);
    }
    false
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn the_peer_of_a_connection_is_this_very_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        assert_eq!(peer_pid(&server_side), Some(std::process::id()));
        assert_eq!(peer_pid(&client), Some(std::process::id()));
    }

    #[test]
    fn the_peer_user_is_the_user_running_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        let me = peer_user(&client).expect("a user name");
        assert_eq!(peer_user(&server_side), Some(me.clone()));
        assert!(!me.is_empty());
    }

    #[test]
    fn a_child_has_this_process_as_an_ancestor() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let me = std::process::id();
        assert!(has_ancestor(child.id(), |p| p == me));
        assert!(!has_ancestor(child.id(), |p| p == u32::MAX));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
