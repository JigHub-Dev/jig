//! The conflict resolver in the server (contract F3 §A): when a `land` (or, if asked, a `sync`)
//! ends in a content conflict, a package is built in a folder of its own, the project's resolver
//! command runs in it, and what it leaves is **accepted only if it passes** the project's checks.

// lang:begin

use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use jig_core::{ConflictKind, FileConflict, diff, draft, merge_files};
use jig_resolver::{
    AttemptReport, ChangeInfo, CommandsInfo, DiffItem, ExecSpec, FileInput, PackageInput, SideInfo,
    SideInput, Verdict, default_test_globs, expand_files, has_conflict_marks, read_verdict,
    test_paths, write_package,
};
use jig_scan::{ApplyOptions, StatCache, add_versioned, apply_with, clone_tree, scan};
use jig_types::{Entry, EntryKind, ErrorCode, JigError, Manifest, RelPath, TxId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{MAX_FOLDERS, ProjectConfig};
use crate::project::{FolderCtx, Project};
use crate::rulemerge::MergeKit;
use crate::run::{ExecPermit, PID_DIR, RunSpec, reap_leftovers};
use crate::settings::{ResolveOn, ResolverSettings};
use crate::util::{Result, busy, conflict_kind, now_ms};
use crate::verify_copy::{COPY_TIMEOUT_FACTOR, INFRASTRUCTURE, copy_failure, in_copy_detail};

/// Where the packages live, inside the project's folders root.
const PACKAGES_DIR: &str = ".resolve";
/// The most trunk changes a package names for the trunk's side.
const THEIRS_CHANGES: usize = 8;
/// How many times a conflict with a member of the same batch is retried before the resolver looks at it.
const BATCH_RETRIES: u32 = 2;
/// How many times a conflict that vanished is retried before the `land` gives up.
const VANISHED_RETRIES: u32 = 3;

/// The resolvers running at once in one project (`max_parallel`), each with its own index.
#[derive(Debug, Default)]
pub(crate) struct ResolverRuntime {
    busy: Mutex<Vec<bool>>,
    freed: Condvar,
    /// The spend brake (review RB5).
    pub(crate) brake: crate::brake::BrakeRuntime,
}

/// A running resolver's place; frees it on drop.
pub(crate) struct Slot<'a> {
    runtime: &'a ResolverRuntime,
    pub(crate) index: usize,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut busy = self.runtime.busy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = busy.get_mut(self.index) {
            *flag = false;
        }
        self.runtime.freed.notify_one();
    }
}

