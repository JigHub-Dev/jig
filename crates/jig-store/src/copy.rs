//! Copying the history of a project into a new one (P6).
//!
//! [`Store::copy_history_into`] fills a staged project (see [`Store::stage`]) with the records of
//! `@1..=cut` and exactly the contents they need, sharing the bytes with the source as the mode says.
//! It touches nothing of the source and publishes nothing: the caller writes `origin.json`, makes
//! the project appear with [`Store::publish`], and a crash before that leaves only a staging
//! directory that [`crate::clean_staging`] removes.
//!
//! Why a copy never depends on the original afterwards: loose blobs are immutable files that nothing
//! rewrites in place (they are made `0444` and only ever renamed in or unlinked), so a clone or a
//! hard link of one stays valid when the other project collects garbage or repacks; the filesystem
//! counts the references. A pack is shared whole only when the copy takes everything the source has
//! (the cut is the tip and the notes come too); packs are self-contained (a repack merges them), so
//! the shared pack needs nothing the copy lacks. Otherwise the contents the cut needs are written
//! one by one as loose blobs, so nothing past the cut and no withheld notes travel inside a pack.
//! The trunk log is never shared: it is written record by record.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jig_types::{EntryKind, Hash, JigError, NotesRedacted, TxId};
use serde::Serialize;

use crate::Store;
use crate::origin::ShareMode;
use crate::pack::PackSet;

type Result<T> = std::result::Result<T, JigError>;

/// What to copy and how to hold it.
#[derive(Debug, Clone, Copy)]
pub struct CopyOptions {
    /// The last `@N` to copy; `None` is the tip.
    pub until: Option<u64>,
    /// Copy the long notes. Without them each record keeps their hash and size as `notes_redacted`.
    pub notes: bool,
    /// How the contents are held.
    pub share: ShareMode,
}

/// What a copy did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CopyReport {
    /// The last `@N` copied.
    pub tip: u64,
    /// Hash of the manifest at `tip`.
    pub tip_manifest: String,
    /// Records written.
    pub records: u64,
    /// Contents written as loose blobs (shared or copied).
    pub blobs: u64,
    /// Blobs whose blocks are shared with the source (clone or hard link).
    pub blobs_shared: u64,
    /// Blobs written as new bytes.
    pub blobs_copied: u64,
    /// Pack files shared whole.
    pub packs_shared: u64,
    /// Packed contents rebuilt as loose blobs (a cut or withheld notes keep the pack out).
    pub packed_rebuilt: u64,
    /// Bytes written as new data (not shared).
    pub bytes_copied: u64,
    /// Records whose notes were withheld.
    pub notes_withheld: u64,
}

#[derive(Default)]
struct Durable {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Durable {
    fn dir(&mut self, path: &Path) -> io::Result<()> {
        if !path.exists() {
            fs::create_dir_all(path)?;
            self.dirs.push(path.to_path_buf());
            if let Some(parent) = path.parent() {
                self.dirs.push(parent.to_path_buf());
            }
        }
        Ok(())
    }

