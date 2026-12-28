//! The warning of a name two drafts of this machine declare at once, said before either lands: each
//! one builds by itself and the two together do not. One line, never a brake.
//!
//! Each folder keeps what its own `status` or its last automatic photo saw of it, and the others
//! read only that: no command reads another folder's trees. Nothing is written or sent. Off with
//! `[names] repeated = false` in the trunk's `jig.toml`.
//!
//! What a draft holds is its owner's. It is compared only where every folder is of whoever asks: a
//! `jigd` that serves nobody over the network, a request that did not come over it, and folders of
//! the same responsible account.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use jig_core::{
    Added, Merge3, Repeated, added_by_both, added_names, declared_twice, declares_names,
};
use jig_types::{Change, ChangeOp, Entry, Hash, Manifest, ResponsibleKind, TxId, msg, tr};
use serde_json::{Value, json};

use crate::card::{FolderCard, FolderState};
use crate::land::{NAMES, keep_names};
use crate::project::{Photo, Project};
use crate::util::{Result, lock, now_ms};
use crate::writer::Writer;

/// A folder with nothing new for this long is not at work.
const STALE_MS: u64 = 2 * 60 * 60 * 1000;
/// The most names one line tells, and folders of each.
const NAMES_SHOWN: usize = 2;
const FOLDERS_SHOWN: usize = 2;
/// The most characters of each part of the line.
const NAME_CHARS: usize = 48;
const PATH_CHARS: usize = 56;
const AGENT_CHARS: usize = 24;
/// The entries kept of each kind before starting over.
const KEPT: usize = 256;

/// The draft of a folder as last seen, with what it declares: all another folder needs of it.
struct Seen {
    base: Hash,
    manifest: Hash,
    /// The changes to files whose declarations are read.
    changes: Vec<Change>,
    added: Arc<Vec<Added>>,
    /// The names it declares that its own tree already declares.
    twice: Vec<Repeated>,
}

/// What the process keeps of one kind.
type Kept<K, V> = LazyLock<Mutex<HashMap<K, V>>>;

/// By the cards of the project and the folder.
static SEEN: Kept<(PathBuf, String), Arc<Seen>> = LazyLock::new(Default::default);
/// What a draft adds, by the content of its changes.
static ADDED: Kept<Hash, Arc<Vec<Added>>> = LazyLock::new(Default::default);
/// The homes of the servers that serve the network: their folders are of many people.
static NETWORKED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
/// By the cards of the project, the base of a draft and its paths: up to which change the trunk was
/// looked at, and whether it had touched one of them.
static SINCE: Kept<(PathBuf, u64, Hash), (u64, bool)> = LazyLock::new(Default::default);

/// Gives back what can be read again.
pub(crate) fn forget() {
    lock(&ADDED).clear();
    lock(&SINCE).clear();
}

fn keep<K: std::hash::Hash + Eq, V>(cache: &Mutex<HashMap<K, V>>, key: K, value: V) {
    let mut held = lock(cache);
    if held.len() >= KEPT {
        held.clear();
    }
    held.insert(key, value);
}

/// A name another folder adds too.
struct Clash {
    name: String,
    path: String,
    /// `(folder, agent)`.
    with: Vec<(String, String)>,
}

/// The changes of `draft` to files whose declarations are read.
fn code_of(draft: &[Change]) -> Vec<Change> {
    draft
        .iter()
        .filter(|c| declares_names(c.path.as_str()))
        .cloned()
        .collect()
}

/// What tells one set of changes from another: each path with its content before and after.
fn content_of(changes: &[Change]) -> Hash {
    let mut said = Vec::new();
    for c in changes {
        said.extend_from_slice(c.path.as_str().as_bytes());
        let (from, to) = sides(c);
        for side in [from, to] {
            said.push(0);
            if let Some(e) = side {
                said.extend_from_slice(&e.hash.0);
            }
        }
    }
    Hash::of(&said)
}

/// The content before and after of a change.
fn sides(change: &Change) -> (Option<&Entry>, Option<&Entry>) {
    match &change.op {
        ChangeOp::Add(e) => (None, Some(e)),
        ChangeOp::Modify { from, to } => (Some(from), Some(to)),
        ChangeOp::Delete(e) => (Some(e), None),
    }
}

/// The server of `home` started to serve the network.
pub(crate) fn serves_network(home: &Path) {
    lock(&NETWORKED).insert(home.to_path_buf());
}

/// The account that answers for a folder's agent, as far as it says.
fn account(card: &FolderCard) -> Option<(ResponsibleKind, &str, bool)> {
    let r = card.responsible.as_ref()?;
    Some((r.kind, r.id.as_str(), r.verified))
}

