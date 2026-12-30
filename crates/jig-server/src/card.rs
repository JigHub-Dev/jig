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
/// The reason of a photo the server took by itself. It has limits of its own.
pub(crate) const AUTO_REASON: &str = "auto";
/// The reason of the photos taken to keep the main folder up to date. It has limits of its own.
pub(crate) const FOLLOW_REASON: &str = "follow";
/// The most of those a card holds.
const KEEP_FOLLOW: usize = 10;
/// The most automatic photos a card holds.
pub(crate) const KEEP_AUTO: usize = 50;
/// How long an automatic photo is kept, at most, in milliseconds (one day).
const KEEP_AUTO_FOR_MS: u64 = 24 * 3600 * 1000;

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

fn not_landed(tx: &u64) -> bool {
    *tx == 0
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
    /// The `@N` of the last `land` that left the folder behind the tip, holding what it landed.
    #[serde(default, skip_serializing_if = "not_landed")]
    pub landed_tx: u64,
    /// The trees of the `land`s waiting in the folder (`land_queue`): the card names them so that
    /// their contents are kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<Hash>,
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
    /// The person's own folder: jig never deletes, moves or empties it (see `main_folder`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub main: bool,
    /// The main folder is brought to the tip by itself while it holds nothing of its own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub follow: bool,
    /// Written in the folder's marker too: recognises the main folder after the person moves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_token: Option<String>,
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
        self.queued.clear();
        self.lineage = Lineage::default();
    }

    /// Records a photo and returns its id; an identical consecutive photo reuses the previous id.
    pub fn add_photo(&mut self, manifest: Hash, reason: &str) -> PhotoId {
        if let Some(last) = self.photos.last_mut()
            && last.manifest == manifest
        {
            // What an order photographs is kept as long as the order's photos are.
            if is_background(&last.reason) && !is_background(reason) {
                last.reason = reason.to_string();
            }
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

    /// Drops the references to old photos: of those the orders took, only the last [`KEEP_PHOTOS`]
    /// and those newer than seven days stay; of the automatic ones, the last [`KEEP_AUTO`] of the
    /// last day, and of those that keep the main folder up to date the last [`KEEP_FOLLOW`], each
    /// apart, so that they never push out the others. The newest photo always stays. The
    /// manifests and contents no card names are freed by a later garbage collection.
    pub(crate) fn prune_photos(&mut self, now: u64) {
        let ordered = self.photos.iter().filter(|p| !is_background(&p.reason));
        let excess = ordered.clone().count().saturating_sub(KEEP_PHOTOS);
        let mut drop_ordered = ordered
            .take(excess)
            .take_while(|p| now.saturating_sub(p.time) > KEEP_PHOTOS_FOR_MS)
            .count();
        let of = |reason: &str| self.photos.iter().filter(|p| p.reason == reason).count();
        let mut over = of(AUTO_REASON).saturating_sub(KEEP_AUTO);
        let mut over_follow = of(FOLLOW_REASON).saturating_sub(KEEP_FOLLOW);
        let newest = self.photos.last().map(|p| p.id);
        self.photos.retain(|p| {
            if is_background(&p.reason) {
                let count = match p.reason == AUTO_REASON {
                    true => &mut over,
                    false => &mut over_follow,
                };
                let extra = *count > 0;
                *count = count.saturating_sub(1);
                Some(p.id) == newest || !(extra || now.saturating_sub(p.time) > KEEP_AUTO_FOR_MS)
            } else if drop_ordered > 0 {
                drop_ordered -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// Whether nobody asked for the photo taken for `reason`.
fn is_background(reason: &str) -> bool {
    reason == AUTO_REASON || reason == FOLLOW_REASON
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
            landed_tx: 0,
            queued: Vec::new(),
            created_unix_ms: 0,
            pending: None,
            task_started_ms: None,
            for_request_ms: None,
            clone_mode: None,
            marked: Vec::new(),
            lineage: Default::default(),
            main: false,
            follow: false,
            main_token: None,
        }
    }

    #[test]
    fn automatic_photos_never_push_out_the_others() {
        let now = 100 * DAY;
        // Ten old photos of orders, then many automatic ones.
        let mut card = card_with(&[now - 10 * DAY; 10]);
        for i in 0..80u8 {
            card.add_photo(Hash::of(&[1, i]), AUTO_REASON);
        }
        card.prune_photos(now_ms());
        let autos = |c: &FolderCard| c.photos.iter().filter(|p| p.reason == AUTO_REASON).count();
        assert_eq!(autos(&card), KEEP_AUTO);
        assert_eq!(card.photos.len(), KEEP_AUTO + 10);
        // A day later they are gone but the newest, and the others are still there.
        card.prune_photos(now_ms() + 2 * DAY);
        assert_eq!(autos(&card), 1);
        assert_eq!(card.photos.len(), 11);
    }

    #[test]
    fn an_order_that_finds_the_folder_as_an_automatic_photo_keeps_it_as_its_own() {
        let mut card = card_with(&[]);
        let first = card.add_photo(Hash::of(b"x"), AUTO_REASON);
        assert_eq!(card.add_photo(Hash::of(b"x"), "discard"), first);
        assert_eq!(card.photos[0].reason, "discard");
        assert_eq!(card.add_photo(Hash::of(b"x"), AUTO_REASON), first);
        assert_eq!(card.photos[0].reason, "discard");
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
