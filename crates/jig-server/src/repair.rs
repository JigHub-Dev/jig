//! F11: the repairer. When the verifier reverts a change for a failing test, an agent fixes it and the
//! fix enters again as a normal change (contract `docs/F11-CONTRATO.md`).
//!
//! This file holds what surrounds a repair: the queue and its worker, the record of each job, the
//! trigger the verifier pulls, the `repair` operation and what `jig verify` and the board show. The
//! attempt itself (package, launch, acceptance, landing) is in `repair_run.rs`.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use jig_fs::{WriteOptions, write_atomic};
use jig_heal::{FailedTest, Failure, Location, TestId};
use jig_types::{JigError, LinkKind, TxId, TxKind, TxRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::project::Project;
use crate::util::{Result, lock, now_ms};
use crate::verify::state::clip;

/// The agent name the repairer's changes enter under.
pub(crate) const REPAIR_AGENT: &str = "jig-repair";
/// How many jobs the panel lists.
const PANEL_JOBS: usize = 8;
/// The longest detail kept per attempt in a job record.
pub(crate) const DETAIL_KEEP: usize = 1500;

/// What started a repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// The verifier, right after reverting.
    Auto,
    /// `jig repair @N` with `[repair]` on.
    Manual,
    /// `jig repair @N --once` with `[repair]` off.
    Once,
}

impl Trigger {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Trigger::Auto => "auto",
            Trigger::Manual => "manual",
            Trigger::Once => "once",
        }
    }
}

/// A repair waiting for its turn.
#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub of: u64,
    pub revert_tx: u64,
    pub trigger: Trigger,
    /// Check again the kept result of the last attempt instead of calling the repairer (F12.1).
    pub recheck: bool,
}

/// The in-memory side of the repairer of one project.
#[derive(Debug, Default)]
pub(crate) struct RepairRuntime {
    queue: Mutex<VecDeque<Job>>,
    wake: Condvar,
    /// The changes with a repair queued or running: never two at once for the same one.
    active: Mutex<BTreeSet<u64>>,
    /// Folders whose `land` the repairer already vetted (the reverted-content gate does not run again).
    vetted: Mutex<BTreeSet<String>>,
    /// Serializes the reads and writes of job files.
    files: Mutex<()>,
    pub(crate) started: AtomicBool,
}

impl RepairRuntime {
    fn enqueue(&self, job: Job) -> bool {
        if !lock(&self.active).insert(job.of) {
            return false;
        }
        lock(&self.queue).push_back(job);
        self.wake.notify_one();
        true
    }

    fn take(&self) -> Job {
        let mut queue = lock(&self.queue);
        loop {
            if let Some(job) = queue.pop_front() {
                return job;
            }
            queue = self
                .wake
                .wait_timeout(queue, Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Whether any repair is queued or running.
    pub(crate) fn busy(&self) -> bool {
        !lock(&self.active).is_empty()
    }

    pub(crate) fn is_active(&self, of: u64) -> bool {
        lock(&self.active).contains(&of)
    }

    pub(crate) fn vet(&self, folder: &str) {
        lock(&self.vetted).insert(folder.to_string());
    }

    pub(crate) fn unvet(&self, folder: &str) {
        lock(&self.vetted).remove(folder);
    }

    /// Whether the folder's change is a repair the server already checked itself.
    pub(crate) fn is_vetted(&self, folder: &str) -> bool {
        lock(&self.vetted).contains(folder)
    }
}

/// Frees the "active" mark of a change when its repair ends, however it ends.
struct ActiveMark<'a> {
    runtime: &'a RepairRuntime,
    of: u64,
}

impl Drop for ActiveMark<'_> {
    fn drop(&mut self) {
        lock(&self.runtime.active).remove(&self.of);
    }
}

/// One attempt of a repair, as the job record keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AttemptLog {
    pub attempt: u32,
    /// `accepted`, `rejected` or `held`.
    pub outcome: String,
    /// Why it was rejected (`rerun_failed`, `test_deleted`, `timeout`, ...); empty when accepted.
    pub reason: String,
    pub detail: String,
    pub verdict: Option<String>,
    pub explanation: String,
    pub duration_ms: u64,
    pub started_ms: u64,
    /// What the server ran itself on the result.
    #[serde(default)]
    pub checks: Vec<CheckLog>,
    /// What the repairer's command left behind (exit code, time, cost, the tail of its output with the
    /// secrets struck out): kept even when the package is deleted (contract F12 §5).
    #[serde(default)]
    pub diag: Option<jig_resolver::auth::RunDiag>,
    /// Set on the attempt of a `--recheck`: the attempt whose kept result the server checked again (F12.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck_of: Option<u32>,
}

