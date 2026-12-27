//! What changes for a working folder that is already on a Windows drive (WSL).

// lang:file

use jig_types::tr;
use std::path::PathBuf;

use jig_types::{Entry, Manifest, Result};
use serde_json::{Value, json};

use crate::project::Project;

/// `found` with the permissions of `base`: there the disk says every file is executable. A file the
/// base does not have takes them from one with the same content (it was moved), else is not
/// executable.
pub(crate) fn keep_base_modes(base: &Manifest, found: Manifest) -> Result<Manifest> {
    let moved: std::collections::HashMap<_, _> = base
        .entries
        .values()
        .filter_map(|e| Some((e.hash, e.file_mode()?)))
        .collect();
    let mut kept = found.entries;
    for (path, entry) in &mut kept {
        if entry.file_mode().is_some() {
            let mode = base
                .get(path)
                .and_then(Entry::file_mode)
                .or_else(|| moved.get(&entry.hash).copied())
                .unwrap_or(0o644);
            *entry = Entry::file_with_mode(mode, entry.hash, entry.size);
        }
    }
    Manifest::from_entries(kept)
}

impl Project {
    /// Where the server makes its own scratch copies of this project: beside the working folders,
    /// or in the store when those are on a Windows drive.
    pub(crate) fn scratch_root(&self) -> PathBuf {
        match jig_fs::windows_mount(&self.work_default) {
            Some(_) => self.store.dir().join("scratch"),
            None => self.work_default.join(&self.name),
        }
    }

    /// `answer`, with the notice to move `folder` the first time it is given about one.
    pub(crate) fn say_move(&self, folder: &str, mut answer: Value) -> Value {
        let Ok(path) = self.with_folder(folder, |ctx| Ok(ctx.path())) else {
            return answer;
        };
        let Some(mount) = jig_fs::windows_mount(&path) else {
            return answer;
        };
        let said = self.cache_dir().join(format!("{folder}.windows-mount"));
        if said.exists() || std::fs::write(&said, b"").is_err() {
            return answer;
        }
        let text = json!(tr!(
                es: "esta carpeta está en un disco de Windows montado en WSL ({}): entra o saca tu trabajo y pasa a una carpeta dentro de Linux (~/…); el permiso de ejecución se toma del tronco, no del disco. Guía: {}",
                en: "this folder is on a Windows disk mounted in WSL ({}): land or take out your work and move to a folder inside Linux (~/…); the executable bit comes from trunk, not from the disk. Guide: {}",
            mount.display(),
            jig_fs::WSL_GUIDE
        ));
        match answer["notices"].as_array_mut() {
            Some(list) => list.push(text),
            None => answer["notices"] = json!([text]),
        }
        answer
    }
}