/// One folder's work is the other's: a sub-agent starts with its parent's draft.
fn kin(a: &FolderCard, b: &FolderCard) -> bool {
    a.lineage.parent.as_deref() == Some(b.id.as_str())
        || b.lineage.parent.as_deref() == Some(a.id.as_str())
}

/// Text another wrote, on one line and cut; `tail` keeps its end, as a path wants.
fn short(text: &str, max: usize, tail: bool) -> String {
    let clean: Vec<char> = text
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '«' | '»' | '“' | '”' | '\u{2028}' | '\u{2029}')
        })
        .collect();
    if clean.len() <= max {
        clean.into_iter().collect()
    } else if tail {
        let end: String = clean[clean.len() - (max - 1)..].iter().collect();
        format!("…{end}")
    } else {
        let head: String = clean[..max - 1].iter().collect();
        format!("{head}…")
    }
}

fn more(n: usize) -> String {
    tr!(es: " y {n} más", en: " and {n} more")
}

/// The names told, those a draft already declares twice first; `None` when there are none.
fn line(own: &[Repeated], clashes: &[Clash]) -> Option<String> {
    let total = own.len() + clashes.len();
    let twice = own.iter().map(|r| {
        tr!(es: "{} ({}) ya está declarado en {}", en: "{} ({}) is already declared in {}",
            short(&r.name, NAME_CHARS, false),
            short(&r.path, PATH_CHARS, true),
            short(&r.other_path, PATH_CHARS, true))
    });
    let both = clashes.iter().map(|c| {
        let folders: Vec<String> = c
            .with
            .iter()
            .take(FOLDERS_SHOWN)
            .map(|(folder, agent)| {
                tr!(es: "{} (agente «{}»)", en: "{} (agent “{}”)",
                    short(folder, NAME_CHARS, true), short(agent, AGENT_CHARS, false))
            })
            .collect();
        let rest = c.with.len().saturating_sub(FOLDERS_SHOWN);
        tr!(es: "{} ({}) también en la carpeta {}{}", en: "{} ({}) is also in folder {}{}",
            short(&c.name, NAME_CHARS, false),
            short(&c.path, PATH_CHARS, true),
            folders.join(", "),
            if rest > 0 { more(rest) } else { String::new() })
    });
    let shown: Vec<String> = twice.chain(both).take(NAMES_SHOWN).collect();
    if shown.is_empty() {
        return None;
    }
    let rest = total - shown.len();
    Some(
        tr!(es: "nombres repetidos: {}{}", en: "repeated names: {}{}",
        shown.join("; "),
        if rest > 0 { format!(";{}", more(rest)) } else { String::new() }),
    )
}

impl Project {
    /// What was seen of a folder, if it is of this base and this tree.
    fn known(&self, card: &FolderCard, manifest: Hash) -> Option<Arc<Seen>> {
        lock(&SEEN)
            .get(&(self.cards_dir(), card.id.clone()))
            .filter(|s| s.base == card.base && s.manifest == manifest)
            .cloned()
    }

    /// Reads what a draft declares while its tree is in memory, and keeps it for the others.
    fn remember(
        &self,
        card: &FolderCard,
        manifest: Hash,
        tree: &Manifest,
        draft: &[Change],
    ) -> Arc<Seen> {
        if let Some(seen) = self.known(card, manifest) {
            return seen;
        }
        let changes = code_of(draft);
        let added = self.added(&changes);
        let twice = declared_twice(&changes, tree, &NAMES, &mut |h| self.store.read(h).ok());
        let seen = Arc::new(Seen {
            base: card.base,
            manifest,
            changes,
            added,
            twice,
        });
        keep(&SEEN, (self.cards_dir(), card.id.clone()), seen.clone());
        seen
    }

    /// Whether every folder here is of whoever asks: this `jigd` serves nobody over the network and
    /// this request did not come over it.
    fn folders_are_the_askers(&self) -> bool {
        !lock(&NETWORKED).contains(&self.home) && !Writer::current().over_the_network()
    }

    fn switched_off(&self) -> Result<bool> {
        Ok(self.tip_config()?.names.repeated == Some(false))
    }

    /// For an automatic photo, on its own thread: its folder may run no command for a long while.
    pub(crate) fn photographed(&self, card: &FolderCard, photo: &Photo) {
        if lock(&NETWORKED).contains(&self.home)
            || !self.switched_off().is_ok_and(|off| !off)
            || self.known(card, photo.hash).is_some()
        {
            return;
        }
        let Ok(base) = self.store.manifest_shared(&card.base) else {
            return;
        };
        let draft = jig_core::draft(&base, &photo.manifest);
        self.remember(card, photo.hash, &photo.manifest, &draft);
        if NAMES.bytes() > 0 {
            keep_names();
        }
    }

