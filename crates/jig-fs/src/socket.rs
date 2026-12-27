//! Where the local socket of a `jigd` lives.
//!
//! A unix socket path is limited (`sun_path`), and a home such as
//! `~/.jig/remotes/<server>` can exceed it. Then the socket goes to a short per-user directory
//! under `/tmp`, named after a hash of the home, so server and client agree without talking.

// lang:file

use jig_types::tr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

/// The longest unix socket path, in bytes (`sun_path` less its final NUL).
pub const SOCKET_PATH_MAX: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

/// The socket's name inside a home.
const NAME: &str = "jigd.sock";
/// The directory of a home where `jigd` binds before renaming: the longest path used there.
pub const BIND_DIR: &str = ".jigd-bind";

/// The socket of the `jigd` of `home`: `<home>/jigd.sock` when it (and the path it is bound at) fits.
pub fn socket_path(home: &Path) -> PathBuf {
    let bound = home.join(BIND_DIR).join(NAME);
    if bound.as_os_str().len() <= SOCKET_PATH_MAX {
        return home.join(NAME);
    }
    short_socket_dir().join(format!("{:016x}.sock", fnv1a(&canonical(home))))
}

/// Whether `socket` is in the short directory rather than in its home.
pub fn is_short_socket(socket: &Path) -> bool {
    socket.parent() == Some(short_socket_dir().as_path())
}

/// Refuses a path no socket can have, saying why.
pub fn check_socket_len(socket: &Path) -> Result<(), String> {
    let len = socket.as_os_str().len();
    if len <= SOCKET_PATH_MAX {
        return Ok(());
    }
    Err(
        tr!(es: "la ruta del socket local es demasiado larga ({len} bytes; el sistema admite {SOCKET_PATH_MAX}): {}", en: "the path of the local socket is too long ({len} bytes; the system allows {SOCKET_PATH_MAX}): {}",
            socket.display()
        ),
    )
}

/// For a socket in the short directory: the directory, if it exists, must be this user's alone.
/// Anyone can create a name under `/tmp`, so it is checked before binding and before connecting.
/// Once it passes, the sticky bit of `/tmp` keeps others from replacing it.
pub fn trusted_socket(socket: &Path) -> io::Result<()> {
    if is_short_socket(socket) {
        match check_private_dir(&short_socket_dir(), uid()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            checked => checked?,
        }
    }
    Ok(())
}

/// Writes `bytes` to `stream` for as long as the other end keeps taking them: it gives up when a
/// whole `window` passes with fewer than `min` bytes taken. There is no limit on the total time.
pub fn write_paced(
    stream: &UnixStream,
    mut bytes: &[u8],
    window: Duration,
    min: usize,
) -> io::Result<()> {
    let window = window.max(Duration::from_millis(1));
    let mut until = Instant::now() + window;
    let mut taken = 0;
    stream.set_nonblocking(true)?;
    let mut writer = stream;
    let outcome = loop {
        if bytes.is_empty() {
            break Ok(());
        }
        let now = Instant::now();
        if now >= until {
            if taken < min {
                break Err(io::ErrorKind::TimedOut.into());
            }
            (until, taken) = (now + window, 0);
        }
        match writer.write(bytes) {
            Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                taken += n;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut fds = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let left = until.saturating_duration_since(Instant::now());
                let ms = left.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                // SAFETY: one `pollfd` on the stack, and a count of one. An interrupted or failed
                // wait goes around: the write says what is wrong.
                unsafe { libc::poll(&mut fds, 1, ms) };
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    stream.set_nonblocking(false)?;
    outcome
}

/// Whether the other end of the unix socket `fd` has closed it. One that only stopped writing has
/// not left on Linux; no client of jig does that.
pub fn hung_up(fd: RawFd) -> bool {
    let mut fds = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one `pollfd` on the stack, a count of one and no wait; a closed or unknown
    // descriptor is only reported in `revents`.
    let ready = unsafe { libc::poll(&mut fds, 1, 0) };
    ready > 0 && fds.revents & libc::POLLHUP != 0
}

/// Makes the TCP socket `fd` report room to write only once less than `max` bytes wait to be sent,
/// so that a writer sees a slow reader move instead of waiting for megabytes of buffer to empty.
/// A system that refuses it keeps its own.
pub fn keep_little_unsent(fd: BorrowedFd<'_>, max: u32) {
    #[cfg(target_os = "macos")]
    const OPTION: libc::c_int = 0x201;
    #[cfg(not(target_os = "macos"))]
    const OPTION: libc::c_int = libc::TCP_NOTSENT_LOWAT;
    // SAFETY: an option of a borrowed descriptor, from a value on the stack with its size.
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::IPPROTO_TCP,
            OPTION,
            std::ptr::from_ref(&max).cast(),
            size_of::<u32>() as libc::socklen_t,
        );
    }
}

