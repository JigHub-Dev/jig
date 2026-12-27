//! What a restore cut short leaves beside its target, and what may not start over it.
//!
//! `.<home>.restoring-<pid>` is the copy it was building, `.<home>.restoring-<pid>.from` the command
//! that was running and `.<home>.replaced-<pid>` the target it had set aside with its revocations.

// lang:file

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use jig_types::tr;
use jig_types::{ErrorCode, JigError};

use super::{RestoreOptions, only_revocations};
use crate::{Result, read_revoked};

#[derive(Debug, Default)]
pub(crate) struct Leftovers {
    /// Targets set aside.
    pub aside: Vec<PathBuf>,
    /// Copies being built, each with the process that was building it.
    pub staging: Vec<(PathBuf, u32)>,
    /// The commands, each with the process that ran it.
    pub notes: Vec<(PathBuf, u32)>,
}

impl Leftovers {
    pub(crate) fn find(parent: &Path, leaf: &str) -> Result<Leftovers> {
        let (aside, restoring) = (format!(".{leaf}.replaced-"), format!(".{leaf}.restoring-"));
        let mut found = Leftovers::default();
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(pid) = name.strip_prefix(&aside) {
                if pid.parse::<u32>().is_ok() {
                    found.aside.push(entry.path());
                }
            } else if let Some(rest) = name.strip_prefix(&restoring) {
                if let Ok(pid) = rest.parse() {
                    found.staging.push((entry.path(), pid));
                } else if let Some(Ok(pid)) = rest.strip_suffix(".from").map(str::parse) {
                    found.notes.push((entry.path(), pid));
                }
            }
        }
        Ok(found)
    }

    /// Everything that was found, for a message.
    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        let mut all = self.aside.clone();
        all.extend(
            self.staging
                .iter()
                .chain(&self.notes)
                .map(|(p, _)| p.clone()),
        );
        all.sort();
        all
    }

    /// Every runner any of them holds as revoked.
    pub(crate) fn revoked(&self) -> Result<BTreeSet<String>> {
        let mut all = BTreeSet::new();
        for dir in self.aside.iter().chain(self.staging.iter().map(|(p, _)| p)) {
            all.extend(read_revoked(dir)?);
        }
        Ok(all)
    }

    /// Removes the copies and notes of restores that are no longer running.
    pub(crate) fn remove_staging(&self) {
        let gone = |pid: u32| pid == std::process::id() || !jig_fs::process_alive(pid);
        for (dir, _) in self.staging.iter().filter(|(_, pid)| gone(*pid)) {
            let _ = fs::remove_dir_all(dir);
        }
        for (file, _) in self.notes.iter().filter(|(_, pid)| gone(*pid)) {
            let _ = fs::remove_file(file);
        }
    }

    /// The process of another restore that seems to be running still.
    fn running(&self) -> Option<u32> {
        (self.staging.iter().chain(&self.notes))
            .map(|(_, pid)| *pid)
            .find(|pid| *pid != std::process::id() && jig_fs::process_alive(*pid))
    }

    /// The command of the newest of them.
    fn command(&self) -> Option<String> {
        let newest = self
            .notes
            .iter()
            .max_by_key(|(file, _)| fs::metadata(file).and_then(|m| m.modified()).ok())?;
        let text = fs::read_to_string(&newest.0).ok()?;
        Some(text.trim_end().to_string()).filter(|t| !t.is_empty())
    }
}

/// `text` as one word of a shell.
fn quoted(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

fn word(path: &Path) -> String {
    quoted(&path.to_string_lossy())
}

/// The `jig restore` that was asked for.
pub(crate) fn command(backup: &Path, home: &Path, options: &RestoreOptions) -> String {
    let absolute = |p: &Path| word(&std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()));
    let mut line = format!("jig restore {} {}", absolute(backup), absolute(home));
    for project in &options.projects {
        line.push_str(&format!(" --project {}", quoted(project)));
    }
    if !options.folders {
        line.push_str(" --no-folders");
    }
    if options.server_exec {
        line.push_str(" --server-exec on");
    }
    if let Some(from) = &options.revoked_from {
        line.push_str(&format!(" --revoked-from {}", absolute(from)));
    }
    line
}

/// Whether a server may start on `home`, given what a restore cut short left beside it.
///
/// An error says why not and how to finish: the home is not in place (nothing but perhaps its list of
/// revocations), or it lacks revocations that were set aside. `Ok(Some(..))` is a warning about
/// leftovers that change nothing.
pub fn check_unfinished_restore(home: &Path) -> Result<Option<String>> {
    let home = std::path::absolute(home)?;
    let (Some(parent), Some(leaf)) = (home.parent(), home.file_name()) else {
        return Ok(None);
    };
    let found = match Leftovers::find(parent, &leaf.to_string_lossy()) {
        Ok(found) => found,
        // A folder that cannot be listed is not one a restore of this user wrote in.
        Err(_) => return Ok(None),
    };
    let paths = found.paths();
    if paths.is_empty() {
        return Ok(None);
    }
    let list = paths.iter().map(|p| word(p)).collect::<Vec<_>>().join(" ");
    let command = found.command().unwrap_or_else(|| {
        tr!(es: "jig restore <respaldo> {}   (`jig backup --list` los enseña)", en: "jig restore <backup> {}   (`jig backup --list` shows them)", word(&home))
    });
    let running = found.running().map_or_else(String::new, |pid| {
        tr!(es: " El proceso {pid}, que la empezó, parece vivo: si sigue restaurando, espera a que termine.", en: " Process {pid}, which started it, seems alive: if it is still restoring, wait for it to finish.")
    });
    let absent = match fs::symlink_metadata(&home) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        _ => home.is_dir() && only_revocations(&home, &home)?,
    };
    let refused =
        |message: String| Err(JigError::new(ErrorCode::Conflict, message).server_path(&home));
    if absent {
        return refused(tr!(
            es: "hay una restauración sin terminar sobre {}: se cortó antes de dejar el hogar puesto, y lo apartado puede tener revocaciones de runners que un hogar vacío no tendría; no se arranca nada ahí. Apartado: {list}.{running} Para terminarla: {command}",
            en: "there is an unfinished restore on {}: it was cut before the home was in place, and what it set aside may hold runner revocations that an empty home would not have; nothing is started there. Set aside: {list}.{running} To finish it: {command}",
            home.display()
        ));
    }
    let held = read_revoked(&home)?;
    if !found.revoked()?.is_subset(&held) {
        return refused(tr!(
            es: "hay una restauración sin terminar junto a {}: a este hogar le faltan revocaciones de runners que están apartadas, así que no se arranca. Apartado: {list}.{running} Para terminarla: mv {} {} && {command}",
            en: "there is an unfinished restore beside {}: this home lacks runner revocations that are set aside, so it is not started. Set aside: {list}.{running} To finish it: mv {} {} && {command}",
            home.display(),
            word(&home),
            quoted(&format!("{}.aparte", home.to_string_lossy()))
        ));
    }
    Ok(Some(tr!(
        es: "quedaron restos de una restauración cortada junto a {}; sus revocaciones ya están en el hogar.{running} Para quitarlos: rm -rf {list}",
        en: "a restore that was cut left things beside {}; their revocations are already in the home.{running} To remove them: rm -rf {list}",
        home.display()
    )))
}