    /// What `changes` declare anew, parsed once for each content of them.
    fn added(&self, changes: &[Change]) -> Arc<Vec<Added>> {
        let key = content_of(changes);
        if let Some(known) = lock(&ADDED).get(&key) {
            return known.clone();
        }
        let added = Arc::new(added_names(changes, &NAMES, &mut |h| {
            self.store.read(h).ok()
        }));
        keep(&ADDED, key, added.clone());
        added
    }

    /// Whether the trunk touched one of these files after `base_tx`. Each change of the trunk is
    /// read once for a draft, and no tree is loaded to answer.
    fn touched_since(&self, base_tx: u64, changes: &[Change]) -> Result<bool> {
        let paths: HashSet<&str> = changes.iter().map(|c| c.path.as_str()).collect();
        let mut said: Vec<&str> = paths.iter().copied().collect();
        said.sort_unstable();
        let key = (
            self.cards_dir(),
            base_tx,
            Hash::of(said.join("\0").as_bytes()),
        );
        let (upto, mut touched) = lock(&SINCE).get(&key).copied().unwrap_or((base_tx, false));
        let TxId(tip) = self.store.tip();
        if !touched && upto < tip {
            touched = self
                .store
                .records_touched(upto + 1..=tip)?
                .iter()
                .any(|r| r.changes.iter().any(|c| paths.contains(c.path.as_str())));
        }
        keep(&SINCE, key, (tip, touched));
        Ok(touched)
    }

