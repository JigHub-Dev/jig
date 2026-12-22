//! Reading the process table through `/proc` (Linux).
//!
//! macOS answers these questions with `proc_pidinfo`; Linux answers them with files. Every function
//! returns `None` or an empty list when the process is gone or unreadable: a process can exit between
//! being listed and being read, and that is never an error for the callers.

use std::fs;
use std::path::PathBuf;

/// What `/proc/<pid>/stat` says about a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stat {
    /// The parent process id (0 for the kernel's own tasks).
    pub ppid: u32,
    /// Start time in clock ticks since boot (field 22): with the pid it identifies a process for good.
    pub start_ticks: u64,
}

/// Parses the content of a `stat` file. The command name (field 2) sits between parentheses and may
/// itself contain spaces and parentheses, so the rest is read after the **last** `)`.
pub(crate) fn parse_stat(content: &str) -> Option<Stat> {
    let rest = &content[content.rfind(')')? + 1..];
    // Fields from 3 on: state, ppid, pgrp, ... starttime is field 22, i.e. index 19 of this list.
    let mut fields = rest.split_whitespace();
    let ppid: u32 = fields.nth(1)?.parse().ok()?;
    let start_ticks: u64 = fields.nth(17)?.parse().ok()?;
    Some(Stat { ppid, start_ticks })
}

/// The `stat` of `pid`.
pub(crate) fn stat(pid: u32) -> Option<Stat> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Every process id in the table.
pub(crate) fn all_pids() -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .collect()
}

/// The direct children of `parent`: the kernel's own list when it keeps one (`CONFIG_PROC_CHILDREN`),
/// otherwise a scan of every process's parent.
pub(crate) fn children(parent: u32) -> Vec<u32> {
    if let Ok(tasks) = fs::read_dir(format!("/proc/{parent}/task")) {
        let mut found = Vec::new();
        let mut listed = false;
        for task in tasks.flatten() {
            let mut path = task.path();
            path.push("children");
            if let Ok(text) = fs::read_to_string(&path) {
                listed = true;
                found.extend(
                    text.split_whitespace()
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
        }
        if listed {
            found.sort_unstable();
            found.dedup();
            return found;
        }
    }
    all_pids()
        .into_iter()
        .filter(|&pid| stat(pid).is_some_and(|s| s.ppid == parent))
        .collect()
}

/// The inode of the pipe behind descriptor `fd` of `pid` and whether that descriptor can write.
pub(crate) fn pipe_fd(pid: u32, fd: u32) -> Option<(u64, bool)> {
    let target = fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
    let inode = target
        .to_str()?
        .strip_prefix("pipe:[")?
        .strip_suffix(']')?
        .parse()
        .ok()?;
    let info = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")).ok()?;
    let flags = info
        .lines()
        .find_map(|l| l.strip_prefix("flags:"))
        .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())?;
    // O_ACCMODE: 0 read-only, 1 write-only, 2 read-write.
    Some((inode, flags & 3 != 0))
}

/// The descriptors `pid` has open (empty when it is not readable: another user's process).
pub(crate) fn fds(pid: u32) -> Vec<u32> {
    let path: PathBuf = format!("/proc/{pid}/fd").into();
    let Ok(dir) = fs::read_dir(path) else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_survives_a_command_name_with_spaces_and_parentheses() {
        let line = "42 (a b) c)) S 7 42 42 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 100 18446744073709551615";
        assert_eq!(
            parse_stat(line),
            Some(Stat {
                ppid: 7,
                start_ticks: 987654
            })
        );
    }

    #[test]
    fn this_process_reads_back() {
        let me = stat(std::process::id()).unwrap();
        assert!(me.ppid > 0 && me.start_ticks > 0);
        assert!(all_pids().contains(&std::process::id()));
    }
}
