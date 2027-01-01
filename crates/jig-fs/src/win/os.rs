//! Stand-ins for the Unix extensions of `std` (see [`crate::os`]).

use jig_types::tr;
use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt as WinFileExt, OpenOptionsExt as WinOpenOptionsExt};
use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket};
use std::os::windows::process::CommandExt as WinCommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

pub use crate::socket::{UnixListener, UnixStream};

/// A socket, where Unix code holds a descriptor.
pub type RawFd = std::os::windows::io::RawSocket;

pub trait AsRawFd {
    fn as_raw_fd(&self) -> RawFd;
}

macro_rules! raw_fd {
    ($($socket:ty),*) => {$(
        impl AsRawFd for $socket {
            fn as_raw_fd(&self) -> RawFd {
                self.as_raw_socket()
            }
        }
    )*};
}
raw_fd!(std::net::TcpStream, UnixStream);

/// A pipe's handle: only [`crate::Sweeper::watch_pipe`] takes it, which ignores it here.
macro_rules! raw_pipe {
    ($($pipe:ty),*) => {$(
        impl AsRawFd for $pipe {
            fn as_raw_fd(&self) -> RawFd {
                std::os::windows::io::AsRawHandle::as_raw_handle(self) as usize as RawFd
            }
        }
    )*};
}
raw_pipe!(
    std::io::PipeReader,
    std::process::ChildStdout,
    std::process::ChildStderr,
    File
);

pub trait AsFd {
    fn as_fd(&self) -> BorrowedSocket<'_>;
}

impl<T: AsSocket> AsFd for T {
    fn as_fd(&self) -> BorrowedSocket<'_> {
        self.as_socket()
    }
}

/// Names are kept as their UTF-8 bytes. Bytes that are not UTF-8 give a name no call accepts.
pub trait OsStrExt {
    fn as_bytes(&self) -> &[u8];
    fn from_bytes(bytes: &[u8]) -> &Self;
}

impl OsStrExt for OsStr {
    fn as_bytes(&self) -> &[u8] {
        self.as_encoded_bytes()
    }
    fn from_bytes(bytes: &[u8]) -> &OsStr {
        OsStr::new(std::str::from_utf8(bytes).unwrap_or("\0"))
    }
}

pub trait OsStringExt {
    fn into_vec(self) -> Vec<u8>;
    fn from_vec(bytes: Vec<u8>) -> Self;
}

impl OsStringExt for OsString {
    fn into_vec(self) -> Vec<u8> {
        self.into_encoded_bytes()
    }
    fn from_vec(bytes: Vec<u8>) -> OsString {
        String::from_utf8(bytes)
            .unwrap_or_else(|_| "\0".into())
            .into()
    }
}

pub mod flags {
    pub const O_NOFOLLOW: i32 = 1;
    pub const O_NONBLOCK: i32 = 2;
    pub const O_DIRECTORY: i32 = 4;
}

/// `FILE_FLAG_OPEN_REPARSE_POINT` and `FILE_FLAG_BACKUP_SEMANTICS`.
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// There are no permission bits: what is private is so by the ACL of the user's profile.
pub trait OpenOptionsExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
    fn custom_flags(&mut self, flags: i32) -> &mut Self;
}

impl OpenOptionsExt for OpenOptions {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
    fn custom_flags(&mut self, flags: i32) -> &mut Self {
        let mut native = 0;
        if flags & flags::O_NOFOLLOW != 0 {
            native |= OPEN_REPARSE_POINT;
        }
        if flags & flags::O_DIRECTORY != 0 {
            native |= BACKUP_SEMANTICS;
        }
        WinOpenOptionsExt::custom_flags(self, native)
    }
}

pub trait DirBuilderExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

impl DirBuilderExt for DirBuilder {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}

