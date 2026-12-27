//! What a home keeps about its runners: who is revoked and who has asked for work. The server writes
//! it; backups carry it and a restore only ever adds revocations.

// lang:file

use jig_types::tr;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{ErrorCode, JigError};

/// The server's own directory under `projects/`: dot-prefixed so that it is never a project.
const RUNNERS_DIR: &str = ".runners";

/// The revoked runners of `home`, one per line, as the queue names them (issuer and `sub`; a bare
/// `sub`, from a revocation on the local socket with no issuer, is that `sub` of every issuer).
pub fn revoked_file(home: &Path) -> PathBuf {
    home.join("projects").join(RUNNERS_DIR).join("denied")
}

/// What the runners of `home` that asked for work may run.
pub fn seen_file(home: &Path) -> PathBuf {
    home.join("projects").join(RUNNERS_DIR).join("seen.json")
}

/// What a backup carries of the runners besides the revocations: who asked for work and the records
/// of who changed organizations and exceptions. The exceptions themselves (`allow.json`) stay out: a
/// restore never gives one back.
pub(crate) fn record_files(home: &Path) -> [PathBuf; 3] {
    let dir = home.join("projects").join(RUNNERS_DIR);
    [seen_file(home), dir.join("org.log"), dir.join("allow.log")]
}

/// Every revoked runner of `home`. A file that cannot be read is an error, never an empty list.
pub fn read_revoked(home: &Path) -> Result<BTreeSet<String>, JigError> {
    let file = revoked_file(home);
    match std::fs::read_to_string(&file) {
        Ok(text) => Ok(text.lines().map(str::to_string).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(JigError::new(
            ErrorCode::Io,
            tr!(es: "no se puede leer la lista de runners revocados {}: {e}. Corrige sus permisos o su \
                 contenido (texto UTF-8, un runner por línea) y vuelve a intentar; borrarla o vaciarla \
                 levanta las revocaciones", en: "cannot read the list of revoked runners {}: {e}. Fix its permissions or its \
                 contents (UTF-8 text, one runner per line) and try again; deleting or emptying it \
                 lifts the revocations",
                file.display()
            ),
        ).server_path(&file)),
    }
}

/// Replaces [`revoked_file`] of `home` with `ids`, on stable storage when this returns.
pub fn write_revoked(home: &Path, ids: &BTreeSet<String>) -> Result<(), JigError> {
    let file = revoked_file(home);
    let text: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let dir = home.join("projects").join(RUNNERS_DIR);
    std::fs::create_dir_all(&dir)?;
    // The directory itself may be new: its entry must last as long as the file.
    jig_fs::sync_dir(&home.join("projects"))?;
    jig_fs::sync_dir(home)?;
    let durable = WriteOptions {
        durable: true,
        ..WriteOptions::default()
    };
    write_atomic(&file, text.as_bytes(), durable)?;
    Ok(())
}
