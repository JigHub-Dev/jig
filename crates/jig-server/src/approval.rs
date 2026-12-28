//! Approvals by zone (contract F5 §1): a `land` that touches a zone a person must approve, or that
//! changes a sensitive command, waits as a durable record until a person approves or rejects it.

// lang:begin

use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use jig_core::{Glob, draft, merge_files};
use jig_fs::{WriteOptions, write_atomic};
use jig_types::{
    Author, Change, ChangeOp, Dossier, ErrorCode, Graft, Hash, JigError, Manifest, RelPath, TxId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::batch::{Job, Outcome};
use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::ledger::{self, LedgerEntry};
use crate::project::{FolderCtx, Photo, Project};
use crate::rulemerge::MergeKit;
use crate::util::{Result, busy, lock, now_ms};

/// Command names a project may declare as sensitive.
const COMMAND_NAMES: [&str; 5] = ["setup", "relocate", "check", "test", "regenerate"];
/// The leaves of `jig.toml` whose change never needs a person even when the project has an
/// `[approval]`: they execute nothing and relax no protection (review RB3). It is a list of what is
/// allowed, not of what is forbidden: any other key, and any section added later, needs approval.
/// An entry ending in `.` stands for every key below it.
const HARMLESS_KEYS: [&str; 15] = [
    "folders.template_exclude",
    "folders.preserve_mtime",
    "folders.root",
    "resources.port_base",
    "resources.port_step",
    "board.",
    "batch.window_ms",
    "batch.max_size",
    "batch.bisect_max_checks",
    "merge.max_bytes",
    "merge.sequence",
    "commands.check_timeout_s",
    "commands.test_timeout_s",
    "commands.relocate_timeout_s",
    "commands.setup_timeout_s",
];
/// Keys the sensitive-command names stand for (to avoid reporting them twice).
fn keys_of_command(name: &str) -> &'static [&'static str] {
    match name {
        "check" => &["commands.check"],
        "setup" => &["commands.setup"],
        "relocate" => &["commands.relocate"],
        "test" => &["commands.test", "zones"],
        "regenerate" => &["merge.rules"],
        _ => &[],
    }
}
/// Files a record lists.
const FILES_CAP: usize = 200;
/// Paths a reason lists.
const REASON_PATHS: usize = 12;
/// Paths the summaries list.
const SUMMARY_PATHS: usize = 12;
/// How long a command text may be in a reason.
const COMMAND_SHOWN: usize = 300;
/// Notices a `start` shows.
const NOTICES_CAP: usize = 5;
/// Files a response lists.
const LIST_CAP: usize = 50;

/// The `[approval]` table of `jig.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApprovalSettings {
    /// Sensitive commands: a change to any of them needs a person.
    pub commands: Vec<String>,
    /// Zones whose changes need a person.
    pub zones: Vec<ApprovalZoneSetting>,
}

/// One `[[approval.zones]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalZoneSetting {
    /// Name shown to people and agents.
    pub name: String,
    /// Path patterns (contract F2 §A.4.2).
    pub paths: Vec<String>,
}

fn bad(message: String) -> JigError {
    JigError::invalid(
        tr!(es: "jig.toml inválido: [approval] {message}", en: "invalid jig.toml: [approval] {message}"),
    )
}

impl ApprovalSettings {
    /// Whether the gate is on at all.
    pub fn enabled(&self) -> bool {
        !self.commands.is_empty() || !self.zones.is_empty()
    }

    /// The zones with their patterns compiled.
    pub fn compiled(&self) -> Result<Vec<(String, Vec<Glob>)>> {
        let mut out = Vec::new();
        for (i, z) in self.zones.iter().enumerate() {
            let at = tr!(es: "[[approval.zones]] n.º {}", en: "[[approval.zones]] #{}", i + 1);
            if z.name.trim().is_empty() {
                return Err(bad(
                    tr!(es: "{at}: name no puede estar vacío", en: "{at}: name cannot be empty"),
                ));
            }
            if z.paths.is_empty() {
                return Err(bad(
                    tr!(es: "{at}: paths no puede estar vacío", en: "{at}: paths cannot be empty"),
                ));
            }
            let globs = z
                .paths
                .iter()
                .map(|p| Glob::new(p).map_err(|e| bad(format!("{at}: {e}"))))
                .collect::<Result<Vec<_>>>()?;
            out.push((z.name.clone(), globs));
        }
        Ok(out)
    }

    /// Checks the table; a configuration that fails never enters the trunk.
    pub fn validate(&self) -> Result<()> {
        let mut seen = BTreeSet::new();
        for name in &self.commands {
            if !COMMAND_NAMES.contains(&name.as_str()) {
                return Err(bad(
                    tr!(es: "commands: «{name}» no es un comando conocido ({})", en: "commands: “{name}” is not a known command ({})",
                        COMMAND_NAMES.join(", ")
                    ),
                ));
            }
            if !seen.insert(name) {
                return Err(bad(
                    tr!(es: "commands: «{name}» está repetido", en: "commands: “{name}” is repeated"),
                ));
            }
        }
        self.compiled().map(|_| ())
    }
}

mod provenance;

/// Version of what a record says about where its change comes from (`provenance_v`).
const PROVENANCE: u32 = 1;

/// Where an approval is in its life (contract F5 §1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    /// Waits for a person.
    Pending,
    /// A person approved it; it is entering.
    Approved,
    /// It is in the trunk.
    Landed,
    /// A person rejected it.
    Rejected,
    /// Approved, but it could not enter (conflict, failed gate): back with its author.
    Blocked,
}

impl ApprovalState {
    fn name(self) -> &'static str {
        match self {
            ApprovalState::Pending => "pending",
            ApprovalState::Approved => "approved",
            ApprovalState::Landed => "landed",
            ApprovalState::Rejected => "rejected",
            ApprovalState::Blocked => "blocked",
        }
    }

    fn open(self) -> bool {
        matches!(
            self,
            ApprovalState::Pending | ApprovalState::Approved | ApprovalState::Blocked
        )
    }
}

/// One file of the change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRow {
    path: String,
    op: String,
    size: u64,
    secret_like: bool,
}

/// One line of the history of an approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryRow {
    time: u64,
    event: String,
    by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// The decision of a person.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    by: String,
    /// The person behind the decider, when the caller's identity says so (a network token with `human`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    human: Option<String>,
    time: u64,
    /// Why, when the decider said (always on a rejection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// An approved change that could not enter.
