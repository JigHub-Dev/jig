//! The note a backup keeps of what it verified ([`NOTE_NAME`]), so the next one into the same place
//! does not read it all again.
//!
//! A file of `blobs/` is left unread when this backup cloned it (the same blocks, not new bytes) and
//! the file of the home is the one that was verified: same size, inode, mtime and ctime, both older
//! than the backup that noted them. What was verified is not read again for any lapse of time or
//! number of backups: a project is verified whole when anything the note relies on does not hold,
//! or when asked. `restore` and `restore --check` never read the note.

use jig_fs::os::MetadataExt;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use jig_types::Hash;
use serde::{Deserialize, Serialize};

use crate::manifests;
use crate::pack::PackSet;

/// The note, at the root of a backup. An older jig does not look at it.
pub(crate) const NOTE_NAME: &str = "CHECKED.json";
const FORMAT: u32 = 1;
/// A file of the home changed less than this before the backup started is not noted as settled.
const SETTLED_NS: i128 = 100_000_000;

/// `(trunk, records, length, CRC-32)` of a log; the first trunk is `""`.
pub(crate) type LogNote = (String, u64, u64, u32);

/// Inode, mtime and ctime (nanoseconds) of a file of the home.
type Identity = (u64, i64, i64);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Note {
    format: u32,
    /// BLAKE3 of the `MANIFEST.json` beside it: a note of another backup does not pass.
    manifest: String,
    source_home: String,
    pub(crate) projects: Vec<ProjectNote>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProjectNote {
    pub(crate) name: String,
    /// The logs whose closure was checked.
    pub(crate) logs: Vec<LogNote>,
    /// Every file of `blobs/`: path, size and, when it was settled, the identity in the home.
    files: Vec<(String, u64, Option<Identity>)>,
}

/// What a verification of one project may leave unread.
#[derive(Debug, Default)]
pub(crate) struct Trusted {
    /// Loose blobs and records, by their path in the copy.
    pub(crate) files: HashSet<PathBuf>,
    /// Packs, by name.
    pub(crate) packs: HashSet<String>,
}

/// The note of the backup in `dir`, when it has one that is its own and intact.
pub(crate) fn read(dir: &Path, source_home: &str) -> Option<Note> {
    let raw = fs::read(dir.join(NOTE_NAME)).ok()?;
    let at = raw.iter().position(|b| *b == b'\n')?;
    let (sum, body) = (&raw[..at], &raw[at + 1..]);
    if Hash::of(body).to_hex().as_bytes() != sum {
        return None;
    }
    let note: Note = serde_json::from_slice(body).ok()?;
    let manifest = fs::read(dir.join(super::MANIFEST_NAME)).ok()?;
    (note.format == FORMAT
        && note.source_home == source_home
        && note.manifest == Hash::of(&manifest).to_hex())
    .then_some(note)
}

pub(crate) fn write(
    staging: &Path,
    source_home: &str,
    projects: Vec<ProjectNote>,
) -> std::io::Result<()> {
    let manifest = fs::read(staging.join(super::MANIFEST_NAME))?;
    let note = Note {
        format: FORMAT,
        manifest: Hash::of(&manifest).to_hex(),
        source_home: source_home.to_string(),
        projects,
    };
    let body = serde_json::to_vec(&note).map_err(std::io::Error::other)?;
    let mut out = Hash::of(&body).to_hex().into_bytes();
    out.push(b'\n');
    out.extend(body);
    jig_fs::write_atomic(
        &staging.join(NOTE_NAME),
        &out,
        jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        },
    )
}

/// The files of one copied `blobs/`, each with the size in the copy and what the home has now.
pub(crate) struct Listing {
    files: Vec<Listed>,
}

struct Listed {
    path: String,
    size: u64,
    identity: Option<Identity>,
    settled: bool,
}

