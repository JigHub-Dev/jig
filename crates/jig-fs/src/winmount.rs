//! Windows drives seen from Linux (WSL: `/mnt/c`, `drvfs` or `9p`).
//!
//! A jig home or working folder does not belong there: every file operation crosses to Windows, every
//! file looks executable, and `jigd` cannot open its socket. Only Linux looks at the mount table,
//! once per path and process; other systems pay nothing.

// lang:file

use jig_types::tr;
use std::path::{Path, PathBuf};

/// Debug builds only: path prefixes (separated by `:`) to treat as Windows drives, for the tests of
/// what jig does there.
#[cfg(debug_assertions)]
const SIMULATE: &str = "JIG_SIMULATE_WINDOWS_MOUNT";

/// The guide the refusals point to.
pub const WSL_GUIDE: &str = "https://github.com/jighub-dev/jig/blob/main/docs/WSL.md";

/// The mount point, when `path` (which need not exist yet) is on a Windows drive.
pub fn windows_mount(path: &Path) -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(list) = std::env::var_os(SIMULATE) {
        let path = resolved(path);
        return std::env::split_paths(&list)
            .map(|prefix| resolved(&prefix))
            .find(|prefix| path.starts_with(prefix));
    }
    detect(path)
}

#[cfg(not(target_os = "linux"))]
fn detect(_path: &Path) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn detect(path: &Path) -> Option<PathBuf> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    static SEEN: LazyLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> =
        LazyLock::new(Default::default);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.entry(path.to_path_buf())
        .or_insert_with(|| {
            let table = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
            in_mount_table(&table, &resolved(path))
        })
        .clone()
}

/// `path` with the symbolic links of its existing part followed.
#[cfg(any(target_os = "linux", debug_assertions))]
fn resolved(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            return rest.iter().rev().fold(real, |p, name| p.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Which Windows drive of a `/proc/self/mountinfo` table holds `path` (absolute, links followed).
///
/// The mount that holds a path is the deepest one, the last of those at the same place. It is a
/// Windows drive if it is `drvfs`, or `9p`/`virtiofs` either marked `aname=drvfs` or mounted at
/// `/mnt/<letter>`.
#[cfg(any(target_os = "linux", test))]
fn in_mount_table(table: &str, path: &Path) -> Option<PathBuf> {
    let mut found: Option<(PathBuf, bool)> = None;
    for line in table.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let Some(point) = before.split(' ').nth(4) else {
            continue;
        };
        let point = PathBuf::from(point.replace("\\040", " "));
        let deeper = found
            .as_ref()
            .is_none_or(|(p, _)| point.components().count() >= p.components().count());
        if !deeper || !path.starts_with(&point) {
            continue;
        }
        let mut after = after.split(' ');
        let (kind, options) = (after.next().unwrap_or(""), after.nth(1).unwrap_or(""));
        let at_letter = point
            .strip_prefix("/mnt")
            .ok()
            .and_then(Path::to_str)
            .is_some_and(|l| l.len() == 1 && l.bytes().all(|b| b.is_ascii_lowercase()));
        let windows = kind == "drvfs"
            || (matches!(kind, "9p" | "v9fs" | "virtiofs")
                && (at_letter || options.contains("aname=drvfs")));
        found = Some((point, windows));
    }
    found.and_then(|(point, windows)| windows.then_some(point))
}

/// What to say when something of jig would be made at `path`, on the Windows drive `mount`.
pub fn windows_mount_refusal(path: &Path, mount: &Path) -> String {
    tr!(es: "{} está en un disco de Windows montado en WSL ({}): ahí jig va muy lento, todos los archivos se ven ejecutables y jigd no arranca con su hogar ahí. No se ha creado nada. Ponlo dentro de Linux, en ~/… Guía: {WSL_GUIDE}", en: "{} is on a Windows disk mounted in WSL ({}): jig is very slow there, every file looks executable and jigd does not start with its home there. Nothing was created. Put it inside Linux, under ~/… Guide: {WSL_GUIDE}",
        path.display(),
        mount.display()
    )
}

/// Refuses a jig home on a Windows drive, unless a `jigd` already ran there (its owner must be able
/// to get their work out).
pub fn check_home_mount(home: &Path) -> Result<(), String> {
    match windows_mount(home) {
        Some(mount) if !home.join("jigd.lock").exists() => Err(windows_mount_refusal(home, &mount)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
1 0 8:1 / / rw - ext4 /dev/sdd rw\n\
2 1 0:30 / /mnt/c rw,noatime - 9p C:\\134 rw,aname=drvfs;path=C:\\;uid=1000\n\
3 1 0:31 / /mnt/d rw - virtiofs D: rw\n\
4 1 0:32 / /windows/e rw - 9p E: rw,aname=drvfs;path=E:\\\n\
5 1 0:33 / /mnt/share rw - 9p host rw\n\
6 1 0:34 / /mnt/f rw - drvfs F: rw\n\
7 2 8:2 / /mnt/c/linux\\040disk rw - ext4 /dev/sde rw\n";

    fn mount_of(path: &str) -> Option<String> {
        in_mount_table(TABLE, Path::new(path)).map(|p| p.display().to_string())
    }

    #[test]
    fn windows_drives_are_told_apart_from_linux_disks() {
        assert_eq!(mount_of("/mnt/c/Users/x/work").as_deref(), Some("/mnt/c"));
        assert_eq!(mount_of("/mnt/c").as_deref(), Some("/mnt/c"));
        assert_eq!(mount_of("/mnt/d/a").as_deref(), Some("/mnt/d"));
        assert_eq!(mount_of("/windows/e/a").as_deref(), Some("/windows/e"));
        assert_eq!(mount_of("/mnt/f/a").as_deref(), Some("/mnt/f"));
        assert_eq!(mount_of("/home/x/jig-work"), None);
        assert_eq!(mount_of("/mnt/cache"), None);
        assert_eq!(mount_of("/mnt/share/a"), None);
        assert_eq!(mount_of("/mnt/c/linux disk/a"), None);
    }

    #[test]
    fn a_home_that_already_ran_is_not_refused() {
        let d = tempfile::tempdir().unwrap();
        assert!(check_home_mount(d.path()).is_ok());
    }
}