pub(crate) struct Stuck {
    pub(crate) number: u64,
    pub(crate) agent: String,
    pub(crate) responsible: Option<jig_types::Responsible>,
    pub(crate) summary: String,
    pub(crate) output: String,
    pub(crate) created_ms: u64,
    /// `(when, by, @N)` when it ended; no `@N` when it was rejected.
    pub(crate) ended: Option<(u64, String, Option<u64>)>,
}

/// A change waiting for, or decided by, a person (`approvals/A<N>.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    id: String,
    project: String,
    state: ApprovalState,
    request_id: String,
    folder: String,
    agent: Option<String>,
    model: Option<String>,
    /// The author the caller declared on someone else's behalf (`land --author`), kept so the
    /// approved change enters under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    /// The party answerable for the agent that wrote it (P13): kept for the approval and for the
    /// entry, and what the separation of duties compares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    responsible: Option<jig_types::Responsible>,
    task: String,
    motive: String,
    base_tx: u64,
    base: Hash,
    photo: Hash,
    /// The `if_unchanged_since` condition of the `land`, which still holds when the change enters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    expect: Vec<(String, u64)>,
    created_unix_ms: u64,
    reasons: Vec<Value>,
    files: Vec<FileRow>,
    files_total: usize,
    history: Vec<HistoryRow>,
    decision: Option<Decision>,
    tx: Option<u64>,
    landed_unix_ms: Option<u64>,
    report: Option<Value>,
    reclaimed_unix_ms: Option<u64>,
    acked_unix_ms: Option<u64>,
    /// The card the agent wrote for the change (contract F6): kept so the approved change enters with it.
    #[serde(default, skip_serializing_if = "Dossier::is_empty")]
    dossier: Dossier,
    /// Set by every engine that records `grafted_from` and `reverts`: with it, their absence means the
    /// change is neither. A record without it was written before they existed and says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provenance_v: Option<u32>,
    /// The change of another trunk a held graft carries over, as `show` gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grafted_from: Option<Graft>,
    /// The `@N` a held revert undoes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reverts: Option<u64>,
    /// With `provenance_v`: the change may carry a recovered graft or revert that cannot be told for
    /// sure, so the two fields above are left out and say nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    provenance_unknown: bool,
    /// The folders that reclaimed this record, and when.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reclaimed_into: Vec<Reclaimed>,
}

/// One `reclaim` of a record.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reclaimed {
    folder: String,
    at_ms: u64,
}

impl Approval {
    fn push(&mut self, event: &str, by: &str, note: Option<&str>) {
        self.history.push(HistoryRow {
            time: now_ms(),
            event: event.into(),
            by: by.into(),
            note: note.map(str::to_string),
        });
    }

    /// The request id the entry of this approval travels under.
    fn entry_request_id(&self) -> String {
        format!("approval-{}-{}", self.project, self.id)
    }

    /// Held because whoever landed it asked for a review (`land --review`).
    fn requested_by_author(&self) -> bool {
        self.reasons.iter().any(|r| r["kind"] == "review")
    }

    fn summary(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "state": self.state.name(),
            "motive": self.motive,
            "task": self.task,
            "agent": self.agent,
            "author": self.author,
            "responsible": self.responsible,
            "folder": self.folder,
            "base_tx": self.base_tx,
            "created_unix_ms": self.created_unix_ms,
            "reasons": self.reasons,
            "requested_by_author": self.requested_by_author(),
            "files_total": self.files_total,
            "paths": self.files.iter().take(SUMMARY_PATHS).map(|f| json!({"path": f.path, "op": f.op, "secret_like": f.secret_like})).collect::<Vec<_>>(),
            "decision": self.decision,
            "tx": self.tx,
            "report": self.report,
            "reclaimed_unix_ms": self.reclaimed_unix_ms,
            "acked_unix_ms": self.acked_unix_ms,
        });
        if let Some(version) = self.provenance_v {
            v["provenance_v"] = json!(version);
            if self.provenance_unknown {
                v["provenance_unknown"] = json!(true);
            } else {
                v["grafted_from"] = json!(self.grafted_from);
                v["reverts"] = json!(self.reverts);
            }
        }
        v
    }

    fn full(&self) -> Value {
        let mut v = self.summary();
        v["files"] = json!(self.files);
        v["history"] = json!(self.history);
        v["request_id"] = json!(crate::server::client_request_id(&self.request_id));
        v["model"] = json!(self.model);
        v["base"] = json!(self.base);
        v["photo"] = json!(self.photo);
        v["landed_unix_ms"] = json!(self.landed_unix_ms);
        v
    }

    /// The id, when the change has yet to enter: pending, or approved and not in the trunk yet.
    pub(crate) fn waiting_id(&self) -> Option<&str> {
        matches!(self.state, ApprovalState::Pending | ApprovalState::Approved)
            .then_some(self.id.as_str())
    }

    pub(crate) fn state_name(&self) -> &'static str {
        self.state.name()
    }

    fn number(&self) -> u64 {
        self.id.trim_start_matches('A').parse().unwrap_or(0)
    }
}

/// Locks by approval (and by "new approval" per project): decisions on one id never run twice at once.
fn lock_for(key: String) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<BTreeMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    Arc::clone(lock(map).entry(key).or_default())
}

fn clip(text: &str) -> String {
    if text.chars().count() > COMMAND_SHOWN {
        let head: String = text.chars().take(COMMAND_SHOWN).collect();
        format!("{head}…")
    } else {
        text.to_string()
    }
}

