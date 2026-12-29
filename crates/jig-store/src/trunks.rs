//! More than one trunk per project (P1, alternative A): one log per trunk, the contents shared.
//!
//! The first trunk, `principal`, is the project as it always was: its log is `<project>/log/trunk.log`
//! and a project that never creates another trunk keeps every byte it had. Each other trunk lives in
//! `<project>/trunks/<slug>/` with its own log, a `trunk.json` that says what it is for, where it was
//! born and whether it is open, and the state a trunk keeps of its own (folder cards, verifier, diary).
//! Blobs, manifests and packs stay in `<project>/blobs`, so a new trunk copies no data: its first
//! record has the manifest of the change it was born from.
//!
//! A trunk appears whole or not at all: it is built in a staging directory, with the first record
//! durable, and renamed into place. There is no registry to keep in step: the trunks of a project are
//! the directories that hold a `trunk.json`.

// lang:file

use jig_types::tr;
use std::path::{Path, PathBuf};

use jig_types::{ErrorCode, JigError, TxRecord, trunk};
use serde::{Deserialize, Serialize};

use crate::{FORMAT_VERSION_TRUNKS, ProjectInfo, Result, Store, log};

/// Directory of a project that holds its extra trunks.
pub const TRUNKS_DIR: &str = "trunks";
/// File that describes a trunk, inside its directory.
pub const META_FILE: &str = "trunk.json";

/// What a trunk is (`trunk.json`). Everything but the state is fixed when the trunk is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrunkMeta {
    /// The name of the trunk.
    pub name: String,
    /// What it is for.
    pub purpose: String,
    /// The trunk it was born from.
    pub origin_trunk: String,
    /// The change of that trunk whose tree is its first tree.
    pub origin_tx: u64,
    /// Who created it (the identity the server verified).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// When it was created, milliseconds since the Unix epoch.
    pub created_unix_ms: u64,
    /// The trunk is never closed for being idle.
    #[serde(default)]
    pub keep: bool,
    /// When it was closed; `None` while it is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_unix_ms: Option<u64>,
    /// Why it was closed (`done`, `idle`, `grafted`…).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<String>,
    /// The trunk it was grafted to when it was closed as done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grafted_to: Option<String>,
    /// When the idle warning was given, so it is given once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warned_unix_ms: Option<u64>,
}

impl TrunkMeta {
    /// Whether the trunk takes new changes.
    pub fn is_open(&self) -> bool {
        self.closed_unix_ms.is_none()
    }
}

fn trunks_dir(root: &Path) -> PathBuf {
    root.join(TRUNKS_DIR)
}

/// The directory of trunk `name` of the project at `root`.
pub fn trunk_dir(root: &Path, name: &str) -> PathBuf {
    trunks_dir(root).join(trunk::slug(name))
}

/// Removes the staging directories of trunks whose creation did not finish.
pub(crate) fn clean_trunk_staging(project_dir: &Path) -> Result<usize> {
    let dir = trunks_dir(project_dir);
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(0),
    };
    let mut removed = 0;
    for entry in rd.flatten() {
        if entry.file_name().to_str().is_some_and(crate::is_staging) {
            std::fs::remove_dir_all(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn write_meta(dir: &Path, meta: &TrunkMeta) -> Result<()> {
    jig_fs::write_atomic(
        &dir.join(META_FILE),
        &serde_json::to_vec_pretty(meta)?,
        jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        },
    )?;
    Ok(())
}

fn read_meta(dir: &Path, name: &str) -> Result<TrunkMeta> {
    let raw = std::fs::read(dir.join(META_FILE)).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => JigError::not_found(
            tr!(es: "el tronco {name} no existe", en: "trunk {name} does not exist"),
        ),
        _ => e.into(),
    })?;
    serde_json::from_slice(&raw)
        .map_err(|e| JigError::corrupt(format!("trunk.json of {name}: {e}")))
}

impl Store {
    /// Whether this is the first trunk, the project as it always was.
    pub fn is_principal(&self) -> bool {
        self.trunk == trunk::PRINCIPAL
    }

