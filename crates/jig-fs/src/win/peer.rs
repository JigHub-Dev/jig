//! Who is on the other end of the local socket (see `../peer.rs`).

use std::os::windows::io::AsRawSocket;

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Networking::WinSock as ws;
use windows_sys::Win32::System::Diagnostics::ToolHelp as help;

use crate::socket::UnixStream;

const MAX_DEPTH: usize = 64;

/// The process connected to `stream` (`SIO_AF_UNIX_GETPEERPID`).
pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
    const SIO_AF_UNIX_GETPEERPID: u32 = 0x5800_0100;
    let (mut pid, mut written) = (0u32, 0u32);
    // SAFETY: an output buffer of the size passed; the call does not wait.
    let rc = unsafe {
        ws::WSAIoctl(
            stream.as_raw_socket() as ws::SOCKET,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&mut pid as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut written,
            std::ptr::null_mut(),
            None,
        )
    };
    (rc == 0 && pid > 0).then_some(pid)
}

/// The socket is in the user's own profile, so whoever connects to it is this user.
pub fn peer_user(_stream: &UnixStream) -> Option<String> {
    std::env::var("USERNAME").ok().filter(|n| !n.is_empty())
}

/// `(pid, parent)` of every process.
pub(crate) fn process_table() -> Vec<(u32, u32)> {
    let mut table = Vec::new();
    // SAFETY: a snapshot of our own, closed below; `entry` is plain data with its size set.
    unsafe {
        let snapshot = help::CreateToolhelp32Snapshot(help::TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return table;
        }
        let mut entry: help::PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<help::PROCESSENTRY32W>() as u32;
        let mut more = help::Process32FirstW(snapshot, &mut entry);
        while more != 0 {
            table.push((entry.th32ProcessID, entry.th32ParentProcessID));
            more = help::Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    table
}

pub fn parent_pid(pid: u32) -> Option<u32> {
    process_table()
        .into_iter()
        .find(|&(p, _)| p == pid)
        .map(|(_, parent)| parent)
        .filter(|&p| p > 4)
}

pub fn has_ancestor(pid: u32, is_root: impl Fn(u32) -> bool) -> bool {
    let table = process_table();
    let mut at = Some(pid);
    for _ in 0..MAX_DEPTH {
        let Some(p) = at else {
            return false;
        };
        if is_root(p) {
            return true;
        }
        at = table
            .iter()
            .find(|&&(q, _)| q == p)
            .map(|&(_, parent)| parent)
            .filter(|&parent| parent > 4);
    }
    false
}
