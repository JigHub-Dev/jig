//! The rich card of a change (contract F6 §2): notes, typed links, what the server observed, notes added
//! afterwards, and the questions agents ask of them (`show`, `log` filters, `why`).

// lang:file

pub(crate) mod blame;
pub(crate) mod logq;
pub mod post;

use jig_types::{msg, tr};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use jig_types::{
    AgentTest, ChangeOp, Dossier, ErrorCode, Evidence, Hash, JigError, Link, LinkKind, Manifest,
    TxId, TxKind, TxRecord,
};
use serde_json::{Value, json};

use crate::caller::Person;
use crate::gitindex::{Origins, note_origin};
use crate::project::Project;
use crate::util::{Result, lock, now_ms, op_name};
use post::PostNotes;

pub(crate) use jig_types::limits::NOTES_MAX_BYTES;
/// The most links a change may declare.
pub const LINKS_MAX: usize = 32;
/// The most changes `why` and `log` list.
const LIST_CAP: usize = 200;
/// The longest file `why path:line` attributes.
const BLAME_MAX_BYTES: usize = 4 * 1024 * 1024;
/// How much of the notes the resolver's package carries.
const PACKAGE_NOTES_BYTES: usize = 4096;
/// How many characters of the notes a short mention carries.
const BRIEF_CHARS: usize = 160;

/// What a `land` request carries for the card.
#[derive(Debug, Clone, Default)]
pub(crate) struct LandExtras {
    /// The change of another trunk this land carries over (P1 §5.4).
    pub graft: Option<jig_types::Graft>,
    /// The author the caller declared on someone else's behalf (`land --author`, P3 §3.1) and who
    /// the server verified entered it.
    pub author: Option<String>,
    pub merged_by: Option<String>,
    pub notes: Option<String>,
    pub links: Vec<(String, u64)>,
    /// The reverted change a copy's `land` brings back, and the changes whose clash it settled.
    pub reapplies: Option<u64>,
    pub resolves_conflict_with: Vec<u64>,
    /// The notes file the agent passed, relative to the folder, when it lies inside it.
    pub notes_file: Option<String>,
    /// The Git commit the change comes from (a `git push` through `git-remote-jig`).
    pub git: Option<jig_types::GitOrigin>,
    /// The author stays who asks, whatever `git` says (`history_apply`).
    pub keep_author: bool,
    /// `land if_unchanged_since`: no path of the draft may have changed after this `@N`.
    pub unchanged_since: Option<u64>,
    /// The same condition for given paths (each file of a `land` with its content inside).
    pub unchanged_paths: Vec<(String, u64)>,
    /// Land only these paths of the draft (exact, directory or pattern); the rest stays as draft (P14).
    pub paths: Vec<String>,
    /// The task this change is entered under, when it is not the folder's (`jig split`).
    pub record_task: Option<String>,
    /// The task the caller says this change belongs to; compared with the folder's.
    pub declared_task: Option<String>,
    /// Only say what would enter and what would stay.
    pub dry_run: bool,
    /// Shared mode (`land --mine`): enter only what this agent path alone wrote (P14).
    pub mine: Option<String>,
    /// With `mine`: also enter the files this agent touched together with others.
    pub with_shared: bool,
    /// `land --review`: hold the change for a person; why, or empty to take the motive.
    pub review: Option<String>,
    /// `land --replace`: files whose replacement the author confirms (the clobber brake).
    pub replace: Vec<String>,
    /// The client says it knows the clobber brake (`clobber_guard`); one that does not is not braked.
    pub clobber_guard: bool,
}

/// The change, the path and whether renames are followed.
type BlameKey = (u64, String, bool);

/// The in-memory side of the cards of one project.
#[derive(Debug, Default)]
pub(crate) struct DossierState {
    post: OnceLock<PostNotes>,
    id: crate::util::InstanceId,
    extras: Mutex<HashMap<String, LandExtras>>,
    /// Whole-file attributions by `(tx, path)`: immutable, so remembered, with their last use.
    blame_cache: Mutex<HashMap<BlameKey, (Value, Instant)>>,
}

#[derive(Debug, Default)]
struct Index {
    upto: u64,
    /// What it takes in memory, roughly.
    weight: u64,
    /// Target -> (source, kind name).
    links_in: HashMap<u64, Vec<(u64, &'static str)>>,
    /// Path -> changes that touched it, oldest first.
    paths: HashMap<String, Vec<u64>>,
    /// Agent -> its changes, oldest first.
    agents: HashMap<String, Vec<u64>>,
}

impl DossierState {
    pub(crate) fn set_extras(&self, folder: &str, extras: LandExtras) {
        lock(&self.extras).insert(folder.to_string(), extras);
    }

    pub(crate) fn extras_for(&self, folder: &str) -> Option<LandExtras> {
        lock(&self.extras).get(folder).cloned()
    }

    /// Forgets what was worked out from the trunk's records.
    pub(crate) fn forget_history(&self) {
        PATHS.remove(&self.id.0);
        lock(&self.blame_cache).clear();
    }

    fn kept_blame(&self, key: &BlameKey) -> Option<Value> {
        let mut cache = lock(&self.blame_cache);
        let (answer, used) = cache.get_mut(key)?;
        *used = Instant::now();
        Some(answer.clone())
    }

    /// Lets go of the attributions nobody asked for in the last `after`. Whether any left.
    pub(crate) fn release_unused(&self, after: Duration) -> bool {
        let mut cache = lock(&self.blame_cache);
        let before = cache.len();
        cache.retain(|_, (_, used)| used.elapsed() < after);
        cache.len() < before
    }