    /// The metadata of every extra trunk of the project, by name. Open or closed.
    pub fn trunk_metas(&self) -> Result<Vec<TrunkMeta>> {
        let rd = match std::fs::read_dir(trunks_dir(&self.root)) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut metas = Vec::new();
        for entry in rd.flatten() {
            let Some(slug) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if slug.starts_with('.') || !entry.path().join(META_FILE).is_file() {
                continue;
            }
            metas.push(read_meta(&entry.path(), &slug)?);
        }
        metas.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(metas)
    }

    /// The metadata of trunk `name`; `NotFound` if there is none.
    pub fn trunk_meta(&self, name: &str) -> Result<TrunkMeta> {
        read_meta(&trunk_dir(&self.root, name), name)
    }

    /// Rewrites the metadata of a trunk (closing it, marking the idle warning), durably.
    pub fn write_trunk_meta(&self, meta: &TrunkMeta) -> Result<()> {
        write_meta(&trunk_dir(&self.root, &meta.name), meta)?;
        self.blobs.set_trunk_closed(&meta.name, !meta.is_open());
        Ok(())
    }

    /// Opens trunk `name` of this project, running recovery on its log. It shares this project's blobs.
    pub fn open_trunk(&self, name: &str) -> Result<Store> {
        trunk::valid_name(name)?;
        if name == trunk::PRINCIPAL {
            return Err(JigError::invalid(
                tr!(es: "principal es el tronco del proyecto, no un tronco extra", en: "principal is the project's trunk, not an extra trunk"),
            ));
        }
        self.open_trunk_dir(trunk_dir(&self.root, name), name)
    }

    fn open_trunk_dir(&self, dir: PathBuf, name: &str) -> Result<Store> {
        let meta = read_meta(&dir, name)?;
        if meta.name != name {
            return Err(JigError::corrupt(format!(
                "trunk.json of {name} says it is {}",
                meta.name
            )));
        }
        let listed = crate::pack::Listed::default();
        let log = log::TrunkLog::open(&dir.join("log").join("trunk.log"), |h, recent| {
            self.blobs.logged_listed(h, recent, &listed)
        })?;
        let info: ProjectInfo = self.info.clone();
        let store = Store {
            manifest_reads: Default::default(),
            manifest_puts: Default::default(),
            dir,
            root: self.root.clone(),
            trunk: name.to_string(),
            info,
            blobs: std::sync::Arc::clone(&self.blobs),
            log,
            guard: None,
            origin: Default::default(),
        };
        self.blobs.set_trunk_closed(name, !meta.is_open());
        store.verify_tip()?;
        Ok(store)
    }