impl ResolverRuntime {
    /// Waits (at most `wait`) until fewer than `max` resolvers run, and takes the lowest free place.
    pub(crate) fn acquire(&self, max: usize, wait: Duration) -> Option<Slot<'_>> {
        let deadline = Instant::now() + wait;
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if busy.len() < max {
                busy.resize(max, false);
            }
            if let Some(index) = busy.iter().take(max).position(|b| !*b) {
                busy[index] = true;
                return Some(Slot {
                    runtime: self,
                    index,
                });
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            busy = self
                .freed
                .wait_timeout(busy, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// What a resolved `land` remembers about its resolution (`resolver/notes/<folder>.json` in the store).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ResolutionNote {
    /// The resolved paths.
    pub paths: Vec<String>,
    /// Their content in the folder after the resolution (`None`: the path was deleted).
    pub hashes: BTreeMap<String, Option<String>>,
    /// The resolver command.
    pub resolver: String,
    /// The verdict (`resuelto`).
    pub verdict: String,
    /// The resolver's explanation.
    pub explanation: String,
    /// The trunk changes that clashed with the folder's.
    pub theirs: Vec<ChangeInfo>,
    /// The folder's own side.
    pub mine: ChangeInfo,
    /// The fingerprint of the clash (the brake's key).
    #[serde(default)]
    pub key: String,
    /// Which attempt did it.
    pub attempt: u32,
    /// How many attempts were allowed.
    pub max_attempts: u32,
    /// The tests that passed (side names or `project`).
    pub tests: Vec<String>,
    /// Milliseconds the resolver's command took.
    pub duration_ms: u64,
    /// Paths the resolver changed that were not conflicted.
    pub ignored_paths: Vec<String>,
    /// Milliseconds spent making the package (clone, merge, marks, first scan).
    #[serde(default)]
    pub package_ms: u64,
    /// Milliseconds spent accepting the result (scan, `check`, tests).
    #[serde(default)]
    pub accept_ms: u64,
    /// Whether `check` and the tests ran on a copy rebuilt from the stored tree.
    #[serde(default)]
    pub clean_copy: bool,
}

impl ResolutionNote {
    /// The line the transaction's motive gets (contract F3 §A.7).
    // The line is stored with the change: always the same words.
    // lang:end
    fn motive_line(&self) -> String {
        let at: Vec<String> = self
            .theirs
            .iter()
            .map(|c| match c.tx {
                Some(tx) => format!("@{tx} «{}» (agente {})", c.motive, c.agent),
                None => format!("«{}» (agente {})", c.motive, c.agent),
            })
            .collect();
        let explanation = if self.explanation.is_empty() {
            String::new()
        } else {
            format!(" {}", self.explanation)
        };
        format!(
            "[resuelto por el resolutor ({}): choque en {} con {}.{}]",
            self.resolver,
            self.paths.join(", "),
            at.join("; "),
            explanation
        )
    }

    fn response(&self) -> Value {
        // lang:begin
        json!({
            "attempts": self.attempt,
            "max_attempts": self.max_attempts,
            "paths": self.paths,
            "resolver": self.resolver,
            "verdict": self.verdict,
            "explanation": self.explanation,
            "theirs": self.theirs.iter().map(|c| json!({"tx": c.tx, "motive": c.motive, "agent": c.agent})).collect::<Vec<_>>(),
            "tests": self.tests,
            "duration_ms": self.duration_ms,
            "ignored_paths": self.ignored_paths,
            "package_ms": self.package_ms,
            "accept_ms": self.accept_ms,
            "clean_copy": self.clean_copy,
        })
    }
}

/// What one round of the resolver came to.
pub(crate) enum Round {
    /// Nothing for the resolver to do here (reason for the report).
    Skip(&'static str),
    /// Its result passed everything and is now in the folder.
    Accepted(AttemptReport),
    /// Its result was refused, or it gave up.
    Rejected(AttemptReport),
    /// The brake did not let the resolver run (review RB5).
    GaveUp {
        why: &'static str,
        last: Option<Value>,
        retry_after_s: Option<u64>,
    },
}

/// Removes a package folder when dropped unless told to keep it.
pub(crate) struct PackageDir {
    pub(crate) path: PathBuf,
    pub(crate) keep: bool,
}

impl Drop for PackageDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// The report of an attempt as it is written down.
fn kept(report: &AttemptReport) -> Value {
    let mut report = json!(report);
    crate::stored::report_to_spanish(&mut report);
    report
}

fn rejected(
    attempt: u32,
    reason: &str,
    detail: impl Into<String>,
    started: Instant,
    sandbox: &str,
) -> AttemptReport {
    AttemptReport {
        attempt,
        outcome: "rejected".into(),
        reason: reason.into(),
        detail: detail.into(),
        verdict: None,
        explanation: String::new(),
        duration_ms: started.elapsed().as_millis() as u64,
        ignored_paths: Vec::new(),
        sandbox: sandbox.into(),
        side: None,
        diag: None,
    }
}

/// Kinds of conflict a resolver can be given.
fn resolvable(c: &FileConflict) -> bool {
    // Which name a file keeps is for a person or the agent to say.
    c.rename.is_none()
        && matches!(
            c.kind,
            ConflictKind::ModifyModify
                | ConflictKind::AddAdd
                | ConflictKind::ModifyDelete
                | ConflictKind::DeleteModify
        )
        && [c.base, c.mine, c.theirs]
            .iter()
            .flatten()
            .all(|e| matches!(e.kind, EntryKind::File { .. }))
}

fn entry_text(project: &Project, entry: Option<Entry>) -> Option<Vec<u8>> {
    entry.and_then(|e| project.store.read(&e.hash).ok())
}

fn error_with_resolver(
    mut err: JigError,
    log: &[AttemptReport],
    max: u32,
    gave_up: &str,
) -> JigError {
    if log.is_empty() && gave_up == "disabled" {
        return err;
    }
    let report = json!({"attempts": log, "max_attempts": max, "gave_up": gave_up});
    match err.details.as_object_mut() {
        Some(map) => {
            map.insert("resolver".into(), report);
        }
        None => err.details = json!({"resolver": report}),
    }
    err
}

impl Project {
    /// Makes the package folder: the template cloned (and relocated), then brought to `target`. Without a
    /// template, `[commands] setup` runs on it, as in a new folder.
    pub(crate) fn build_tree(
        &self,
        dir: &Path,
        target: &Manifest,
        cfg: &ProjectConfig,
        env: &[(String, String)],
    ) -> Result<StatCache> {
        let _ = std::fs::remove_dir_all(dir);
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tip_manifest = self.store.tip_manifest()?.1;
        let template = self.template()?.filter(|t| t.is_dir());
        let setup = cfg.commands.setup.as_ref().filter(|_| template.is_none());
        match template {
            Some(template) => {
                clone_tree(&template, dir, &cfg.template_exclude()?)?;
                if let Some(cmd) = &cfg.commands.relocate {
                    let out = self.run_project_shell(&RunSpec {
                        permit: self.exec_permit()?,
                        command: cmd,
                        dir,
                        env,
                        passthrough: &cfg.commands.env_passthrough,
                        timeout: Some(cfg.relocate_timeout()),
                        pid_dir: None,
                        cancel: None,
                    })?;
                    if !out.success() {
                        return Err(JigError::internal(
                            tr!(es: "el comando relocate falló en el paquete: {}", en: "the relocate command failed in the package: {}",
                                out.output
                            ),
                        ));
                    }
                }
            }
            None => std::fs::create_dir_all(dir)?,
        }
        let mut cache = StatCache::new();
        // A working copy of the trunk: what enters it is judged by `[scan]`, not here.
        cache.set_lets_secrets(true);
        let mut now = scan(dir, &self.store, &mut cache)?.manifest;
        add_versioned(dir, &self.store, &cache, target, &mut now)?;
        let options = ApplyOptions {
            versioned: true,
            ..Default::default()
        };
        apply_with(dir, &now, target, &self.store, options)?;
        self.store.sync_blobs()?;
        write_package_ignore(dir, cfg, &tip_manifest)?;
        if let Some(cmd) = setup {
            let out = self.run_project_shell(&RunSpec {
                permit: self.exec_permit()?,
                command: cmd,
                dir,
                env,
                passthrough: &cfg.commands.env_passthrough,
                timeout: Some(cfg.setup_timeout()),
                pid_dir: None,
                cancel: None,
            })?;
            if !out.success() {
                return Err(JigError::internal(
                    tr!(es: "el comando setup falló en el paquete: {}", en: "the setup command failed in the package: {}",
                        out.output
                    ),
                ));
            }
            // Only what setup leaves in ignored paths stays: the rest goes back to the tree.
            let after = scan(dir, &self.store, &mut cache)?.manifest;
            apply_with(dir, &after, target, &self.store, ApplyOptions::default())?;
        }
        Ok(cache)
    }

    /// Where the packages of this project live.
    pub(crate) fn packages_dir(&self) -> PathBuf {
        self.scratch_root().join(PACKAGES_DIR)
    }

    /// Kills what a dead server left running in packages and removes them; returns how many groups died.
    pub(crate) fn reap_resolver_packages(&self) -> usize {
        let dir = self.packages_dir();
        let mut killed = 0;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                killed += reap_leftovers(&entry.path());
                // The kept result of a repair the server refused is what `jig repair @N --recheck` checks
                // again: it survives a restart (F12.1).
                if self.keeps_for_recheck(&entry.file_name().to_string_lossy()) {
                    continue;
                }
                if std::fs::remove_dir_all(entry.path()).is_err() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        killed
    }
}

/// How many times a `land` of a copy is regenerated and sent again while the trunk moves under it.
const REGEN_RETRIES: u32 = 3;

/// Whether the server refused a `land` only because it cannot regenerate these files.
fn needs_regeneration(e: &JigError) -> bool {
    e.code == ErrorCode::Unsupported
        && matches!(
            e.details["reason"].as_str(),
            Some("server_exec_off" | "host_only")
        )
        && e.details["paths"].is_array()
}

impl FolderCtx<'_> {
    /// The note lives in the server's store, never in the agent's folder: what the agent can write it
    /// can forge, and the note becomes a line of the trunk's record (review RB20).
    fn note_path(&self) -> PathBuf {
        self.p
            .store
            .dir()
            .join("resolver")
            .join("notes")
            .join(format!("{}.json", self.card.id))
    }

    /// The accepted resolution the folder still holds, if the folder's files are still exactly what
    /// it produced; a stale note is removed.
    fn live_note(&self, photo: &Manifest) -> Option<ResolutionNote> {
        let raw = std::fs::read(self.note_path()).ok()?;
        let note: ResolutionNote = serde_json::from_slice(&raw).ok()?;
        let holds = note.paths.iter().all(|p| {
            let have = RelPath::new(p)
                .ok()
                .and_then(|rel| photo.get(&rel).map(|e| e.hash.to_hex()));
            have == note.hashes.get(p).cloned().flatten()
        });
        if holds {
            Some(note)
        } else {
            let _ = std::fs::remove_file(self.note_path());
            None
        }
    }

    /// The motive a `land` records: the author's, plus the line about the resolution it holds.
    pub(crate) fn motive_with_note(
        &self,
        photo: &Manifest,
        motive: &str,
    ) -> (String, Option<ResolutionNote>) {
        match self.live_note(photo) {
            Some(note) => (format!("{motive}\n{}", note.motive_line()), Some(note)),
            None => (motive.to_string(), None),
        }
    }

    /// After the change entered as `tx`: keeps the record of the resolution and drops the note.
    pub(crate) fn finish_note(&self, tx: u64, note: &ResolutionNote, response: &mut Value) {
        response["resolved"] = note.response();
        let dir = self.p.store.dir().join("resolutions");
        let mut record = note.response();
        record["tx"] = json!(tx);
        record["mine"] =
            json!({"task": note.mine.task, "motive": note.mine.motive, "agent": note.mine.agent});
        let _ = std::fs::create_dir_all(&dir).and_then(|()| {
            std::fs::write(
                dir.join(format!("{tx}.json")),
                serde_json::to_vec_pretty(&record).unwrap_or_default(),
            )
        });
        let _ = std::fs::remove_file(self.note_path());
        if !note.key.is_empty() {
            self.p.brake_done(&note.key);
        }
    }

    /// Drops the note (the change it described is already in the trunk).
    pub(crate) fn drop_note(&self) {
        let _ = std::fs::remove_file(self.note_path());
    }

    /// `land` with the resolver in the loop (contract F3 §A.1).
    pub(crate) fn land_with_resolver(
        &mut self,
        request_id: &str,
        motive: &str,
        allow_mass_delete: bool,
        retry_resolver: bool,
    ) -> Result<Value> {
        let mut retry = retry_resolver;
        let mut log: Vec<AttemptReport> = Vec::new();
        let (mut batch_retries, mut vanished) = (0u32, 0u32);
        let (mut regen_retries, mut regenerated) = (0u32, Vec::new());
        loop {
            let err = match self.land_once(request_id, motive, allow_mass_delete) {
                // The server of a copy runs no command: the copy regenerates and sends it again.
                Err(e) if self.p.replica().is_some() && needs_regeneration(&e) => {
                    if !self.p.runs_commands() {
                        return Err(self.p.regenerate_hint(e));
                    }
                    if regen_retries == REGEN_RETRIES {
                        return Err(e);
                    }
                    regen_retries += 1;
                    regenerated = self.regenerate_for_land(&e)?;
                    continue;
                }
                Ok(mut done) if !regenerated.is_empty() => {
                    done["regenerated"] = json!(regenerated);
                    return Ok(done);
                }
                Err(e)
                    if e.code == ErrorCode::Conflict && e.details["reason"] == "file_conflict" =>
                {
                    e
                }
                Err(e) if !log.is_empty() => {
                    let max = self.p.tip_config().map_or(0, |c| c.resolver.max_attempts());
                    return Err(error_with_resolver(e, &log, max, "resolved_then_failed"));
                }
                other => return other,
            };
            let cfg = self.p.tip_config()?;
            let rs = &cfg.resolver;
            if !rs.runs_on(ResolveOn::Land) || !self.p.runs_commands() {
                return Err(err);
            }
            if err.details["batch"] == true && batch_retries < BATCH_RETRIES {
                batch_retries += 1;
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            let attempt = log.len() as u32 + 1;
            if attempt > rs.max_attempts() {
                return Err(error_with_resolver(
                    err,
                    &log,
                    rs.max_attempts(),
                    "attempts_exhausted",
                ));
            }
            let round = self.resolve_round(ResolveOn::Land, motive, attempt, &log, retry)?;
            retry = false;
            match round {
                Round::GaveUp {
                    why,
                    last,
                    retry_after_s,
                } => {
                    let mut e = error_with_resolver(err, &log, rs.max_attempts(), why);
                    e.details["resolver"]["last"] = last.unwrap_or(Value::Null);
                    e.details["resolver"]["retry_after_s"] = json!(retry_after_s);
                    e.details["resolver"]["budget"] =
                        self.p.brake_counters(rs, self.card.agent.as_deref());
                    return Err(e);
                }
                Round::Skip("no_conflict") if vanished < VANISHED_RETRIES => vanished += 1,
                Round::Skip(why) => {
                    return Err(error_with_resolver(err, &log, rs.max_attempts(), why));
                }
                Round::Accepted(report) => log.push(report),
                Round::Rejected(report) => {
                    let verdict = report.verdict.clone();
                    let infrastructure = report.reason == INFRASTRUCTURE;
                    log.push(report);
                    // Running the model again would not repair the server's side.
                    if infrastructure {
                        return Err(error_with_resolver(
                            err,
                            &log,
                            rs.max_attempts(),
                            INFRASTRUCTURE,
                        ));
                    }
                    if verdict.as_deref() == Some(Verdict::Contradictory.name()) {
                        return Err(error_with_resolver(
                            err,
                            &log,
                            rs.max_attempts(),
                            "contradictory",
                        ));
                    }
                }
            }
        }
    }

    /// `sync` with the resolver in the loop: what it resolves becomes the folder's draft.
    ///
    /// Returns the answer with the trunk photo of its last join, which the conflict marks must use.
    pub(crate) fn sync_with_resolver(&mut self) -> Result<(Value, crate::project::TipState)> {
        let mut snap = self.p.tip_state()?;
        if snap.2.resolver.runs_on(ResolveOn::Sync) && self.p.runs_commands() {
            self.p.require_trust(&snap.2)?;
        }
        let mut result = self.sync_at("sync", &snap)?;
        let mut log: Vec<AttemptReport> = Vec::new();
        loop {
            let has_conflicts = result["conflicts"]
                .as_array()
                .is_some_and(|c| !c.is_empty());
            let cfg = self.p.tip_config()?;
            let rs = &cfg.resolver;
            let attempt = log.len() as u32 + 1;
            if !has_conflicts || !rs.runs_on(ResolveOn::Sync) || attempt > rs.max_attempts() {
                break;
            }
            match self.resolve_round(ResolveOn::Sync, "(jig sync)", attempt, &log, false)? {
                Round::Skip(_) | Round::GaveUp { .. } => break,
                Round::Accepted(report) => {
                    log.push(report);
                    snap = self.p.tip_state()?;
                    result = self.sync_at("sync", &snap)?;
                }
                Round::Rejected(report) => {
                    let stop = report.verdict.as_deref() == Some(Verdict::Contradictory.name())
                        || report.reason == INFRASTRUCTURE;
                    log.push(report);
                    if stop {
                        break;
                    }
                }
            }
        }
        if !log.is_empty() {
            result["resolver"] = json!({"attempts": log});
            let held = self.scan()?.manifest;
            if let Some(note) = self.live_note(&held) {
                result["resolved"] = note.response();
            }
        }
        Ok((result, snap))
    }

    /// One try of the resolver on the folder's current conflict (contract F3 §A.1 to §A.6), behind the
    /// spend brake: a clash that was tried is not tried again, a failing one cools down, the budget
    /// of the project, the agent and the day is respected, and an accepted resolution is reused
    /// whatever else changed in the folder (review RB5).
    pub(crate) fn resolve_round(
        &mut self,
        op: ResolveOn,
        motive: &str,
        attempt: u32,
        previous: &[AttemptReport],
        retry: bool,
    ) -> Result<Round> {
        let (_, tip_manifest, cfg) = self.p.tip_state()?;
        let rs = cfg.resolver.clone();
        if !rs.runs_on(op) || !self.p.runs_commands() {
            return Ok(Round::Skip("disabled"));
        }
        self.p.require_trust(&cfg)?;
        self.drop_marks()?;
        let photo = self.photo("resolve")?;
        let base = self.base()?;
        let kit = MergeKit::new(&self.p.store, &cfg)?.following(self.p);
        let merged = merge_files(&base, &photo.manifest, &tip_manifest, &kit.merger());
        // A clash in a file the trunk renamed needs the folder's file moved first (`resolve` does).
        if merged.conflicts.iter().any(|c| {
            merged
                .moved
                .iter()
                .any(|m| m.folder_moves && m.to == c.path)
        }) {
            return Ok(Round::Skip("disabled_for_kind"));
        }
        if merged.conflicts.is_empty() {
            return Ok(Round::Skip("no_conflict"));
        }
        if !merged.conflicts.iter().all(resolvable) {
            return Ok(Round::Skip("disabled_for_kind"));
        }
        let agent = self.card.agent.clone().unwrap_or_else(|| "agent".into());
        let key = crate::brake::fingerprint(
            &rs,
            cfg.commands.check.as_deref(),
            cfg.commands.test.as_deref(),
            &merged.conflicts,
        );
        let project = self.p;
        let _share = project.brake_enter(&key);
        let reuse = match project.brake_check(&key, &rs, &agent, retry) {
            crate::brake::Gate::Go => {
                project.brake_charge(&key, &agent)?;
                None
            }
            crate::brake::Gate::Reuse(accepted) => Some(accepted),
            crate::brake::Gate::Stop {
                why,
                last,
                retry_after_s,
            } => {
                return Ok(Round::GaveUp {
                    why,
                    last,
                    retry_after_s,
                });
            }
        };
        let mut accepted_out: Option<crate::brake::AcceptedFiles> = None;
        let result = self.resolve_round_inner(
            &RoundArgs {
                motive,
                attempt,
                previous,
                key: &key,
                reuse: reuse.as_ref(),
            },
            &cfg,
            &RoundView {
                photo: &photo,
                base: &base,
                tip_manifest: &tip_manifest,
                merged: &merged,
            },
            &mut accepted_out,
        );
        self.log_round(&key, &agent, attempt, reuse.is_some(), &result);
        match &result {
            Ok(Round::Accepted(r)) => {
                let _ = project.brake_record(
                    &key,
                    "accepted",
                    r.verdict.as_deref(),
                    kept(r),
                    accepted_out,
                );
            }
            // A copy that could not be built is not a try of this clash.
            Ok(Round::Rejected(r)) if reuse.is_none() && r.reason != INFRASTRUCTURE => {
                let _ = project.brake_record(&key, &r.reason, r.verdict.as_deref(), kept(r), None);
            }
            Err(_) if accepted_out.is_some() => {
                // Accepted, but the folder changed before it could be written: keep what was paid for.
                let _ = project.brake_record(
                    &key,
                    "accepted",
                    Some("resuelto"),
                    json!({"outcome": "accepted_not_written"}),
                    accepted_out,
                );
            }
            _ => {}
        }
        result
    }

    /// One line of the activity log per round: what the board's resolver panel shows.
    fn log_round(
        &self,
        key: &str,
        agent: &str,
        attempt: u32,
        reused: bool,
        result: &Result<Round>,
    ) {
        let (outcome, reason, verdict, ms) = match result {
            Ok(Round::Accepted(r)) => (
                "accepted",
                r.reason.clone(),
                r.verdict.clone(),
                r.duration_ms,
            ),
            Ok(Round::Rejected(r)) => (
                "rejected",
                r.reason.clone(),
                r.verdict.clone(),
                r.duration_ms,
            ),
            Ok(Round::GaveUp { why, .. }) => ("gave_up", (*why).to_string(), None, 0),
            Ok(Round::Skip(why)) => ("skipped", (*why).to_string(), None, 0),
            Err(e) => ("error", e.message.chars().take(120).collect(), None, 0),
        };
        self.p.ext.event(json!({
            "event": "resolver",
            "project": self.p.name,
            "folder": self.card.id,
            "agent": agent,
            "clash": key.chars().take(12).collect::<String>(),
            "attempt": attempt,
            "outcome": outcome,
            "reason": reason,
            "verdict": verdict,
            "reused": reused,
            "ms": ms,
        }));
    }

    fn resolve_round_inner(
        &mut self,
        args: &RoundArgs<'_>,
        cfg: &ProjectConfig,
        view: &RoundView<'_>,
        accepted_out: &mut Option<crate::brake::AcceptedFiles>,
    ) -> Result<Round> {
        let RoundArgs {
            motive,
            attempt,
            previous,
            key,
            reuse,
        } = *args;
        let (photo, base, tip_manifest, merged) =
            (view.photo, view.base, view.tip_manifest, view.merged);
        let tip = self.p.store.tip();
        let rs = cfg.resolver.clone();
        let cfg = cfg.clone();
        let started = Instant::now();
        let wait = rs
            .timeout()
            .saturating_mul(2)
            .min(Duration::from_secs(3600));
        let Some(slot) = self.p.resolver.acquire(rs.max_parallel(), wait) else {
            return Ok(Round::Skip("resolvers_busy"));
        };
        let id = format!("{}-{}-{attempt}", self.card.id, now_ms());
        let mut dir = PackageDir {
            path: self.p.packages_dir().join(&id),
            keep: false,
        };
        let env = package_env(self.p, &cfg, &id, slot.index);
        let built = self.p.build_tree(&dir.path, &merged.merged, &cfg, &env);
        let mut cache = match built {
            Ok(cache) => cache,
            Err(e) => {
                return Ok(Round::Rejected(rejected(
                    attempt,
                    "package_failed",
                    e.message,
                    started,
                    "off",
                )));
            }
        };
        let globs = rs.test_globs().unwrap_or_else(default_test_globs);
        let package = self.package_input(&PackageArgs {
            id: &id,
            attempt,
            max_attempts: rs.max_attempts(),
            motive,
            tip,
            base,
            photo: &photo.manifest,
            tip_manifest,
            conflicts: &merged.conflicts,
            cfg: &cfg,
            globs: &globs,
            previous,
        })?;
        write_package(&dir.path, &package).map_err(JigError::from)?;
        self.p.set_secret_brakes(&mut cache, &[&merged.merged])?;
        let prepared = scan(&dir.path, &self.p.store, &mut cache)?.manifest;
        let package_ms = started.elapsed().as_millis() as u64;
        let rules_before = rule_files(&dir.path);
        let command = rs.command.clone().unwrap_or_default();
        let token_path = rs.auth_token_path();
        let token = match crate::auth::token_env(token_path.as_deref(), &self.p.home) {
            Ok(t) => t,
            Err(why) => {
                return Ok(Round::Rejected(rejected(
                    attempt,
                    "auth_token_file",
                    why,
                    started,
                    "off",
                )));
            }
        };
        // The resolver never learns where the server lives (review RB4): no `JIG_HOME`.
        let mut env_vars: Vec<(String, String)> = env
            .iter()
            .filter(|(k, _)| k != "JIG_HOME")
            .cloned()
            .collect();
        env_vars.extend(resolver_env(
            &dir.path,
            &id,
            attempt,
            &rs,
            &merged.conflicts,
        ));
        let mut writable = vec![dir.path.clone()];
        writable.extend(rs.sandbox_write_dirs());
        let mut deny_read = vec![self.p.home.clone()];
        if let Some(user) = std::env::var_os("HOME") {
            deny_read.extend(jig_resolver::credential_paths(Path::new(&user)));
        }
        let allow_read = jig_resolver::resolver_script_dirs(
            &self.p.home,
            std::env::var_os("HOME").as_deref().map(Path::new),
        );
        env_vars.extend(token);
        deny_read.extend(token_path);
        let deny_connect = [self.p.socket_path()];
        let outcome = if let Some(accepted) = reuse {
            // The same clash was accepted before: the model is not called again. The package gets the
            // accepted content and goes through the whole acceptance (check and tests) like any result.
            let mut target = prepared.clone();
            for (path, entry) in &accepted.files {
                let Ok(rel) = RelPath::new(path) else {
                    continue;
                };
                match entry {
                    Some(e) => target.entries.insert(rel, *e),
                    None => target.entries.remove(&rel),
                };
            }
            target.prune_dirs();
            apply_with(
                &dir.path,
                &prepared,
                &target,
                &self.p.store,
                ApplyOptions::default(),
            )?;
            jig_resolver::ExecOutcome {
                exit_code: 0,
                output: String::new(),
                duration_ms: 0,
                timed_out: false,
                sandbox: "reused",
            }
        } else {
            self.p
                .run_project_agent(&ExecSpec {
                    command: &command,
                    dir: &dir.path,
                    env: &env_vars,
                    passthrough: &rs.env_passthrough,
                    timeout: rs.timeout(),
                    writable: self
                        .p
                        .agent_sandbox(rs.sandbox())
                        .then_some(writable.as_slice()),
                    network: rs.network(),
                    deny_read: &deny_read,
                    allow_read: &allow_read,
                    deny_connect: &deny_connect,
                    deny_ports: &crate::project_exec::listening_ports(),
                    mark: rs.process_mark(),
                    pid_dir: Some(dir.path.join(".jig").join(PID_DIR)),
                })?
                .map_err(JigError::from)?
        };
        let sandbox = outcome.sandbox;
        let mut report = rejected(attempt, "", "", started, sandbox);
        if reuse.is_none() {
            let diag = jig_resolver::auth::RunDiag::of(
                &outcome,
                &dir.path.join(jig_resolver::CONFLICT_DIR).join("cost.json"),
            );
            report.diag = Some(diag);
        }
        let auth_failure = report.diag.as_ref().is_some_and(|d| d.auth_failure);
        let diag_line = report.diag.as_ref().map(|d| d.line()).unwrap_or_default();
        let tail = |s: &str| {
            s.chars()
                .rev()
                .take(1200)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>()
        };
        let read = match reuse {
            Some(accepted) => Ok(jig_resolver::VerdictFile {
                verdict: Verdict::Resolved,
                explanation: accepted.explanation.clone(),
            }),
            None => read_verdict(&dir.path),
        };
        if let Ok(v) = &read {
            report.verdict = Some(v.verdict.name().to_string());
            report.explanation = v.explanation.clone();
        }
        let refuse = |mut report: AttemptReport, reason: &str, detail: String| {
            report.reason = reason.into();
            report.detail = detail;
            report.duration_ms = started.elapsed().as_millis() as u64;
            report
        };
        if outcome.timed_out {
            dir.keep = rs.keep_failed.unwrap_or(false);
            return Ok(Round::Rejected(refuse(
                report,
                "timeout",
                tr!(es: "el resolutor superó el límite de {} s y se detuvo", en: "the resolver ran past the {} s limit and was stopped",
                    rs.timeout().as_secs()
                ),
            )));
        }
        let unusable = outcome.exit_code != 0
            || match &read {
                Err(_) => true,
                Ok(v) => v.verdict == Verdict::Cannot,
            };
        if unusable && auth_failure {
            dir.keep = rs.keep_failed.unwrap_or(false);
            return Ok(Round::Rejected(refuse(
                report,
                "auth",
                format!("{} ({diag_line})", jig_resolver::auth::AUTH_FAILURE_TEXT),
            )));
        }
        if outcome.exit_code != 0 {
            dir.keep = rs.keep_failed.unwrap_or(false);
            return Ok(Round::Rejected(refuse(
                report,
                "command_failed",
                tr!(es: "el comando terminó con código {} ({diag_line}): {}", en: "the command ended with code {} ({diag_line}): {}",
                    outcome.exit_code,
                    tail(&outcome.output)
                ),
            )));
        }
        let verdict = match read {
            Ok(v) => v,
            Err(why) => {
                dir.keep = rs.keep_failed.unwrap_or(false);
                return Ok(Round::Rejected(refuse(
                    report,
                    "no_verdict",
                    format!("{why} ({diag_line})"),
                )));
            }
        };
        match verdict.verdict {
            Verdict::Contradictory => {
                return Ok(Round::Rejected(refuse(
                    report,
                    "contradictory",
                    msg!(es: "el resolutor declara que las intenciones de los dos cambios se contradicen", en: "the resolver says the intentions of the two changes contradict each other").get()
                        .into(),
                )));
            }
            Verdict::Cannot => {
                return Ok(Round::Rejected(refuse(
                    report,
                    "cannot",
                    msg!(es: "el resolutor declara que no puede resolverlo", en: "the resolver says it cannot resolve it").get().into(),
                )));
            }
            Verdict::Resolved => {}
        }
        let accept_started = Instant::now();
        let permit = self.p.exec_permit()?;
        let judged = self.accept(AcceptArgs {
            permit,
            dir: &dir.path,
            cache: &mut cache,
            prepared: &prepared,
            conflicts: &merged.conflicts,
            cfg: &cfg,
            env: &env,
            package: &package,
            rules_before: &rules_before,
            model_ran: reuse.is_none(),
        });
        let accepted = match judged {
            Ok(a) => a,
            Err((reason, detail, side, ignored)) => {
                report.ignored_paths = ignored;
                report.side = side;
                dir.keep = rs.keep_failed.unwrap_or(false);
                return Ok(Round::Rejected(refuse(report, reason, detail)));
            }
        };
        *accepted_out = Some(crate::brake::AcceptedFiles {
            files: accepted
                .files
                .iter()
                .map(|(p, e)| (p.as_str().to_string(), *e))
                .collect(),
            explanation: verdict.explanation.clone(),
            resolver: command.clone(),
        });
        // Accepted: the folder takes the resolved files as if its author had edited them and run
        // `jig resolve` (the base of those paths becomes the trunk's entry).
        let mut after = photo.manifest.clone();
        let mut new_base = base.clone();
        for (path, entry) in &accepted.files {
            match entry {
                Some(e) => after.entries.insert(path.clone(), *e),
                None => after.entries.remove(path),
            };
            match tip_manifest.get(path) {
                Some(e) => new_base.entries.insert(path.clone(), *e),
                None => new_base.entries.remove(path),
            };
        }
        after.prune_dirs();
        new_base.prune_dirs();
        if let Err(e) = new_base.validate() {
            return Ok(Round::Rejected(refuse(report, "package_failed", e.message)));
        }
        let (mine_change, theirs_changes) = (
            package.mine.info.changes[0].clone(),
            package.theirs.info.changes.clone(),
        );
        let note = ResolutionNote {
            paths: accepted
                .files
                .iter()
                .map(|(p, _)| p.as_str().to_string())
                .collect(),
            hashes: accepted
                .files
                .iter()
                .map(|(p, e)| (p.as_str().to_string(), e.map(|e| e.hash.to_hex())))
                .collect(),
            resolver: command.clone(),
            key: key.to_string(),
            verdict: verdict.verdict.name().to_string(),
            explanation: verdict.explanation.clone(),
            theirs: theirs_changes,
            mine: mine_change,
            attempt,
            max_attempts: rs.max_attempts(),
            tests: accepted.tests.clone(),
            duration_ms: outcome.duration_ms,
            ignored_paths: accepted.ignored.clone(),
            package_ms,
            accept_ms: accept_started.elapsed().as_millis() as u64,
            clean_copy: accepted.clean_copy,
        };
        let note_path = self.note_path();
        std::fs::create_dir_all(note_path.parent().unwrap_or(Path::new(".")))?;
        jig_fs::write_atomic(
            &note_path,
            &serde_json::to_vec_pretty(&note)?,
            jig_fs::WriteOptions::default(),
        )?;
        let written =
            self.rebase_apply(&photo.manifest, &after, &new_base, TxId(self.card.base_tx))?;
        if !written.skipped_dirty.is_empty() || !written.skipped_ignored.is_empty() {
            let _ = std::fs::remove_file(&note_path);
            return Err(busy(
                msg!(es: "no se pudo escribir la resolución en la carpeta (cambió mientras tanto); vuelve a intentarlo", en: "the resolution could not be written to the folder (it changed in the meantime); try again").get(),
            ));
        }
        report.outcome = "accepted".into();
        report.ignored_paths = accepted.ignored;
        report.duration_ms = started.elapsed().as_millis() as u64;
        Ok(Round::Accepted(report))
    }

    /// Everything the package is made of, from the folder's, the trunk's and the conflict's data.
    fn package_input(&self, a: &PackageArgs<'_>) -> Result<PackageInput> {
        let rs = &a.cfg.resolver;
        let conflict_paths: BTreeSet<&RelPath> = a.conflicts.iter().map(|c| &c.path).collect();
        // The trunk's side: the latest changes after the folder's base that touched a conflicted path.
        let first = (self.card.base_tx + 1).max(1);
        let mut theirs_changes: Vec<ChangeInfo> = Vec::new();
        let mut theirs_paths: BTreeSet<String> = BTreeSet::new();
        if first <= a.tip.0 {
            for record in self.p.store.records(first..=a.tip.0)?.iter().rev() {
                if theirs_changes.len() >= THEIRS_CHANGES {
                    break;
                }
                if record
                    .changes
                    .iter()
                    .any(|c| conflict_paths.contains(&c.path))
                {
                    let (notes, links) = self.p.package_card(record);
                    theirs_changes.push(ChangeInfo {
                        tx: Some(record.id.0),
                        agent: record.author.agent.clone(),
                        task: record.task.clone(),
                        motive: record.motive.clone(),
                        notes,
                        links,
                    });
                    theirs_paths.extend(record.changes.iter().map(|c| c.path.as_str().to_string()));
                }
            }
        }
        let mine_draft = draft(a.base, a.photo);
        let mine_paths: Vec<&str> = mine_draft.iter().map(|c| c.path.as_str()).collect();
        let mine_tests = test_paths(mine_paths.iter().copied(), a.globs);
        let theirs_tests = test_paths(theirs_paths.iter().map(String::as_str), a.globs);
        let diff_items = |tests: &[String], now: &Manifest| -> Vec<DiffItem> {
            tests
                .iter()
                .filter_map(|p| RelPath::new(p).ok())
                .map(|rel| DiffItem {
                    path: rel.as_str().to_string(),
                    old: entry_text(self.p, a.base.get(&rel).copied()),
                    new: entry_text(self.p, now.get(&rel).copied()),
                })
                .collect()
        };
        let (agent, task) = (
            self.card.agent.clone().unwrap_or_else(|| "agent".into()),
            self.card.task.clone().unwrap_or_default(),
        );
        let declared = self.p.dossier.extras_for(&self.card.id).unwrap_or_default();
        let mine_change = ChangeInfo {
            tx: None,
            agent: agent.clone(),
            task: task.clone(),
            motive: a.motive.to_string(),
            notes: declared
                .notes
                .as_deref()
                .map(crate::dossier::clip_notes)
                .filter(|t| !t.is_empty()),
            links: declared
                .links
                .iter()
                .map(|(k, to)| format!("{k} @{to}"))
                .collect(),
        };
        let latest = theirs_changes.first().cloned();
        let files = a
            .conflicts
            .iter()
            .map(|c| FileInput {
                path: c.path.as_str().to_string(),
                kind: conflict_kind(c.kind).to_string(),
                rule: c
                    .detail
                    .as_ref()
                    .map_or("file", |d| d.rule.as_str())
                    .to_string(),
                base: entry_text(self.p, c.base),
                mine: entry_text(self.p, c.mine),
                theirs: entry_text(self.p, c.theirs),
                keys: c
                    .detail
                    .as_ref()
                    .map(|d| d.keys.clone())
                    .unwrap_or_default(),
                note: c.detail.as_ref().and_then(|d| d.note.clone()),
            })
            .collect();
        Ok(PackageInput {
            project: self.p.name.clone(),
            package_id: a.id.to_string(),
            attempt: a.attempt,
            max_attempts: a.max_attempts,
            base_tx: self.card.base_tx,
            tip_tx: a.tip.0,
            mine: SideInput {
                info: SideInfo {
                    folder: Some(self.card.id.clone()),
                    agent,
                    task,
                    motive: a.motive.to_string(),
                    changes: vec![mine_change],
                    tests: mine_tests.clone(),
                    diff: String::new(),
                },
                extra_diffs: diff_items(&mine_tests, a.photo),
            },
            theirs: SideInput {
                info: SideInfo {
                    folder: None,
                    // A name the resolver receives.
                    // lang:end
                    agent: latest.as_ref().map_or("tronco".into(), |c| c.agent.clone()),
                    // lang:begin
                    task: latest.as_ref().map_or(String::new(), |c| c.task.clone()),
                    motive: latest.as_ref().map_or(String::new(), |c| c.motive.clone()),
                    changes: theirs_changes,
                    tests: theirs_tests.clone(),
                    diff: String::new(),
                },
                extra_diffs: diff_items(&theirs_tests, a.tip_manifest),
            },
            files,
            commands: CommandsInfo {
                check: a.cfg.commands.check.clone(),
                test: a.cfg.commands.test.clone(),
                side_test: rs.side_test.clone(),
            },
            previous: a.previous.to_vec(),
        })
    }

    /// The acceptance (contract F3 §A.6) of what the resolver left in the package.
    ///
    /// `Err((reason, detail, side, ignored))` refuses it.
    fn accept(&self, a: AcceptArgs<'_>) -> std::result::Result<Accepted, Refusal> {
        let rs = &a.cfg.resolver;
        let fail = |reason: &'static str, detail: String| -> Refusal {
            (reason, detail, None, Vec::new())
        };
        let after = scan(a.dir, &self.p.store, &mut *a.cache)
            .map_err(|e| {
                fail(
                    "package_failed",
                    tr!(es: "no se pudo leer el paquete: {}", en: "the package could not be read: {}", e.message),
                )
            })?
            .manifest;
        // 0. The files that tell the scan what to ignore are the resolver's to leave alone: a changed
        // `.ignore` could hide from every check below what it did (review RB6).
        let rules_now = rule_files(a.dir);
        if &rules_now != a.rules_before {
            let changed: Vec<&str> = rules_now
                .keys()
                .chain(a.rules_before.keys())
                .filter(|k| rules_now.get(*k) != a.rules_before.get(*k))
                .map(String::as_str)
                .collect();
            return Err(fail(
                "package_failed",
                tr!(es: "el resolutor cambió archivos de reglas de ignorar: {}", en: "the resolver changed ignore rule files: {}",
                    changed.join(", ")
                ),
            ));
        }
        // 1. Only the conflicted paths are taken; every other change is ignored and undone.
        let conflict_set: BTreeSet<&RelPath> = a.conflicts.iter().map(|c| &c.path).collect();
        let mut ignored: Vec<String> = Vec::new();
        let mut expected = after.clone();
        for change in diff(a.prepared, &after) {
            if conflict_set.contains(&change.path) {
                continue;
            }
            ignored.push(change.path.as_str().to_string());
            match a.prepared.get(&change.path) {
                Some(e) => expected.entries.insert(change.path.clone(), *e),
                None => expected.entries.remove(&change.path),
            };
        }
        if !ignored.is_empty() {
            let undone = apply_with(
                a.dir,
                &after,
                &expected,
                &self.p.store,
                ApplyOptions::default(),
            )
            .map_err(|e| {
                fail(
                    "package_failed",
                    tr!(es: "no se pudo deshacer lo ignorado: {}", en: "what was ignored could not be undone: {}", e.message),
                )
            })?;
            // A path the undo skipped is still what the resolver left: nothing that is not checked enters.
            if !undone.skipped_dirty.is_empty() || !undone.skipped_ignored.is_empty() {
                let left: Vec<&str> = undone
                    .skipped_dirty
                    .iter()
                    .chain(&undone.skipped_ignored)
                    .map(RelPath::as_str)
                    .collect();
                return Err(fail(
                    "package_failed",
                    tr!(es: "no se pudo deshacer del todo lo ignorado: {}", en: "what was ignored could not be fully undone: {}",
                        left.join(", ")
                    ),
                ));
            }
            // And the whole tree that enters (the photo) is exactly what the checks will see.
            let again = scan(a.dir, &self.p.store, &mut *a.cache)
                .map_err(|e| {
                    fail(
                        "package_failed",
                        tr!(es: "no se pudo releer el paquete: {}", en: "the package could not be read again: {}", e.message),
                    )
                })?
                .manifest;
            if let Some(change) = diff(&expected, &again).first() {
                return Err(fail(
                    "package_failed",
                    tr!(es: "el paquete no quedó como se esperaba en {}", en: "the package did not end up as expected at {}", change.path),
                ));
            }
        }
        let refuse = |reason: &'static str, detail: String, side: Option<String>| -> Refusal {
            (reason, detail, side, ignored.clone())
        };
        // 2. The conflicted files: no marks, and nothing deleted that both sides kept.
        let mut files = Vec::new();
        let mut marked = Vec::new();
        for c in a.conflicts {
            let entry = after.get(&c.path).copied();
            files.push((c.path.clone(), entry));
            match entry {
                None if c.mine.is_some() && c.theirs.is_some() => {
                    return Err(refuse(
                        "missing_path",
                        tr!(es: "{} fue borrado, y ninguno de los dos cambios lo borra", en: "{} was deleted, and neither change deletes it",
                            c.path
                        ),
                        None,
                    ));
                }
                None => {}
                Some(e) => {
                    // A conflicted path comes back as a regular file, like every version it came from:
                    // never a symbolic link (it would enter the trunk and every folder), never a change
                    // of the executable bit that neither side made (review RB7).
                    let EntryKind::File { executable } = e.kind else {
                        return Err(refuse(
                            "not_a_file",
                            tr!(es: "{} dejó de ser un archivo regular (enlace simbólico u otro)", en: "{} is no longer a regular file (a symlink or something else)",
                                c.path
                            ),
                            None,
                        ));
                    };
                    let allowed = [c.mine, c.theirs, c.base].into_iter().flatten().any(
                        |v| matches!(v.kind, EntryKind::File { executable: x } if x == executable),
                    );
                    if !allowed {
                        return Err(refuse(
                            "mode_changed",
                            tr!(es: "{} cambió su bit de ejecución sin que ningún lado lo hiciera", en: "{} changed its executable bit without either side doing so",
                                c.path
                            ),
                            None,
                        ));
                    }
                    let bytes = self.p.store.read(&e.hash).unwrap_or_default();
                    let originals: Vec<Vec<u8>> = [c.base, c.mine, c.theirs]
                        .into_iter()
                        .flatten()
                        .filter_map(|o| self.p.store.read(&o.hash).ok())
                        .collect();
                    let refs: Vec<&[u8]> = originals.iter().map(Vec::as_slice).collect();
                    if !bytes[..bytes.len().min(8192)].contains(&0)
                        && has_conflict_marks(&bytes, &refs)
                    {
                        marked.push(c.path.as_str().to_string());
                    }
                }
            }
        }
        if !marked.is_empty() {
            return Err(refuse(
                "markers",
                tr!(es: "quedaron marcas de choque en: {}", en: "clash markers were left in: {}", marked.join(", ")),
                None,
            ));
        }
        // 3. `check` of the trunk over the resulting tree; after a resolver run, on a fresh copy of it, so
        // only the stored tree is used (D91).
        let runs_something = a.cfg.commands.check.is_some()
            || a.cfg.commands.test.is_some()
            || rs.side_test.is_some();
        let mut copy = if a.model_ran && rs.verify_on_copy() && runs_something {
            Some(
                self.p
                    .verify_copy(a.dir, &expected, a.cfg, a.env)
                    .map_err(|e| refuse(INFRASTRUCTURE, copy_failure(&e.message), None))?,
            )
        } else {
            None
        };
        let copied = copy.is_some();
        let slack = if copied { COPY_TIMEOUT_FACTOR } else { 1 };
        let said = |detail: String| {
            if copied {
                in_copy_detail(&detail, rs.keep_failed.unwrap_or(false))
            } else {
                detail
            }
        };
        let (run_dir, run_cache) = match &mut copy {
            Some(c) => (c.dir.path.as_path(), &mut c.cache),
            None => (a.dir, &mut *a.cache),
        };
        if let Some(check) = &a.cfg.commands.check {
            let out = self
                .p
                .run_project_shell(&RunSpec {
                    permit: a.permit,
                    command: check,
                    dir: run_dir,
                    env: a.env,
                    passthrough: &a.cfg.commands.env_passthrough,
                    timeout: Some(a.cfg.check_timeout().saturating_mul(slack)),
                    pid_dir: Some(run_dir.join(".jig").join(PID_DIR)),
                    cancel: None,
                })
                .map_err(|e| refuse("package_failed", e.message, None))?;
            if !out.success() {
                return Err(refuse(
                    "check_failed",
                    said(command_detail(check, &out)),
                    None,
                ));
            }
        }
        // 4. The tests of the two changes.
        let present = |tests: &[String]| -> Vec<String> {
            tests
                .iter()
                .filter(|t| RelPath::new(t).is_ok_and(|r| expected.get(&r).is_some()))
                .cloned()
                .collect()
        };
        let (mine_tests, theirs_tests) = (
            present(&a.package.mine.info.tests),
            present(&a.package.theirs.info.tests),
        );
        let limit = rs.test_timeout_s.map_or_else(
            || Duration::from_secs(a.cfg.test_timeout_s()),
            Duration::from_secs,
        );
        let mut runs: Vec<(String, String)> = Vec::new();
        match (
            &rs.side_test,
            mine_tests.is_empty() || theirs_tests.is_empty(),
        ) {
            (Some(template), false) => {
                runs.push(("theirs".into(), expand_files(template, &theirs_tests)));
                runs.push(("mine".into(), expand_files(template, &mine_tests)));
            }
            _ => match &a.cfg.commands.test {
                Some(test) => runs.push(("project".into(), test.clone())),
                None if rs.allow_untested.unwrap_or(false) => {}
                None => {
                    return Err(refuse(
                        "no_tests",
                        msg!(es: "ninguna prueba verifica la resolución: define [commands] test o [resolver] side_test", en: "no test verifies the resolution: set [commands] test or [resolver] side_test").get().into(),
                        None,
                    ));
                }
            },
        }
        let mut passed = Vec::new();
        for (side, command) in &runs {
            let out = self
                .p
                .run_project_shell(&RunSpec {
                    permit: a.permit,
                    command,
                    dir: run_dir,
                    env: a.env,
                    passthrough: &a.cfg.commands.env_passthrough,
                    timeout: Some(limit.saturating_mul(slack)),
                    pid_dir: Some(run_dir.join(".jig").join(PID_DIR)),
                    cancel: None,
                })
                .map_err(|e| refuse("package_failed", e.message, None))?;
            if !out.success() {
                return Err(refuse(
                    "tests_failed",
                    said(
                        tr!(es: "fallaron las pruebas del lado {side}: {}", en: "the tests of side {side} failed: {}",
                            command_detail(command, &out)
                        ),
                    ),
                    Some(side.clone()),
                ));
            }
            passed.push(side.clone());
        }
        // What was tested is what enters: the checks and tests must not have touched the files taken.
        let settled = scan(run_dir, &self.p.store, run_cache)
            .map_err(|e| refuse("package_failed", e.message, None))?
            .manifest;
        for (path, entry) in &files {
            if settled.get(path).copied() != *entry {
                return Err(refuse(
                    "changed_during_tests",
                    said(
                        tr!(es: "{path} cambió mientras corrían el check o las pruebas", en: "{path} changed while the check or the tests were running"
                        ),
                    ),
                    None,
                ));
            }
        }
        Ok(Accepted {
            files,
            tests: passed,
            ignored,
            clean_copy: copied,
        })
    }
}

/// Directories the rule-file walk does not enter (build output and dependencies).
const WALK_SKIP: [&str; 5] = [".jig", "target", "node_modules", ".venv", ".git"];

/// Every rule file (`.gitignore`, `.ignore`, `.jigignore`) of the package with the hash of its content.
pub(crate) fn rule_files(dir: &Path) -> BTreeMap<String, jig_types::Hash> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, jig_types::Hash>, depth: usize) {
        let Ok(entries) = std::fs::read_dir(at) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                if depth < 12 && !WALK_SKIP.contains(&name.as_str()) {
                    walk(root, &path, out, depth + 1);
                }
            } else if jig_scan::RULE_FILES.contains(&name.as_str()) {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                // A link is read through by the scan's rules: record where it points as well.
                let bytes = std::fs::read(&path).unwrap_or_default();
                out.insert(rel, jig_types::Hash::of(&bytes));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out, 0);
    out
}