    /// Whether these changes no longer join the trunk. Only their paths are looked at.
    fn clashes_with_trunk(&self, base_tx: u64, changes: &[Change]) -> Result<bool> {
        if !self.touched_since(base_tx, changes)? {
            return Ok(false);
        }
        let (_, tip) = self.store.tip_manifest_shared()?;
        for change in changes {
            let (from, to) = sides(change);
            let trunk = tip.get(&change.path);
            let hash = |e: Option<&Entry>| e.map(|e| e.hash);
            if hash(trunk) == hash(from) || hash(trunk) == hash(to) {
                continue;
            }
            // Both moved it: a deletion on either side clashes, two texts may join.
            let (Some(mine), Some(trunk)) = (to, trunk) else {
                return Ok(true);
            };
            let base = match from {
                Some(e) => self.store.read(&e.hash)?,
                None => Vec::new(),
            };
            let (mine, trunk) = (self.store.read(&mine.hash)?, self.store.read(&trunk.hash)?);
            if let Merge3::Conflict(_) = jig_core::merge3_lines(&base, &mine, &trunk) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The names of `mine` that other folders at work add too.
    fn clashes(&self, card: &FolderCard, mine: &[Added]) -> Result<Vec<Clash>> {
        let now = now_ms();
        let mut found: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for other in self.list_cards()? {
            if other.id == card.id
                || other.state != FolderState::Busy
                || kin(card, &other)
                || account(&other) != account(card)
            {
                continue;
            }
            let Some(last) = other.photos.last() else {
                continue;
            };
            if now.saturating_sub(last.time) > STALE_MS {
                continue;
            }
            // Never read from its trees: without a `status` or an automatic photo it is not known.
            let Some(seen) = self.known(&other, last.manifest) else {
                continue;
            };
            let both = added_by_both(mine, &seen.added, &NAMES, &mut |h| self.store.read(h).ok());
            if both.is_empty() {
                continue;
            }
            // A draft that no longer joins the trunk, or is halfway through something and
            // declares a name twice on its own, has other things to settle first.
            if self.clashes_with_trunk(other.base_tx, &seen.changes)? {
                continue;
            }
            for a in both
                .iter()
                .filter(|a| !seen.twice.iter().any(|r| r.name == a.name))
            {
                found
                    .entry((a.name.clone(), a.path.clone()))
                    .or_default()
                    .push((other.id.clone(), other.agent.clone().unwrap_or_default()));
            }
        }
        Ok(found
            .into_iter()
            .map(|((name, path), with)| Clash { name, path, with })
            .collect())
    }

    /// What this draft adds and other folders add too; nothing when the project switched it off.
    fn repeats_of(&self, card: &FolderCard, code: &[Change]) -> Result<Vec<Clash>> {
        if code.is_empty() || self.switched_off()? || !self.folders_are_the_askers() {
            return Ok(Vec::new());
        }
        let mine = self.added(code);
        if mine.is_empty() {
            return Ok(Vec::new());
        }
        self.clashes(card, &mine)
    }

    /// `status`: the line among its notices. `saving` is what `status` was asked: `Some(false)` when
    /// it records a photo. It is not said to who only looks (hooks, dashboards).
    pub(crate) fn warn_repeated_in_status(
        &self,
        status: &mut Value,
        saving: Option<bool>,
        card: &FolderCard,
        manifest: &Manifest,
        draft: &[Change],
    ) {
        if saving != Some(false) {
            return;
        }
        let Some(last) = card.photos.last() else {
            return;
        };
        let seen = self.remember(card, last.manifest, manifest, draft);
        // A warning that cannot be worked out is not said: it stops nothing.
        let Ok(clashes) = self.repeats_of(card, &seen.changes) else {
            return;
        };
        let own = match self.switched_off().is_ok_and(|off| !off) {
            true => seen.twice.as_slice(),
            false => &[],
        };
        if NAMES.bytes() > 0 {
            keep_names();
        }
        if let (Some(line), Some(notices)) = (line(own, &clashes), status["notices"].as_array_mut())
        {
            notices.push(json!(tr!(es: "{line}. No bloquea: cambia uno o acordad cuál queda", en: "{line}. Not blocking: rename one or agree which stays")));
        }
    }

    /// `land`: the warning, worked out before the change enters. What the trunk already declares is
    /// told after it, by the warning of repeated names.
    pub(crate) fn draft_warnings(&self, card: &FolderCard, mine: &[Change]) -> Vec<Value> {
        let Ok(clashes) = self.repeats_of(card, &code_of(mine)) else {
            return Vec::new();
        };
        if NAMES.bytes() > 0 {
            keep_names();
        }
        let Some(line) = line(&[], &clashes) else {
            return Vec::new();
        };
        vec![json!({
            "code": "repeated_name_draft",
            "path": clashes[0].path,
            "message": line,
            "next": msg!(es: "esa carpeta lo tiene sin entrar: avisa a ese agente para que cambie el suyo", en: "that folder has not landed it: tell that agent to rename theirs").get(),
        })]
    }
}

/// Puts `found` among the warnings of an answer that came from elsewhere (a copy's `land`).
pub(crate) fn add_warnings(response: &mut Value, found: Vec<Value>) {
    if found.is_empty() || response["landed"] != true {
        return;
    }
    if !response["warnings"].is_array() {
        response["warnings"] = json!([]);
    }
    if let Some(warnings) = response["warnings"].as_array_mut() {
        warnings.extend(found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;

    #[test]
    fn the_line_stays_one_line_however_much_there_is() {
        let long = "x\n".repeat(500);
        let clashes: Vec<Clash> = (0..40)
            .map(|_| Clash {
                name: long.clone(),
                path: long.clone(),
                with: (0..30).map(|_| (long.clone(), long.clone())).collect(),
            })
            .collect();
        let own = vec![Repeated {
            name: long.clone(),
            path: long.clone(),
            line: 1,
            other_path: long.clone(),
            other_line: 2,
            tests_only: false,
        }];
        let text = line(&own, &clashes).unwrap();
        assert!(!text.contains('\n'), "{text}");
        assert!(text.chars().count() < 600, "{}", text.chars().count());
        assert!(text.contains("39"), "{text}");
        assert_eq!(line(&[], &[]), None);
    }

    #[test]
    fn a_request_over_the_network_is_told_nothing_of_other_folders() {
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let [home, work, src] = &dirs;
        std::fs::write(src.path().join("a.rs"), "fn a() {}\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let call = |id: &str, op: &str, args: Value| {
            let r = server.handle_value(json!({"id": id, "op": op, "args": args}));
            assert_eq!(r["ok"], true, "{op}: {r}");
            r["result"].clone()
        };
        call(
            "1",
            "import",
            json!({"project": "p", "dir": src.path(), "template": false}),
        );
        let folders = [
            ("2", "one", "fn a() {}\nfn shared() {}\n"),
            ("3", "two", "fn shared() {}\nfn a() {}\n"),
        ]
        .map(|(id, task, text)| {
            let r = call(
                id,
                "start",
                json!({"project": "p", "task": task, "agent": task}),
            );
            let path = Path::new(r["path"].as_str().unwrap()).join("a.rs");
            std::fs::write(path, text).unwrap();
            r["folder"].as_str().unwrap().to_string()
        });
        let told = |id: &str, folder: &str| {
            call(id, "status", json!({"folder": folder}))["notices"].to_string()
        };
        told("4", &folders[1]);
        let here = told("5", &folders[0]);
        assert!(here.contains("shared ("), "{here}");
        let over = crate::with_token(|| None, || told("6", &folders[0]));
        assert!(!over.contains("shared ("), "{over}");
    }
}