/// What a command-like setting looks like, to compare the base and the photo.
fn command_view(cfg: &ProjectConfig, name: &str) -> String {
    let opt = |v: &Option<String>| v.clone().unwrap_or_default();
    match name {
        "check" => opt(&cfg.commands.check),
        "setup" => opt(&cfg.commands.setup),
        "relocate" => opt(&cfg.commands.relocate),
        "test" => {
            let mut lines = vec![opt(&cfg.commands.test)];
            lines.extend(cfg.zones.iter().map(|z| {
                // Compared between two states and kept in the approval: always the same words.
                // lang:end
                let gate = if z.gate == Some(false) {
                    " (sin compuerta)"
                } else {
                    ""
                };
                format!("zona {}: {}{gate}", z.name, opt(&z.command))
                // lang:begin
            }));
            lines.join("\n")
        }
        "regenerate" => cfg
            .merge
            .rules
            .iter()
            .filter(|r| r.rule == "regenerate")
            .map(|r| format!("{} => {}", r.paths.join(","), opt(&r.command)))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The leaves of a TOML document by dotted path; arrays (and arrays of tables) are one leaf.
fn leaves(value: &toml::Value, prefix: &str, out: &mut BTreeMap<String, String>) {
    match value {
        toml::Value::Table(table) => {
            for (k, v) in table {
                let at = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                leaves(v, &at, out);
            }
        }
        other => {
            out.insert(prefix.to_string(), other.to_string());
        }
    }
}

/// `merge.rules` as the approval looks at it: only the rules that run a command count.
fn without_harmless_rules(doc: &mut toml::Value) {
    if let Some(rules) = doc
        .get_mut("merge")
        .and_then(|m| m.get_mut("rules"))
        .and_then(toml::Value::as_array_mut)
    {
        rules.retain(|r| r.get("rule").and_then(toml::Value::as_str) == Some("regenerate"));
    }
}

fn harmless(key: &str) -> bool {
    HARMLESS_KEYS
        .iter()
        .any(|h| key == *h || (h.ends_with('.') && key.starts_with(h)))
}

/// The settings of `jig.toml` that differ between `before` and `after` and are not on the harmless
/// list, as dotted paths. An unreadable document counts as every key different (the caller decides).
pub(crate) fn sensitive_config_changes(before: &str, after: &str) -> Vec<String> {
    let parse = |text: &str| -> toml::Value {
        let mut doc = toml::from_str::<toml::Value>(text)
            .unwrap_or_else(|_| toml::Value::Table(Default::default()));
        without_harmless_rules(&mut doc);
        doc
    };
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    leaves(&parse(before), "", &mut a);
    leaves(&parse(after), "", &mut b);
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|k| a.get(*k) != b.get(*k) && !harmless(k))
        .cloned()
        .collect()
}

fn config_text(store: &jig_store::Store, manifest: &Manifest) -> String {
    RelPath::new(CONFIG_FILE)
        .ok()
        .and_then(|p| manifest.get(&p).copied())
        .and_then(|e| store.read(&e.hash).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default()
}

fn file_rows(changes: &[Change]) -> Vec<FileRow> {
    changes
        .iter()
        .take(FILES_CAP)
        .map(|c| {
            let (op, size) = match &c.op {
                ChangeOp::Add(e) => ("add", e.size),
                ChangeOp::Modify { to, .. } => ("modify", to.size),
                ChangeOp::Delete(e) => ("delete", e.size),
            };
            FileRow {
                path: c.path.as_str().to_string(),
                op: op.into(),
                size,
                secret_like: jig_types::secret_like(c.path.as_str()),
            }
        })
        .collect()
}

impl Project {
    fn approvals_dir(&self) -> PathBuf {
        self.store.dir().join("approvals")
    }

    /// The numbers of the files in the approvals directory, readable or not.
    fn approval_numbers_on_disk(&self) -> Vec<u64> {
        std::fs::read_dir(self.approvals_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                name.to_str()?
                    .strip_suffix(".json")?
                    .strip_prefix('A')?
                    .parse()
                    .ok()
            })
            .collect()
    }

    fn approval_path(&self, id: &str) -> PathBuf {
        self.approvals_dir().join(format!("{id}.json"))
    }

    fn save_approval(&self, a: &Approval) -> Result<()> {
        let dir = self.approvals_dir();
        std::fs::create_dir_all(&dir)?;
        jig_fs::os::set_mode(&dir, 0o700)?;
        write_atomic(
            &self.approval_path(&a.id),
            &serde_json::to_vec_pretty(a)?,
            WriteOptions {
                mode: 0o600,
                durable: true,
            },
        )?;
        Ok(())
    }

    fn load_approval(&self, id: &str) -> Result<Approval> {
        let id = normalize_id(id)?;
        let raw = std::fs::read(self.approval_path(&id)).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => JigError::not_found(tr!(es: "el cambio {id} no existe en el proyecto {}", en: "change {id} does not exist in project {}",
                self.name
            )),
            _ => e.into(),
        })?;
        serde_json::from_slice(&raw).map_err(|e| {
            JigError::corrupt(
                tr!(es: "el registro de aprobación {id}: {e}", en: "the approval record {id}: {e}"),
            )
        })
    }

    /// Every approval, newest first. A record that cannot be read is skipped (never hides the others).
    pub(crate) fn list_approvals(&self) -> Vec<Approval> {
        let mut out: Vec<Approval> = std::fs::read_dir(self.approvals_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.number()));
        out
    }

    /// The held changes that were approved and then clashed, for the notices (P16 R4).
    pub(crate) fn stuck_approvals(&self) -> Vec<Stuck> {
        self.list_approvals()
            .into_iter()
            .filter_map(|a| {
                let blocked_at = a.history.iter().find(|h| h.event == "blocked")?.time;
                let clash = a.report.as_ref().is_some_and(|r| r["code"] == "Conflict");
                if a.state == ApprovalState::Blocked && !clash {
                    return None;
                }
                let decided = a.decision.as_ref().map(|d| (d.time, d.by.clone()));
                let ended = match a.state {
                    ApprovalState::Landed => Some((
                        a.landed_unix_ms.unwrap_or(blocked_at),
                        "jigd".to_string(),
                        a.tx,
                    )),
                    ApprovalState::Rejected => decided.map(|(ms, by)| (ms, by, None)),
                    _ => None,
                };
                Some(Stuck {
                    number: a.number(),
                    summary: clip(&tr!(es: "«{}» se aprobó y ya no une con el tronco", en: "“{}” was approved and no longer merges with the trunk",
                        a.motive
                    )),
                    output: a
                        .report
                        .as_ref()
                        .map(|r| r["details"].to_string())
                        .unwrap_or_default(),
                    agent: a.agent.unwrap_or_else(|| "agent".into()),
                    responsible: a.responsible,
                    created_ms: blocked_at,
                    ended,
                })
            })
            .collect()
    }

    /// Why `mine` (the draft of a folder whose base is `base` and whose photo is `photo`) must wait for
    /// a person under the tip's policy; empty when it enters the normal way.
    pub(crate) fn approval_reasons(
        &self,
        base: &Manifest,
        photo: &Manifest,
        mine: &[Change],
    ) -> Result<Vec<Value>> {
        let policy = self.tip_config()?.approval;
        if !policy.enabled() || mine.is_empty() {
            return Ok(Vec::new());
        }
        if self.config_refused(photo, mine) {
            return Ok(Vec::new());
        }
        let mut reasons = Vec::new();
        for ((name, globs), setting) in policy.compiled()?.into_iter().zip(&policy.zones) {
            let hit: Vec<&str> = mine
                .iter()
                .map(|c| c.path.as_str())
                .filter(|p| globs.iter().any(|g| g.matches(p)))
                .collect();
            if !hit.is_empty() {
                reasons.push(json!({
                    "kind": "zone",
                    "trigger": "path",
                    "zone": name,
                    "rule": setting.paths,
                    "matched_paths": hit.iter().take(REASON_PATHS).collect::<Vec<_>>(),
                    "omitted": hit.len().saturating_sub(REASON_PATHS),
                }));
            }
        }
        if mine.iter().any(|c| c.path.as_str() == CONFIG_FILE) {
            let before = ProjectConfig::from_manifest(&self.store, base).unwrap_or_default();
            if let Ok(after) = ProjectConfig::from_manifest(&self.store, photo) {
                for name in &policy.commands {
                    let (from, to) = (command_view(&before, name), command_view(&after, name));
                    if from != to {
                        reasons.push(json!({
                            "kind": "command",
                            "trigger": "command",
                            "what": name,
                            "from": clip(&from),
                            "to": clip(&to),
                        }));
                    }
                }
                let policy_changed = before.approval != after.approval;
                if policy_changed {
                    reasons.push(json!({"kind": "policy", "trigger": "policy"}));
                }
                // Everything else in `jig.toml` that is not on the harmless list (review RB3): a
                // command, a resolver, the verifier, the sandbox, an environment variable the commands
                // may see. The sections the reasons above already name are not listed twice.
                let covered: Vec<&str> = policy
                    .commands
                    .iter()
                    .flat_map(|n| keys_of_command(n).iter().copied())
                    .collect();
                let rest: Vec<String> = sensitive_config_changes(
                    &config_text(&self.store, base),
                    &config_text(&self.store, photo),
                )
                .into_iter()
                .filter(|k| {
                    !(policy_changed && (k == "approval" || k.starts_with("approval.")))
                        && !covered
                            .iter()
                            .any(|c| k == c || k.starts_with(&format!("{c}.")))
                })
                .collect();
                if !rest.is_empty() {
                    reasons.push(json!({
                        "kind": "config",
                        "trigger": "config",
                        "keys": rest.iter().take(REASON_PATHS).collect::<Vec<_>>(),
                        "keys_more": rest.len().saturating_sub(REASON_PATHS),
                    }));
                }
            }
        }
        Ok(reasons)
    }

    /// A configuration that cannot enter is refused by the normal path; never hold a change that
    /// a person could approve and the trunk would still reject.
    fn config_refused(&self, photo: &Manifest, mine: &[Change]) -> bool {
        mine.iter().any(|c| c.path.as_str() == CONFIG_FILE)
            && ProjectConfig::from_manifest(&self.store, photo)
                .and_then(|cfg| cfg.validate())
                .is_err()
    }

    /// [`Project::approval_reasons`] plus the review its author asked for (`review`: why, or empty to
    /// take `motive`), which holds the change whether or not the project has an `[approval]` table.
    pub(crate) fn hold_reasons(
        &self,
        base: &Manifest,
        photo: &Manifest,
        mine: &[Change],
        review: Option<&str>,
        motive: &str,
    ) -> Result<Vec<Value>> {
        let mut reasons = self.approval_reasons(base, photo, mine)?;
        if let Some(why) = review
            && !mine.is_empty()
            && !self.config_refused(photo, mine)
        {
            let why = if why.is_empty() { motive } else { why };
            reasons.push(json!({
                "kind": "review",
                "trigger": "author",
                "requested_by_author": true,
                "reason": why,
            }));
        }
        Ok(reasons)
    }

    /// Held while a held change is recorded; `project_delete` holds it too.
    pub(crate) fn approval_turn(&self) -> Arc<Mutex<()>> {
        lock_for(format!("{}|{}|new", self.home.display(), self.name))
    }

    /// Creates the record of a held change, or returns the one that already exists for it.
    pub(crate) fn open_approval(&self, new: NewApproval<'_>) -> Result<Approval> {
        let creating = self.approval_turn();
        let _turn = lock(&creating);
        if self.is_retired() {
            return Err(busy(msg!(es: "el proyecto se está borrando: no se retiene nada", en: "the project is being deleted: nothing is held").get()));
        }
        let existing = self.list_approvals();
        if let Some(found) = existing.iter().find(|a| {
            a.request_id == new.request_id
                || (a.state == ApprovalState::Pending && a.photo == new.photo && a.base == new.base)
        }) {
            return Ok(found.clone());
        }
        // A held change is one the identity put in: it enters later under whoever approves it.
        let charge = crate::identity_caps::charge(self.base_name(), &[new.mine.len()])?;
        // The next number comes from the names in the directory, not from what could be read: a damaged
        // record keeps its number and is never overwritten by a new one (review RB19).
        let next = existing
            .iter()
            .map(Approval::number)
            .chain(self.approval_numbers_on_disk())
            .max()
            .unwrap_or(0)
            + 1;
        let origin = self.origin_of_held(&new, &existing);
        let mut a = Approval {
            id: format!("A{next}"),
            project: self.name.clone(),
            state: ApprovalState::Pending,
            request_id: new.request_id.to_string(),
            folder: new.folder.to_string(),
            agent: new.agent.map(str::to_string),
            model: new.model.map(str::to_string),
            author: new.author.map(str::to_string),
            responsible: new.responsible,
            task: new.task.to_string(),
            motive: new.motive.to_string(),
            base_tx: new.base_tx,
            base: new.base,
            photo: new.photo,
            expect: new
                .expect
                .iter()
                .map(|(p, since)| (p.as_str().to_string(), *since))
                .collect(),
            created_unix_ms: now_ms(),
            reasons: new.reasons,
            files: file_rows(new.mine),
            files_total: new.mine.len(),
            history: Vec::new(),
            decision: None,
            tx: None,
            landed_unix_ms: None,
            report: None,
            reclaimed_unix_ms: None,
            acked_unix_ms: None,
            dossier: new.dossier.clone(),
            provenance_v: Some(PROVENANCE),
            grafted_from: origin.grafted_from,
            reverts: origin.reverts,
            provenance_unknown: origin.unknown,
            reclaimed_into: Vec::new(),
        };
        a.push("held", new.agent.unwrap_or("agent"), None);
        self.save_approval(&a)?;
        charge.keep();
        self.emit(
            "approval_pending",
            json!({"id": a.id, "folder": a.folder, "agent": a.agent, "task": a.task, "requested_by_author": a.requested_by_author()}),
        );
        Ok(a)
    }

    /// `approvals(project, state?, agent?, ack?, limit?)`: every open one plus the latest decided ones.
    pub(crate) fn approvals_list(
        &self,
        state: Option<&str>,
        agent: Option<&str>,
        ack: bool,
        limit: usize,
    ) -> Result<Value> {
        let mut shown = Vec::new();
        let mut decided = 0usize;
        for a in self.list_approvals() {
            if agent.is_some() && a.agent.as_deref() != agent {
                continue;
            }
            let wanted = match state {
                None | Some("all") => a.state.open() || decided < limit,
                Some("open") => a.state.open(),
                Some(s) => a.state.name() == s,
            };
            if !wanted {
                continue;
            }
            if !a.state.open() {
                decided += 1;
            }
            shown.push(a);
        }
        if ack && agent.is_some() {
            for a in &mut shown {
                let notice = matches!(
                    a.state,
                    ApprovalState::Rejected | ApprovalState::Blocked | ApprovalState::Landed
                );
                if notice && a.acked_unix_ms.is_none() {
                    let turn = lock_for(format!("{}|{}|{}", self.home.display(), self.name, a.id));
                    let _turn = lock(&turn);
                    let mut fresh = self.load_approval(&a.id)?;
                    fresh.acked_unix_ms = Some(now_ms());
                    self.save_approval(&fresh)?;
                }
            }
        }
        Ok(json!({
            "project": self.name,
            "approvals": shown.iter().map(Approval::summary).collect::<Vec<_>>(),
        }))
    }

    /// The held changes of this trunk for `approvals` with `all_trunks`: `(created, number, summary)`,
    /// each summary with its `trunk`. No cap: the caller caps the total.
    pub(crate) fn approval_rows(
        &self,
        state: Option<&str>,
        agent: Option<&str>,
    ) -> Vec<(u64, u64, Value)> {
        self.list_approvals()
            .into_iter()
            .filter(|a| agent.is_none() || a.agent.as_deref() == agent)
            .filter(|a| match state {
                None | Some("all") => true,
                Some("open") => a.state.open(),
                Some(s) => a.state.name() == s,
            })
            .map(|a| {
                let mut row = a.summary();
                row["trunk"] = json!(self.trunk());
                (a.created_unix_ms, a.number(), row)
            })
            .collect()
    }

    /// `approval(project, id)`: the whole record (no file contents).
    pub(crate) fn approval_show(&self, id: &str) -> Result<Value> {
        Ok(self.load_approval(id)?.full())
    }

    /// `approval(project, id, diff: true, path?)`: the held change against the base it was made on, in
    /// the shape of `diff`, for whoever reviews it.
    pub(crate) fn approval_diff(
        &self,
        id: &str,
        only: Option<&str>,
        opts: crate::diffs::DiffOpts,
    ) -> Result<Value> {
        let a = self.load_approval(id)?;
        let base = self.store.read_manifest(&a.base)?;
        let held = self.store.read_manifest(&a.photo)?;
        let label = json!({"kind": "approval", "id": a.id, "motive": a.motive});
        Ok(self.diff_of(label, &draft(&base, &held), only, opts))
    }

    /// What an agent still has to be told about its held changes (decided and not yet read).
    pub(crate) fn approval_notices(&self, agent: Option<&str>) -> Value {
        let Some(agent) = agent else {
            return json!([]);
        };
        let notices: Vec<Value> = self
            .list_approvals()
            .into_iter()
            .filter(|a| a.agent.as_deref() == Some(agent) && a.acked_unix_ms.is_none())
            .filter(|a| {
                matches!(
                    a.state,
                    ApprovalState::Rejected | ApprovalState::Blocked | ApprovalState::Landed
                ) || (a.state == ApprovalState::Pending && a.agent.as_deref() == Some(agent))
            })
            .take(NOTICES_CAP)
            .map(|a| {
                json!({
                    "id": a.id,
                    "state": a.state.name(),
                    "motive": a.motive,
                    "requested_by_author": a.requested_by_author(),
                    "note": a.decision.as_ref().and_then(|d| d.reason.clone()),
                    "tx": a.tx,
                    "report": a.report.as_ref().and_then(|r| r.get("message")).cloned(),
                })
            })
            .collect();
        Value::Array(notices)
    }

    /// `approve(project, id, by)`: the change enters the normal way, once. Never on a closed trunk,
    /// and never decided by whoever made the change (its agent, session or responsible party).
    pub(crate) fn approve(
        &self,
        id: &str,
        by: &str,
        human: Option<&str>,
        caller: Option<&str>,
        answers_for: Option<&str>,
    ) -> Result<Value> {
        let claims = [Some(by), human, caller];
        let by = clean_by(by)?;
        let id = normalize_id(id)?;
        let turn = lock_for(format!("{}|{}|{id}", self.home.display(), self.name));
        let _turn = lock(&turn);
        let mut a = self.load_approval(&id)?;
        if a.state == ApprovalState::Landed {
            return Ok(self.decision_result(&a));
        }
        if a.state == ApprovalState::Rejected {
            return Err(JigError::invalid(
                tr!(es: "el cambio {id} fue rechazado; el autor puede traerlo de vuelta con jig reclaim y volver a entrarlo", en: "change {id} was rejected; its author can bring it back with jig reclaim and land it again"
                ),
            ));
        }
        // A trunk that closed while the change waited takes it no more.
        self.ensure_open()?;
        // Refused before the decision is recorded, so that the change stays pending.
        self.admit_writer()?;
        let base = self.store.read_manifest(&a.base)?;
        let photo = self.store.read_manifest(&a.photo)?;
        let changed = draft(&base, &photo);
        crate::writer::Writer::current().admit_paths(changed.iter().map(|c| &c.path))?;
        // A decision already taken (and being entered) is not judged again.
        if a.state != ApprovalState::Approved {
            refuse_own_change(&a, &claims, answers_for)?;
        }
        if a.state != ApprovalState::Approved {
            let event = if a.state == ApprovalState::Blocked {
                "reapproved"
            } else {
                "approved"
            };
            a.state = ApprovalState::Approved;
            a.decision = Some(Decision {
                by: by.clone(),
                human: human.map(str::to_string),
                time: now_ms(),
                reason: None,
            });
            a.report = None;
            a.push(event, &by, None);
            self.save_approval(&a)?;
            self.approvals_retry_later();
            self.emit(
                "approval_decided",
                json!({"id": a.id, "by": by, "decision": "approved", "folder": a.folder, "agent": a.agent}),
            );
        }
        self.enter_approved(&mut a)?;
        Ok(self.decision_result(&a))
    }

    fn decision_result(&self, a: &Approval) -> Value {
        json!({"id": a.id, "state": a.state.name(), "tx": a.tx, "report": a.report})
    }

    /// Sends an approved change through the lanes; records how it ended. `Busy` leaves it approved.
    fn enter_approved(&self, a: &mut Approval) -> Result<()> {
        let request_id = a.entry_request_id();
        if let Some(tx) = self.already_entered(&request_id, a) {
            a.state = ApprovalState::Landed;
            a.tx = Some(tx);
            a.landed_unix_ms = Some(now_ms());
            // Kept in the history of the approval.
            // lang:end
            a.push("landed", "jigd", Some("ya estaba en el tronco"));
            // lang:begin
            return self.save_approval(a);
        }
        let base = self.store.read_manifest(&a.base)?;
        let photo = self.store.read_manifest(&a.photo)?;
        let mine: BTreeSet<RelPath> = draft(&base, &photo).into_iter().map(|c| c.path).collect();
        let approver = a.decision.as_ref().map(|d| d.by.clone());
        let expect = a
            .expect
            .iter()
            .map(|(p, since)| Ok((RelPath::new(p)?, *since)))
            .collect::<Result<Vec<_>>>()?;
        let (reply, inbox) = channel();
        let job = Job {
            request_id,
            folder: a.folder.clone(),
            photo_hash: a.photo,
            base: std::sync::Arc::new(base),
            photo: std::sync::Arc::new(photo),
            base_tx: a.base_tx,
            mine,
            expect,
            motive: a.motive.clone(),
            task: a.task.clone(),
            author: Author {
                agent: a.agent.clone().unwrap_or_else(|| "agent".into()),
                model: a.model.clone(),
                human: a.author.clone().or_else(|| approver.clone()),
                responsible: a.responsible.clone(),
            },
            approved_by: approver,
            dossier: a.dossier.clone(),
            group: None,
            // A held `graft` without folder is judged against the tree it enters on.
            judge_exact: a.folder.is_empty() && a.dossier.graft.is_some(),
            writer: crate::writer::Writer::current(),
            lang: jig_types::lang::current(),
            enqueued: Instant::now(),
            reply,
        };
        match self.submit(job, &inbox) {
            Ok(Outcome::Landed(landed)) => {
                a.state = ApprovalState::Landed;
                a.tx = Some(landed.tx);
                a.report = None;
                a.landed_unix_ms = Some(now_ms());
                a.push("landed", "jigd", None);
                self.save_approval(a)
            }
            Ok(Outcome::Empty) => {
                a.state = ApprovalState::Landed;
                a.landed_unix_ms = Some(now_ms());
                // Kept in the history of the approval.
                // lang:end
                a.push("landed", "jigd", Some("el tronco ya tenía este contenido"));
                // lang:begin
                self.save_approval(a)
            }
            // Nothing was judged: the same approval enters it when asked again.
            Err(e) if matches!(e.code, ErrorCode::Busy | ErrorCode::Unauthenticated) => Err(e),
            Err(e) => {
                // An approved change that now clashes goes through the resolver when the project has
                // one on, like any other `land` (review: F3 and F5 were not connected).
                let clash = e.code == ErrorCode::Conflict && e.details["reason"] == "file_conflict";
                let mut e = e;
                if clash && let Some(resolved) = self.enter_approved_with_resolver(a) {
                    match resolved {
                        Ok(landed) => {
                            a.state = ApprovalState::Landed;
                            a.tx = landed["tx"].as_u64();
                            a.report = None;
                            a.landed_unix_ms = Some(now_ms());
                            // Kept in the history of the approval.
                            // lang:end
                            a.push("landed", "jigd", Some("el resolutor resolvió el choque"));
                            // lang:begin
                            return self.save_approval(a);
                        }
                        Err(again) => e = again,
                    }
                }
                a.state = ApprovalState::Blocked;
                let said = json!({
                    "code": e.code,
                    "message": e.message,
                    "details": e.details,
                });
                let mut said = said;
                crate::stored::report_to_spanish(&mut said);
                a.report = Some(crate::server::kept_error(said, &e));
                a.push(
                    "blocked",
                    "jigd",
                    Some(&crate::stored::to_spanish(&e.message)),
                );
                self.save_approval(a)
            }
        }
    }

    /// Brings an approved change that clashes into its (free) folder and lands it with the resolver in
    /// the loop. `None`: the resolver is off or the folder is not free (the change is then blocked as
    /// before); `Some(result)`: what the `land` came to.
    fn enter_approved_with_resolver(&self, a: &Approval) -> Option<Result<Value>> {
        // The resolver runs a command of the project.
        if !self.runs_commands() {
            return None;
        }
        // A folder `land` cannot carry the revert mark: a clashing revert stays blocked.
        if a.dossier.reverts.is_some() {
            return None;
        }
        let cfg = self.tip_config().ok()?;
        if !cfg.resolver.runs_on(crate::settings::ResolveOn::Land) {
            return None;
        }
        let held = self.store.read_manifest(&a.photo).ok()?;
        let request_id = a.entry_request_id();
        let by = a.decision.as_ref().map(|d| d.by.clone())?;
        // Any folder will do: the held photo is written into it, on the approval's own base.
        let started = self
            .start(&a.task, a.agent.as_deref(), a.model.as_deref())
            .ok()?;
        let folder = started["folder"].as_str()?.to_string();
        Some(self.with_folder(&folder, |ctx| {
            let from = ctx.scan()?.manifest;
            ctx.apply(&from, &held)?;
            ctx.card.base = a.base;
            ctx.card.base_tx = a.base_tx;
            ctx.save()?;
            ctx.preapproved = Some(by);
            let result = ctx.land_with_resolver(&request_id, &a.motive, true, false);
            ctx.preapproved = None;
            ctx.card.free();
            ctx.save()?;
            result
        }))
    }

    /// The `@N` of an earlier entry of this approval, when the trunk holds it.
    fn already_entered(&self, request_id: &str, a: &Approval) -> Option<u64> {
        let entry = ledger::lookup(&self.home, request_id).ok().flatten()?;
        if entry.op != "land" {
            return None;
        }
        let tx = entry.response.get("tx").and_then(Value::as_u64)?;
        let manifest = entry
            .response
            .get("manifest")
            .and_then(Value::as_str)
            .and_then(|h| Hash::from_hex(h).ok())?;
        let record = self.store.record(TxId(tx)).ok()?;
        (record.manifest == manifest && record.motive == a.motive).then_some(tx)
    }

    /// `reject(project, id, by, reason)`.
    pub(crate) fn reject(
        &self,
        id: &str,
        by: &str,
        human: Option<&str>,
        reason: &str,
    ) -> Result<Value> {
        let by = clean_by(by)?;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "rechazar necesita un motivo", en: "rejecting needs a reason").get(),
            ));
        }
        let id = normalize_id(id)?;
        let turn = lock_for(format!("{}|{}|{id}", self.home.display(), self.name));
        let _turn = lock(&turn);
        let mut a = self.load_approval(&id)?;
        match a.state {
            ApprovalState::Rejected => return Ok(self.decision_result(&a)),
            ApprovalState::Pending | ApprovalState::Blocked => {}
            other => {
                return Err(JigError::invalid(
                    tr!(es: "el cambio {id} está «{}»: ya no se puede rechazar", en: "change {id} is “{}”: it can no longer be rejected",
                        other.name()
                    ),
                ));
            }
        }
        a.state = ApprovalState::Rejected;
        a.decision = Some(Decision {
            by: by.clone(),
            human: human.map(str::to_string),
            time: now_ms(),
            reason: Some(reason.to_string()),
        });
        a.push("rejected", &by, Some(reason));
        self.save_approval(&a)?;
        self.emit(
            "approval_decided",
            json!({"id": a.id, "by": by, "decision": "rejected", "folder": a.folder, "agent": a.agent}),
        );
        Ok(self.decision_result(&a))
    }

    /// `approval_policy(project)`: the zones and sensitive commands of the tip's `[approval]` table, and
    /// the change they were read from.
    pub(crate) fn approval_policy_op(&self) -> Result<Value> {
        let (tip, _, cfg) = self.tip_state()?;
        let policy = cfg.approval;
        Ok(json!({
            "project": self.name,
            "enabled": policy.enabled(),
            "zones": policy.zones.iter().map(|z| json!({"name": z.name, "paths": z.paths})).collect::<Vec<_>>(),
            "sensitive_commands": policy.commands,
            "source": {"file": CONFIG_FILE, "tx": tip.0},
        }))
    }

    /// `zone_for(project, path)`: the zones of the tip's policy that cover `path`, with the pattern that
    /// matched; `held` says a change that touches it waits for a person (changes to `jig.toml` itself are judged by what they change, not by this path).
    pub(crate) fn zone_for_op(&self, path: &str) -> Result<Value> {
        let rel = RelPath::new(path.trim_start_matches("./"))?;
        let (tip, _, cfg) = self.tip_state()?;
        let policy = cfg.approval;
        let mut zones = Vec::new();
        for ((name, globs), setting) in policy.compiled()?.into_iter().zip(&policy.zones) {
            if globs.iter().any(|g| g.matches(rel.as_str())) {
                let rule: Vec<&String> = setting
                    .paths
                    .iter()
                    .zip(&globs)
                    .filter(|(_, g)| g.matches(rel.as_str()))
                    .map(|(p, _)| p)
                    .collect();
                zones.push(json!({"zone": name, "rule": rule}));
            }
        }
        Ok(json!({
            "project": self.name,
            "path": rel.as_str(),
            "zones": zones,
            "held": !zones.is_empty(),
            "source": {"file": CONFIG_FILE, "tx": tip.0},
        }))
    }

    /// The approval a change entered through, if any.
    pub(crate) fn approval_of_tx(&self, tx: u64) -> Option<Value> {
        self.list_approvals()
            .into_iter()
            .find(|a| a.tx == Some(tx))
            .map(|a| a.summary())
    }

    /// Whether some approved change is still to enter.
    pub(crate) fn has_approved_waiting(&self) -> bool {
        let approvals = self.list_approvals();
        approvals.iter().any(|a| a.state == ApprovalState::Approved)
    }

    /// Re-sends the approved changes a crash left half-way (each one enters once: same request id).
    pub(crate) fn redrive_approved(&self) -> usize {
        let mut redriven = 0;
        for a in self.list_approvals() {
            if a.state == ApprovalState::Approved {
                redriven += 1;
                let _ = self.approve(
                    &a.id,
                    a.decision.as_ref().map_or("jigd", |d| d.by.as_str()),
                    a.decision.as_ref().and_then(|d| d.human.as_deref()),
                    None,
                    None,
                );
            }
        }
        redriven
    }
}