/// `(reason, detail, side, ignored paths)` of a refused resolution.
type Refusal = (&'static str, String, Option<String>, Vec<String>);

struct Accepted {
    files: Vec<(RelPath, Option<Entry>)>,
    tests: Vec<String>,
    ignored: Vec<String>,
    clean_copy: bool,
}

/// What a round is told besides the folder.
#[derive(Clone, Copy)]
struct RoundArgs<'a> {
    motive: &'a str,
    attempt: u32,
    previous: &'a [AttemptReport],
    key: &'a str,
    reuse: Option<&'a crate::brake::AcceptedFiles>,
}

/// What the round looks at: the folder's photo, its base, the trunk and their merge.
struct RoundView<'a> {
    photo: &'a crate::project::Photo,
    base: &'a Manifest,
    tip_manifest: &'a Manifest,
    merged: &'a jig_core::MergeResult,
}

struct PackageArgs<'a> {
    id: &'a str,
    attempt: u32,
    max_attempts: u32,
    motive: &'a str,
    tip: TxId,
    base: &'a Manifest,
    photo: &'a Manifest,
    tip_manifest: &'a Manifest,
    conflicts: &'a [FileConflict],
    cfg: &'a ProjectConfig,
    globs: &'a [jig_core::Glob],
    previous: &'a [AttemptReport],
}

