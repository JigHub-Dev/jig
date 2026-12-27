//! Folder cards: the server's record of each working folder.

// lang:file

use jig_types::tr;
use std::path::Path;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Hash, JigError, PhotoId};
use serde::{Deserialize, Serialize};

use crate::util::{Result, now_ms, valid_folder_id};

/// The photos a card always keeps, however old.
const KEEP_PHOTOS: usize = 50;
/// Photos newer than this are kept even beyond [`KEEP_PHOTOS`], in milliseconds (seven days).
const KEEP_PHOTOS_FOR_MS: u64 = 7 * 24 * 3600 * 1000;

/// Lifecycle of a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderState {
    /// Available for the next task.
    Free,
    /// Assigned to a task.
    Busy,
    /// Being created; a card in this state at start-up is an abandoned creation.
    Creating,
    /// A free folder reserved by a `start` that is still resetting it; at start-up it goes back to free.
    Assigning,
}

/// One saved state of a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhotoRecord {
    /// Per-folder sequence number.
    pub id: PhotoId,
    /// Time of the photo, milliseconds since the Unix epoch.
    pub time: u64,
    /// Hash of the manifest blob of the photo.
    pub manifest: Hash,
    /// Why it was taken.
    pub reason: String,
}

/// A write into the folder that was started and may not have finished (see `FolderCtx::rebase_apply`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApply {
    /// Manifest the folder held when the write began.
    pub from: Hash,
    /// Manifest the write brings the folder to.
    pub to: Hash,
    /// The base the card takes once the write is complete.
    pub base: Hash,
    /// Trunk transaction recorded with that base.
    pub base_tx: u64,
    /// When the write puts conflict marks: the marked files the card then knows. In the intent, so
    /// that a server killed midway never leaves marks it does not know are marks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marked: Option<Vec<MarkedFile>>,
    /// The graft the write carries over, likewise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graft: Option<jig_types::Graft>,
}

/// Where a folder sits in the tree of agents (P14). Empty for an ordinary folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lineage {
    /// The folder this one was made from (a sub-agent's folder is a sibling of its parent's on disk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The agent path of whoever launched this agent, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_parent: Option<String>,
    /// Opaque short hash of the client's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// What this agent was asked to do inside the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtask: Option<String>,
    /// The folder's base is the parent's draft at the moment of the fork, not a trunk state: the
    /// folder's own draft is only what changed after it, and `land` enters only that.
    #[serde(default, skip_serializing_if = "is_false")]
    pub baseline: bool,
    /// The tip when the folder was made: what it entered is in the log after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born_tip: Option<u64>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Lineage {
    /// Whether the folder is an ordinary one.
    pub fn is_empty(&self) -> bool {
        *self == Lineage::default()
    }
}

/// The persistent record of one folder (`folders/<id>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderCard {
    /// Folder identifier, e.g. `example-03`.
    pub id: String,
    /// Project name.
    pub project: String,
    /// Absolute path of the folder.
    pub path: String,
    /// Lifecycle state.
    pub state: FolderState,
    /// Current task, when busy.
    pub task: Option<String>,
    /// Current agent, when busy.
    pub agent: Option<String>,
    /// Model of the current agent, when known (declared by the agent).
    pub model: Option<String>,
    /// The person the agent works for, as the agent declares it (`JIG_HUMAN`); only an
    /// authenticated identity makes it verified.
    #[serde(default)]
    pub human: Option<String>,
    /// The party answerable for the agent (P13): declared (`JIG_RESPONSIBLE`) or, over the network,
    /// taken from the token (`verified`).
    #[serde(default)]
    pub responsible: Option<jig_types::Responsible>,
    /// A graft in progress (P1): the change of another trunk this folder carries over; the `land`
    /// that closes it records it.
    #[serde(default)]
    pub graft: Option<jig_types::Graft>,
    /// Whether the agent id was given by the caller (`JIG_AGENT` or `--agent`); only then may a
    /// repeated `start` of the same task return this folder.
    #[serde(default)]
    pub agent_explicit: bool,
    /// Hash of the per-path base manifest blob.
    pub base: Hash,
    /// Trunk transaction the base was last brought to (informational).
    pub base_tx: u64,
    /// Stable slot number.
    pub slot: u32,
    /// Photos, oldest first.
    pub photos: Vec<PhotoRecord>,
    /// The id the next photo gets.
    pub next_photo: u64,
    /// Creation time, milliseconds since the Unix epoch.
    pub created_unix_ms: u64,
    /// A write into the folder that began and has not been recorded as finished.
    #[serde(default)]
    pub pending: Option<PendingApply>,
    /// When the current task was assigned, milliseconds since the Unix epoch (the board's age).
    #[serde(default)]
    pub task_started_ms: Option<u64>,
    /// Set when the server took the folder for one request's own work (`land` with files, git
    /// push, a repair): when. Nobody will come back for it, so a restart releases it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_request_ms: Option<u64>,
    /// How the folder's files were last made from the store or the template: `clone` (reflink, blocks
    /// shared), `copy` (bytes copied: the disk cannot reflink) or `mixed`.
    #[serde(default)]
    pub clone_mode: Option<String>,
    /// Paths where the last `sync` left conflict marks (or that the agent is resolving by hand): they
    /// are closed by `jig resolve <path>`, not by merging again.
    #[serde(default)]
    pub marked: Vec<MarkedFile>,
    /// Its place in the tree of agents (P14).
    #[serde(default, skip_serializing_if = "Lineage::is_empty")]
    pub lineage: Lineage,
}

