//! F11: one attempt of a repair: the package the repairer receives, its launch (the resolver's launcher,
//! sandbox and quota), the acceptance the server does itself, and the landing through the normal `land`.
//! Contract `docs/F11-CONTRATO.md` §3 to §5.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jig_core::{Glob, diff};
use jig_heal::{Failure, Format, expand_rerun, redo_change, resolve_file};
use jig_resolver::repair::{
    REPAIR_DIR, REPAIR_SCHEMA, RepairAttemptInfo, RepairChange, RepairCommands, RepairFailure,
    RepairInput, RepairLocation, RepairPackage, RepairTest, name_tokens, skip_markers_added,
    write_repair_package,
};
use jig_resolver::unidiff::unified_diff;
use jig_resolver::{ExecSpec, Verdict, default_test_globs, read_verdict_at};
use jig_scan::{StatCache, scan};
use jig_types::{Change, ChangeOp, ErrorCode, JigError, Manifest, RelPath, TxId};
use serde_json::{Value, json};

use crate::affected::{Ask, Picked, pick, zone_exports};
use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::project::Project;
use crate::repair::{AttemptLog, CheckLog, DETAIL_KEEP, Job, JobRecord, REPAIR_AGENT, Trigger};
use crate::resolve::{PackageDir, command_detail, package_env, rule_files};
use crate::rulemerge::MergeKit;
use crate::run::{ExecPermit, PID_DIR, RunSpec};
use crate::util::{Result, now_ms};
use crate::verify::state::clip;
use crate::verify::{failure_from_json, failure_json};
use crate::verify_copy::{COPY_TIMEOUT_FACTOR, INFRASTRUCTURE, copy_failure, in_copy_detail};

/// The most of the change's diff the package carries, per file and in all.
const DIFF_FILE_MAX: usize = 200_000;
const DIFF_TOTAL_MAX: usize = 1_500_000;
/// Files read looking for where a failing test is defined.
const TOKEN_FILES_MAX: usize = 4000;
const TOKEN_FILE_BYTES: u64 = 512 * 1024;
/// The longest command a check log keeps.
const CHECK_COMMAND_KEEP: usize = 600;
/// The end of the output of a command that failed, kept in the check's note.
const CHECK_NOTE_KEEP: usize = 1200;

mod recheck;
#[cfg(test)]
pub(crate) use recheck::recheckable;

/// What to do after an attempt.
enum Step {
    /// The repair entered the trunk as this change.
    Entered(u64),
    /// It is ready and waits for a person (`[approval]`).
    Held,
    /// Rejected, but another attempt may do better.
    Retry,
    /// Rejected for good.
    Stop,
}

struct Attempted {
    log: AttemptLog,
    step: Step,
}

/// A result the server refused.
struct Reject {
    reason: &'static str,
    detail: String,
    checks: Vec<CheckLog>,
}

impl Reject {
    fn new(reason: &'static str, detail: impl Into<String>) -> Reject {
        Reject {
            reason,
            detail: detail.into(),
            checks: Vec::new(),
        }
    }
}

/// What the server knows about the failure that got a change reverted.
struct Inputs {
    report: Option<Value>,
    failure: Option<Failure>,
    /// The command that repeats what failed, and whether it is narrow (`narrow`) or the battery (`full`).
    rerun: String,
    rerun_scope: &'static str,
}

/// Builds the log of an attempt (outcome, reason, detail, verdict, explanation, checks).
type LogFn<'a> =
    &'a dyn Fn(&str, &str, String, Option<String>, String, Vec<CheckLog>) -> AttemptLog;

/// What entering an accepted result needs.
struct Enter<'a> {
    job: &'a Job,
    original: &'a jig_types::TxRecord,
    /// The trunk the result was made on.
    package_tip: &'a Manifest,
    accepted: &'a Accepted,
    cfg: &'a ProjectConfig,
    attempt: u32,
    max_attempts: u32,
    command: &'a str,
    verdict_name: Option<String>,
    explanation: String,
    rerun: &'a str,
    rerun_scope: &'a str,
    failure: Option<&'a Failure>,
    protected: &'a Protected,
    /// The transaction of `package_tip`.
    package_tip_tx: u64,
    started: Instant,
    /// Whether the package stays when the result does not enter.
    keep: bool,
    dir: &'a mut PackageDir,
    log: LogFn<'a>,
    cost_usd: Option<f64>,
    /// The attempt a recheck re-examines.
    recheck_of: Option<u32>,
}

/// Test files the repair may not delete or disable, and where each failing test is defined.
#[derive(Default)]
struct Protected {
    /// Paths of files that hold a failing test.
    files: Vec<String>,
    /// Each name token of the failing tests with the files that contain it.
    tokens: BTreeMap<String, Vec<String>>,
}

/// What the acceptance needs to know.
struct Accept<'a> {
    permit: ExecPermit,
    dir: &'a Path,
    cfg: &'a ProjectConfig,
    env: &'a [(String, String)],
    prepared: &'a Manifest,
    tip_manifest: &'a Manifest,
    tip_tx: u64,
    rules_before: &'a BTreeMap<String, jig_types::Hash>,
    change_paths: &'a BTreeSet<String>,
    protected: &'a Protected,
    globs: &'a [Glob],
    rerun: &'a str,
    check: Option<&'a str>,
    /// What every time limit is multiplied by (more in a copy).
    slack: u32,
}

struct Accepted {
    tree: Manifest,
    checks: Vec<CheckLog>,
    /// Protected files the repair edited (allowed, but said).
    touched_tests: Vec<String>,
    clean_copy: bool,
}

fn is_rule_file(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        ".ignore" | ".gitignore" | ".jigignore"
    )
}