pub(crate) struct NewApproval<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) folder: &'a str,
    pub(crate) agent: Option<&'a str>,
    pub(crate) model: Option<&'a str>,
    pub(crate) author: Option<&'a str>,
    pub(crate) responsible: Option<jig_types::Responsible>,
    pub(crate) task: &'a str,
    pub(crate) motive: &'a str,
    pub(crate) base_tx: u64,
    pub(crate) base: Hash,
    pub(crate) photo: Hash,
    pub(crate) reasons: Vec<Value>,
    pub(crate) mine: &'a [Change],
    pub(crate) expect: &'a [(RelPath, u64)],
    pub(crate) dossier: &'a Dossier,
    /// When the task of the folder that lands it began; `None` without a folder.
    pub(crate) task_started_ms: Option<u64>,
}

fn normalize_id(id: &str) -> Result<String> {
    let digits = id.trim().trim_start_matches(['A', 'a']);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) || digits.len() > 9 {
        return Err(JigError::invalid(
            tr!(es: "identificador de cambio inválido: «{id}» (se espera A<número>)", en: "invalid change id: “{id}” (expected A<number>)"
            ),
        ));
    }
    let n: u64 = digits.parse().map_err(|_| {
        JigError::invalid(
            tr!(es: "identificador de cambio inválido: «{id}»", en: "invalid change id: “{id}”"),
        )
    })?;
    Ok(format!("A{n}"))
}