    /// Creates trunk `meta.name` whose first record is `first` (id 1, parent 0, the manifest of the
    /// change it was born from) and opens it. The project becomes format 3 first, so an older `jigd`
    /// refuses to open it. `Conflict` if the trunk exists.
    pub fn create_trunk(&self, meta: &TrunkMeta, first: &TxRecord) -> Result<Store> {
        static STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        trunk::valid_name(&meta.name)?;
        if meta.name == trunk::PRINCIPAL {
            return Err(JigError::invalid(
                tr!(es: "principal es el tronco del proyecto: elige otro nombre", en: "principal is the project's trunk: choose another name"),
            ));
        }
        if first.id.0 != 1 || first.parent.0 != 0 {
            return Err(JigError::invalid(
                tr!(es: "el primer registro de un tronco es @1 con padre @0", en: "the first record of a trunk is @1 with parent @0"),
            ));
        }
        let dest = trunk_dir(&self.root, &meta.name);
        if dest.exists() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el tronco {} ya existe", en: "trunk {} already exists", meta.name),
            ));
        }
        self.mark_trunks_allowed()?;
        let parent = trunks_dir(&self.root);
        std::fs::create_dir_all(&parent)?;
        let staging = parent.join(format!(
            ".{}.{}-{}.stage",
            trunk::slug(&meta.name),
            std::process::id(),
            STAGING.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&staging);
        for sub in ["log", "folders"] {
            std::fs::create_dir_all(staging.join(sub))?;
        }
        log::create(&staging.join("log").join("trunk.log"))?;
        write_meta(&staging, meta)?;
        {
            let log = log::TrunkLog::open(&staging.join("log").join("trunk.log"), |h, recent| {
                self.blobs.logged(h, recent)
            })?;
            if !self.blobs.contains(&first.manifest) {
                return Err(JigError::not_found(format!(
                    "manifest blob {} does not exist",
                    first.manifest
                )));
            }
            log.append_with(first, true)?;
        }
        for sub in ["log", "folders"] {
            jig_fs::sync_dir(&staging.join(sub))?;
        }
        jig_fs::sync_dir(&staging)?;
        let moved = std::fs::rename(&staging, &dest).and_then(|()| jig_fs::sync_dir(&parent));
        if let Err(e) = moved {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(if dest.exists() {
                JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "el tronco {} ya existe", en: "trunk {} already exists", meta.name),
                )
            } else {
                e.into()
            });
        }
        self.open_trunk(&meta.name)
    }

    /// Records in `project.json` that this project has more than one trunk (version 3), durably. Call
    /// it before the first extra trunk exists; a no-op when already recorded.
    pub fn mark_trunks_allowed(&self) -> Result<()> {
        let raw = std::fs::read(self.root.join("project.json"))?;
        let mut info: ProjectInfo = serde_json::from_slice(&raw)
            .map_err(|e| JigError::corrupt(format!("project.json: {e}")))?;
        if info.format_version >= FORMAT_VERSION_TRUNKS {
            return Ok(());
        }
        info.format_version = FORMAT_VERSION_TRUNKS;
        jig_fs::write_atomic(
            &self.root.join("project.json"),
            &serde_json::to_vec_pretty(&info)?,
            jig_fs::WriteOptions {
                mode: 0o644,
                durable: true,
            },
        )?;
        Ok(())
    }

    /// Before the first extra trunk: saves `project.json` as it is into `dir`, durably. It is the only
    /// file of the project that creating a trunk rewrites (logs and contents are only added to), so
    /// nothing else needs a copy. `false`, and nothing written, when the project is already format 3.
    pub fn save_info_before_trunks(&self, dir: &Path) -> Result<bool> {
        // One read for both the check and the copy: a trunk created meanwhile cannot slip between.
        let raw = std::fs::read(self.root.join("project.json"))?;
        let info: ProjectInfo = serde_json::from_slice(&raw)
            .map_err(|e| JigError::corrupt(format!("project.json: {e}")))?;
        if self.past_first_trunk(info.format_version)? {
            return Ok(false);
        }
        std::fs::create_dir_all(dir)?;
        jig_fs::write_atomic(
            &dir.join("project.json"),
            &raw,
            jig_fs::WriteOptions {
                mode: 0o644,
                durable: true,
            },
        )?;
        Ok(true)
    }

    /// Whether the project has had an extra trunk. Format 3 says so by itself; a later one does not.
    pub fn has_had_trunks(&self) -> Result<bool> {
        self.past_first_trunk(self.format_version_on_disk()?)
    }

    fn past_first_trunk(&self, version: u32) -> Result<bool> {
        Ok(version == FORMAT_VERSION_TRUNKS
            || (version > FORMAT_VERSION_TRUNKS && !self.trunk_metas()?.is_empty()))
    }

    /// The `format_version` `project.json` holds now.
    pub fn format_version_on_disk(&self) -> Result<u32> {
        let raw = std::fs::read(self.root.join("project.json"))?;
        let info: ProjectInfo = serde_json::from_slice(&raw)
            .map_err(|e| JigError::corrupt(format!("project.json: {e}")))?;
        Ok(info.format_version)
    }

    /// The records of every extra trunk, read without opening them (the intact prefix of each log):
    /// what collecting garbage and backing up must count as reachable.
    pub fn extra_trunk_records(&self) -> Result<Vec<(String, Vec<TxRecord>)>> {
        let mut out = Vec::new();
        for meta in self.trunk_metas()? {
            let path = trunk_dir(&self.root, &meta.name)
                .join("log")
                .join("trunk.log");
            out.push((meta.name, log::scan_readonly(&path)?.records));
        }
        Ok(out)
    }
}