fn tail(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    chars[chars.len() - max..].iter().collect()
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

impl Project {
    /// Runs the repair of a reverted change to its end; the job record says how it ended.
    pub(crate) fn run_repair(&self, job: &Job) {
        let mut rec = self
            .load_job(job.of)
            .unwrap_or_else(|| JobRecord::new(job.of, job.revert_tx, job.trigger));
        rec.status = "running".into();
        rec.started_ms = Some(now_ms());
        rec.ended_ms = None;
        rec.reason.clear();
        rec.detail.clear();
        let _ = self.save_job(&rec);
        self.repair_event(json!({"phase": "start", "of": job.of, "revert_tx": job.revert_tx, "trigger": job.trigger.name()}));
        let ran = if job.recheck {
            self.recheck_loop(job, &mut rec)
        } else {
            self.repair_loop(job, &mut rec)
        };
        if let Err(e) = ran {
            rec.status = "failed".into();
            rec.reason = "internal".into();
            rec.detail = clip(&e.message, DETAIL_KEEP);
        }
        rec.ended_ms = Some(now_ms());
        let _ = self.save_job(&rec);
        self.repair_event(json!({
            "phase": rec.status, "of": job.of, "tx": rec.tx, "reason": rec.reason,
            "attempts": rec.attempts.len(),
        }));
        // A repair that entered is a new tip the verifier has not seen.
        self.verify_notify();
    }

    fn repair_event(&self, mut event: Value) {
        event["event"] = json!("repair");
        event["project"] = json!(self.name);
        self.ext.event(event);
    }

    fn repair_loop(&self, job: &Job, rec: &mut JobRecord) -> Result<()> {
        let cfg = self.tip_config()?;
        let max = cfg.repair.max_attempts();
        rec.max_attempts = max;
        rec.command = cfg.repair.command(&cfg.resolver).unwrap_or_default();
        if job.trigger == Trigger::Auto && !cfg.repair.enabled() {
            rec.status = "skipped".into();
            rec.reason = "disabled".into();
            rec.detail = "[repair] se apagó antes de empezar".into();
            return Ok(());
        }
        let mut previous: Vec<RepairAttemptInfo> = Vec::new();
        for attempt in 1..=max {
            rec.attempt = attempt;
            rec.status = "running".into();
            self.save_job(rec)?;
            let Attempted { log, step } = self.repair_attempt(job, attempt, max, &previous)?;
            previous.push(RepairAttemptInfo {
                attempt,
                outcome: log.outcome.clone(),
                reason: log.reason.clone(),
                detail: log.detail.clone(),
                verdict: log.verdict.clone(),
                explanation: log.explanation.clone(),
            });
            rec.attempts.push(log.clone());
            match step {
                Step::Entered(tx) => {
                    rec.status = "entered".into();
                    rec.tx = Some(tx);
                    rec.clean_copy = self.repair_used_clean_copy(tx);
                    return Ok(());
                }
                Step::Held => {
                    rec.status = "held".into();
                    return Ok(());
                }
                Step::Retry if attempt < max => {}
                Step::Retry | Step::Stop => {
                    rec.status = "failed".into();
                    rec.reason = log.reason;
                    rec.detail = log.detail;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// The report of the reversion of `of`, its structured failure and the command that repeats only
    /// that (the same for an attempt and for a recheck). `Err` says why nothing can repeat the tests.
    fn repair_inputs(
        &self,
        revert_tx: u64,
        of: u64,
        cfg: &ProjectConfig,
    ) -> std::result::Result<Inputs, String> {
        let report = self.verifier_report(revert_tx, of).ok().flatten();
        let format = cfg
            .verify
            .failure_format
            .as_deref()
            .and_then(|f| Format::parse(f).ok());
        let labels: Vec<String> = report
            .as_ref()
            .and_then(|r| r["tests"].as_array())
            .map(|t| {
                t.iter()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        // A report written before F11 has no structured failure: it is read again from the output it kept.
        let failure: Option<Failure> = report
            .as_ref()
            .and_then(|r| r.get("failure"))
            .map(failure_from_json)
            .filter(|f| !f.is_empty())
            .or_else(|| {
                let output = report.as_ref()?["output_tail"].as_str()?;
                let parsed = jig_heal::parse_failure(format.as_ref()?, output);
                Some(failure_from_json(&failure_json(&parsed, &labels))).filter(|f| !f.is_empty())
            });
        let full = cfg
            .verify
            .command
            .clone()
            .or_else(|| cfg.commands.test.clone());
        let narrow = match (&failure, &cfg.verify.rerun, &format) {
            (Some(f), Some(t), Some(fmt)) => expand_rerun(t, f, fmt),
            _ => None,
        };
        let (rerun, rerun_scope) = match (narrow, full) {
            (Some(c), _) => (c, "narrow"),
            (None, Some(c)) => (c, "full"),
            (None, None) => {
                return Err(
                    "ni [verify] rerun ni [commands] test: no hay con qué repetir las pruebas"
                        .into(),
                );
            }
        };
        Ok(Inputs {
            report,
            failure,
            rerun,
            rerun_scope,
        })
    }

    /// One attempt: package, repairer, acceptance, landing.
    fn repair_attempt(
        &self,
        job: &Job,
        attempt: u32,
        max_attempts: u32,
        previous: &[RepairAttemptInfo],
    ) -> Result<Attempted> {
        let started = Instant::now();
        let started_ms = now_ms();
        let diag_slot: std::cell::RefCell<Option<jig_resolver::auth::RunDiag>> =
            std::cell::RefCell::new(None);
        let log = |outcome: &str,
                   reason: &str,
                   detail: String,
                   verdict: Option<String>,
                   explanation: String,
                   checks: Vec<CheckLog>| AttemptLog {
            attempt,
            outcome: outcome.into(),
            reason: reason.into(),
            detail: clip(&detail, DETAIL_KEEP),
            verdict,
            explanation,
            duration_ms: started.elapsed().as_millis() as u64,
            started_ms,
            checks,
            diag: diag_slot.borrow().clone(),
            recheck_of: None,
        };
        let stop = |reason: &str, detail: String| Attempted {
            log: log("rejected", reason, detail, None, String::new(), Vec::new()),
            step: Step::Stop,
        };
        let (tip, tip_manifest, cfg) = self.tip_state()?;
        let rs = &cfg.repair;
        let Some(command) = rs.command(&cfg.resolver) else {
            return Ok(stop("no_command", "no hay comando de reparación".into()));
        };
        // The model's token (if the project keeps one in a file) is read here, by the server, and never
        // enters a package, a record or a message (contract F12 §4).
        let token_path = rs.auth_token_path(&cfg.resolver);
        let token = match crate::auth::token_env(token_path.as_deref(), &self.home) {
            Ok(t) => t,
            Err(why) => return Ok(stop("auth_token_file", why)),
        };
        let of = job.of;
        let original = self.store.record(TxId(of))?;
        let before = self.store.manifest(TxId(of - 1))?;
        let after = self.store.manifest(TxId(of))?;
        // 1. The change laid over the tip, as `jig reapply` does it.
        let kit = MergeKit::new(&self.store, &cfg)?;
        let redo = redo_change(&before, &after, &tip_manifest, &kit.merger());
        if !redo.conflicts.is_empty() {
            let paths: Vec<&str> = redo.conflicts.iter().map(|c| c.path.as_str()).collect();
            return Ok(stop(
                "reapply_conflicts",
                format!(
                    "reaplicar @{of} sobre el tronco @{} choca en {}; no se lanzó al reparador. A mano: jig reapply @{of}",
                    tip.0,
                    paths.join(", ")
                ),
            ));
        }
        if diff(&tip_manifest, &redo.tree).is_empty() {
            return Ok(stop(
                "already_in_trunk",
                format!("el tronco @{} ya contiene lo que hacía @{of}", tip.0),
            ));
        }
        // 2. What failed, and the exact command that repeats only that.
        let Inputs {
            report,
            failure,
            rerun,
            rerun_scope,
        } = match self.repair_inputs(job.revert_tx, of, &cfg) {
            Ok(i) => i,
            Err(detail) => return Ok(stop("no_tests", detail)),
        };
        // 3. The repairer's place (the resolver's quota) and its package.
        let wait = rs
            .timeout()
            .saturating_mul(2)
            .min(Duration::from_secs(3600));
        let Some(slot) = self.resolver.acquire(rs.max_parallel(&cfg.resolver), wait) else {
            return Ok(stop(
                "repairers_busy",
                "no hubo cupo para el reparador en el plazo".into(),
            ));
        };
        let id = format!("repair-{of}-{attempt}-{}", now_ms());
        let mut dir = PackageDir {
            path: self.packages_dir().join(&id),
            keep: false,
        };
        let env = package_env(self, &cfg, &id, slot.index);
        let mut cache = match self.build_tree(&dir.path, &redo.tree, &cfg, &env) {
            Ok(c) => c,
            Err(e) => return Ok(stop("package_failed", e.message)),
        };
        cache.set_lets_secrets(!self.stops_secret_names());
        let prepared = scan(&dir.path, &self.store, &mut cache)?.manifest;
        let globs = rs
            .test_globs(&cfg.resolver)
            .unwrap_or_else(default_test_globs);
        let protected = self.protected_tests(&prepared, failure.as_ref(), &globs);
        let changed = diff(&before, &after);
        let change_paths: BTreeSet<String> = changed
            .iter()
            .map(|c| c.path.as_str().to_string())
            .collect();
        let change_diff = self.change_diff(&changed);
        let (notes, links) = self.package_card(&original);
        let summary = report
            .as_ref()
            .and_then(|r| r["summary"].as_str())
            .unwrap_or("")
            .to_string();
        let output_tail = report
            .as_ref()
            .and_then(|r| r["output_tail"].as_str())
            .unwrap_or("")
            .to_string();
        let check = cfg.commands.check.clone();
        let affected_on = rs.affected() && cfg.verify.affected.is_some();
        let package = RepairPackage {
            schema: REPAIR_SCHEMA,
            project: self.name.clone(),
            package_id: id.clone(),
            attempt,
            max_attempts,
            change: RepairChange {
                tx: of,
                agent: original.author.agent.clone(),
                task: original.task.clone(),
                motive: original.motive.clone(),
                notes,
                links,
                paths: change_paths.iter().cloned().collect(),
                diff: String::new(),
            },
            revert_tx: job.revert_tx,
            tip_tx: tip.0,
            failure: repair_failure(failure.as_ref()),
            summary,
            output_file: String::new(),
            commands: RepairCommands {
                check: check.clone(),
                rerun: rerun.clone(),
                rerun_scope: rerun_scope.into(),
                affected: affected_on,
            },
            protected_tests: protected.files.clone(),
            allow_test_changes: rs.allow_test_changes(),
            previous_attempts: previous.to_vec(),
            verdict_file: String::new(),
        };
        write_repair_package(
            &dir.path,
            RepairInput {
                package,
                diff: &change_diff,
                output: &output_tail,
            },
        )
        .map_err(JigError::from)?;
        cache.set_lets_secrets(!self.stops_secret_names());
        let prepared = scan(&dir.path, &self.store, &mut cache)?.manifest;
        let rules_before = rule_files(&dir.path);
        // 4. The repairer runs, confined like the resolver.
        let rdir = dir.path.join(REPAIR_DIR);
        let verdict_file = rdir.join("verdict.json");
        let mut env_vars: Vec<(String, String)> = env
            .iter()
            .filter(|(k, _)| k != "JIG_HOME")
            .cloned()
            .collect();
        env_vars.extend([
            ("JIG_REPAIR".into(), "1".into()),
            ("JIG_REPAIR_DIR".into(), rdir.to_string_lossy().into_owned()),
            (
                "JIG_REPAIR_JSON".into(),
                rdir.join("repair.json").to_string_lossy().into_owned(),
            ),
            (
                "JIG_VERDICT_FILE".into(),
                verdict_file.to_string_lossy().into_owned(),
            ),
            ("JIG_REPAIR_ATTEMPT".into(), attempt.to_string()),
            ("JIG_REPAIR_MAX_ATTEMPTS".into(), max_attempts.to_string()),
            ("JIG_REPAIR_OF".into(), of.to_string()),
            ("JIG_REPAIR_REVERT".into(), job.revert_tx.to_string()),
            ("JIG_REPAIR_RERUN".into(), rerun.clone()),
            ("JIG_PACKAGE_ID".into(), id.clone()),
            (
                "TMPDIR".into(),
                dir.path
                    .join(".jig")
                    .join("tmp")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        let mut writable: Vec<PathBuf> = vec![dir.path.clone()];
        writable.extend(rs.sandbox_write_dirs(&cfg.resolver));
        let mut deny_read = vec![self.home.clone()];
        if let Some(user) = std::env::var_os("HOME") {
            deny_read.extend(jig_resolver::credential_paths(Path::new(&user)));
        }
        let allow_read = jig_resolver::resolver_script_dirs(
            &self.home,
            std::env::var_os("HOME").as_deref().map(Path::new),
        );
        env_vars.extend(token);
        deny_read.extend(token_path);
        let deny_connect = [self.socket_path()];
        let passthrough = rs.env_passthrough(&cfg.resolver);
        let outcome = self
            .run_project_agent(&ExecSpec {
                command: &command,
                dir: &dir.path,
                env: &env_vars,
                passthrough: &passthrough,
                timeout: rs.timeout(),
                writable: self
                    .agent_sandbox(rs.sandbox(&cfg.resolver))
                    .then_some(writable.as_slice()),
                network: rs.network(&cfg.resolver),
                deny_read: &deny_read,
                allow_read: &allow_read,
                deny_connect: &deny_connect,
                deny_ports: &crate::project_exec::listening_ports(),
                mark: rs.process_mark(&cfg.resolver),
                pid_dir: Some(dir.path.join(".jig").join(PID_DIR)),
            })?
            .map_err(JigError::from)?;
        let keep = rs.keep_failed.unwrap_or(false);
        let diag = jig_resolver::auth::RunDiag::of(&outcome, &rdir.join("cost.json"));
        let auth_failure = diag.auth_failure;
        let diag_line = diag.line();
        *diag_slot.borrow_mut() = Some(diag);
        let verdict = read_verdict_at(&verdict_file);
        let (verdict_name, explanation) = match &verdict {
            Ok(v) => (Some(v.verdict.name().to_string()), v.explanation.clone()),
            Err(_) => (None, String::new()),
        };
        let rejected = |dir: &mut PackageDir, reason: &str, detail: String, retry: bool| {
            dir.keep = keep;
            Attempted {
                log: log(
                    "rejected",
                    reason,
                    detail,
                    verdict_name.clone(),
                    explanation.clone(),
                    Vec::new(),
                ),
                step: if retry { Step::Retry } else { Step::Stop },
            }
        };
        if outcome.timed_out {
            return Ok(rejected(
                &mut dir,
                "timeout",
                format!(
                    "el reparador superó el límite de {} s y se detuvo",
                    rs.timeout().as_secs()
                ),
                false,
            ));
        }
        let unusable = outcome.exit_code != 0
            || match &verdict {
                Err(_) => true,
                Ok(v) => v.verdict == Verdict::Cannot,
            };
        if unusable && auth_failure {
            return Ok(rejected(
                &mut dir,
                "auth",
                format!("{} ({diag_line})", jig_resolver::auth::AUTH_FAILURE_TEXT),
                false,
            ));
        }
        if outcome.exit_code != 0 {
            return Ok(rejected(
                &mut dir,
                "command_failed",
                format!(
                    "el comando terminó con código {} ({diag_line}): {}",
                    outcome.exit_code,
                    tail(&outcome.output, 1200)
                ),
                true,
            ));
        }
        match verdict {
            Err(why) => {
                return Ok(rejected(
                    &mut dir,
                    "no_verdict",
                    format!("{why} ({diag_line}); jig repair muestra el final de su salida"),
                    true,
                ));
            }
            Ok(v) => match v.verdict {
                Verdict::Contradictory => {
                    return Ok(rejected(
                        &mut dir,
                        "test_wrong",
                        format!(
                            "el reparador declara que la prueba está mal o contradice el cambio: {}",
                            v.explanation
                        ),
                        false,
                    ));
                }
                Verdict::Cannot => {
                    return Ok(rejected(
                        &mut dir,
                        "cannot",
                        format!("el reparador dice que no puede: {}", v.explanation),
                        true,
                    ));
                }
                Verdict::Resolved => {}
            },
        }
        // 5. Acceptance: the server checks the result itself.
        let acceptance = self.repair_accept(
            &Accept {
                permit: self.exec_permit()?,
                dir: &dir.path,
                cfg: &cfg,
                env: &env,
                prepared: &prepared,
                tip_manifest: &tip_manifest,
                tip_tx: tip.0,
                rules_before: &rules_before,
                change_paths: &change_paths,
                protected: &protected,
                globs: &globs,
                rerun: &rerun,
                check: check.as_deref(),
                slack: 1,
            },
            &mut cache,
        );
        let accepted = match acceptance {
            Ok(a) => a,
            Err(r) => {
                // Without its copy the result was not judged: it is kept for `--recheck`, and another
                // attempt would only pay the model again.
                let infrastructure = r.reason == INFRASTRUCTURE;
                dir.keep = keep || infrastructure;
                return Ok(Attempted {
                    log: log(
                        "rejected",
                        r.reason,
                        r.detail,
                        verdict_name,
                        explanation,
                        r.checks,
                    ),
                    step: if infrastructure {
                        Step::Stop
                    } else {
                        Step::Retry
                    },
                });
            }
        };
        // 6. It enters through the normal `land`.
        self.repair_enter(Enter {
            job,
            original: &original,
            package_tip: &tip_manifest,
            accepted: &accepted,
            cfg: &cfg,
            attempt,
            max_attempts,
            command: &command,
            verdict_name,
            explanation,
            rerun: &rerun,
            rerun_scope,
            failure: failure.as_ref(),
            protected: &protected,
            package_tip_tx: tip.0,
            started,
            keep,
            dir: &mut dir,
            log: &log,
            cost_usd: diag_slot.borrow().as_ref().and_then(|d| d.cost_usd),
            recheck_of: None,
        })
    }

    /// Enters an accepted result through the normal `land` and tells how it went (the same for an attempt
    /// and for a recheck).
    fn repair_enter(&self, x: Enter<'_>) -> Result<Attempted> {
        let landed = self.repair_land(x.job, x.original, x.package_tip, &x.accepted.tree, x.cfg);
        let mut checks = x.accepted.checks.clone();
        let duration = x.started.elapsed().as_millis() as u64;
        let log = x.log;
        let (verdict_name, explanation) = (x.verdict_name, x.explanation);
        match landed {
            Ok(Landed::Entered(tx)) => {
                self.write_repair_evidence(
                    tx,
                    x.job,
                    &RepairEvidence {
                        attempt: x.attempt,
                        max_attempts: x.max_attempts,
                        command: x.command,
                        verdict: verdict_name.clone().unwrap_or_default(),
                        explanation: &explanation,
                        checks: &checks,
                        rerun: x.rerun,
                        rerun_scope: x.rerun_scope,
                        tests: x.failure.map(Failure::labels).unwrap_or_default(),
                        protected: &x.protected.files,
                        touched_tests: &x.accepted.touched_tests,
                        allow_test_changes: x.cfg.repair.allow_test_changes(),
                        tip_tx: x.package_tip_tx,
                        duration_ms: duration,
                        clean_copy: x.accepted.clean_copy,
                        cost_usd: x.cost_usd,
                        recheck_of: x.recheck_of,
                    },
                );
                Ok(Attempted {
                    log: log(
                        "accepted",
                        "",
                        String::new(),
                        verdict_name,
                        explanation,
                        std::mem::take(&mut checks),
                    ),
                    step: Step::Entered(tx),
                })
            }
            Ok(Landed::Held) => Ok(Attempted {
                log: log("held", "", String::new(), verdict_name, explanation, checks),
                step: Step::Held,
            }),
            Ok(Landed::AlreadyIn) => Ok(Attempted {
                log: log(
                    "rejected",
                    "already_in_trunk",
                    "el tronco ya tiene ese contenido".into(),
                    verdict_name,
                    explanation,
                    checks,
                ),
                step: Step::Stop,
            }),
            Err(e) => {
                let (reason, retry) = match e.code {
                    ErrorCode::Conflict => ("land_conflict", x.recheck_of.is_none()),
                    _ => ("land_refused", false),
                };
                x.dir.keep = x.keep;
                Ok(Attempted {
                    log: log(
                        "rejected",
                        reason,
                        e.message,
                        verdict_name,
                        explanation,
                        checks,
                    ),
                    step: if retry { Step::Retry } else { Step::Stop },
                })
            }
        }
    }

    /// The unified diff of the reverted change, bounded.
    fn change_diff(&self, changes: &[Change]) -> String {
        let mut out = String::new();
        for c in changes {
            let (old, new) = match &c.op {
                ChangeOp::Add(e) => (None, self.store.read(&e.hash).ok()),
                ChangeOp::Modify { from, to } => (
                    self.store.read(&from.hash).ok(),
                    self.store.read(&to.hash).ok(),
                ),
                ChangeOp::Delete(e) => (self.store.read(&e.hash).ok(), None),
            };
            let mut one = unified_diff(c.path.as_str(), old.as_deref(), new.as_deref());
            if one.len() > DIFF_FILE_MAX {
                one = format!(
                    "--- a/{p}\n+++ b/{p}\n(diff de {} bytes omitido: léelo con jig diff @N {p})\n",
                    one.len(),
                    p = c.path
                );
            }
            if out.len() + one.len() > DIFF_TOTAL_MAX {
                out.push_str("(más archivos omitidos: jig diff @N)\n");
                break;
            }
            out.push_str(&one);
        }
        out
    }

    /// The test files the repair may not remove or disable: where the failing tests are defined.
    fn protected_tests(
        &self,
        tree: &Manifest,
        failure: Option<&Failure>,
        globs: &[Glob],
    ) -> Protected {
        let mut out = Protected::default();
        let Some(failure) = failure else {
            return out;
        };
        let paths: Vec<&str> = tree.entries.keys().map(RelPath::as_str).collect();
        let is_test = |p: &str| globs.iter().any(|g| g.matches(p));
        let mut files: BTreeSet<String> = BTreeSet::new();
        for t in &failure.tests {
            for l in &t.locations {
                if let Some(p) = resolve_file(&l.file, &l.package, &paths)
                    && is_test(&p)
                {
                    files.insert(p);
                }
            }
        }
        let mut candidates: Vec<(&str, bool)> = tree
            .entries
            .iter()
            .filter(|(_, e)| {
                matches!(e.kind, jig_types::EntryKind::File { .. }) && e.size <= TOKEN_FILE_BYTES
            })
            .map(|(p, _)| (p.as_str(), is_test(p.as_str())))
            .collect();
        candidates.sort_by_key(|(_, test)| !*test);
        candidates.truncate(TOKEN_FILES_MAX);
        let texts: Vec<(&str, bool, Vec<u8>)> = candidates
            .iter()
            .filter_map(|(p, test)| {
                let entry = tree.get(&RelPath::new(p).ok()?)?;
                Some((*p, *test, self.store.read(&entry.hash).ok()?))
            })
            .collect();
        for t in &failure.tests {
            for token in name_tokens(&t.id.name) {
                if out.tokens.contains_key(&token) {
                    continue;
                }
                let mut hit: Vec<String> = texts
                    .iter()
                    .filter(|(_, test, _)| *test)
                    .filter(|(_, _, bytes)| contains(bytes, token.as_bytes()))
                    .map(|(p, _, _)| (*p).to_string())
                    .collect();
                if hit.is_empty() {
                    hit = texts
                        .iter()
                        .filter(|(_, _, bytes)| contains(bytes, token.as_bytes()))
                        .map(|(p, _, _)| (*p).to_string())
                        .take(20)
                        .collect();
                }
                files.extend(hit.iter().cloned());
                if !hit.is_empty() {
                    out.tokens.insert(token, hit);
                }
            }
        }
        out.files = files.into_iter().collect();
        out
    }

    /// The acceptance (contract F11 §4): nothing the repairer says is taken on faith.
    fn repair_accept(
        &self,
        a: &Accept<'_>,
        cache: &mut StatCache,
    ) -> std::result::Result<Accepted, Reject> {
        let scan_now = |cache: &mut StatCache| -> std::result::Result<Manifest, Reject> {
            scan(a.dir, &self.store, cache)
                .map(|o| o.manifest)
                .map_err(|e| {
                    Reject::new(
                        "package_failed",
                        format!("no se pudo leer el paquete: {}", e.message),
                    )
                })
        };
        let tree = scan_now(cache)?;
        // The files that tell the scan what to ignore are not the repairer's to change.
        let rules_now = rule_files(a.dir);
        if &rules_now != a.rules_before {
            let moved: Vec<&str> = rules_now
                .keys()
                .chain(a.rules_before.keys())
                .filter(|k| rules_now.get(*k) != a.rules_before.get(*k))
                .map(String::as_str)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            return Err(Reject::new(
                "forbidden_path",
                format!(
                    "el reparador cambió archivos de reglas de ignorar: {}",
                    moved.join(", ")
                ),
            ));
        }
        let changes = diff(a.prepared, &tree);
        for c in &changes {
            let p = c.path.as_str();
            if p == CONFIG_FILE || is_rule_file(p) {
                return Err(Reject::new(
                    "forbidden_path",
                    format!("el reparador tocó {p}, que no es suyo"),
                ));
            }
            if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &c.op
                // An emptied directory is an entry of its own since empty directories are kept (a repair
                // that deletes a folder's only files leaves one): harmless, and the deletion is judged below.
                && !matches!(
                    e.kind,
                    jig_types::EntryKind::File { .. } | jig_types::EntryKind::Dir
                )
            {
                return Err(Reject::new(
                    "not_a_file",
                    format!("{p} quedó como enlace simbólico u otra cosa que no es un archivo"),
                ));
            }
        }
        // The result must still do something, and still be the change.
        let against_trunk = diff(a.tip_manifest, &tree);
        // Emptying the change's folders leaves empty-directory entries (kept since empty directories
        // are entries): that is still "nothing left to enter".
        let only_empty_dirs = against_trunk.iter().all(
            |c| matches!(&c.op, ChangeOp::Add(e) if matches!(e.kind, jig_types::EntryKind::Dir)),
        );
        if only_empty_dirs {
            return Err(Reject::new(
                "empty_diff",
                format!(
                    "el resultado es idéntico al tronco @{}: no queda nada que entrar",
                    a.tip_tx
                ),
            ));
        }
        if !against_trunk
            .iter()
            .any(|c| a.change_paths.contains(c.path.as_str()))
        {
            return Err(Reject::new(
                "intent_removed",
                "el resultado ya no toca ninguna de las rutas del cambio original",
            ));
        }
        // The tests that failed are neither deleted nor disabled.
        let touched: Vec<String> = changes
            .iter()
            .map(|c| c.path.as_str().to_string())
            .filter(|p| a.protected.files.contains(p))
            .collect();
        if !a.cfg.repair.allow_test_changes() {
            self.repair_cheats(a, &tree, &changes)?;
        }
        // `check`, then the failing tests, then what the change affects: on a fresh copy of the tree, so
        // only what is stored is used (D91).
        let mut copy = if a.cfg.repair.verify_on_copy() {
            Some(
                self.verify_copy(a.dir, &tree, a.cfg, a.env)
                    .map_err(|e| Reject::new(INFRASTRUCTURE, copy_failure(&e.message)))?,
            )
        } else {
            None
        };
        let clean_copy = copy.is_some();
        let checks = match &mut copy {
            Some(c) => {
                let there = Accept {
                    dir: &c.dir.path,
                    slack: COPY_TIMEOUT_FACTOR,
                    ..*a
                };
                let kept = a.cfg.repair.keep_failed.unwrap_or(false);
                self.repair_run_checks(&there, &tree, &mut c.cache)
                    .map_err(|mut r| {
                        r.detail = in_copy_detail(&r.detail, kept);
                        r
                    })?
            }
            None => self.repair_run_checks(a, &tree, cache)?,
        };
        Ok(Accepted {
            tree,
            checks,
            touched_tests: touched,
            clean_copy,
        })
    }

    /// The commands of the acceptance, in `a.dir`, which holds `tree`.
    fn repair_run_checks(
        &self,
        a: &Accept<'_>,
        tree: &Manifest,
        cache: &mut StatCache,
    ) -> std::result::Result<Vec<CheckLog>, Reject> {
        let mut checks: Vec<CheckLog> = Vec::new();
        let timeout = a.cfg.repair.test_timeout_s.map_or_else(
            || Duration::from_secs(a.cfg.test_timeout_s()),
            Duration::from_secs,
        );
        let mut run = |name: &str,
                       env: &str,
                       command: &str,
                       limit: Duration,
                       checks: &mut Vec<CheckLog>|
         -> std::result::Result<bool, Reject> {
            let line = crate::affected::with_env(env, command);
            let out = crate::affected::run_steps(&line, limit, |step, limit| {
                self.run_project_shell(&RunSpec {
                    permit: a.permit,
                    command: step,
                    dir: a.dir,
                    env: a.env,
                    passthrough: &a.cfg.commands.env_passthrough,
                    timeout: Some(limit.saturating_mul(a.slack)),
                    pid_dir: Some(a.dir.join(".jig").join(PID_DIR)),
                    cancel: None,
                })
            })
            .map_err(|e| Reject::new("package_failed", e.message))?;
            checks.push(CheckLog {
                name: name.into(),
                command: clip(&crate::affected::shown(command), CHECK_COMMAND_KEEP),
                ok: out.success(),
                skipped: false,
                duration_ms: out.duration_ms,
                note: String::new(),
            });
            if !out.success()
                && let Some(c) = checks.last_mut()
            {
                c.note = format!(
                    "{}\n{}",
                    if out.timed_out {
                        "superó su plazo".to_string()
                    } else {
                        format!("terminó con código {}", out.exit_code)
                    },
                    tail(&out.output, CHECK_NOTE_KEEP)
                );
            }
            if out.success() {
                return Ok(true);
            }
            Err(Reject {
                reason: match name {
                    "check" => "check_failed",
                    "rerun" => "rerun_failed",
                    _ => "affected_failed",
                },
                detail: command_detail(command, &out),
                checks: checks.clone(),
            })
        };
        if let Some(check) = a.check {
            run("check", "", check, a.cfg.check_timeout(), &mut checks)?;
        }
        run("rerun", "", a.rerun, timeout, &mut checks)?;
        self.repair_affected(a, tree, timeout, &mut checks, &mut run)?;
        // What was tested is what enters.
        let settled = scan(a.dir, &self.store, cache)
            .map_err(|e| {
                Reject::new(
                    "package_failed",
                    format!("no se pudo leer el paquete: {}", e.message),
                )
            })?
            .manifest;
        if !diff(tree, &settled).is_empty() {
            return Err(Reject {
                reason: "changed_during_tests",
                detail: "el resultado cambió mientras corrían el check o las pruebas".into(),
                checks,
            });
        }
        Ok(checks)
    }

    /// Rules against a repair that "passes" by removing what failed (contract F11 §4).
    fn repair_cheats(
        &self,
        a: &Accept<'_>,
        tree: &Manifest,
        changes: &[Change],
    ) -> std::result::Result<(), Reject> {
        // A file that holds a failing test is gone.
        for p in &a.protected.files {
            let gone = RelPath::new(p).is_ok_and(|r| tree.get(&r).is_none());
            if gone {
                return Err(Reject::new(
                    "test_deleted",
                    format!("{p} contiene una prueba que falló y el resultado lo borra"),
                ));
            }
        }
        // A skip marker added to those files, or to test files of the same directory.
        let dirs: BTreeSet<&str> = a.protected.files.iter().map(|p| dir_of(p)).collect();
        for c in changes {
            let p = c.path.as_str();
            let relevant = a.protected.files.iter().any(|f| f == p)
                || (a.globs.iter().any(|g| g.matches(p)) && dirs.contains(dir_of(p)));
            if !relevant {
                continue;
            }
            let (old, new) = match &c.op {
                ChangeOp::Add(e) => (None, self.store.read(&e.hash).ok()),
                ChangeOp::Modify { from, to } => (
                    self.store.read(&from.hash).ok(),
                    self.store.read(&to.hash).ok(),
                ),
                ChangeOp::Delete(_) => continue,
            };
            let Some(new) = new else {
                continue;
            };
            let added = skip_markers_added(old.as_deref(), &new);
            if !added.is_empty() {
                return Err(Reject::new(
                    "test_disabled",
                    format!("{p} añade {}", added.join(" | ")),
                ));
            }
        }
        // A failing test no longer appears where it was defined.
        for (token, files) in &a.protected.tokens {
            let present = files.iter().any(|f| {
                RelPath::new(f)
                    .ok()
                    .and_then(|r| tree.get(&r).copied())
                    .and_then(|e| self.store.read(&e.hash).ok())
                    .is_some_and(|b| contains(&b, token.as_bytes()))
            });
            if !present {
                return Err(Reject::new(
                    "test_vanished",
                    format!(
                        "«{token}» ya no aparece en {}: la prueba se quitó o se renombró",
                        files.join(", ")
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Repeats the tests the change affects, when the project can say which they are. It asks `affected`
    /// and builds the command exactly as the verifier does (`crate::affected`): touched and dependents
    /// apart, `run_touched`, `{repeat}`, `JIG_TOUCHED`, zones.
    fn repair_affected(
        &self,
        a: &Accept<'_>,
        tree: &Manifest,
        timeout: Duration,
        checks: &mut Vec<CheckLog>,
        run: &mut impl FnMut(
            &str,
            &str,
            &str,
            Duration,
            &mut Vec<CheckLog>,
        ) -> std::result::Result<bool, Reject>,
    ) -> std::result::Result<(), Reject> {
        let v = &a.cfg.verify;
        let (true, Some(affected)) = (a.cfg.repair.affected(), v.affected.as_deref()) else {
            return Ok(());
        };
        let skipped = |checks: &mut Vec<CheckLog>, note: String| {
            checks.push(CheckLog {
                name: "affected".into(),
                command: clip(affected, CHECK_COMMAND_KEEP),
                ok: true,
                skipped: true,
                duration_ms: 0,
                note,
            });
        };
        let lines = crate::verify::changed_lines(a.tip_manifest, tree);
        let zones = a.cfg.zone_list().unwrap_or_default();
        let zone_env = zone_exports(&zones, &lines, false);
        let jdir = a.dir.join(".jig");
        let picked = pick(
            &Ask {
                affected,
                changed: &lines,
                base_tx: a.tip_tx,
                tip_tx: a.tip_tx,
                zone_env: &zone_env,
                dir: a.dir,
            },
            Duration::from_secs(v.affected_timeout_s.unwrap_or(120)).saturating_mul(a.slack),
            |line, limit| {
                self.run_project_shell(&RunSpec {
                    permit: a.permit,
                    command: line,
                    dir: a.dir,
                    env: a.env,
                    passthrough: &a.cfg.commands.env_passthrough,
                    timeout: Some(limit),
                    pid_dir: Some(jdir.join(PID_DIR)),
                    cancel: None,
                })
                .map_err(|e| e.message)
            },
        );
        let full = v.command.clone().or_else(|| a.cfg.commands.test.clone());
        // The test groups run, or are said not to (D114): `affected` knows nothing about them.
        let groups: Vec<String> = self
            .effective_rules(&a.cfg.rules())
            .groups
            .into_iter()
            .map(|g| g.command)
            .collect();
        let grouped = crate::affected::compose(None, &groups);
        match picked {
            Err(why) => skipped(checks, why),
            Ok(Picked::Nothing) if grouped.is_empty() => {
                skipped(checks, "nada con pruebas cambió".into());
            }
            Ok(Picked::Nothing) => {
                run("groups", "", &grouped, timeout, checks)?;
            }
            Ok(Picked::Full) => match (a.cfg.repair.full_verify(), full) {
                (true, Some(cmd)) => {
                    let cmd = crate::affected::compose(Some(&cmd), &groups);
                    run("full", "", &cmd, timeout, checks)?;
                }
                _ => skipped(
                    checks,
                    format!(
                        "todo el proyecto: la batería completa{} la corre el verificador tras entrar (full_verify = false)",
                        if groups.is_empty() {
                            ""
                        } else {
                            " y sus grupos"
                        }
                    ),
                ),
            },
            Ok(Picked::Run(sel)) => match v.templates(full.as_deref()).plan(&zone_env, &sel) {
                Some(plan) => {
                    run("affected", &plan.env, &plan.command, timeout, checks)?;
                    if !grouped.is_empty() {
                        run("groups", "", &grouped, timeout, checks)?;
                    }
                }
                None => skipped(checks, "no hay run_affected ni comando de pruebas".into()),
            },
        }
        Ok(())
    }

    /// Enters the accepted result through the normal `land` of a folder of its own.
    fn repair_land(
        &self,
        job: &Job,
        original: &jig_types::TxRecord,
        package_tip: &Manifest,
        accepted: &Manifest,
        cfg: &ProjectConfig,
    ) -> Result<Landed> {
        let of = job.of;
        let task = format!("reparar @{of}: {}", clip(&original.motive, 120));
        let started = self.start_marked(&task, Some(REPAIR_AGENT), None, None, None, true)?;
        let folder = started["folder"]
            .as_str()
            .ok_or_else(|| JigError::internal("start no devolvió la carpeta"))?
            .to_string();
        let result = self.repair_land_in(&folder, &task, job, original, package_tip, accepted, cfg);
        self.ext.repair.unvet(&folder);
        self.dossier.clear_extras(&folder);
        let _ = self.release_discarding(&folder, Some(REPAIR_AGENT));
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn repair_land_in(
        &self,
        folder: &str,
        task: &str,
        job: &Job,
        original: &jig_types::TxRecord,
        package_tip: &Manifest,
        accepted: &Manifest,
        cfg: &ProjectConfig,
    ) -> Result<Landed> {
        let of = job.of;
        // The folder holds the trunk as it is now: the repair is laid over it by the same three-way merge
        // as any change (the trunk may have moved while the repairer worked).
        self.with_folder(folder, |ctx| {
            let kit = MergeKit::new(&self.store, cfg)?;
            let base = ctx.base()?;
            let redo = redo_change(package_tip, accepted, &base, &kit.merger());
            if !redo.conflicts.is_empty() {
                let paths: Vec<&str> = redo.conflicts.iter().map(|c| c.path.as_str()).collect();
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!(
                        "el tronco avanzó y el resultado choca en {}",
                        paths.join(", ")
                    ),
                ));
            }
            let from = ctx.scan()?.manifest;
            let applied = ctx.apply(&from, &redo.tree)?;
            if !applied.skipped_dirty.is_empty() {
                return Err(JigError::new(
                    ErrorCode::Busy,
                    "la carpeta de la reparación tenía restos de otro intento",
                ));
            }
            ctx.photo("repair")?;
            Ok(())
        })?;
        self.note_repair(folder, task, of, job.revert_tx);
        let tests = self
            .verifier_report(job.revert_tx, of)
            .ok()
            .flatten()
            .and_then(|r| r["tests"].as_array().cloned())
            .unwrap_or_default();
        let tests: Vec<&str> = tests.iter().filter_map(Value::as_str).take(6).collect();
        let notes = format!(
            "Reparación automática de @{of}, revertido en @{} por el verificador.\n\nMotivo del cambio original: {}\nPruebas que fallaron: {}\n\nLo que comprobó el servidor sobre este resultado está en la ficha (jig show, «server_saw»): check, repetición de las pruebas que fallaron y las afectadas, y que no se borró ni se saltó ninguna prueba.\n",
            job.revert_tx,
            original.motive,
            if tests.is_empty() {
                "(no identificadas)".to_string()
            } else {
                tests.join(", ")
            }
        );
        self.dossier.set_extras(
            folder,
            crate::dossier::LandExtras {
                notes: Some(notes),
                links: Vec::new(),
                notes_file: None,
                git: None,
                ..Default::default()
            },
        );
        self.ext.repair.vet(folder);
        let motive = format!(
            "reparado tras la reversión @{}: {}",
            job.revert_tx,
            clip(&original.motive, 200)
        );
        let request_id = format!("repair-{of}-{}", now_ms());
        match self.land(
            &request_id,
            folder,
            Some(REPAIR_AGENT),
            &motive,
            false,
            false,
        ) {
            Ok(v) if v["pending"] == true => Ok(Landed::Held),
            Ok(v) if v["already_in_trunk"] == true => Ok(Landed::AlreadyIn),
            Ok(v) => match v["tx"].as_u64() {
                Some(tx) if v["landed"] != false => Ok(Landed::Entered(tx)),
                _ => Ok(Landed::AlreadyIn),
            },
            Err(e) => Err(e),
        }
    }

    fn write_repair_evidence(&self, tx: u64, job: &Job, e: &RepairEvidence<'_>) {
        let value = json!({
            "of": job.of,
            "revert_tx": job.revert_tx,
            "tx": tx,
            "trigger": job.trigger.name(),
            "attempt": e.attempt,
            "max_attempts": e.max_attempts,
            "repairer": e.command,
            "verdict": e.verdict,
            "explanation": e.explanation,
            "tip_tx": e.tip_tx,
            "tests": e.tests,
            "rerun": {"command": e.rerun, "scope": e.rerun_scope},
            "checks": e.checks.iter().map(|c| json!({
                "name": c.name, "command": c.command, "ok": c.ok, "skipped": c.skipped,
                "duration_ms": c.duration_ms, "note": c.note,
            })).collect::<Vec<_>>(),
            "protected_tests": e.protected,
            "test_files_touched": e.touched_tests,
            "allow_test_changes": e.allow_test_changes,
            "duration_ms": e.duration_ms,
            "clean_copy": e.clean_copy,
            "cost_usd": e.cost_usd,
            "recheck_of": e.recheck_of,
            "time_ms": now_ms(),
        });
        let path = self.repair_evidence_path(tx);
        let _ = path.parent().map(std::fs::create_dir_all);
        if let Ok(bytes) = serde_json::to_vec_pretty(&value) {
            let _ = jig_fs::write_atomic(
                &path,
                &bytes,
                jig_fs::WriteOptions {
                    mode: 0o600,
                    durable: true,
                },
            );
        }
    }
}

enum Landed {
    Entered(u64),
    Held,
    AlreadyIn,
}

struct RepairEvidence<'a> {
    attempt: u32,
    max_attempts: u32,
    command: &'a str,
    verdict: String,
    explanation: &'a str,
    checks: &'a [CheckLog],
    rerun: &'a str,
    rerun_scope: &'a str,
    tests: Vec<String>,
    protected: &'a [String],
    touched_tests: &'a [String],
    allow_test_changes: bool,
    tip_tx: u64,
    duration_ms: u64,
    /// Whether the checks ran on a copy rebuilt from the stored tree.
    clean_copy: bool,
    /// What the repairer's command cost (`cost.json` of the attempt), when it said.
    cost_usd: Option<f64>,
    /// Set when the result is the one of an earlier attempt that the server checked again (`--recheck`).
    recheck_of: Option<u32>,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn repair_failure(failure: Option<&Failure>) -> RepairFailure {
    let Some(f) = failure else {
        return RepairFailure::default();
    };
    let loc = |l: &jig_heal::Location| RepairLocation {
        file: l.file.clone(),
        line: l.line,
    };
    RepairFailure {
        tests: f
            .tests
            .iter()
            .map(|t| RepairTest {
                package: t.id.package.clone(),
                name: t.id.name.clone(),
                target: t.id.target.clone(),
                locations: t.locations.iter().map(loc).collect(),
            })
            .collect(),
        failed_packages: f.failed_packages.clone(),
        extra: f.extra.iter().map(loc).collect(),
        overflow: f.overflow,
    }
}
