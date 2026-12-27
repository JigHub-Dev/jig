//! Content merge in the server: the rule merger over the project's store, regeneration of
//! generated files and the conflict reports (contract F2 §A.5 to §A.7).

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use jig_core::{
    Blobs, ConflictHunk, ContentMerge, ContentMerger, FileConflict, MergeNote, RegenRequest,
    Renumbered, Rule, RuleMerger, RuleSet, SequenceOutcome, diff, merge_files,
};
use jig_store::Store;
use jig_types::{Entry, ErrorCode, Hash, JigError, Manifest, RelPath};
use serde_json::{Value, json};

use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::project::{FolderCtx, Project};
use crate::util::{Result, conflict_kind};

/// The refusal of a change that needs files regenerated where the server runs no command; `off` is
/// why (`Project::exec_off`).
pub(crate) fn no_regeneration(off: &str, requests: &[RegenRequest]) -> JigError {
    let why = if off == "host_only" {
        msg!(es: "este jigd solo aloja (host_only)", en: "this jigd only hosts (host_only)").get()
    } else {
        msg!(
            es: "este jigd no ejecuta comandos de este proyecto (server_exec; lo permite quien administra con `jig project server-exec <proyecto> on`)",
            en: "this jigd does not run this project's commands (server_exec; the administrator allows it with `jig project server-exec <project> on`)"
        ).get()
    };
    let paths: Vec<&str> = requests.iter().map(|r| r.path.as_str()).collect();
    // The command is left out: the project wrote it, and an agent told to run it would go around
    // the person's approval.
    JigError::new(
        ErrorCode::Unsupported,
        tr!(
                es: "hay que regenerar {} y {why}: la regla regenerate del proyecto no corrió. Su orden viene del servidor, no la corras por tu cuenta: haz jig sync (quedan como choque: jig resolve) y pide a tu persona que la revise en jig.toml (en un clon se aprueba con `jig trust --hash <huella>`), o regenera tú esos archivos; después jig land",
                en: "{} must be regenerated and {why}: the project's regenerate rule did not run. Its command comes from the server, do not run it on your own: run jig sync (they stay as a clash: jig resolve) and ask your person to review it in jig.toml (in a clone it is approved with `jig trust --hash <fingerprint>`), or regenerate those files yourself; then jig land",
            paths.join(", ")
        ),
    )
    .with_details(json!({"reason": off, "paths": paths}))
}

/// What is said when undoing `@of` needs files regenerated and this server runs no command: whoever
/// wants it undone does it in a copy, where the regeneration can run.
pub(crate) fn revert_by_hand(of: u64, requests: &[RegenRequest]) -> String {
    let paths: Vec<&str> = requests.iter().map(|r| r.path.as_str()).collect();
    tr!(
            es: "deshacer @{of} pide regenerar {paths} y este servidor no ejecuta comandos del proyecto. Hazlo en tu copia: jig start, deja los archivos de @{of} como estaban antes (jig show @{of} los lista; jig cat @{before} <ruta>), regenera {paths} y jig land",
            en: "undoing @{of} requires regenerating {paths} and this server does not run the project's commands. Do it in your copy: jig start, put the files of @{of} back as they were before (jig show @{of} lists them; jig cat @{before} <path>), regenerate {paths} and jig land",
        paths = paths.join(", "),
        before = of.saturating_sub(1),
    )
}

/// How many of the latest trunk records are searched for the change that touched a conflicted path.
const RECENT_RECORDS: u64 = 2000;
/// Report limits (contract F2 §A.7).
const MAX_HUNKS: usize = 8;
const MAX_LINES: usize = 12;
const MAX_LINE_BYTES: usize = 240;

/// The configuration to merge `draft` (made over `base`) under: the trunk's, without the `regenerate`
/// rules the draft removes or changes. Their command (or the script it calls) may be gone with the draft,
/// and a command the draft introduces never runs before it has entered.
pub(crate) fn draft_config(
    store: &Store,
    base: &Manifest,
    draft: &Manifest,
    tip: &Manifest,
    cfg: &ProjectConfig,
) -> Result<ProjectConfig> {
    let path = RelPath::new(CONFIG_FILE)?;
    if base.get(&path) == draft.get(&path) {
        return Ok(cfg.clone());
    }
    let only = |m: &Manifest| {
        let mut one = Manifest::new();
        if let Some(entry) = m.get(&path) {
            one.insert(path.clone(), *entry);
        }
        one
    };
    let kit = MergeKit::new(store, cfg)?;
    let merged = merge_files(&only(base), &only(draft), &only(tip), &kit.merger());
    let wanted = if merged.conflicts.is_empty() {
        ProjectConfig::from_manifest(store, &merged.merged)
    } else {
        ProjectConfig::from_manifest(store, draft)
    };
    // An unreadable jig.toml is refused when it tries to enter; here the trunk's stays.
    let Ok(wanted) = wanted else {
        return Ok(cfg.clone());
    };
    let mut out = cfg.clone();
    out.merge.rules.retain(|rule| {
        rule.rule != "regenerate"
            || wanted.merge.rules.iter().any(|other| {
                other.rule == rule.rule
                    && other.command == rule.command
                    && other.paths == rule.paths
            })
    });
    Ok(out)
}