    fn flush(&self, root: &Path) -> Result<()> {
        for file in &self.files {
            jig_fs::fsync_submit(&File::open(file)?)?;
        }
        for dir in &self.dirs {
            jig_fs::fsync_submit(&File::open(dir)?)?;
        }
        jig_fs::full_fsync_path(root)?;
        Ok(())
    }
}

/// Puts `from` at `to` the way `share` says; returns `(shared, bytes written)`.
fn put(from: &Path, to: &Path, share: ShareMode, sync: &mut Durable) -> Result<(bool, u64)> {
    if let Some(parent) = to.parent() {
        sync.dir(parent)?;
    }
    match share {
        ShareMode::Link => match fs::hard_link(from, to) {
            Ok(()) => return Ok((true, 0)),
            // Another volume, or one that cannot link: the copy still holds.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok((true, 0)),
            Err(_) => {}
        },
        ShareMode::None => {
            let bytes = plain_copy(from, to)?;
            sync.files.push(to.to_path_buf());
            return Ok((false, bytes));
        }
        ShareMode::Clone => {}
    }
    let cloned = jig_fs::clone_or_copy_file(from, to)?;
    if cloned {
        Ok((true, 0))
    } else {
        sync.files.push(to.to_path_buf());
        Ok((false, fs::metadata(to).map_or(0, |m| m.len())))
    }
}

/// Copies the bytes of `from` into a new file `to`, never by cloning.
fn plain_copy(from: &Path, to: &Path) -> Result<u64> {
    let mut input = File::open(from)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(to)?;
    Ok(io::copy(&mut input, &mut out)?)
}

impl crate::BlobStore {
    /// Looks the packs up again, after files were added to `blobs/packs/` by something other than a repack.
    pub(crate) fn reload_packs(&self) {
        let set = PackSet::load(&self.packs_dir(), None);
        *self.packs.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(set);
    }