/// Connects to `socket`. In the short directory it first requires the directory to exist and pass the
/// check: one that is missing now could be somebody else's by the time of the `connect`.
pub fn connect_socket(socket: &Path) -> io::Result<UnixStream> {
    let dir = is_short_socket(socket).then(short_socket_dir);
    connect_in(dir.as_deref(), socket, uid())
}

fn connect_in(dir: Option<&Path>, socket: &Path, owner: u32) -> io::Result<UnixStream> {
    if let Some(dir) = dir {
        check_private_dir(dir, owner)?;
    }
    UnixStream::connect(socket)
}

/// The socket to remove when this process is terminated, and the process that owns it.
static DOOMED: AtomicPtr<libc::c_char> = AtomicPtr::new(std::ptr::null_mut());
static OWNER: AtomicI32 = AtomicI32::new(0);

extern "C" fn remove_and_die(signal: libc::c_int) {
    let path = DOOMED.load(Ordering::SeqCst);
    // SAFETY: `getpid`, `unlink`, `signal` and `raise` are async-signal-safe; `path` is null or a
    // string that is never freed.
    unsafe {
        if !path.is_null() && libc::getpid() == OWNER.load(Ordering::SeqCst) {
            libc::unlink(path);
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

static ASKED_TO_STOP: AtomicBool = AtomicBool::new(false);

/// What the handler writes a byte to, and where [`wait_for_termination`] waits for it.
static BELL: AtomicI32 = AtomicI32::new(-1);
static HEARD: OnceLock<UnixStream> = OnceLock::new();

extern "C" fn note_termination(signal: libc::c_int) {
    // Asked twice: at once.
    if ASKED_TO_STOP.swap(true, Ordering::SeqCst) {
        remove_and_die(signal);
    }
    // SAFETY: `write` is async-signal-safe; the descriptor is never closed.
    unsafe {
        libc::write(BELL.load(Ordering::SeqCst), [0u8].as_ptr().cast(), 1);
    }
}

/// Turns the first `SIGTERM`, `SIGINT` or `SIGHUP` into a request that [`termination_requested`]
/// waits for, for the program to finish what it is doing; a second one ends the process. A signal that
/// is ignored or handled by somebody else is left as it is.
pub fn catch_termination() -> io::Result<()> {
    if HEARD.get().is_none() {
        let (bell, heard) = UnixStream::pair()?;
        if HEARD.set(heard).is_ok() {
            BELL.store(bell.into_raw_fd(), Ordering::SeqCst);
        }
    }
    let note: extern "C" fn(libc::c_int) = note_termination;
    let die: extern "C" fn(libc::c_int) = remove_and_die;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: as in `remove_on_termination`.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            if old.sa_sigaction != libc::SIG_DFL
                && old.sa_sigaction != die as *const () as libc::sighandler_t
            {
                continue;
            }
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = note as *const () as libc::sighandler_t;
            new.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut new.sa_mask);
            if libc::sigaction(signal, &new, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Returns when a signal caught by [`catch_termination`] arrived, which must have been called.
/// It sleeps until then: nothing wakes the process to ask.
pub fn wait_for_termination() {
    while !ASKED_TO_STOP.load(Ordering::SeqCst) {
        let mut byte = [0u8];
        let heard = HEARD.get().map(|mut heard| heard.read(&mut byte));
        match heard {
            Some(Ok(_)) => {}
            Some(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => std::thread::sleep(Duration::from_secs(1)),
        }
    }
}

/// Removes `socket` when the process gets `SIGTERM`, `SIGINT` or `SIGHUP`, which then ends it as it
/// would have. A signal that is ignored or already handled is left as it is.
pub fn remove_on_termination(socket: &Path) -> io::Result<()> {
    let path = std::ffi::CString::new(socket.as_os_str().as_bytes())?;
    OWNER.store(std::process::id() as i32, Ordering::SeqCst);
    DOOMED.store(path.into_raw(), Ordering::SeqCst);
    let handler: extern "C" fn(libc::c_int) = remove_and_die;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: `sigaction` reads and writes the structures passed to it, which live through the
        // call; an all-zero one is valid, and the handler only does async-signal-safe calls.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            if old.sa_sigaction != libc::SIG_DFL {
                continue;
            }
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = handler as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut new.sa_mask);
            if libc::sigaction(signal, &new, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Creates the short directory (0700) when `socket` lives there, and checks it.
pub fn prepare_short_dir(socket: &Path) -> io::Result<()> {
    if is_short_socket(socket) {
        create_short_socket_dir()?;
    }
    Ok(())
}

/// Creates the short directory (0700), or checks the one there is. Nothing is repaired: a directory
/// that is not as it should be is refused.
pub fn create_short_socket_dir() -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(short_socket_dir()) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    check_private_dir(&short_socket_dir(), uid())
}

/// `dir` is a real directory of `owner` that nobody else can enter. What is checked is what was
/// opened, without following a link, so it cannot be swapped between the open and the check.
fn check_private_dir(dir: &Path, owner: u32) -> io::Result<()> {
    let refused = |why: String| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            tr!(es: "no se usa {}: {why} (debe ser un directorio de este usuario con permisos 0700; bórralo o pide a su dueño que lo haga)", en: "{} is not used: {why} (it must be a directory of this user with permissions 0700; delete it or ask its owner to)",
                dir.display()
            ),
        ))
    };
    let other = |uid: u32| tr!(es: "es de otro usuario (uid {uid})", en: "it belongs to another user (uid {uid})");
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir);
    let meta = match opened {
        Ok(file) => file.metadata()?,
        // Why it did not open.
        Err(e) => {
            return match fs::symlink_metadata(dir) {
                Ok(m) if m.is_symlink() => {
                    refused(tr!(es: "es un enlace simbólico", en: "it is a symbolic link"))
                }
                Ok(m) if !m.is_dir() => {
                    refused(tr!(es: "no es un directorio", en: "it is not a directory"))
                }
                Ok(m) if m.uid() != owner => refused(other(m.uid())),
                _ => Err(e),
            };
        }
    };
    if meta.uid() != owner {
        return refused(other(meta.uid()));
    }
    if meta.mode() & 0o077 != 0 {
        return refused(
            tr!(es: "tiene permisos {:04o}, más amplios que 0700", en: "its permissions are {:04o}, wider than 0700",
                meta.mode() & 0o7777
            ),
        );
    }
    Ok(())
}