/// A file `sync` marked: the trunk's entry it was marked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkedFile {
    /// The path, relative to the folder.
    pub path: String,
    /// The trunk's content hash for the path when the marks were written (a later change of the
    /// trunk makes the marks stale: `sync` marks again, `resolve` refuses).
    pub theirs: Option<Hash>,
}

impl FolderCard {
    /// Reads the card `id` from the cards directory.
    pub fn load(dir: &Path, id: &str) -> Result<FolderCard> {
        if !valid_folder_id(id) {
            return Err(JigError::invalid(
                tr!(es: "identificador de carpeta inválido: {id:?}", en: "invalid folder id: {id:?}"
                ),
            ));
        }
        let raw = std::fs::read(dir.join(format!("{id}.json"))).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => JigError::not_found(
                tr!(es: "la carpeta {id} no existe", en: "folder {id} does not exist"),
            ),
            _ => e.into(),
        })?;
        serde_json::from_slice(&raw).map_err(|e| {
            JigError::corrupt(
                tr!(es: "ficha de la carpeta {id}: {e}", en: "record of folder {id}: {e}"),
            )
        })
    }

    /// Writes the card atomically and so that it survives a power cut. The manifests
    /// the card names must already be durable (`Store::sync_blobs`): [`crate::project::FolderCtx::save`]
    /// takes care of it, so a card that reaches the disk never names a content that did not.
    pub fn save(&self, dir: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        write_atomic(
            &dir.join(format!("{}.json", self.id)),
            &bytes,
            WriteOptions {
                mode: 0o600,
                durable: true,
            },
        )?;
        Ok(())
    }

    /// Clears the task assignment and marks the folder free.
    pub fn free(&mut self) {
        self.state = FolderState::Free;
        self.task = None;
        self.agent = None;
        self.model = None;
        self.human = None;
        self.responsible = None;
        self.graft = None;
        self.agent_explicit = false;
        self.task_started_ms = None;
        self.for_request_ms = None;
        self.marked.clear();
        self.lineage = Lineage::default();
    }

    /// Records a photo and returns its id; an identical consecutive photo reuses the previous id.
    pub fn add_photo(&mut self, manifest: Hash, reason: &str) -> PhotoId {
        if let Some(last) = self.photos.last()
            && last.manifest == manifest
        {
            return last.id;
        }
        let id = PhotoId(self.next_photo);
        self.next_photo += 1;
        self.photos.push(PhotoRecord {
            id,
            time: now_ms(),
            manifest,
            reason: reason.to_string(),
        });
        self.prune_photos(now_ms());
        id
    }

    /// Drops the references to old photos: only the last [`KEEP_PHOTOS`] and those newer than seven
    /// days stay. The manifests and contents they named are freed by a later garbage collection
    /// (none exists yet: blobs are never deleted).
    pub(crate) fn prune_photos(&mut self, now: u64) {
        let excess = self.photos.len().saturating_sub(KEEP_PHOTOS);
        let droppable = self
            .photos
            .iter()
            .take(excess)
            .take_while(|p| now.saturating_sub(p.time) > KEEP_PHOTOS_FOR_MS)
            .count();
        self.photos.drain(..droppable);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 3600 * 1000;

    fn card_with(times: &[u64]) -> FolderCard {
        FolderCard {
            id: "p-01".into(),
            project: "p".into(),
            path: "/x".into(),
            state: FolderState::Free,
            task: None,
            agent: None,
            model: None,
            human: None,
            responsible: None,
            graft: None,
            agent_explicit: false,
            base: Hash::of(b"base"),
            base_tx: 0,
            slot: 1,
            photos: times
                .iter()
                .enumerate()
                .map(|(i, t)| PhotoRecord {
                    id: PhotoId(i as u64 + 1),
                    time: *t,
                    manifest: Hash::of(&[i as u8]),
                    reason: "t".into(),
                })
                .collect(),
            next_photo: times.len() as u64 + 1,
            created_unix_ms: 0,
            pending: None,
            task_started_ms: None,
            for_request_ms: None,
            clone_mode: None,
            marked: Vec::new(),
            lineage: Default::default(),
        }
    }

    #[test]
    fn photos_keep_the_last_fifty_and_everything_newer_than_seven_days() {
        let now = 100 * DAY;
        // 120 photos, all ten days old: only the last fifty stay.
        let mut card = card_with(&vec![now - 10 * DAY; 120]);
        card.prune_photos(now);
        assert_eq!(card.photos.len(), 50);
        assert_eq!(card.photos[0].id, PhotoId(71));
        // 120 photos, the newest 80 are one day old: all of those stay, the old ones go.
        let mut times = vec![now - 10 * DAY; 40];
        times.extend(vec![now - DAY; 80]);
        let mut card = card_with(&times);
        card.prune_photos(now);
        assert_eq!(card.photos.len(), 80);
        assert!(card.photos.iter().all(|p| p.time == now - DAY));
        // Fewer than fifty are never dropped, however old.
        let mut card = card_with(&vec![0; 30]);
        card.prune_photos(now);
        assert_eq!(card.photos.len(), 30);
    }
}