    /// `(pack, index)` of every pack that is loaded.
    fn pack_files(&self) -> Vec<(PathBuf, PathBuf)> {
        self.packs_snapshot()
            .packs
            .iter()
            .map(|p| (p.path.clone(), p.path.with_extension("idx")))
            .collect()
    }
}

impl Store {
    /// Copies `@1..=cut` of this project into `dest`, a staged project with no records.
    ///
    /// The records are written as they are, so ids, parents, manifests, hashes and the rest of every
    /// card are the same; with `notes: false` a record that has notes keeps only their hash and size.
    /// `dest` is made durable before this returns, but it is not published.
    pub fn copy_history_into(&self, dest: &Store, o: &CopyOptions) -> Result<CopyReport> {
        if dest.tip().0 != 0 {
            return Err(JigError::internal(
                "the destination of a copy must be empty",
            ));
        }
        let tip = self.tip().0;
        let cut = o.until.unwrap_or(tip);
        if tip == 0 {
            return Err(JigError::invalid("el proyecto no tiene cambios que copiar"));
        }
        if cut == 0 || cut > tip {
            return Err(JigError::not_found(format!(
                "@{cut} no existe: el tronco llega a @{tip}"
            )));
        }
        let records = self.records(1..=cut)?;

        // What the cut needs: every manifest, every content in them, and the notes if they travel.
        let mut needed: Vec<Hash> = Vec::new();
        let mut seen: HashSet<Hash> = HashSet::new();
        fn want(needed: &mut Vec<Hash>, seen: &mut HashSet<Hash>, h: Hash) {
            if seen.insert(h) {
                needed.push(h);
            }
        }
        let mut report = CopyReport {
            tip: cut,
            ..CopyReport::default()
        };
        for record in &records {
            if o.notes
                && let Some(notes) = record.dossier.notes
            {
                want(&mut needed, &mut seen, notes);
            }
        }
        // With each, the manifests it is kept against, the bottom of its chain first: one of them
        // may be named by no record of this trunk.
        let mut named = HashSet::new();
        let mut manifests: Vec<Hash> = Vec::new();
        for record in &records {
            let mut chain = Vec::new();
            let mut next = Some(record.manifest);
            while let Some(hash) = next.filter(|h| named.insert(*h)) {
                chain.push(hash);
                next = self.blobs().manifest_base(&hash)?;
            }
            manifests.extend(chain.into_iter().rev());
        }
        for manifest_hash in records.iter().map(|r| &r.manifest) {
            let manifest = self.manifest_shared(manifest_hash)?;
            for entry in manifest.entries.values() {
                if !matches!(entry.kind, EntryKind::Dir) {
                    want(&mut needed, &mut seen, entry.hash);
                }
            }
        }

        let mut sync = Durable::default();
        let blobs_dst = dest.dir().join("blobs");
        let whole_packs = o.notes && cut == tip;
        let packs = self.blobs().pack_files();
        if whole_packs && !packs.is_empty() {
            let dst_packs = blobs_dst.join("packs");
            sync.dir(&dst_packs)?;
            // The pack goes first and its index after: the index is what makes a pack exist.
            for (pack, idx) in &packs {
                for file in [pack, idx] {
                    let name = file
                        .file_name()
                        .ok_or_else(|| JigError::internal("a pack without a file name"))?;
                    let (_, bytes) = put(file, &dst_packs.join(name), o.share, &mut sync)?;
                    report.bytes_copied += bytes;
                    if file == pack {
                        report.packs_shared += 1;
                    }
                }
            }
            dest.mark_packs_allowed()?;
            dest.blobs().reload_packs();
        }

        // Manifests. A record goes as it is when what it rests on goes too; the rest, and what a
        // shared pack does not hold, is written again after the manifest before it.
        let mut previous = None;
        for hash in &manifests {
            if !dest.blobs().contains(hash) {
                let loose = crate::manifests::record_path(&self.blobs().root, hash);
                let carried = crate::manifests::loose_header(&self.blobs().root, hash).is_some();
                let kept_whole = fs::symlink_metadata(self.blobs().get_path(hash)).is_ok();
                if carried || kept_whole {
                    let (from, to) = match kept_whole {
                        true => (self.blobs().get_path(hash), dest.blobs().get_path(hash)),
                        false => (
                            loose,
                            crate::manifests::record_path(&dest.blobs().root, hash),
                        ),
                    };
                    if let Some(parent) = to.parent() {
                        sync.dir(parent)?;
                    }
                    if !kept_whole {
                        dest.mark_packs_allowed()?;
                    }
                    let (shared, bytes) = put(&from, &to, o.share, &mut sync)?;
                    report.bytes_copied += bytes;
                    if shared {
                        report.blobs_shared += 1;
                    } else {
                        report.blobs_copied += 1;
                    }
                } else {
                    let tree = self.manifest_shared(hash)?;
                    match previous {
                        Some(previous) => dest.put_manifest_after(&previous, &tree)?,
                        None => dest.put_manifest(&tree)?,
                    };
                    report.blobs_copied += 1;
                }
                report.blobs += 1;
            }
            previous = Some(*hash);
        }

        for hash in &needed {
            let target = dest.blobs().get_path(hash);
            let loose = self.blobs().get_path(hash);
            if fs::symlink_metadata(&loose).is_ok() {
                let (shared, bytes) = put(&loose, &target, o.share, &mut sync)?;
                report.blobs += 1;
                report.bytes_copied += bytes;
                if shared {
                    report.blobs_shared += 1;
                } else {
                    report.blobs_copied += 1;
                }
            } else if whole_packs && dest.blobs().contains(hash) {
                // Held by a shared pack.
            } else {
                let bytes = self.read(hash)?;
                if let Some(parent) = target.parent() {
                    sync.dir(parent)?;
                }
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o444)
                    .open(&target)?;
                io::Write::write_all(&mut out, &bytes)?;
                sync.files.push(target);
                report.blobs += 1;
                report.blobs_copied += 1;
                report.packed_rebuilt += 1;
                report.bytes_copied += bytes.len() as u64;
            }
        }

        // The records. The manifest of each is in place; a record without notes keeps what it had.
        for mut record in records {
            if !o.notes
                && let Some(hash) = record.dossier.notes.take()
            {
                record.dossier.notes_redacted = Some(NotesRedacted {
                    reason: "not_copied".into(),
                    hash,
                    bytes: record.dossier.notes_bytes,
                });
                record.dossier.notes_bytes = 0;
                report.notes_withheld += 1;
            }
            if record.id == TxId(cut) {
                report.tip_manifest = record.manifest.to_hex();
            }
            dest.append_unsynced(&record)?;
            report.records += 1;
        }
        dest.sync_log()?;
        sync.flush(dest.dir())?;
        Ok(report)
    }
}