fn uid() -> u32 {
    // SAFETY: `getuid` takes nothing and cannot fail.
    unsafe { libc::getuid() }
}

/// `/tmp/jig-<uid>`, by its real path (on macOS `/tmp` is a link), and never `$TMPDIR`: the server
/// and its clients may not share it. Sandboxes keep project commands out of it.
pub fn short_socket_dir() -> PathBuf {
    fs::canonicalize("/tmp")
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join(format!("jig-{}", uid()))
}

/// The real path of `path`, also before it exists: the same before and after it is created.
fn canonical(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for base in path.ancestors() {
        if let Ok(real) = fs::canonicalize(base) {
            return path
                .strip_prefix(base)
                .map_or_else(|_| path.clone(), |rest| real.join(rest));
        }
    }
    path
}

fn fnv1a(path: &Path) -> u64 {
    path.components()
        .flat_map(|c| c.as_os_str().as_encoded_bytes().iter().copied().chain([0]))
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_short_home_keeps_its_socket_and_a_long_one_gets_a_short_private_one() {
        let short = Path::new("/h/.jig");
        assert_eq!(socket_path(short), short.join("jigd.sock"));

        let tmp = tempfile::tempdir().unwrap();
        let long = tmp.path().join("x".repeat(120));
        let socket = socket_path(&long);
        assert!(is_short_socket(&socket), "{}", socket.display());
        check_socket_len(&socket).unwrap();
        // The same before and after the home exists, and another home gets another socket.
        fs::create_dir_all(&long).unwrap();
        assert_eq!(socket_path(&long), socket);
        assert_ne!(socket_path(&tmp.path().join("y".repeat(120))), socket);

        prepare_short_dir(&socket).unwrap();
        assert_eq!(
            fs::metadata(short_socket_dir()).unwrap().mode() & 0o777,
            0o700
        );
        let _ = fs::remove_file(&socket);
        let _listener = UnixListener::bind(&socket).unwrap();
        UnixStream::connect(&socket).unwrap();
        fs::remove_file(&socket).unwrap();
    }

    #[test]
    fn a_directory_that_is_not_private_is_refused_saying_why() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        let kind = |p: &Path| check_private_dir(p, uid()).unwrap_err().kind();
        assert_eq!(kind(&dir), io::ErrorKind::NotFound);
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        check_private_dir(&dir, uid()).unwrap();

        let why = |p: &Path, owner: u32| check_private_dir(p, owner).unwrap_err().to_string();
        let owner = why(&dir, uid() + 1);
        assert!(owner.contains("es de otro usuario"), "{owner}");
        let link = tmp.path().join("l");
        symlink(&dir, &link).unwrap();
        let linked = why(&link, uid());
        assert!(linked.contains("es un enlace simbólico"), "{linked}");
        let file = tmp.path().join("f");
        fs::write(&file, "").unwrap();
        let plain = why(&file, uid());
        assert!(plain.contains("no es un directorio"), "{plain}");
        for mode in [0o710, 0o701, 0o755, 0o777] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            let wide = why(&dir, uid());
            assert!(wide.contains(&format!("{mode:04o}")), "{wide}");
            // Refused, not repaired.
            assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, mode);
        }
    }

    #[test]
    fn nothing_is_connected_to_through_a_planted_link_or_another_owners_directory() {
        let tmp = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let dir = tmp.path().join("d");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let socket = dir.join("s.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        connect_in(Some(&dir), &socket, uid()).unwrap();

        let refused = |dir: &Path, socket: &Path, owner: u32| {
            connect_in(Some(dir), socket, owner).unwrap_err().kind()
        };
        assert_eq!(
            refused(&dir, &socket, uid() + 1),
            io::ErrorKind::PermissionDenied
        );
        let link = tmp.path().join("l");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert_eq!(
            refused(&link, &link.join("s.sock"), uid()),
            io::ErrorKind::PermissionDenied
        );
        // A missing directory is not connected through either.
        assert_eq!(
            refused(&tmp.path().join("gone"), &socket, uid()),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn two_long_homes_never_share_a_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("x".repeat(120));
        let homes = [
            base.join("a"),
            base.join("b"),
            base.join("ab"),
            base.join("a/b"),
        ];
        let sockets: std::collections::HashSet<_> = homes.iter().map(|h| socket_path(h)).collect();
        assert_eq!(sockets.len(), homes.len(), "{sockets:?}");
        assert!(sockets.iter().all(|s| is_short_socket(s)));
    }

    #[test]
    fn a_path_no_socket_can_have_is_refused_with_its_length() {
        let path = PathBuf::from(format!("/{}", "a".repeat(SOCKET_PATH_MAX)));
        let why = check_socket_len(&path).unwrap_err();
        assert!(
            why.contains("demasiado larga")
                && why.contains(&format!("{} bytes", path.as_os_str().len())),
            "{why}"
        );
        check_socket_len(Path::new(&format!("/{}", "a".repeat(SOCKET_PATH_MAX - 1)))).unwrap();
    }
}