struct AcceptArgs<'a> {
    permit: ExecPermit,
    dir: &'a Path,
    cache: &'a mut StatCache,
    prepared: &'a Manifest,
    conflicts: &'a [FileConflict],
    cfg: &'a ProjectConfig,
    env: &'a [(String, String)],
    package: &'a PackageInput,
    /// The rule files (`.ignore`, ...) the package had before the resolver ran.
    rules_before: &'a BTreeMap<String, jig_types::Hash>,
    /// Whether the resolver ran in `dir` (a reused result did not).
    model_ran: bool,
}

// Kept in the record of a repair: always the same words.
// lang:end
pub(crate) fn command_detail(command: &str, out: &crate::run::CommandOutcome) -> String {
    let how = if out.timed_out {
        "superó su plazo".to_string()
    } else {
        format!("terminó con código {}", out.exit_code)
    };
    let tail: String = out
        // lang:begin
        .output
        .chars()
        .rev()
        .take(800)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("`{command}` {how}: {tail}")
}

/// The variables of the package's own commands (`check`, tests, `relocate`).
pub(crate) fn package_env(
    project: &Project,
    cfg: &ProjectConfig,
    id: &str,
    index: usize,
) -> Vec<(String, String)> {
    let slot = MAX_FOLDERS.saturating_sub(index as u32);
    vec![
        ("JIG_PROJECT".into(), project.base_name().to_string()),
        ("JIG_FOLDER".into(), id.to_string()),
        ("JIG_SLOT".into(), slot.to_string()),
        ("JIG_PORT_BASE".into(), cfg.port_base(slot).to_string()),
        (
            "JIG_HOME".into(),
            project.home.to_string_lossy().into_owned(),
        ),
        ("GOFLAGS".into(), "-trimpath".into()),
    ]
}