/// `Err` when the decider is who made the change (P13). `claims` is every name the decider goes by
/// (`by`, `human`, `agent`); `answers_for` is the party answerable for the decider. An agent's name is
/// `session/subagent`: anything of the same session is the author too.
fn refuse_own_change(
    a: &Approval,
    claims: &[Option<&str>],
    answers_for: Option<&str>,
) -> Result<()> {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_lowercase()
    };
    let claims: Vec<String> = claims.iter().flatten().map(|c| norm(c)).collect();
    let agent = a.agent.as_deref().map(norm);
    let author = a.author.as_deref().map(norm);
    let own = claims.iter().any(|c| {
        Some(c) == author.as_ref()
            || agent
                .as_deref()
                .is_some_and(|x| crate::cuts::agent_root(c) == crate::cuts::agent_root(x))
    });
    if own {
        return Err(JigError::invalid(
            msg!(es: "nadie aprueba su propio cambio (ni el agente, ni su sesión, ni el autor declarado): lo decide otra identidad", en: "nobody approves their own change (not the agent, its session or the declared author): another identity decides it").get(),
        )
        .with_details(json!({"reason": "self_approval"})));
    }
    if let Some(theirs) = a.responsible.as_ref() {
        let id = norm(&theirs.id);
        if claims.contains(&id) || answers_for.is_some_and(|m| norm(m) == id) {
            return Err(JigError::invalid(tr!(es: "quien decide responde por el mismo responsable que el autor del cambio ({}): lo decide otra identidad", en: "whoever decides is answerable to the same responsible party as the change’s author ({}): another identity decides it",
                theirs.id
            ))
            .with_details(json!({"reason": "same_responsible", "responsible": theirs.id})));
        }
    }
    Ok(())
}

