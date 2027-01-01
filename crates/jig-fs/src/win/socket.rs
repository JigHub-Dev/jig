//! The local socket of a `jigd` on Windows: `AF_UNIX` (Windows 10 1803 or later), so that what
//! goes over it is the same protocol as elsewhere. Access is that of the folder it is in, which is
//! inside the user's profile.
//!
//! A connected `AF_UNIX` socket takes `recv`, `send`, timeouts and `shutdown` like any other, so a
//! [`UnixStream`] is a `TcpStream` over one; only creating, binding and accepting are done here.

// lang:file

use jig_types::tr;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, Once};
use std::time::{Duration, Instant};

use windows_sys::Win32::Networking::WinSock as ws;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

/// The longest unix socket path, in bytes (`sun_path` less its final NUL).
pub const SOCKET_PATH_MAX: usize = 107;

const NAME: &str = "jigd.sock";
/// The directory of a home where Unix binds before renaming; kept for the length of the paths.
pub const BIND_DIR: &str = ".jigd-bind";

/// Winsock has to be started once before a socket is made by hand.
fn startup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // `std` starts Winsock on its first use of the network and keeps it for the process.
        let _ = std::net::UdpSocket::bind("127.0.0.1:0");
    });
}

fn last_error() -> io::Error {
    // SAFETY: takes nothing.
    io::Error::from_raw_os_error(unsafe { ws::WSAGetLastError() })
}

fn address(path: &Path) -> io::Result<ws::SOCKADDR_UN> {
    let bytes = path
        .to_str()
        .map(str::as_bytes)
        .filter(|b| !b.is_empty() && b.len() <= SOCKET_PATH_MAX && !b.contains(&0))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "no socket can have that path")
        })?;
    // SAFETY: plain data, for which all zeros is a value.
    let mut addr: ws::SOCKADDR_UN = unsafe { std::mem::zeroed() };
    addr.sun_family = ws::AF_UNIX;
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as _;
    }
    Ok(addr)
}

fn new_socket() -> io::Result<OwnedSocket> {
    startup();
    // SAFETY: plain values; `WSA_FLAG_NO_HANDLE_INHERIT` keeps it out of what is started.
    let s = unsafe {
        ws::WSASocketW(
            i32::from(ws::AF_UNIX),
            ws::SOCK_STREAM,
            0,
            std::ptr::null(),
            0,
            ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if s == ws::INVALID_SOCKET {
        return Err(last_error());
    }
    // SAFETY: a socket just made, owned by nobody else.
    Ok(unsafe { OwnedSocket::from_raw_socket(s as RawSocket) })
}

/// One end of a connection.
#[derive(Debug)]
pub struct UnixStream(TcpStream);

impl UnixStream {
    pub fn connect(path: impl AsRef<Path>) -> io::Result<UnixStream> {
        let addr = address(path.as_ref())?;
        let socket = new_socket()?;
        // SAFETY: an address of the size passed, on a socket of ours.
        let rc = unsafe {
            ws::connect(
                socket.as_raw_socket() as ws::SOCKET,
                std::ptr::from_ref(&addr).cast(),
                size_of::<ws::SOCKADDR_UN>() as i32,
            )
        };
        if rc != 0 {
            return Err(last_error());
        }
        Ok(UnixStream(TcpStream::from(socket)))
    }

    /// Two ends joined, through a socket file that lasts as long as this call.
    pub fn pair() -> io::Result<(UnixStream, UnixStream)> {
        static PAIRS: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "jig-pair-{}-{}.sock",
            std::process::id(),
            PAIRS.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        let one = UnixStream::connect(&path)?;
        let other = listener.accept()?.0;
        let _ = fs::remove_file(&path);
        Ok((one, other))
    }

    pub fn try_clone(&self) -> io::Result<UnixStream> {
        self.0.try_clone().map(UnixStream)
    }
    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(t)
    }
    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(t)
    }
    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.0.set_nonblocking(on)
    }
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }
}

impl AsRawSocket for UnixStream {
    fn as_raw_socket(&self) -> RawSocket {
        self.0.as_raw_socket()
    }
}

impl Read for &UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buf)
    }
}

impl Write for &UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub struct UnixListener(OwnedSocket);