/// The store seen as the blob storage the merge rules read and write.
pub(crate) struct StoreBlobs<'a>(pub &'a Store);

impl Blobs for StoreBlobs<'_> {
    fn read(&self, hash: &Hash) -> Option<Vec<u8>> {
        self.0.read(hash).ok()
    }

    fn put(&self, bytes: &[u8]) -> Option<Hash> {
        self.0.put_bytes(bytes).ok()
    }
}

/// The rules of one configuration bound to the store: build once per operation, borrow a merger.
pub(crate) struct MergeKit<'a> {
    rules: RuleSet,
    blobs: StoreBlobs<'a>,
    by_hand: bool,
}

/// The rules, for a folder where no command may run: a generated file changed on both sides is then
/// an ordinary conflict, never one side dropped for a regeneration that will not happen.
pub(crate) struct KitMerger<'a> {
    rules: RuleMerger<'a>,
    by_hand: bool,
}

impl ContentMerger for KitMerger<'_> {
    fn merge(
        &self,
        path: &RelPath,
        base: Option<&Entry>,
        mine: Option<&Entry>,
        theirs: Option<&Entry>,
    ) -> ContentMerge {
        match self.rules.merge(path, base, mine, theirs) {
            ContentMerge::Regenerate { .. } if self.by_hand => ContentMerge::NoMerge,
            other => other,
        }
    }

    fn after_merge(
        &self,
        base: &Manifest,
        mine: &Manifest,
        theirs: &Manifest,
        merged: &mut BTreeMap<RelPath, Entry>,
    ) -> SequenceOutcome {
        self.rules.after_merge(base, mine, theirs, merged)
    }
}

impl<'a> MergeKit<'a> {
    /// The merge rules of `cfg` over `store`.
    pub fn new(store: &'a Store, cfg: &ProjectConfig) -> Result<Self> {
        Ok(MergeKit {
            rules: cfg.rule_set()?,
            blobs: StoreBlobs(store),
            by_hand: false,
        })
    }

    /// With `true`, `regenerate` rules decline instead of asking for a command.
    pub fn by_hand(mut self, by_hand: bool) -> Self {
        self.by_hand = by_hand;
        self
    }

    /// The merger to pass to `merge_files`, `land_plan` and `sync_plan`.
    pub fn merger(&self) -> KitMerger<'_> {
        KitMerger {
            rules: RuleMerger::new(&self.rules, &self.blobs),
            by_hand: self.by_hand,
        }
    }
}

fn clip(line: &str) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line.to_string();
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

fn side(span: jig_core::Span, lines: &[String]) -> Value {
    json!({
        "start": span.start,
        "count": span.count,
        "lines": lines.iter().take(MAX_LINES).map(|l| clip(l)).collect::<Vec<_>>(),
        "lines_more": lines.len().saturating_sub(MAX_LINES),
    })
}

fn hunk_json(h: &ConflictHunk) -> Value {
    json!({
        "base": {"start": h.base.start, "count": h.base.count},
        "mine": side(h.mine, &h.mine_lines),
        "theirs": side(h.theirs, &h.theirs_lines),
    })
}

impl Project {
    /// For each path, the latest trunk change after `base_tx` that touched it: `{tx, motive, agent, task}`.
    fn trunk_changes_of(&self, base_tx: u64, paths: &HashSet<&RelPath>) -> HashMap<RelPath, Value> {
        let mut found = HashMap::new();
        let tip = self.store.tip().0;
        let first = (base_tx + 1).max(tip.saturating_sub(RECENT_RECORDS)).max(1);
        if paths.is_empty() || first > tip {
            return found;
        }
        let records = self.store.records(first..=tip).unwrap_or_default();
        for record in records.iter().rev() {
            for change in &record.changes {
                if paths.contains(&change.path) && !found.contains_key(&change.path) {
                    found.insert(
                        change.path.clone(),
                        json!({
                            "tx": record.id.0,
                            "motive": record.motive,
                            "agent": record.author.agent,
                            "task": record.task,
                            "note": self.note_brief(record.id.0),
                        }),
                    );
                }
            }
            if found.len() == paths.len() {
                break;
            }
        }
        found
    }