/// The variables only the resolver's command gets (contract F3 §A.4).
fn resolver_env(
    dir: &Path,
    id: &str,
    attempt: u32,
    rs: &ResolverSettings,
    conflicts: &[FileConflict],
) -> Vec<(String, String)> {
    let cdir = dir.join(jig_resolver::CONFLICT_DIR);
    let paths: Vec<&str> = conflicts.iter().map(|c| c.path.as_str()).collect();
    vec![
        ("JIG_RESOLVER".into(), "1".into()),
        (
            "JIG_CONFLICT_DIR".into(),
            cdir.to_string_lossy().into_owned(),
        ),
        (
            "JIG_CONFLICT_JSON".into(),
            cdir.join("conflict.json").to_string_lossy().into_owned(),
        ),
        (
            "JIG_VERDICT_FILE".into(),
            cdir.join("verdict.json").to_string_lossy().into_owned(),
        ),
        ("JIG_RESOLVER_ATTEMPT".into(), attempt.to_string()),
        (
            "JIG_RESOLVER_MAX_ATTEMPTS".into(),
            rs.max_attempts().to_string(),
        ),
        ("JIG_RESOLVE_PATHS".into(), paths.join("\n")),
        ("JIG_PACKAGE_ID".into(), id.to_string()),
        (
            "TMPDIR".into(),
            dir.join(".jig").join("tmp").to_string_lossy().into_owned(),
        ),
    ]
}