fn clean_by(by: &str) -> Result<String> {
    let cleaned: String = by
        .chars()
        .filter(|c| !c.is_control())
        .take(jig_types::limits::BY_MAX)
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return Err(JigError::invalid(
            msg!(es: "falta quién decide (by)", en: "missing who decides (by)").get(),
        ));
    }
    // Checked on what is kept: cutting it short may leave the daemon's name.
    if crate::caller::names_the_daemon(&cleaned) {
        return Err(crate::caller::reserved_name("by"));
    }
    Ok(cleaned)
}

impl FolderCtx<'_> {
    /// The gate of `land`: when the change must wait for a person, stores it and frees the folder.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hold_for_approval(
        &mut self,
        request_id: &str,
        motive: &str,
        photo: &Photo,
        base: &Manifest,
        mine: &[Change],
        expect: &[(RelPath, u64)],
        dossier: &Dossier,
    ) -> Result<Option<Value>> {
        if self.preapproved.is_some() {
            return Ok(None);
        }
        let extras = self.p.dossier.extras_for(&self.card.id).unwrap_or_default();
        let reasons = self.p.hold_reasons(
            base,
            &photo.manifest,
            mine,
            extras.review.as_deref(),
            motive,
        )?;
        if reasons.is_empty() {
            return Ok(None);
        }
        self.p.store.sync_blobs()?;
        let a = self.p.open_approval(NewApproval {
            request_id,
            folder: &self.card.id,
            agent: self.card.agent.as_deref(),
            model: self.card.model.as_deref(),
            author: extras.author.as_deref(),
            responsible: self.card.responsible.clone(),
            task: self.card.task.as_deref().unwrap_or(""),
            motive,
            base_tx: self.card.base_tx,
            base: self.card.base,
            photo: photo.hash,
            reasons,
            mine,
            expect,
            dossier,
            task_started_ms: self.card.task_started_ms,
        })?;
        let response = json!({
            "landed": false,
            "pending": true,
            "approval": a.id,
            "folder": self.card.id,
            "motive": a.motive,
            "reasons": a.reasons,
            "requested_by_author": a.requested_by_author(),
            "files": {"total": a.files_total, "changes": change_rows(&a), "cap": LIST_CAP},
            "released": true,
        });
        ledger::store(
            &self.p.home,
            request_id,
            &LedgerEntry {
                op: "land".into(),
                response: response.clone(),
                check: None,
            },
            true,
        )?;
        self.card.free();
        self.save()?;
        Ok(Some(response))
    }

    /// `reclaim(folder, id)`: brings a rejected or blocked change into this folder.
    pub(crate) fn reclaim(&mut self, caller: Option<&str>, id: &str) -> Result<Value> {
        self.check_owner(caller)?;
        self.require_busy()?;
        let id = normalize_id(id)?;
        let turn = lock_for(format!("{}|{}|{id}", self.p.home.display(), self.p.name));
        let _turn = lock(&turn);
        let mut a = self.p.load_approval(&id)?;
        if !matches!(a.state, ApprovalState::Rejected | ApprovalState::Blocked) {
            return Err(JigError::invalid(
                tr!(es: "el cambio {id} está «{}»: solo se trae uno rechazado o que no pudo entrar", en: "change {id} is “{}”: only a rejected one, or one that could not land, can be brought back",
                    a.state.name()
                ),
            ));
        }
        if let (Some(me), Some(author)) = (caller, a.agent.as_deref())
            && me != author
        {
            return Err(JigError::invalid(
                tr!(es: "el cambio {id} es de otro agente", en: "change {id} belongs to another agent"
                ),
            ));
        }
        let photo = self.photo("reclaim")?;
        let base = self.p.store.read_manifest(&a.base)?;
        let held = self.p.store.read_manifest(&a.photo)?;
        let cfg = self.p.tip_config()?;
        let kit = MergeKit::new(&self.p.store, &cfg)?;
        let merged = merge_files(&base, &photo.manifest, &held, &kit.merger());
        let applied = self.apply(&photo.manifest, &merged.merged)?;
        self.photo("reclaim")?;
        self.save()?;
        let at_ms = now_ms();
        a.reclaimed_unix_ms = Some(at_ms);
        a.reclaimed_into.push(Reclaimed {
            folder: self.card.id.clone(),
            at_ms,
        });
        a.push(
            "reclaimed",
            a.agent.clone().as_deref().unwrap_or("agent"),
            None,
        );
        self.p.save_approval(&a)?;
        let skipped: Vec<&str> = merged
            .conflicts
            .iter()
            .map(|c| c.path.as_str())
            .chain(applied.skipped_dirty.iter().map(RelPath::as_str))
            .collect();
        Ok(json!({
            "id": a.id,
            "motive": a.motive,
            "written": merged.taken_from_theirs.iter().map(RelPath::as_str).collect::<Vec<_>>(),
            "skipped": skipped,
        }))
    }
}