    /// The conflict reports of contract F2 §A.7; `base_tx` is the trunk version the folder started from.
    pub(crate) fn conflict_list(&self, base_tx: u64, conflicts: &[FileConflict]) -> Value {
        let paths: HashSet<&RelPath> = conflicts.iter().map(|c| &c.path).collect();
        let changes = self.trunk_changes_of(base_tx, &paths);
        Value::Array(
            conflicts
                .iter()
                .map(|c| {
                    let detail = c.detail.as_ref();
                    let hunks = detail.map(|d| d.hunks.as_slice()).unwrap_or(&[]);
                    json!({
                        "path": c.path.as_str(),
                        "kind": conflict_kind(c.kind),
                        "rule": detail.map_or("file", |d| d.rule.as_str()),
                        "fallback": detail.and_then(|d| d.fallback.clone()),
                        "hunks": hunks.iter().take(MAX_HUNKS).map(hunk_json).collect::<Vec<_>>(),
                        "hunks_more": hunks.len().saturating_sub(MAX_HUNKS),
                        "keys": detail.map(|d| d.keys.clone()).unwrap_or_default(),
                        "note": detail.and_then(|d| d.note.clone()),
                        "theirs_change": changes.get(&c.path).cloned().unwrap_or(Value::Null),
                    })
                })
                .collect(),
        )
    }
}

/// `[{path, rule}]` of the paths a rule combined.
pub(crate) fn joined_list(notes: &[MergeNote]) -> Value {
    Value::Array(
        notes
            .iter()
            .map(|n| json!({"path": n.path.as_str(), "rule": n.rule}))
            .collect(),
    )
}

/// `[{from, to}]` of the migrations renumbered.
pub(crate) fn renumbered_list(renamed: &[Renumbered]) -> Value {
    Value::Array(
        renamed
            .iter()
            .map(|r| json!({"from": r.from.as_str(), "to": r.to.as_str()}))
            .collect(),
    )
}

/// Whether `path` is an output of one of `commands`: the rule that wins for it names that command.
fn produced_by(rules: &RuleSet, path: &RelPath, commands: &HashSet<&str>) -> bool {
    matches!(
        rules.by_path(path.as_str()),
        Some(Rule::Regenerate(Some(command))) if commands.contains(command.as_str())
    )
}

impl FolderCtx<'_> {
    /// For a folder of the server (batch, verifier), before regenerating: removes the files under the
    /// patterns of the rules that `tree` does not hold. They are outputs of an older version left
    /// behind; a command that rewrote one of them as it was would look as if it had produced nothing.
    /// Never for an agent's folder, where such a file is the agent's own.
    pub(crate) fn drop_stale_outputs(
        &mut self,
        cfg: &ProjectConfig,
        requests: &[RegenRequest],
        tree: &Manifest,
    ) -> Result<()> {
        if requests.is_empty() {
            return Ok(());
        }
        let rules = cfg.rule_set()?;
        let commands: HashSet<&str> = requests.iter().map(|r| r.command.as_str()).collect();
        let found = self.scan()?.manifest;
        for path in found.entries.keys() {
            if tree.get(path).is_some() || !produced_by(&rules, path, &commands) {
                continue;
            }
            let target = self.path().join(path.as_str());
            if std::fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir()) {
                std::fs::remove_file(&target)?;
            }
        }
        Ok(())
    }

    /// Runs the regeneration commands of `requests` in the folder (each distinct command once) and
    /// reads back everything they produced inside the patterns of their rules (contract F2 §A.6):
    /// the conflicted paths, and every file a command created, changed or deleted there. A manifest
    /// that names files with a hash in their name is no use without them. Returns each path with its
    /// new entry (`None` when the command left it absent), sorted by path.
    pub(crate) fn regenerate(
        &mut self,
        cfg: &ProjectConfig,
        requests: &[RegenRequest],
    ) -> Result<Vec<(RelPath, Option<Entry>)>> {
        if let Some(off) = self.p.exec_off() {
            return Err(no_regeneration(off, requests));
        }
        let limit = cfg.regenerate_timeout();
        let rules = cfg.rule_set()?;
        let before = self.scan()?.manifest;
        let mut done: HashSet<&str> = HashSet::new();
        for request in requests {
            if !done.insert(request.command.as_str()) {
                continue;
            }
            let out = self.run(&request.command, cfg, Some(limit))?;
            if out.success() {
                continue;
            }
            let message = if out.timed_out {
                tr!(
                        es: "el comando de regeneración superó el límite de {} s y se detuvo",
                        en: "the regenerate command went over the {} s limit and was stopped",
                    limit.as_secs()
                )
            } else {
                tr!(
                        es: "el comando de regeneración falló con código {}",
                        en: "the regenerate command failed with code {}",
                    out.exit_code
                )
            };
            let paths: Vec<&str> = requests
                .iter()
                .filter(|r| r.command == request.command)
                .map(|r| r.path.as_str())
                .collect();
            return Err(
                JigError::new(ErrorCode::CheckFailed, message).with_details(json!({
                    "reason": "regenerate_failed",
                    "command": request.command,
                    "paths": paths,
                    "exit_code": out.exit_code,
                    "timed_out": out.timed_out,
                    "output": out.output,
                })),
            );
        }
        let after = self.scan()?.manifest;
        let mut paths: BTreeSet<RelPath> = requests.iter().map(|r| r.path.clone()).collect();
        for change in diff(&before, &after) {
            if produced_by(&rules, &change.path, &done) {
                paths.insert(change.path);
            }
        }
        Ok(paths
            .into_iter()
            .map(|path| {
                let entry = after.get(&path).copied();
                (path, entry)
            })
            .collect())
    }
}