impl Listing {
    /// Walks the copy `dst` and looks at the same files in `src`. `started` is when this backup
    /// began: a file of the home changed after that may not be the one that was copied.
    pub(crate) fn take(src: &Path, dst: &Path, started_ms: u64) -> std::io::Result<Listing> {
        let mut files = Vec::new();
        walk(dst, "", &mut |path, size| {
            let limit = i128::from(started_ms) * 1_000_000 - SETTLED_NS;
            let found = fs::symlink_metadata(src.join(&path))
                .ok()
                .filter(|m| m.is_file() && m.len() == size);
            let settled = found.as_ref().is_some_and(|m| {
                i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()) < limit
            });
            let identity = found.map(|m| {
                let ns = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
                (
                    m.ino(),
                    ns(m.mtime(), m.mtime_nsec()),
                    ns(m.ctime(), m.ctime_nsec()),
                )
            });
            files.push(Listed {
                path,
                size,
                identity,
                settled,
            });
        })?;
        Ok(Listing { files })
    }

    /// What of the copy in `dst` need not be read, given `note`; `written` are the files whose bytes
    /// this backup wrote, which are always read. `None`: something the note counts on is not as it
    /// was, and the project is verified whole.
    pub(crate) fn trust(
        &self,
        note: &ProjectNote,
        dst: &Path,
        written: &HashSet<&Path>,
        packs: &PackSet,
    ) -> Option<Trusted> {
        let now: HashMap<&str, &Listed> = self.files.iter().map(|f| (f.path.as_str(), f)).collect();
        let mut trusted = Trusted::default();
        let mut bad_packs = HashSet::new();
        for (path, size, identity) in &note.files {
            let pack = path.strip_prefix("packs/");
            let Some(file) = now.get(path.as_str()) else {
                // A loose blob or record may have gone into a pack; a pack may not go.
                if pack.is_none() && packs.find(&hash_of(path)?).ok()?.is_some() {
                    continue;
                }
                return None;
            };
            if file.size != *size {
                return None;
            }
            let full = dst.join(path);
            let same = identity.is_some()
                && file.identity == *identity
                && !written.contains(full.as_path());
            match pack {
                Some(name) => {
                    // Packs are never rewritten: one that looks different is not explained.
                    if identity.is_some() && file.identity != *identity {
                        return None;
                    }
                    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
                    if same {
                        trusted.packs.insert(stem.to_string());
                    } else {
                        bad_packs.insert(stem.to_string());
                    }
                }
                None if same => {
                    trusted.files.insert(full);
                }
                None => {}
            }
        }
        // Both the pack and its index have to be the ones verified.
        trusted.packs.retain(|p| !bad_packs.contains(p));
        Some(trusted)
    }

    /// The note of this project for the next backup.
    pub(crate) fn note(self, name: &str, logs: Vec<LogNote>) -> ProjectNote {
        ProjectNote {
            name: name.to_string(),
            logs,
            files: self
                .files
                .into_iter()
                .map(|f| (f.path, f.size, f.identity.filter(|_| f.settled)))
                .collect(),
        }
    }
}

/// The hash a loose blob or a record is named after.
fn hash_of(path: &str) -> Option<Hash> {
    let rest = path
        .strip_prefix(manifests::DIR)
        .and_then(|p| p.strip_prefix('/'))
        .unwrap_or(path);
    Hash::from_hex(&rest.replace('/', "")).ok()
}

fn walk(dir: &Path, prefix: &str, f: &mut impl FnMut(String, u64)) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if entry.file_type()?.is_dir() {
            walk(&entry.path(), &path, f)?;
        } else {
            f(path, entry.metadata()?.len());
        }
    }
    Ok(())
}

/// Rewrites the note of the backup in `dir` after `edit`, and lets it take the files of `home_blobs`
/// (one project) as the verified ones: what a disk that changes bytes without saying so looks like.
#[cfg(test)]
pub(crate) fn forge(dir: &Path, home_blobs: &Path, edit: impl FnOnce(&mut ProjectNote)) {
    let raw = fs::read(dir.join(NOTE_NAME)).unwrap();
    let body = &raw[raw.iter().position(|b| *b == b'\n').unwrap() + 1..];
    let mut note: Note = serde_json::from_slice(body).unwrap();
    let now = Listing::take(home_blobs, home_blobs, u64::MAX / 2_000_000).unwrap();
    let project = &mut note.projects[0];
    for file in &mut project.files {
        if let Some(found) = now.files.iter().find(|f| f.path == file.0) {
            file.2 = found.identity;
        }
    }
    edit(project);
    let source_home = note.source_home.clone();
    write(dir, &source_home, note.projects).unwrap();
}