/// A command the server ran to accept (or refuse) a result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CheckLog {
    /// `check`, `rerun`, `affected` or `full`.
    pub name: String,
    pub command: String,
    pub ok: bool,
    /// `true` when it was not run (and why, in `note`).
    #[serde(default)]
    pub skipped: bool,
    pub duration_ms: u64,
    #[serde(default)]
    pub note: String,
}

/// A repair that was itself reverted by the verifier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Again {
    /// The repairing change.
    pub tx: u64,
    /// The reversion of it.
    pub revert_tx: u64,
}

/// `repair/jobs/<of>.json`: what became of the repair of change `of`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JobRecord {
    /// The reverted change.
    pub of: u64,
    /// Its reversion.
    pub revert_tx: u64,
    /// `auto`, `manual` or `once`.
    pub trigger: String,
    /// `queued`, `running`, `entered`, `held` (waiting for a person), `failed` or `skipped`.
    pub status: String,
    pub attempt: u32,
    pub max_attempts: u32,
    pub queued_ms: u64,
    #[serde(default)]
    pub started_ms: Option<u64>,
    #[serde(default)]
    pub ended_ms: Option<u64>,
    /// Why it failed or was skipped.
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub detail: String,
    /// The change that entered, when one did.
    #[serde(default)]
    pub tx: Option<u64>,
    /// The repairer's command.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub attempts: Vec<AttemptLog>,
    /// Set when the repair entered and the verifier reverted it too.
    #[serde(default)]
    pub reverted_again: Option<Again>,
    /// Whether the entered result was verified on a copy rebuilt from the stored tree.
    #[serde(default)]
    pub clean_copy: bool,
}

impl JobRecord {
    pub(crate) fn new(of: u64, revert_tx: u64, trigger: Trigger) -> JobRecord {
        JobRecord {
            of,
            revert_tx,
            trigger: trigger.name().into(),
            status: "queued".into(),
            attempt: 0,
            max_attempts: 0,
            queued_ms: now_ms(),
            started_ms: None,
            ended_ms: None,
            reason: String::new(),
            detail: String::new(),
            tx: None,
            command: String::new(),
            attempts: Vec::new(),
            reverted_again: None,
            clean_copy: false,
        }
    }

    pub(crate) fn is_final(&self) -> bool {
        !matches!(self.status.as_str(), "queued" | "running")
    }

    /// The line a person reads: what became of the repair and what to do next.
    pub(crate) fn line(&self) -> String {
        let of = self.of;
        match self.status.as_str() {
            "queued" => format!("reparación de @{of} en cola"),
            "running" => format!(
                "reparación de @{of} en curso (intento {} de {})",
                self.attempt, self.max_attempts
            ),
            "entered" => match &self.reverted_again {
                Some(a) => format!(
                    "reparación de @{of} entró como @{} y el verificador la revirtió en @{}; no se reintenta sola. Para retomarlo a mano: jig reapply @{of}",
                    a.tx, a.revert_tx
                ),
                None => format!(
                    "reparación de @{of} entró como @{}{}",
                    self.tx.unwrap_or_default(),
                    if self.clean_copy {
                        " (el resultado del reparador se verificó en una copia limpia)"
                    } else {
                        ""
                    }
                ),
            },
            "held" => {
                format!("reparación de @{of} lista y esperando a una persona (jig approvals)")
            }
            "skipped" => format!(
                "reparación de @{of} no se lanzó: {}; para intentarlo: jig repair @{of}",
                self.detail
            ),
            _ if self.reason == crate::verify_copy::INFRASTRUCTURE => format!(
                "reparación de @{of} sin verificar, por un error de infraestructura (no del reparador): {}; para verificar su resultado sin llamar al modelo: jig repair @{of} --recheck",
                first_line(&self.detail)
            ),
            _ => format!(
                "reparación de @{of} falló: {}; para retomarlo a mano: jig reapply @{of}",
                if self.detail.is_empty() {
                    reason_text(&self.reason).to_string()
                } else {
                    format!(
                        "{}: {}",
                        reason_text(&self.reason),
                        first_line(&self.detail)
                    )
                }
            ),
        }
    }