/// The part of a `pending` answer that describes the held change.
pub(crate) fn change_rows_of(a: &Approval) -> Value {
    json!({
        "approval": a.id,
        "folder": Value::Null,
        "motive": a.motive,
        "reasons": a.reasons,
        "requested_by_author": a.requested_by_author(),
        "files": {"total": a.files_total, "changes": change_rows(a), "cap": LIST_CAP},
    })
}

fn change_rows(a: &Approval) -> Vec<Value> {
    a.files
        .iter()
        .take(LIST_CAP)
        .map(|f| json!({"path": f.path, "op": f.op}))
        .collect()
}
// lang:end

#[cfg(test)]
mod idle_tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::server::Server;

    /// A thousand trunks with nothing approved must not wake the process.
    #[test]
    fn a_trunk_with_nothing_approved_sets_no_timer_to_retry() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        let home = dir.path().join("home");
        let server = Arc::new(Server::open(&home, &dir.path().join("work")).unwrap());
        server.start();
        let request = json!({"id": "1", "op": "import", "args": {"project": "p", "dir": source}});
        assert_eq!(server.handle_value(request)["ok"], true);
        let trunks = server.all_instances();
        let task = *trunks[0].ext.verify.approvals.get().expect("served");
        assert!(!crate::background::scheduled(task));
        server.shutdown();
    }
}