/// Writes the generated `.ignore` of a package (like a folder's) unless the project tracks one, so
/// what the project's commands leave in the package (build output) is not mistaken for the resolver's work.
pub(crate) fn write_package_ignore(dir: &Path, cfg: &ProjectConfig, tip: &Manifest) -> Result<()> {
    let path = dir.join(".ignore");
    let name = RelPath::new(".ignore")?;
    if std::fs::symlink_metadata(&path).is_ok() || tip.get(&name).is_some() {
        return Ok(());
    }
    std::fs::write(&path, package_ignore_text(cfg, tip)?)?;
    Ok(())
}

/// What [`write_package_ignore`] writes for the trunk `tip` (a recheck needs it to know what a kept package's
/// generated `.ignore` was before the repairer ran).
// A file jig writes and compares.
// lang:end
pub(crate) fn package_ignore_text(cfg: &ProjectConfig, tip: &Manifest) -> Result<String> {
    let mut text = String::from("# Generado por jig; no entra al tronco.\n/.ignore\n");
    // lang:begin
    for excluded in cfg.template_exclude()? {
        if !tip.entries.keys().any(|p| p.starts_with(&excluded)) {
            text.push_str(&format!("/{}\n", excluded.as_str()));
        }
    }
    Ok(text)
}
// lang:end