pub trait FileExt {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize>;

    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.write_at(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Unlike Unix these move the file's cursor: no caller mixes them with `read` or `write` on one handle.
impl FileExt for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.seek_read(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        self.seek_write(buf, offset)
    }
}

/// What Unix says of a file and Windows does not say without opening it is zero (no identity) or one
/// link; the owner is always this user.
pub trait MetadataExt {
    fn mode(&self) -> u32;
    fn uid(&self) -> u32;
    fn dev(&self) -> u64;
    fn ino(&self) -> u64;
    fn nlink(&self) -> u64;
    fn blocks(&self) -> u64;
    fn mtime(&self) -> i64;
    fn mtime_nsec(&self) -> i64;
    fn ctime(&self) -> i64;
    fn ctime_nsec(&self) -> i64;
}

/// Nanoseconds since the Unix epoch of a `FILETIME` count.
pub(crate) fn unix_ns(filetime: u64) -> i64 {
    const EPOCH: i128 = 116_444_736_000_000_000;
    let ns = (i128::from(filetime) - EPOCH) * 100;
    ns.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

impl MetadataExt for Metadata {
    fn mode(&self) -> u32 {
        mode_of(self)
    }
    fn uid(&self) -> u32 {
        0
    }
    fn dev(&self) -> u64 {
        0
    }
    fn ino(&self) -> u64 {
        0
    }
    fn nlink(&self) -> u64 {
        1
    }
    fn blocks(&self) -> u64 {
        self.len().div_ceil(512)
    }
    fn mtime(&self) -> i64 {
        unix_ns(std::os::windows::fs::MetadataExt::last_write_time(self)).div_euclid(1_000_000_000)
    }
    fn mtime_nsec(&self) -> i64 {
        unix_ns(std::os::windows::fs::MetadataExt::last_write_time(self)).rem_euclid(1_000_000_000)
    }
    fn ctime(&self) -> i64 {
        unix_ns(std::os::windows::fs::MetadataExt::creation_time(self)).div_euclid(1_000_000_000)
    }
    fn ctime_nsec(&self) -> i64 {
        unix_ns(std::os::windows::fs::MetadataExt::creation_time(self)).rem_euclid(1_000_000_000)
    }
}

/// The bits Unix would show for an ordinary entry: there is no executable bit on this disk, so the
/// one of a tree comes from the version a folder was made from.
pub fn mode_of(meta: &Metadata) -> u32 {
    if meta.is_dir() || meta.file_type().is_symlink() {
        0o755
    } else {
        0o644
    }
}

/// Always: there are no permission bits to differ.
pub fn has_mode(_meta: &Metadata, _mode: u32) -> bool {
    true
}

/// Nothing to set: see [`mode_of`]. The path still has to be there.
pub fn set_mode(path: &Path, _mode: u32) -> io::Result<()> {
    std::fs::symlink_metadata(path).map(drop)
}

/// A link's target with `/`, as a tree keeps it.
pub fn read_link(path: &Path) -> io::Result<PathBuf> {
    let target = std::fs::read_link(path)?;
    Ok(match target.to_str() {
        Some(t) => PathBuf::from(t.replace('\\', "/")),
        None => target,
    })
}

/// Creates the link, of a directory when its target is one. Needs Developer Mode (or an
/// administrator); without it this fails saying so, and nothing else is written in its place.
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    let link = link.as_ref();
    let target: PathBuf = match target.as_ref().to_str() {
        Some(t) => PathBuf::from(t.replace('/', "\\")),
        None => target.as_ref().to_path_buf(),
    };
    let resolved = link.parent().unwrap_or(Path::new(".")).join(&target);
    let made = if resolved.is_dir() {
        std::os::windows::fs::symlink_dir(&target, link)
    } else {
        std::os::windows::fs::symlink_file(&target, link)
    };
    made.map_err(|e| match e.raw_os_error() {
        // ERROR_PRIVILEGE_NOT_HELD
        Some(1314) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            tr!(es: "este proyecto tiene enlaces simbólicos y Windows no deja crearlos: activa el Modo de programador (Configuración > Sistema > Para programadores) y repite", en: "this project has symbolic links and Windows does not allow creating them: turn on Developer Mode (Settings > System > For developers) and try again"),
        ),
        _ => e,
    })
}

/// A link a person follows to the folder `target`: a symbolic link, or a junction, which needs no
/// Developer Mode.
pub fn link_folder(target: &Path, link: &Path) -> io::Result<()> {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return Ok(());
    }
    let done = Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    if done.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&done.stderr).trim().to_string(),
        ))
    }
}

/// Takes away a link made by [`link_folder`]: a link to a folder is removed as a folder, and what it
/// leads to stays.
pub fn unlink_folder(link: &Path) -> io::Result<()> {
    std::fs::remove_dir(link)
}

pub trait CommandExt {
    /// A group of its own, so that the console's Ctrl+C does not reach it.
    fn process_group(&mut self, group: i32) -> &mut Self;
}

impl CommandExt for Command {
    fn process_group(&mut self, _group: i32) -> &mut Self {
        /// `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`.
        const FLAGS: u32 = 0x0000_0200 | 0x0800_0000;
        self.creation_flags(FLAGS)
    }
}

pub fn parent_id() -> u32 {
    crate::parent_pid(std::process::id()).unwrap_or(0)
}

/// No process ends by a signal here.
pub trait ExitStatusExt {
    fn signal(&self) -> Option<i32>;
}

impl ExitStatusExt for ExitStatus {
    fn signal(&self) -> Option<i32> {
        None
    }
}

/// Whether Windows shows itself in Spanish: it sets no `LANG` to read.
pub fn ui_is_spanish() -> bool {
    /// `LANG_SPANISH`, the primary language of a language id.
    const SPANISH: u16 = 0x0a;
    // SAFETY: takes nothing.
    let id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
    id & 0x03ff == SPANISH
}

/// Keeps this process's standard handles from what it starts: Windows hands every inheritable handle
/// to a child, so a `jigd` left running would hold open the pipe somebody reads this output from.
/// A child given `Stdio::inherit` still gets them: `std` duplicates them for it.
pub fn keep_std_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console as console;
    for which in [
        console::STD_INPUT_HANDLE,
        console::STD_OUTPUT_HANDLE,
        console::STD_ERROR_HANDLE,
    ] {
        // SAFETY: the handle of this process or none; the call fails harmlessly on what is not one.
        unsafe { SetHandleInformation(console::GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}