impl UnixListener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<UnixListener> {
        let addr = address(path.as_ref())?;
        let socket = new_socket()?;
        let raw = socket.as_raw_socket() as ws::SOCKET;
        // SAFETY: an address of the size passed, on a socket of ours.
        let bound = unsafe {
            ws::bind(
                raw,
                std::ptr::from_ref(&addr).cast(),
                size_of::<ws::SOCKADDR_UN>() as i32,
            )
        };
        // SAFETY: a bound socket of ours.
        if bound != 0 || unsafe { ws::listen(raw, ws::SOMAXCONN as i32) } != 0 {
            return Err(last_error());
        }
        Ok(UnixListener(socket))
    }

    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        // The same socket option for any socket: std sets it through its TCP type.
        let listener = std::net::TcpListener::from(self.0.try_clone()?);
        listener.set_nonblocking(on)
    }

    pub fn accept(&self) -> io::Result<(UnixStream, ())> {
        // SAFETY: the address is not asked for.
        let s = unsafe {
            ws::accept(
                self.0.as_raw_socket() as ws::SOCKET,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if s == ws::INVALID_SOCKET {
            return Err(last_error());
        }
        // SAFETY: a socket just accepted, owned by nobody else.
        let socket = unsafe { OwnedSocket::from_raw_socket(s as RawSocket) };
        Ok((UnixStream(TcpStream::from(socket)), ()))
    }

    pub fn incoming(&self) -> impl Iterator<Item = io::Result<UnixStream>> + '_ {
        std::iter::from_fn(move || Some(self.accept().map(|(s, ())| s)))
    }
}

/// The socket of the `jigd` of `home`: `<home>\jigd.sock` when it fits.
pub fn socket_path(home: &Path) -> PathBuf {
    let bound = home.join(BIND_DIR).join(NAME);
    if bound.as_os_str().len() <= SOCKET_PATH_MAX {
        return home.join(NAME);
    }
    let absolute = std::path::absolute(home).unwrap_or_else(|_| home.to_path_buf());
    // The disk does not tell letter cases apart, so neither does the name.
    let name = absolute
        .to_string_lossy()
        .to_lowercase()
        .replace('/', "\\")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    short_socket_dir().join(format!("{name:016x}.sock"))
}

pub fn is_short_socket(socket: &Path) -> bool {
    socket.parent() == Some(short_socket_dir().as_path())
}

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

/// The user's temporary folder: private by the profile's ACL.
pub fn short_socket_dir() -> PathBuf {
    std::env::temp_dir().join("jig-s")
}

pub fn create_short_socket_dir() -> io::Result<()> {
    fs::create_dir_all(short_socket_dir())
}

pub fn prepare_short_dir(socket: &Path) -> io::Result<()> {
    if is_short_socket(socket) {
        create_short_socket_dir()?;
    }
    Ok(())
}

/// Nothing to check: nobody else can create names in the user's own folders.
pub fn trusted_socket(_socket: &Path) -> io::Result<()> {
    Ok(())
}

pub fn connect_socket(socket: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(socket)
}

/// As on Unix: it gives up when a whole `window` passes with fewer than `min` bytes taken.
pub fn write_paced(
    stream: &UnixStream,
    mut bytes: &[u8],
    window: Duration,
    min: usize,
) -> io::Result<()> {
    let window = window.max(Duration::from_millis(1));
    let mut until = Instant::now() + window;
    let mut taken = 0;
    stream.set_write_timeout(Some(window))?;
    let mut writer = stream;
    let outcome = loop {
        if bytes.is_empty() {
            break Ok(());
        }
        if Instant::now() >= until {
            if taken < min {
                break Err(io::ErrorKind::TimedOut.into());
            }
            (until, taken) = (Instant::now() + window, 0);
        }
        // In pieces, so that a reader that only trickles is seen to move.
        match writer.write(&bytes[..bytes.len().min(64 * 1024)]) {
            Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                taken += n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    stream.set_write_timeout(None)?;
    outcome
}

/// Whether the other end of the socket has closed it.
pub fn hung_up(socket: RawSocket) -> bool {
    let mut fds = ws::WSAPOLLFD {
        fd: socket as ws::SOCKET,
        events: ws::POLLRDNORM,
        revents: 0,
    };
    // SAFETY: one entry on the stack, a count of one and no wait.
    let ready = unsafe { ws::WSAPoll(&mut fds, 1, 0) };
    ready > 0 && fds.revents & ws::POLLHUP != 0
}

/// Windows keeps its own buffering.
pub fn keep_little_unsent(_socket: std::os::windows::io::BorrowedSocket<'_>, _max: u32) {}

static STOP: Mutex<bool> = Mutex::new(false);
static STOPPED: Condvar = Condvar::new();

unsafe extern "system" fn on_console(_event: u32) -> i32 {
    let mut stop = STOP.lock().unwrap_or_else(|e| e.into_inner());
    // Asked twice: the default handler ends the process.
    if *stop {
        return 0;
    }
    *stop = true;
    STOPPED.notify_all();
    1
}

/// Turns Ctrl+C, Ctrl+Break and closing the console into a request to stop. A `jigd` started in
/// the background has no console: it is ended by ending its process, which recovery handles.
pub fn catch_termination() -> io::Result<()> {
    // SAFETY: a handler that lives as long as the program.
    if unsafe { SetConsoleCtrlHandler(Some(on_console), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn wait_for_termination() {
    let mut stop = STOP.lock().unwrap_or_else(|e| e.into_inner());
    while !*stop {
        stop = STOPPED.wait(stop).unwrap_or_else(|e| e.into_inner());
    }
}

/// A socket file left behind is removed by whoever binds next.
pub fn remove_on_termination(_socket: &Path) -> io::Result<()> {
    Ok(())
}