    pub(crate) fn clear_extras(&self, folder: &str) {
        lock(&self.extras).remove(folder);
    }
}

/// The first line of a text, cut to `BRIEF_CHARS`: what a conflict report says about a change.
pub(crate) fn brief(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("");
    let flat: String = line.chars().filter(|c| !c.is_control()).collect();
    if flat.chars().count() > BRIEF_CHARS {
        let cut: String = flat.chars().take(BRIEF_CHARS).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// The notes of a change as the resolver's package carries them: at most `PACKAGE_NOTES_BYTES`.
pub(crate) fn clip_notes(text: &str) -> String {
    let text = text.trim();
    if text.len() <= PACKAGE_NOTES_BYTES {
        return text.to_string();
    }
    let mut end = PACKAGE_NOTES_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The path indexes in memory, by project instance: rebuilt from the log when one was dropped.
static PATHS: std::sync::LazyLock<jig_store::ByteLru<u64, Mutex<Index>>> =
    std::sync::LazyLock::new(|| jig_store::ByteLru::new(PATHS_MOST));

/// The most the path indexes take, however big the search indexes are allowed to be.
const PATHS_MOST: u64 = 16 << 20;

/// Lets go of the path indexes nobody asked for in the last `after`. Whether any left.
pub(crate) fn release_unused_paths(after: Duration) -> bool {
    PATHS.release_unused(after)
}

pub(crate) fn set_path_cache_bytes(bytes: u64) {
    PATHS.set_cap(bytes.min(PATHS_MOST));
}

fn kind_name(k: LinkKind) -> &'static str {
    k.name()
}

impl Project {
    /// The log of notes written after changes entered.
    pub(crate) fn post_notes(&self) -> &PostNotes {
        self.dossier
            .post
            .get_or_init(|| PostNotes::new(self.store.dir()))
    }

    /// The changes that touched `path`, oldest first.
    pub(crate) fn changes_of(&self, path: &str) -> Result<Vec<u64>> {
        self.with_index(|ix| ix.paths.get(path).cloned().unwrap_or_default())
    }

    fn with_index<T>(&self, f: impl FnOnce(&Index) -> T) -> Result<T> {
        let key = self.dossier.id.0;
        let slot = PATHS.get(&key).unwrap_or_default();
        let mut ix = lock(&slot);
        let tip = self.store.tip().0;
        if ix.upto < tip {
            for r in self.store.records(ix.upto + 1..=tip)? {
                let id = r.id.0;
                for c in &r.changes {
                    ix.weight += c.path.as_str().len() as u64 + 96;
                    ix.paths
                        .entry(c.path.as_str().to_string())
                        .or_default()
                        .push(id);
                }
                for l in &r.dossier.links {
                    ix.links_in
                        .entry(l.to.0)
                        .or_default()
                        .push((id, kind_name(l.kind)));
                }
                if let TxKind::Revert { of } = r.kind {
                    ix.links_in.entry(of.0).or_default().push((id, "reverts"));
                }
                ix.agents
                    .entry(r.author.agent.clone())
                    .or_default()
                    .push(id);
            }
            ix.upto = tip;
        }
        let (out, weight) = (f(&ix), ix.weight);
        drop(ix);
        PATHS.insert(key, slot, weight);
        Ok(out)
    }

    /// Validates what a `land` declares and stores the notes: the part of the card the agent wrote.
    pub(crate) fn prepare_dossier(&self, extras: &LandExtras) -> Result<Dossier> {
        let mut d = Dossier {
            git: extras.git.clone(),
            ..Dossier::default()
        };
        if let Some(origin) = &d.git {
            d.truncated = crate::gitbridge::truncations(origin);
            // A `land` takes neither from the commit.
            d.truncated
                .retain(|c| c.field != "task" && c.field != "merged_by");
        }
        if let Some(text) = extras.notes.as_deref().filter(|t| !t.trim().is_empty()) {
            if text.len() > NOTES_MAX_BYTES {
                return Err(JigError::invalid(tr!(
                        es: "las notas pesan {} bytes; el tope es {NOTES_MAX_BYTES}. Resume o parte el texto",
                        en: "the notes are {} bytes; the limit is {NOTES_MAX_BYTES}. Shorten or split the text",
                    text.len()
                ))
                .with_details(json!({"reason": "notes_too_large", "bytes": text.len(), "max": NOTES_MAX_BYTES})));
            }
            d.notes = Some(self.store.put_bytes(text.as_bytes())?);
            d.notes_bytes = text.len() as u64;
        }
        if extras.links.len() > LINKS_MAX {
            return Err(JigError::invalid(tr!(
                    es: "un cambio admite hasta {LINKS_MAX} enlaces, no {}",
                    en: "a change takes up to {LINKS_MAX} links, not {}",
                extras.links.len()
            )));
        }
        let tip = self.store.tip().0;
        for (name, to) in &extras.links {
            let kind = LinkKind::declared(name).ok_or_else(|| {
                JigError::invalid(tr!(
                        es: "enlace desconocido: {name} (usa follows, fixes o relates; reverts, reapplies, resolves-conflict-with y batch-with los pone el servidor)",
                        en: "unknown link: {name} (use follows, fixes or relates; the server sets reverts, reapplies, resolves-conflict-with and batch-with)"
                ))
            })?;
            if *to == 0 || *to > tip {
                return Err(JigError::new(
                    ErrorCode::NotFound,
                    tr!(
                        es: "--{name} @{to}: ese cambio no existe; el tronco llega a @{tip}",
                        en: "--{name} @{to}: that change does not exist; trunk goes up to @{tip}"),
                )
                .with_details(json!({"reason": "link_target", "to": to, "tip": tip})));
            }
            let link = Link {
                kind,
                to: TxId(*to),
            };
            if !d.links.contains(&link) {
                d.links.push(link);
            }
        }
        Ok(d)
    }

    /// The `jig test` receipt of the photo that is about to enter, if the client stored one.
    pub(crate) fn agent_test_receipt(&self, photo_manifest: &jig_types::Hash) -> Option<AgentTest> {
        let dir = self.receipts_dir().join(photo_manifest.to_hex());
        let mut best: Option<(u64, AgentTest)> = None;
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let raw = std::fs::read(entry.path()).ok()?;
            let v: Value = serde_json::from_slice(&raw).ok()?;
            if v["source"].as_str() == Some("verify") {
                continue;
            }
            let time = v["time"].as_u64().unwrap_or(0);
            let test = AgentTest {
                command: v["command"].as_str()?.to_string(),
                exit_code: v["exit_code"].as_i64()?,
                duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
                receipt: entry.file_name().to_string_lossy().into_owned(),
            };
            if best.as_ref().is_none_or(|(t, _)| time >= *t) {
                best = Some((time, test));
            }
        }
        best.map(|(_, t)| t)
    }

    fn pending_path(&self, folder: &str) -> std::path::PathBuf {
        self.store
            .dir()
            .join("dossier")
            .join("pending")
            .join(format!("{folder}.json"))
    }

    /// `reapply` leaves the intention: the next `land` of the folder, for the same task, `reapplies` this.
    pub(crate) fn note_reapply(&self, folder: &str, task: &str, of: u64) {
        let path = self.pending_path(folder);
        let _ = path.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(path, json!({"reapplies": of, "task": task}).to_string());
    }

    /// The repairer (F11) leaves the intention: the next `land` of the folder reapplies `of` and repairs
    /// the reversion `revert_tx`.
    pub(crate) fn note_repair(&self, folder: &str, task: &str, of: u64, revert_tx: u64) {
        let path = self.pending_path(folder);
        let _ = path.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(
            path,
            json!({"reapplies": of, "repairs": revert_tx, "task": task}).to_string(),
        );
    }

    /// The reversion a folder's landing repairs, when the repairer left the intention for its current task.
    pub(crate) fn repair_intent(&self, folder: &str, task: &str) -> Option<u64> {
        let raw = std::fs::read(self.pending_path(folder)).ok()?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        (v["task"].as_str() == Some(task))
            .then(|| v["repairs"].as_u64())
            .flatten()
    }

    /// The change a folder's landing reapplies, when `reapply` left the intention for its current task.
    pub(crate) fn reapply_intent(&self, folder: &str, task: &str) -> Option<u64> {
        let raw = std::fs::read(self.pending_path(folder)).ok()?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        (v["task"].as_str() == Some(task))
            .then(|| v["reapplies"].as_u64())
            .flatten()
    }

    pub(crate) fn clear_reapply_intent(&self, folder: &str) {
        let _ = std::fs::remove_file(self.pending_path(folder));
    }

    fn notes_text(&self, d: &Dossier) -> Option<String> {
        let hash = d.notes?;
        let bytes = self.store.read(&hash).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The first line of the notes of change `tx`, for reports that mention it.
    pub(crate) fn note_brief(&self, tx: u64) -> Option<String> {
        let r = self.store.record(TxId(tx)).ok()?;
        let b = brief(&self.notes_text(&r.dossier)?);
        (!b.is_empty()).then_some(b)
    }

    /// A trunk change's notes and links as the resolver's package carries them.
    pub(crate) fn package_card(&self, r: &TxRecord) -> (Option<String>, Vec<String>) {
        let notes = self
            .notes_text(&r.dossier)
            .map(|t| clip_notes(&t))
            .filter(|t| !t.is_empty());
        let mut links: Vec<String> = r
            .dossier
            .links
            .iter()
            .map(|l| format!("{} @{}", l.kind.name(), l.to.0))
            .collect();
        if let TxKind::Revert { of } = r.kind {
            links.push(format!("reverts @{}", of.0));
        }
        (notes, links)
    }

    /// The first line of the notes a job carries (a change of the same batch, not entered yet).
    pub(crate) fn brief_of(&self, d: &Dossier) -> Option<String> {
        let b = brief(&self.notes_text(d)?);
        (!b.is_empty()).then_some(b)
    }

    fn mention(&self, tx: u64) -> Value {
        match self.store.record(TxId(tx)) {
            Ok(r) => json!({"tx": tx, "motive": r.motive, "agent": r.author.agent}),
            Err(_) => json!({"tx": tx}),
        }
    }

    /// What `show` adds to the record (contract F6 §2.3): the agent's words apart from what the server saw.
    pub(crate) fn show_card(&self, r: &TxRecord) -> Result<Value> {
        let d = &r.dossier;
        let mut out_links: Vec<Value> = d
            .links
            .iter()
            .map(|l| {
                let mut m = self.mention(l.to.0);
                m["kind"] = json!(l.kind.name());
                m
            })
            .collect();
        if let TxKind::Revert { of } = r.kind {
            let mut m = self.mention(of.0);
            m["kind"] = json!("reverts");
            out_links.push(m);
        }
        let mut in_links: Vec<Value> = self.with_index(|ix| {
            ix.links_in
                .get(&r.id.0)
                .map(|v| {
                    v.iter()
                        .map(|(from, kind)| {
                            let mut m = self.mention(*from);
                            m["kind"] = json!(kind);
                            m
                        })
                        .collect()
                })
                .unwrap_or_default()
        })?;
        in_links.truncate(LIST_CAP);
        let declared: Vec<Value> = out_links
            .iter()
            .filter(|l| matches!(l["kind"].as_str(), Some("follows" | "fixes" | "relates")))
            .cloned()
            .collect();
        let notes = self.notes_text(d);
        let evidence = d.evidence.clone().unwrap_or_default();
        let resolver = std::fs::read(
            self.store
                .dir()
                .join("resolutions")
                .join(format!("{}.json", r.id.0)),
        )
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let green = self.vstate(|s| s.green.clone());
        let verified = green.as_ref().filter(|g| g.tx >= r.id.0).map(|g| {
            json!({"green_tx": g.tx, "scope": g.scope, "time_ms": g.time_ms, "kind": g.kind,
                    "not_run": g.not_run, "previous_rules": g.previous_rules})
        });
        let reverted_by = self
            .revert_list()?
            .iter()
            .find(|(_, of)| *of == r.id.0)
            .map(|(rev, _)| *rev);
        let post: Vec<Value> = self
            .post_notes()
            .for_tx(r.id.0)?
            .into_iter()
            .map(|(n, closed)| {
                json!({"id": n.id, "kind": n.kind, "agent": n.agent,
                       "human": n.person.as_ref().map(|p| &p.name), "person": n.person,
                       "time_unix_ms": n.time_unix_ms, "text": n.text,
                       "closed_by": closed.as_ref().map(|c| &c.agent),
                       "closed_by_human": closed.as_ref().and_then(|c| c.person.as_ref()).map(|p| &p.name),
                       "closed_by_person": closed.as_ref().and_then(|c| c.person.as_ref()),
                       "closed_time_unix_ms": closed.as_ref().map(|c| c.time_unix_ms)})
            })
            .collect();
        Ok(json!({
            "agent_says": {
                "motive": r.motive,
                "task": r.task,
                "claimed": d.git.as_ref().and_then(|g| g.claimed.as_ref()),
                "agent": r.author.agent,
                "author": r.author.human,
                "responsible": r.author.responsible,
                "notes": notes.map(|t| json!({"text": t, "bytes": d.notes_bytes, "hash": d.notes})),
                "notes_redacted": d.notes_redacted,
                "links": declared,
            },
            "server_saw": {
                "check": evidence.check,
                "zones": evidence.zones,
                "agent_test": evidence.agent_test.as_ref().map(|t| json!({
                    "command": t.command, "exit_code": t.exit_code, "duration_ms": t.duration_ms,
                    "receipt": t.receipt, "source": msg!(
                        es: "jig test (lo corrió el cliente, no el servidor)",
                        en: "jig test (run by the client, not by the server)"
                    ).get()})),
                "approved_by": evidence.approved_by,
                "approval": self.approval_of_tx(r.id.0),
                "merged_by": evidence.merged_by,
                "truncated": (!d.truncated.is_empty()).then_some(&d.truncated),
                "born_from": d.born_from,
                "grafted_from": d.graft,
                "grafted_to": self.grafted_to_of(Some(r.id.0)).into_iter().map(|(trunk, tx, g)| json!({"trunk": trunk, "tx": tx, "from": g.from, "to": g.to, "exact": g.exact, "squash": g.squash})).collect::<Vec<_>>(),
                "warnings": evidence.warnings,
                "origin": d.origin,
                "batch_size": evidence.batch_size,
                "batch_id": Some(evidence.batch_id).filter(|b| *b > 0),
                "resolver": resolver,
                "repair": self.repair_evidence(r.id.0),
                "verified": verified,
                "reverted_by": reverted_by,
            },
            "links": {"out": out_links, "in": in_links},
            "post_notes": post,
        }))
    }

    /// `log` with `--path`, `--agent` or `--since`: newest first.
    pub(crate) fn log_filtered(
        &self,
        path: Option<&str>,
        agent: Option<&str>,
        since: Option<&str>,
        limit: u64,
        public: bool,
        seen: &mut Origins,
    ) -> Result<Value> {
        let tip = self.store.tip().0;
        let (floor_tx, floor_ms) = match since.map(parse_since).transpose()? {
            Some(Since::Tx(n)) => (n, 0),
            Some(Since::Ms(ms)) => (0, ms),
            None => (0, 0),
        };
        let rel = path
            .map(|p| jig_types::RelPath::new(p.trim_start_matches("./")))
            .transpose()?;
        let mut candidates: Vec<u64> = self.with_index(|ix| {
            let by_path = rel
                .as_ref()
                .map(|p| ix.paths.get(p.as_str()).cloned().unwrap_or_default());
            let by_agent = agent.map(|a| ix.agents.get(a).cloned().unwrap_or_default());
            match (by_path, by_agent) {
                (Some(p), Some(a)) => {
                    let a: BTreeSet<u64> = a.into_iter().collect();
                    p.into_iter().filter(|t| a.contains(t)).collect()
                }
                (Some(p), None) => p,
                (None, Some(a)) => a,
                (None, None) => (1..=tip).collect(),
            }
        })?;
        candidates.retain(|t| *t >= floor_tx.max(1));
        // A public reader is shown sessions, not sub-agents: asking by one finds nothing.
        if public && agent.is_some_and(|a| a.contains('/')) {
            candidates.clear();
        }
        candidates.sort_unstable();
        candidates.dedup();
        let mut privacy = public.then(|| self.privacy()).transpose()?;
        if let (Some(privacy), Some(rel)) = (&privacy, &rel)
            && privacy.hidden_today(rel.as_str())
        {
            candidates.clear();
        }
        // A public reader pays a fixed price, so a path with a long hidden history is not walked whole.
        let budget = if public && rel.is_some() {
            logq::SCAN_BUDGET
        } else {
            usize::MAX
        };
        let limit = limit.clamp(1, LIST_CAP as u64) as usize;
        let mut records = Vec::new();
        let mut truncated = false;
        for (examined, tx) in candidates.into_iter().rev().enumerate() {
            if examined >= budget {
                truncated = true;
                break;
            }
            let mut r = self.store.record(TxId(tx))?;
            if let Some(privacy) = &mut privacy {
                privacy.strip(&mut r)?;
            }
            // A hidden path is a path nobody touched.
            if public
                && let Some(rel) = &rel
                && !r.changes.iter().any(|c| c.path == *rel)
            {
                continue;
            }
            if r.time_unix_ms < floor_ms {
                if floor_ms > 0 {
                    break;
                }
                continue;
            }
            records.push(r);
            if records.len() >= limit {
                break;
            }
        }
        let counts = self.post_notes().counts()?;
        for record in &records {
            note_origin(seen, record);
        }
        Ok(json!({
            "project": self.name,
            "tip": tip,
            "filter": {"path": path, "agent": agent, "since": since},
            "truncated": truncated,
            "records": records.iter().map(|r| {
                let mut s = crate::read::summary(r);
                s["post_notes"] = json!(counts.get(&r.id.0).copied().unwrap_or(0));
                s
            }).collect::<Vec<_>>(),
        }))
    }

    /// `why(path, line?)`: the changes that touched a file and, with a line, the one that introduced it.
    /// `tx` answers as of that change instead of the tip.
    pub(crate) fn why(
        &self,
        path: &str,
        line: Option<u64>,
        tx: Option<u64>,
        public: bool,
    ) -> Result<Value> {
        let rel = jig_types::RelPath::new(path.trim_start_matches("./"))?;
        let at = self.tx_id(tx)?;
        let mut privacy = public.then(|| self.privacy()).transpose()?;
        // Private today, or private as of the change asked about: a path nobody touched.
        let withheld = match &mut privacy {
            Some(privacy) => {
                privacy.hidden_today(rel.as_str()) || privacy.hides(at.0, rel.as_str())?
            }
            None => false,
        };
        let all: Vec<u64> = if withheld {
            Vec::new()
        } else {
            let mut all = self.changes_of(rel.as_str())?;
            all.retain(|t| *t <= at.0);
            all
        };
        // Nor the history of the times the path was private.
        let mut txs = Vec::with_capacity(all.len());
        for tx in &all {
            let concealed = match &mut privacy {
                Some(privacy) => privacy.hides(*tx, rel.as_str())?,
                None => false,
            };
            if !concealed {
                txs.push(*tx);
            }
        }
        if txs.is_empty() {
            return Err(JigError::not_found(tr!(
                    es: "ningún cambio del tronco tocó {rel}; jig log --path <ruta> busca por ruta",
                    en: "no change on trunk touched {rel}; jig log --path <path> searches by path"
            )));
        }
        let mut changes = Vec::new();
        for tx in txs.iter().rev().take(LIST_CAP) {
            let r = self.store.record(TxId(*tx))?;
            let op = r
                .changes
                .iter()
                .find(|c| c.path == rel)
                .map(|c| op_name(&c.op))
                .unwrap_or("modify");
            changes.push(self.why_entry(&r, op));
        }
        let mut out = json!({
            "path": rel.as_str(),
            "tip": self.store.tip().0,
            "touched_by": txs.len(),
            "changes": changes,
        });
        if let Some(line) = line {
            // Every change counts to place the line; one made while the path was private is not named.
            let mut told = self.why_line(&rel, &all, line, at)?;
            if let Some(privacy) = &mut privacy
                && let Some(tx) = told["tx"].as_u64()
                && !txs.contains(&tx)
                && privacy.hides(tx, rel.as_str())?
            {
                told = json!({"line": told["line"], "text": told["text"], "tx": null});
            }
            out["line"] = told;
        }
        Ok(out)
    }

    /// `why(folder, path, line?)`: the same about the draft of a folder. A line the draft added or
    /// changed answers `draft: true`; the others answer for the trunk change that last wrote them.
    pub(crate) fn why_draft(
        &self,
        folder: &str,
        caller: Option<&str>,
        path: &str,
        line: Option<u64>,
    ) -> Result<Value> {
        let rel = jig_types::RelPath::new(path.trim_start_matches("./"))?;
        let file = |m: &Manifest| {
            m.get(&rel)
                .filter(|e| matches!(e.kind, jig_types::EntryKind::File { .. }))
                .copied()
        };
        self.even_when_full(folder, |ctx| {
            ctx.check_owner(caller)?;
            let (base_tx, base) = (ctx.card.base_tx, file(&ctx.base()?));
            // The line in the draft, and where it sits in the base (`None`: the draft wrote it).
            let asked = match line {
                None => None,
                Some(n) => {
                    let entry = file(&ctx.scan()?.manifest).ok_or_else(|| {
                        JigError::not_found(tr!(es: "{rel} no está en tu borrador", en: "{rel} is not in your draft"))
                    })?;
                    if entry.size as usize > BLAME_MAX_BYTES {
                        return Err(JigError::invalid(tr!(
                                es: "{rel} pesa {} bytes; la atribución por línea llega a {BLAME_MAX_BYTES}",
                                en: "{rel} is {} bytes; line attribution goes up to {BLAME_MAX_BYTES}",
                            entry.size
                        )));
                    }
                    let current = self.store.read(&entry.hash)?;
                    let lines = jig_core::split_lines(&current);
                    if n == 0 || n as usize > lines.len() {
                        return Err(JigError::invalid(tr!(
                                es: "{rel} tiene {} líneas; pediste la {n}",
                                en: "{rel} has {} lines; you asked for line {n}",
                            lines.len()
                        )));
                    }
                    let in_base = match base {
                        Some(b) => line_in_base(&self.store.read(&b.hash)?, &current, n as usize - 1),
                        None => None,
                    };
                    Some((n, shown_line(lines[n as usize - 1]), in_base))
                }
            };
            let in_base = asked.as_ref().and_then(|a| a.2);
            let replica = self.replica();
            // The base of one path may hold another change than `base_tx` (a partial `sync`). A copy
            // has no history to search: its server answers as of `base_tx` and the text is compared.
            let (at, known) = match (base, &replica) {
                (Some(b), None) => match self.tx_holding(&rel, &b.hash, base_tx)? {
                    Some(at) => (at, true),
                    None => (TxId(base_tx), false),
                },
                _ => (TxId(base_tx), true),
            };
            let wanted = in_base.filter(|_| known).map(|i| i as u64 + 1);
            let history = match &replica {
                Some(replica) => {
                    let mut args = json!({"project": self.base_name(), "path": rel.as_str(), "line": wanted, "tx": at.0});
                    if self.trunk() != jig_types::trunk::PRINCIPAL {
                        args["trunk"] = json!(self.trunk());
                    }
                    self.ask_server(replica, "why", &args)
                }
                None => self.why(rel.as_str(), wanted, Some(at.0), false),
            };
            let mut out = match history {
                Ok(out) => out,
                // A file the draft adds has no history, which is an answer about its lines.
                Err(e) if e.code == ErrorCode::NotFound && line.is_some() => {
                    json!({"path": rel.as_str(), "touched_by": 0, "changes": []})
                }
                Err(e) => return Err(e),
            };
            out["tip"] = json!(self.store.tip().0);
            out["folder"] = json!(ctx.card.id);
            out["base_tx"] = json!(base_tx);
            if let Some((n, text, in_base)) = asked {
                let found = out["line"].take();
                out["line"] = match in_base {
                    None => json!({"line": n, "text": text, "tx": null, "draft": true}),
                    Some(_) if found["text"] == json!(text) => {
                        let mut found = found;
                        found["line"] = json!(n);
                        found
                    }
                    Some(_) => json!({"line": n, "text": text, "tx": null}),
                };
            }
            Ok(out)
        })
    }

    /// The change whose content of `rel` is `hash`: `prefer` if it holds it, else the newest that left it.
    fn tx_holding(
        &self,
        rel: &jig_types::RelPath,
        hash: &Hash,
        prefer: u64,
    ) -> Result<Option<TxId>> {
        let holds = |tx: TxId| -> Result<bool> {
            Ok(self
                .store
                .manifest(tx)?
                .get(rel)
                .is_some_and(|e| e.hash == *hash))
        };
        if holds(TxId(prefer))? {
            return Ok(Some(TxId(prefer)));
        }
        let txs: Vec<u64> =
            self.with_index(|ix| ix.paths.get(rel.as_str()).cloned().unwrap_or_default())?;
        for tx in txs.iter().rev() {
            if holds(TxId(*tx))? {
                return Ok(Some(TxId(*tx)));
            }
        }
        Ok(None)
    }

    fn why_entry(&self, r: &TxRecord, op: &str) -> Value {
        let mut links: Vec<Value> = r
            .dossier
            .links
            .iter()
            .map(|l| json!({"kind": l.kind.name(), "to": l.to.0}))
            .collect();
        if let TxKind::Revert { of } = r.kind {
            links.push(json!({"kind": "reverts", "to": of.0}));
        }
        json!({
            "tx": r.id.0,
            "op": op,
            "motive": r.motive,
            "task": r.task,
            "agent": r.author.agent,
            "human": r.author.human,
            "responsible": r.author.responsible,
            "merged_by": r.dossier.evidence.as_ref().and_then(|e| e.merged_by.as_deref()),
            "time_unix_ms": r.time_unix_ms,
            "claimed": r.dossier.git.as_ref().and_then(|g| g.claimed.as_ref()),
            "links": links,
            "note": self.notes_text(&r.dossier).map(|t| brief(&t)).filter(|b| !b.is_empty()),
        })
    }

    /// The change (transaction number) that introduced line `line` (1-based) of `rel` as the tree of
    /// `at` holds it; `None` when it cannot be told (file gone, too big, no history).
    pub(crate) fn line_origin(&self, rel: &jig_types::RelPath, at: TxId, line: u32) -> Option<u64> {
        let txs: Vec<u64> = self
            .with_index(|ix| ix.paths.get(rel.as_str()).cloned().unwrap_or_default())
            .ok()?
            .into_iter()
            .filter(|t| *t <= at.0)
            .collect();
        let manifest = self.store.manifest_at(at).ok()?;
        let entry = manifest
            .get(rel)
            .filter(|e| matches!(e.kind, jig_types::EntryKind::File { .. }))?;
        if entry.size as usize > BLAME_MAX_BYTES || line == 0 {
            return None;
        }
        let current = self.store.read(&entry.hash).ok()?;
        let mut steps = Vec::new();
        for tx in txs.iter().rev() {
            let r = self.store.record(TxId(*tx)).ok()?;
            let Some(change) = r.changes.iter().find(|c| c.path == *rel) else {
                continue;
            };
            let before = match &change.op {
                ChangeOp::Add(_) => None,
                ChangeOp::Modify { from, .. } => Some(self.store.read(&from.hash).ok()?),
                ChangeOp::Delete(_) => continue,
            };
            steps.push(blame::Step { tx: *tx, before });
        }
        blame::origin_of_line(&current, &steps, line as usize - 1)
    }

    fn why_line(
        &self,
        rel: &jig_types::RelPath,
        txs: &[u64],
        line: u64,
        tip: TxId,
    ) -> Result<Value> {
        let manifest = self.store.manifest_at(tip)?;
        let entry = manifest
            .get(rel)
            .filter(|e| matches!(e.kind, jig_types::EntryKind::File { .. }))
            .ok_or_else(|| {
                JigError::not_found(tr!(
                        es: "{rel} ya no existe en la punta @{}; sin línea, jig why {rel} lista sus cambios",
                        en: "{rel} no longer exists at the tip @{}; without a line, jig why {rel} lists its changes",
                    tip.0
                ))
            })?;
        if entry.size as usize > BLAME_MAX_BYTES {
            return Err(JigError::invalid(tr!(
                    es: "{rel} pesa {} bytes; la atribución por línea llega a {BLAME_MAX_BYTES}",
                    en: "{rel} is {} bytes; line attribution goes up to {BLAME_MAX_BYTES}",
                entry.size
            )));
        }
        let current = self.store.read(&entry.hash)?;
        let lines = jig_core::split_lines(&current);
        if line == 0 || line as usize > lines.len() {
            return Err(JigError::invalid(tr!(
                    es: "{rel} tiene {} líneas; pediste la {line}",
                    en: "{rel} has {} lines; you asked for line {line}",
                lines.len()
            )));
        }
        // Newest first: each change that touched the file, with the content it started from.
        let mut steps = Vec::new();
        for tx in txs.iter().rev() {
            let r = self.store.record(TxId(*tx))?;
            let Some(change) = r.changes.iter().find(|c| c.path == *rel) else {
                continue;
            };
            let before = match &change.op {
                ChangeOp::Add(_) => None,
                ChangeOp::Modify { from, .. } => Some(self.store.read(&from.hash)?),
                // A delete between two lives of the file: the live one starts at the next add.
                ChangeOp::Delete(_) => continue,
            };
            steps.push(blame::Step { tx: *tx, before });
        }
        let origin = blame::origin_of_line(&current, &steps, line as usize - 1);
        let text = shown_line(lines[line as usize - 1]);
        Ok(match origin {
            Some(tx) => {
                let r = self.store.record(TxId(tx))?;
                // A line that arrived with the birth of this trunk was written in the trunk it was born
                // from (P1): the answer names that change, not `@1` of this trunk.
                let through = (r.kind == TxKind::Origin)
                    .then(|| r.dossier.born_from.clone())
                    .flatten()
                    .and_then(|b| self.line_before_birth(&b, rel, line));
                let mut e = through.unwrap_or_else(|| {
                    let mut e = self.why_entry(&r, "introduced");
                    e["trunk"] = json!(self.trunk());
                    e
                });
                e["line"] = json!(line);
                e["text"] = json!(text);
                e
            }
            None => json!({"line": line, "text": text, "tx": null}),
        })
    }

    /// The change, in the trunk `b` names or further back, that introduced `line` of `rel` as that trunk
    /// held it at the change this trunk was born from.
    fn line_before_birth(
        &self,
        b: &jig_types::BornFrom,
        rel: &jig_types::RelPath,
        line: u64,
    ) -> Option<Value> {
        let origin = self.family.get(&b.trunk)?;
        let tx = origin.line_origin(rel, TxId(b.tx), u32::try_from(line).ok()?)?;
        let r = origin.store.record(TxId(tx)).ok()?;
        if r.kind == TxKind::Origin
            && let Some(bb) = r.dossier.born_from.clone()
            && let Some(found) = origin.line_before_birth(&bb, rel, line)
        {
            return Some(found);
        }
        let mut e = origin.why_entry(&r, "introduced");
        e["trunk"] = json!(origin.trunk());
        Some(e)
    }

    /// `note(tx, text, kind, agent)` or `note(resolve)`. `person` is the verified caller's, never one
    /// the request body names.
    pub(crate) fn note_op(
        &self,
        tx: Option<u64>,
        text: Option<&str>,
        kind: &str,
        agent: &str,
        person: Option<&Person>,
        resolve: Option<&str>,
    ) -> Result<Value> {
        if let Some(id) = resolve {
            let (note, was_open) = self.post_notes().resolve(id, agent, person)?;
            if was_open {
                self.emit(
                    "concern_resolved",
                    json!({"tx": note.tx, "id": note.id, "agent": agent,
                           "human": person.map(|p| &p.name)}),
                );
            }
            return Ok(json!({"resolved": note.id, "tx": note.tx, "already_closed": !was_open}));
        }
        let tx = self.tx_id(tx)?;
        self.check_quota_with(text.map_or(0, str::len) as u64)?;
        let note = self
            .post_notes()
            .add(tx.0, kind, agent, person, text.unwrap_or(""))?;
        self.emit(
            "note_added",
            json!({"tx": tx.0, "id": note.id, "kind": note.kind, "agent": agent,
                   "human": person.map(|p| &p.name)}),
        );
        Ok(json!({"id": note.id, "tx": tx.0, "kind": note.kind,
                  "human": person.map(|p| &p.name), "person": note.person,
                  "time_unix_ms": note.time_unix_ms}))
    }

    /// Open `review-concern` notes on the changes `agent` made (for its `status`), or every open one.
    pub(crate) fn concerns_view(&self, agent: Option<&str>, cap: usize) -> Vec<Value> {
        let Ok(open) = self.post_notes().open_concerns() else {
            return Vec::new();
        };
        open.into_iter()
            .filter(|n| {
                agent.is_none_or(|a| {
                    self.store
                        .record(TxId(n.tx))
                        .is_ok_and(|r| r.author.agent == a)
                })
            })
            .take(cap)
            .map(|n| {
                // Who answers for the change the concern is about.
                let responsible = self
                    .store
                    .record(TxId(n.tx))
                    .ok()
                    .and_then(|r| r.author.responsible);
                json!({"id": n.id, "tx": n.tx, "by": n.agent,
                       "human": n.person.as_ref().map(|p| &p.name), "person": n.person,
                       "text": brief_long(&n.text),
                       "time_unix_ms": n.time_unix_ms, "responsible": responsible})
            })
            .collect()
    }
}

fn brief_long(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 300 {
        format!("{}…", flat.chars().take(300).collect::<String>())
    } else {
        flat
    }
}

enum Since {
    Tx(u64),
    Ms(u64),
}

/// `2h`, `30m`, `3d`, `1w`, `45s`, `@N` or a time in milliseconds since the epoch.
fn parse_since(s: &str) -> Result<Since> {
    let s = s.trim();
    let bad = || {
        JigError::invalid(tr!(
                es: "--since {s:?}: usa 2h, 30m, 3d, 1w, @N o milisegundos",
                en: "--since {s:?}: use 2h, 30m, 3d, 1w, @N or milliseconds"
        ))
    };
    if let Some(n) = s.strip_prefix('@') {
        return n.parse().map(Since::Tx).map_err(|_| bad());
    }
    if let Ok(ms) = s.parse::<u64>() {
        return Ok(Since::Ms(ms));
    }
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = num.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return Err(bad()),
    };
    Ok(Since::Ms(
        now_ms().saturating_sub(n.saturating_mul(secs * 1000)),
    ))
}

/// What the server saw when the batch passed, to put in each member's record.
#[derive(Debug, Clone, Default)]
pub(crate) struct GateEvidence {
    pub check: Option<jig_types::RanCommand>,
    pub zones: Vec<jig_types::RanCommand>,
    /// Why a command the project declares was not run here; `None` when nothing was left out.
    pub exec_off: Option<&'static str>,
}

/// The final card of a member: what the agent declared plus what the server observed and linked.
pub(crate) fn final_dossier(
    declared: &Dossier,
    gate: &GateEvidence,
    approved_by: Option<&str>,
    batch: &[u64],
    batch_id: u64,
    me: u64,
) -> Dossier {
    let mut d = declared.clone();
    for other in batch.iter().filter(|t| **t != me) {
        d.links.push(Link {
            kind: LinkKind::BatchWith,
            to: TxId(*other),
        });
    }
    let mut ev: Evidence = d.evidence.take().unwrap_or_default();
    ev.check = gate.check.clone();
    ev.zones = gate.zones.clone();
    ev.approved_by = approved_by.map(str::to_string);
    ev.batch_size = u32::try_from(batch.len()).unwrap_or(u32::MAX);
    ev.batch_id = batch_id;
    d.evidence = Some(ev);
    d
}

/// A line as `why` shows it: without its end, cut at 200 characters.
fn shown_line(line: &[u8]) -> String {
    String::from_utf8_lossy(line)
        .trim_end_matches(['\n', '\r'])
        .chars()
        .take(200)
        .collect()
}

/// Where line `at` (0-based) of `draft` sits in `base`; `None` when the draft added or changed it.
fn line_in_base(base: &[u8], draft: &[u8], at: usize) -> Option<usize> {
    let mut index = at;
    for h in jig_core::line_hunks(base, draft) {
        if at < h.b_start {
            break;
        }
        if at < h.b_end {
            return None;
        }
        index = h.a_end + (at - h.b_end);
    }
    Some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_takes_the_first_real_line_and_cuts_it() {
        assert_eq!(brief("\n# Título\n\nPorque sí.\nmás"), "Porque sí.");
        assert_eq!(brief("# solo título"), "# solo título");
        assert_eq!(brief("a\u{1b}[2Jb"), "a[2Jb");
        assert!(brief(&"x".repeat(500)).chars().count() <= BRIEF_CHARS + 1);
        assert_eq!(brief(""), "");
    }

    #[test]
    fn since_understands_durations_transactions_and_milliseconds() {
        assert!(matches!(parse_since("@12").unwrap(), Since::Tx(12)));
        assert!(matches!(
            parse_since("1700000000000").unwrap(),
            Since::Ms(1_700_000_000_000)
        ));
        let Since::Ms(ms) = parse_since("2h").unwrap() else {
            panic!()
        };
        let want = now_ms() - 2 * 3600 * 1000;
        assert!(ms.abs_diff(want) < 5000);
        for bad in ["", "h", "2x", "@x", "-3d"] {
            assert!(parse_since(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_final_card_links_the_batch_and_records_what_the_server_saw() {
        let declared = Dossier {
            links: vec![Link {
                kind: LinkKind::Follows,
                to: TxId(3),
            }],
            ..Dossier::default()
        };
        let gate = GateEvidence {
            check: Some(jig_types::RanCommand {
                command: "cargo check".into(),
                duration_ms: 9,
            }),
            zones: vec![],
            exec_off: None,
        };
        let d = final_dossier(&declared, &gate, Some("ana"), &[10, 11, 12], 77, 11);
        assert_eq!(d.links.len(), 3);
        assert!(d.links.contains(&Link {
            kind: LinkKind::BatchWith,
            to: TxId(10)
        }));
        assert!(!d.links.iter().any(|l| l.to == TxId(11)));
        let ev = d.evidence.unwrap();
        assert_eq!(ev.batch_size, 3);
        assert_eq!(ev.batch_id, 77);
        assert_eq!(ev.approved_by.as_deref(), Some("ana"));
        assert_eq!(ev.check.unwrap().command, "cargo check");
    }
}