    pub(crate) fn view(&self) -> Value {
        json!({
            "of": self.of,
            "revert_tx": self.revert_tx,
            "trigger": self.trigger,
            "status": self.status,
            "attempt": self.attempt,
            "max_attempts": self.max_attempts,
            "queued_ms": self.queued_ms,
            "started_ms": self.started_ms,
            "ended_ms": self.ended_ms,
            "reason": self.reason,
            "detail": first_line(&self.detail),
            "tx": self.tx,
            "reverted_again": self.reverted_again,
            "clean_copy": self.clean_copy,
            "attempts": self.attempts.iter().map(|a| json!({
                "attempt": a.attempt, "outcome": a.outcome, "reason": a.reason,
                "verdict": a.verdict, "duration_ms": a.duration_ms,
                "diag": a.diag,
                "detail": a.detail,
                "checks": a.checks.iter().map(|c| json!({"name": c.name, "command": c.command, "ok": c.ok, "skipped": c.skipped, "duration_ms": c.duration_ms, "note": c.note})).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "line": self.line(),
        })
    }
}

fn first_line(text: &str) -> String {
    clip(text.lines().next().unwrap_or(""), 300)
}

/// A reason code in words.
pub(crate) fn reason_text(reason: &str) -> &'static str {
    match reason {
        "timeout" => "se agotó el tiempo del reparador",
        "command_failed" => "el comando del reparador falló",
        "no_verdict" => "el reparador no dejó veredicto",
        "auth" => "el modelo no pudo autenticarse dentro del sandbox: configura auth_token_file",
        "auth_token_file" => "el archivo auth_token_file no sirve",
        "cannot" => "el reparador dijo que no puede",
        "test_wrong" => "el reparador dice que la prueba está mal o contradice el cambio",
        "rerun_failed" => "las pruebas que fallaron siguen fallando",
        "check_failed" => "el check del proyecto falla sobre el resultado",
        "affected_failed" => "fallan las pruebas que afecta el cambio",
        "test_deleted" => "el resultado borra el archivo de una prueba que falló",
        "test_disabled" => "el resultado salta o desactiva una prueba",
        "test_vanished" => "el resultado quita una prueba que falló",
        "empty_diff" => "el resultado no cambia nada respecto al tronco",
        "intent_removed" => "el resultado quitó lo que el cambio hacía",
        "forbidden_path" => "el resultado toca jig.toml o reglas de ignorar",
        "not_a_file" => "el resultado deja algo que no es un archivo regular",
        "package_failed" => "no se pudo preparar o leer el paquete",
        "infrastructure" => "no se pudo construir la copia para verificar el resultado",
        "changed_during_tests" => "el resultado cambió mientras corrían las pruebas",
        "no_tests" => "no hay con qué probar el resultado",
        "reapply_conflicts" => "el cambio no se puede reaplicar sin choque sobre el tronco actual",
        "already_in_trunk" => "el tronco ya contiene el cambio",
        "repairers_busy" => "no hubo cupo para el reparador",
        "land_conflict" => "al entrar chocó con el tronco",
        "land_refused" => "el servidor no dejó entrar el resultado",
        "interrupted" => "el servidor se reinició a mitad de la reparación",
        "budget" => "se agotó el presupuesto diario de reparaciones",
        "internal" => "error interno",
        _ => "no se pudo reparar",
    }
}

/// The structured failure the report keeps (`failure`), from what the analysis found.
pub(crate) fn failure_json(failure: &Failure, labels: &[String]) -> Value {
    let wanted = |t: &FailedTest| labels.is_empty() || labels.contains(&t.id.label());
    let mut tests: Vec<&FailedTest> = failure.tests.iter().filter(|t| wanted(t)).collect();
    if tests.is_empty() {
        tests = failure.tests.iter().collect();
    }
    let loc = |l: &Location| json!({"file": l.file, "line": l.line, "package": l.package});
    json!({
        "tests": tests.iter().map(|t| json!({
            "package": t.id.package, "name": t.id.name, "target": t.id.target,
            "locations": t.locations.iter().take(6).map(loc).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "failed_packages": failure.failed_packages,
        "extra": failure.extra.iter().take(6).map(loc).collect::<Vec<_>>(),
        "overflow": failure.overflow,
    })
}

/// The inverse of [`failure_json`].
pub(crate) fn failure_from_json(v: &Value) -> Failure {
    let loc = |l: &Value| Location {
        file: l["file"].as_str().unwrap_or("").to_string(),
        line: l["line"].as_u64().unwrap_or(0) as u32,
        package: l["package"].as_str().unwrap_or("").to_string(),
    };
    Failure {
        tests: v["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| FailedTest {
                id: TestId {
                    package: t["package"].as_str().unwrap_or("").to_string(),
                    name: t["name"].as_str().unwrap_or("").to_string(),
                    target: t["target"].as_str().unwrap_or("").to_string(),
                },
                locations: t["locations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(loc)
                    .collect(),
                text: String::new(),
            })
            .collect(),
        extra: v["extra"]
            .as_array()
            .into_iter()
            .flatten()
            .map(loc)
            .collect(),
        failed_packages: v["failed_packages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        overflow: v["overflow"].as_bool().unwrap_or(false),
    }
}

/// Starts the repairer's worker of `project` once.
pub(crate) fn start_worker(project: &Arc<Project>) {
    if project.ext.repair.started.swap(true, Ordering::SeqCst) {
        return;
    }
    project.repair_recover();
    let p = Arc::clone(project);
    let _ = std::thread::Builder::new()
        .name(format!("repair-{}", p.name))
        .spawn(move || {
            loop {
                let job = p.ext.repair.take();
                let q = Arc::clone(&p);
                let of = job.of;
                let spawned = std::thread::Builder::new()
                    .name(format!("repair-{}-{of}", p.name))
                    .spawn(move || {
                        let _mark = ActiveMark {
                            runtime: &q.ext.repair,
                            of: job.of,
                        };
                        q.run_repair(&job);
                    });
                if spawned.is_err() {
                    lock(&p.ext.repair.active).remove(&of);
                }
            }
        });
}

impl Project {
    fn repair_dir(&self) -> PathBuf {
        self.store.dir().join("repair")
    }

    pub(crate) fn load_job(&self, of: u64) -> Option<JobRecord> {
        let _files = lock(&self.ext.repair.files);
        self.load_job_unlocked(of)
    }

    fn load_job_unlocked(&self, of: u64) -> Option<JobRecord> {
        let raw = std::fs::read(self.repair_dir().join("jobs").join(format!("{of}.json"))).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub(crate) fn save_job(&self, rec: &JobRecord) -> Result<()> {
        let _files = lock(&self.ext.repair.files);
        self.save_job_unlocked(rec)
    }

    fn save_job_unlocked(&self, rec: &JobRecord) -> Result<()> {
        let dir = self.repair_dir().join("jobs");
        std::fs::create_dir_all(&dir)?;
        write_atomic(
            &dir.join(format!("{}.json", rec.of)),
            &serde_json::to_vec_pretty(rec)?,
            WriteOptions {
                mode: 0o600,
                durable: true,
            },
        )?;
        Ok(())
    }

    /// Every job record, newest first.
    pub(crate) fn repair_jobs(&self) -> Vec<JobRecord> {
        let _files = lock(&self.ext.repair.files);
        let Ok(entries) = std::fs::read_dir(self.repair_dir().join("jobs")) else {
            return Vec::new();
        };
        let mut jobs: Vec<JobRecord> = entries
            .flatten()
            // A server killed while saving leaves the temporary file of the write behind.
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read(e.path()).ok())
            .filter_map(|raw| serde_json::from_slice(&raw).ok())
            .collect();
        jobs.sort_by(|a, b| b.queued_ms.cmp(&a.queued_ms).then(b.of.cmp(&a.of)));
        jobs
    }

    /// A job a crash interrupted is not started again by itself (a spend loop): it is marked failed, with
    /// how to resume it by hand.
    pub(crate) fn repair_recover(&self) {
        for mut job in self.repair_jobs() {
            if !job.is_final() {
                job.status = "failed".into();
                job.reason = "interrupted".into();
                job.detail =
                    "el servidor se reinició mientras se reparaba; no se reintenta solo".into();
                job.ended_ms = Some(now_ms());
                let _ = self.save_job(&job);
            }
        }
    }

    /// What the verifier tells the repairer after it reverted `culprit` as `revert_tx`.
    pub(crate) fn repair_after_revert(&self, culprit: &TxRecord, revert_tx: u64, tests: &[String]) {
        let Ok(cfg) = self.cfg_cached() else {
            return;
        };
        // A repair that the verifier reverts again: noted, and never repaired a second time.
        if let Some(link) = culprit
            .dossier
            .links
            .iter()
            .find(|l| l.kind == LinkKind::Repairs)
        {
            self.note_reverted_again(link.to.0, culprit.id.0, revert_tx);
            return;
        }
        if !cfg.repair.enabled() || !self.runs_commands() {
            return;
        }
        let of = culprit.id.0;
        // Once per change: a failed repair is not tried again by itself.
        if self.load_job(of).is_some() {
            return;
        }
        let mut rec = JobRecord::new(of, revert_tx, Trigger::Auto);
        rec.max_attempts = cfg.repair.max_attempts();
        rec.command = cfg.repair.command(&cfg.resolver).unwrap_or_default();
        if tests.is_empty() {
            rec.status = "skipped".into();
            rec.reason = "no_tests".into();
            rec.detail = "el verificador no identificó la prueba que falló".into();
            rec.ended_ms = Some(now_ms());
            let _ = self.save_job(&rec);
            return;
        }
        let day_ago = now_ms().saturating_sub(24 * 3600 * 1000);
        let today = self
            .repair_jobs()
            .iter()
            .filter(|j| j.trigger == "auto" && j.queued_ms >= day_ago && j.status != "skipped")
            .count();
        if today >= cfg.repair.runs_per_day() as usize {
            rec.status = "failed".into();
            rec.reason = "budget".into();
            rec.detail = format!(
                "ya hubo {today} reparaciones automáticas en las últimas 24 h (max_runs_per_day = {})",
                cfg.repair.runs_per_day()
            );
            rec.ended_ms = Some(now_ms());
            let _ = self.save_job(&rec);
            return;
        }
        if self.save_job(&rec).is_err() {
            return;
        }
        self.ext.repair.enqueue(Job {
            of,
            revert_tx,
            trigger: Trigger::Auto,
            recheck: false,
        });
    }

    fn note_reverted_again(&self, repair_revert: u64, tx: u64, revert_tx: u64) {
        let Ok(record) = self.store.record(TxId(repair_revert)) else {
            return;
        };
        let TxKind::Revert { of } = record.kind else {
            return;
        };
        if let Some(mut job) = self.load_job(of.0) {
            job.reverted_again = Some(Again { tx, revert_tx });
            let _ = self.save_job(&job);
        }
    }

    /// `repair(tx)`: queues the repair of a reverted change (contract F11 §3).
    pub(crate) fn repair_request(&self, tx: TxId, once: bool, recheck: bool) -> Result<Value> {
        // The repairer and its checks run project commands.
        self.exec_permit()?;
        let record = self.store.record(tx)?;
        let list = self.revert_list()?;
        let (of, revert_tx) = match record.kind {
            TxKind::Revert { of } => (of.0, tx.0),
            TxKind::Land => match list.iter().find(|(_, of)| *of == tx.0) {
                Some((r, _)) => (tx.0, *r),
                None => {
                    return Err(JigError::invalid(format!(
                        "@{} no fue revertido; solo se reparan cambios revertidos",
                        tx.0
                    )));
                }
            },
            TxKind::Import | TxKind::Origin => {
                return Err(JigError::invalid(
                    "el primer cambio de un tronco (importación o nacimiento) no se repara",
                ));
            }
        };
        if recheck {
            return self.recheck_request(of);
        }
        let cfg = self.cfg_cached()?;
        if !cfg.repair.enabled() && !once {
            return Err(JigError::invalid(
                "[repair] está apagado en este proyecto: no hay reparador configurado. Para encenderlo, entra al tronco un jig.toml con [repair] enabled = true y command = \"...\" (o usa el command de [resolver]); para un intento puntual sin encenderlo: jig repair @N --once",
            )
            .with_details(json!({"reason": "repair_off", "of": of})));
        }
        if cfg.repair.command(&cfg.resolver).is_none() {
            return Err(JigError::invalid(
                "no hay comando de reparación: define [repair] command (o [resolver] command) en jig.toml",
            )
            .with_details(json!({"reason": "no_command", "of": of})));
        }
        if let Some(job) = self.load_job(of)
            && job.status == "entered"
            && job.reverted_again.is_none()
        {
            return Err(JigError::invalid(format!(
                "@{of} ya tiene una reparación dentro del tronco (@{}); si ya no sirve, vuelve a reaplicarlo a mano: jig reapply @{of}",
                job.tx.unwrap_or_default()
            ))
            .with_details(json!({"reason": "already_repaired", "of": of, "tx": job.tx})));
        }
        let trigger = if cfg.repair.enabled() {
            Trigger::Manual
        } else {
            Trigger::Once
        };
        if self.ext.repair.is_active(of) {
            let status = self.load_job(of).map(|j| j.status);
            return Ok(json!({
                "of": of, "revert_tx": revert_tx, "queued": false, "already": true,
                "status": status.unwrap_or_else(|| "running".into()),
            }));
        }
        let mut rec = JobRecord::new(of, revert_tx, trigger);
        rec.max_attempts = cfg.repair.max_attempts();
        rec.command = cfg.repair.command(&cfg.resolver).unwrap_or_default();
        self.save_job(&rec)?;
        if !self.ext.repair.enqueue(Job {
            of,
            revert_tx,
            trigger,
            recheck: false,
        }) {
            return Ok(
                json!({"of": of, "revert_tx": revert_tx, "queued": false, "already": true, "status": "running"}),
            );
        }
        Ok(json!({
            "of": of,
            "revert_tx": revert_tx,
            "queued": true,
            "trigger": trigger.name(),
            "max_attempts": rec.max_attempts,
            "status": "queued",
        }))
    }

    /// `repair(tx, recheck)`: queues the server's own checks, again, on the result kept from the last
    /// attempt of the repair of `of` (contract F12.1 §3). No model is called, so `[repair] enabled` and its
    /// command do not matter; it needs a kept result that still applies on the trunk.
    fn recheck_request(&self, of: u64) -> Result<Value> {
        let Some(mut rec) = self.load_job(of) else {
            return Err(JigError::invalid(format!(
                "@{of} no tiene ningún intento de reparación que recomprobar; para un intento con el modelo: jig repair @{of}"
            ))
            .with_details(json!({"reason": "no_attempt", "of": of})));
        };
        if self.ext.repair.is_active(of) || !rec.is_final() {
            return Ok(json!({
                "of": of, "revert_tx": rec.revert_tx, "queued": false, "already": true,
                "status": rec.status,
            }));
        }
        if rec.status == "entered" && rec.reverted_again.is_none() {
            return Err(JigError::invalid(format!(
                "@{of} ya tiene una reparación dentro del tronco (@{}); si ya no sirve, vuelve a reaplicarlo a mano: jig reapply @{of}",
                rec.tx.unwrap_or_default()
            ))
            .with_details(json!({"reason": "already_repaired", "of": of, "tx": rec.tx})));
        }
        let cfg = self.tip_config()?;
        let (tip, tip_manifest, _) = self.tip_state()?;
        let opened = self.recheck_open(&rec, tip, &tip_manifest, &cfg)?;
        let revert_tx = rec.revert_tx;
        rec.status = "queued".into();
        rec.queued_ms = now_ms();
        rec.started_ms = None;
        rec.ended_ms = None;
        self.save_job(&rec)?;
        let job = Job {
            of,
            revert_tx,
            trigger: Trigger::Manual,
            recheck: true,
        };
        if !self.ext.repair.enqueue(job) {
            return Ok(
                json!({"of": of, "revert_tx": revert_tx, "queued": false, "already": true, "status": "running"}),
            );
        }
        Ok(json!({
            "of": of,
            "revert_tx": revert_tx,
            "queued": true,
            "recheck": true,
            "attempt": opened.origin,
            "trigger": Trigger::Manual.name(),
            "status": "queued",
        }))
    }

    /// The repairs the panel, `jig verify` and the board show: the latest few.
    pub(crate) fn repair_panel(&self) -> Vec<Value> {
        self.repair_jobs()
            .iter()
            .take(PANEL_JOBS)
            .map(JobRecord::view)
            .collect()
    }

    /// A short view of the repair of `of`, for the notice its author gets.
    pub(crate) fn repair_brief(&self, of: u64) -> Option<Value> {
        let job = self.load_job(of)?;
        Some(json!({"status": job.status, "line": job.line()}))
    }

    /// Whether the repair that entered as `tx` was verified on a rebuilt copy.
    pub(crate) fn repair_used_clean_copy(&self, tx: u64) -> bool {
        self.repair_evidence(tx)
            .is_some_and(|e| e["clean_copy"] == true)
    }

    /// Where the evidence of an entered repair is kept (`jig show` reads it).
    pub(crate) fn repair_evidence_path(&self, tx: u64) -> PathBuf {
        self.repair_dir().join("entered").join(format!("{tx}.json"))
    }

    /// The evidence of the repair that entered as `tx`, if it is one.
    pub(crate) fn repair_evidence(&self, tx: u64) -> Option<Value> {
        let raw = std::fs::read(self.repair_evidence_path(tx)).ok()?;
        serde_json::from_slice(&raw).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;

    #[test]
    fn a_half_saved_repair_job_is_not_a_second_job() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "p").unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        project
            .save_job(&JobRecord::new(2, 3, Trigger::Auto))
            .unwrap();
        let jobs = project.repair_dir().join("jobs");
        std::fs::copy(jobs.join("2.json"), jobs.join(".2.json.tmp.1.0")).unwrap();
        assert_eq!(project.repair_jobs().len(), 1);
    }

    fn parse(text: &str) -> ProjectConfig {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn the_failure_survives_the_report_and_keeps_only_the_tests_the_revert_named() {
        let failure = Failure {
            tests: vec![
                FailedTest {
                    id: TestId {
                        package: "p".into(),
                        name: "TestA/x".into(),
                        target: String::new(),
                    },
                    locations: vec![Location {
                        file: "a_test.go".into(),
                        line: 7,
                        package: "p".into(),
                    }],
                    text: "long".into(),
                },
                FailedTest {
                    id: TestId {
                        package: "p".into(),
                        name: "TestB".into(),
                        target: "--lib".into(),
                    },
                    locations: vec![],
                    text: String::new(),
                },
            ],
            extra: vec![],
            failed_packages: vec!["q".into()],
            overflow: false,
        };
        let all = failure_from_json(&failure_json(&failure, &[]));
        assert_eq!(all.tests.len(), 2);
        assert_eq!(all.tests[0].locations[0].line, 7);
        assert_eq!(all.tests[1].id.target, "--lib");
        assert_eq!(all.failed_packages, ["q"]);
        let one = failure_from_json(&failure_json(&failure, &["p::TestB".to_string()]));
        assert_eq!(one.tests.len(), 1);
        assert_eq!(one.tests[0].id.name, "TestB");
        // Labels that name nothing keep everything: a report is never left without its tests.
        assert_eq!(
            failure_from_json(&failure_json(&failure, &["zzz".to_string()]))
                .tests
                .len(),
            2
        );
    }

    fn attempt(outcome: &str, reason: &str, verdict: Option<&str>) -> AttemptLog {
        AttemptLog {
            attempt: 1,
            outcome: outcome.into(),
            reason: reason.into(),
            detail: String::new(),
            verdict: verdict.map(str::to_string),
            explanation: String::new(),
            duration_ms: 0,
            started_ms: 0,
            checks: Vec::new(),
            diag: None,
            recheck_of: None,
        }
    }

    #[test]
    fn only_a_result_the_model_declared_fixed_and_the_server_refused_can_be_rechecked() {
        use crate::repair_run::recheckable;
        assert!(recheckable(&attempt(
            "rejected",
            "affected_failed",
            Some("resuelto")
        )));
        assert!(recheckable(&attempt(
            "rejected",
            "check_failed",
            Some("resuelto")
        )));
        assert!(!recheckable(&attempt("rejected", "affected_failed", None)));
        assert!(!recheckable(&attempt(
            "rejected",
            "cannot",
            Some("no puedo")
        )));
        assert!(!recheckable(&attempt("rejected", "timeout", None)));
        assert!(!recheckable(&attempt("accepted", "", Some("resuelto"))));
    }

    #[test]
    fn an_attempt_record_written_before_f12_1_still_reads() {
        let old = r#"{"attempt":1,"outcome":"rejected","reason":"affected_failed","detail":"d","verdict":"resuelto","explanation":"e","duration_ms":5,"started_ms":1,"checks":[{"name":"affected","command":"c","ok":false,"duration_ms":2}],"diag":{"auth_failure":false,"cost_usd":0.5,"duration_ms":9,"exit_code":0,"output_tail":"","timed_out":false}}"#;
        let a: AttemptLog = serde_json::from_str(old).unwrap();
        assert_eq!(a.recheck_of, None);
        assert_eq!(a.diag.unwrap().cost_usd, Some(0.5));
        assert!(
            !serde_json::to_string(&attempt("rejected", "x", None))
                .unwrap()
                .contains("recheck_of")
        );
    }

    #[test]
    fn a_job_says_how_it_ended_and_what_to_do_next() {
        let mut job = JobRecord::new(39, 44, Trigger::Auto);
        assert!(job.line().contains("en cola"));
        job.status = "failed".into();
        job.reason = "rerun_failed".into();
        job.detail = "`go test` terminó con código 1\nmás".into();
        let line = job.line();
        assert!(
            line.starts_with("reparación de @39 falló: las pruebas que fallaron siguen fallando")
        );
        assert!(
            line.ends_with("para retomarlo a mano: jig reapply @39"),
            "{line}"
        );
        assert!(!line.contains('\n'));
        job.status = "entered".into();
        job.tx = Some(50);
        assert_eq!(job.line(), "reparación de @39 entró como @50");
        job.reverted_again = Some(Again {
            tx: 50,
            revert_tx: 51,
        });
        assert!(job.line().contains("no se reintenta sola"));
        job.status = "skipped".into();
        job.detail = "sin prueba".into();
        assert!(job.line().contains("jig repair @39"));
    }

    #[test]
    fn it_is_off_by_default_and_takes_what_it_does_not_set_from_the_resolver() {
        let off = parse("[commands]\ntest = \"t\"\n");
        assert!(!off.repair.enabled());
        off.validate().unwrap();
        let cfg = parse(
            "[resolver]\ncommand = \"sh r.sh\"\nnetwork = true\nmax_parallel = 3\nenv_passthrough = [\"A\"]\n[repair]\nenabled = true\n",
        );
        cfg.validate().unwrap();
        let rs = &cfg.repair;
        assert_eq!(rs.command(&cfg.resolver).as_deref(), Some("sh r.sh"));
        assert!(rs.network(&cfg.resolver));
        assert_eq!(rs.max_parallel(&cfg.resolver), 3);
        assert_eq!(rs.env_passthrough(&cfg.resolver), ["A"]);
        assert!(rs.sandbox(&cfg.resolver));
        assert_eq!(rs.max_attempts(), 1);
        assert_eq!(rs.timeout().as_secs(), 900);
        assert!(!rs.allow_test_changes() && rs.affected() && !rs.full_verify());
        let own = parse(
            "[resolver]\ncommand = \"sh r.sh\"\n[repair]\nenabled = true\ncommand = \"sh mine.sh\"\nnetwork = false\nmax_attempts = 2\n",
        );
        own.validate().unwrap();
        assert_eq!(
            own.repair.command(&own.resolver).as_deref(),
            Some("sh mine.sh")
        );
        assert!(!own.repair.network(&own.resolver));
        assert_eq!(own.repair.max_attempts(), 2);
    }

    #[test]
    fn a_repair_setting_that_makes_no_sense_does_not_validate() {
        for (text, what) in [
            ("[repair]\nenabled = true\n", "command"),
            ("[repair]\nmax_attempts = 3\n", "max_attempts"),
            ("[repair]\nmax_attempts = 0\n", "max_attempts"),
            ("[repair]\ntimeout_s = 0\n", "timeout_s"),
            ("[repair]\nmax_parallel = 99\n", "max_parallel"),
            ("[repair]\nmax_runs_per_day = 0\n", "max_runs_per_day"),
            ("[repair]\ncommand = \" \"\n", "command"),
            ("[repair]\nenv_passthrough = [\"A B\"]\n", "env_passthrough"),
            ("[repair]\nfuture = 1\n", ""),
        ] {
            let cfg: std::result::Result<ProjectConfig, _> = toml::from_str(text);
            let err = match cfg {
                Ok(c) => c.validate().unwrap_err().message,
                Err(e) => e.to_string(),
            };
            assert!(err.contains(what), "{text}: {err}");
        }
    }
}
