//! F12.1: `jig repair @N --recheck`. The model said `resuelto` and the server refused the result with its own
//! checks (a failing environment, a fixable `affected`): the package is kept (`keep_failed = true`), so the
//! server can check that same result again, without calling any model, and enter it like a normal repair.

use super::*;
use jig_types::tr;

/// Why an attempt may be checked again: the model declared the fix and the server refused what it left.
const RECHECKABLE: &[&str] = &[
    "check_failed",
    "rerun_failed",
    "affected_failed",
    "test_deleted",
    "test_disabled",
    "test_vanished",
    "empty_diff",
    "intent_removed",
    "forbidden_path",
    "not_a_file",
    "changed_during_tests",
    "land_conflict",
    "land_refused",
    crate::verify_copy::INFRASTRUCTURE,
];

/// Whether the result of this attempt can be checked again.
pub(crate) fn recheckable(a: &AttemptLog) -> bool {
    a.outcome == "rejected"
        && a.verdict.as_deref() == Some(Verdict::Resolved.name())
        && RECHECKABLE.contains(&a.reason.as_str())
}

fn refuse(of: u64, reason: &str, message: String) -> JigError {
    JigError::invalid(message).with_details(json!({"reason": reason, "of": of}))
}

/// A kept package, open and ready to be checked again.
pub(crate) struct Opened {
    pub dir: PathBuf,
    /// The package's id (its folder name).
    pub id: String,
    /// The attempt that made it.
    pub origin: u32,
    /// The trunk it was made on.
    pub package_tip: u64,
    pub package_tip_manifest: Manifest,
    pub cache: StatCache,
}

impl Project {
    /// The package kept for attempt `origin` of the repair of `of` (the newest if the name repeats).
    pub(crate) fn kept_package(&self, of: u64, origin: u32) -> Option<PathBuf> {
        let prefix = format!("repair-{of}-{origin}-");
        std::fs::read_dir(self.packages_dir())
            .ok()?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let at: u128 = name.strip_prefix(&prefix)?.parse().ok()?;
                Some((at, e.path()))
            })
            .filter(|(_, p)| p.join(REPAIR_DIR).join("repair.json").is_file())
            .max_by_key(|(at, _)| *at)
            .map(|(_, p)| p)
    }

    /// Whether the startup cleanup must leave this folder of `.resolve/`: the kept result of the last
    /// attempt of a repair that failed and can be checked again.
    pub(crate) fn keeps_for_recheck(&self, name: &str) -> bool {
        let Some(rest) = name.strip_prefix("repair-") else {
            return false;
        };
        let mut parts = rest.splitn(3, '-');
        let (Some(Ok(of)), Some(Ok(attempt))) = (
            parts.next().map(str::parse::<u64>),
            parts.next().map(str::parse::<u32>),
        ) else {
            return false;
        };
        self.load_job(of).is_some_and(|job| {
            job.is_final()
                && job
                    .attempts
                    .last()
                    .is_some_and(|a| recheckable(a) && a.recheck_of.unwrap_or(a.attempt) == attempt)
        })
    }

    // lang:begin
    /// Opens the kept result of the last attempt of `rec`, or says why it cannot be checked again: no
    /// attempt, the model did not declare the fix, no package, or the trunk moved so that it no longer
    /// applies cleanly.
    pub(crate) fn recheck_open(
        &self,
        rec: &JobRecord,
        tip: TxId,
        tip_manifest: &Manifest,
        cfg: &ProjectConfig,
    ) -> std::result::Result<Opened, JigError> {
        let of = rec.of;
        let again = tr!(es: "para un intento nuevo con el modelo: jig repair @{of}", en: "for a new attempt with the model: jig repair @{of}");
        let Some(last) = rec.attempts.last() else {
            return Err(refuse(
                of,
                "no_attempt",
                tr!(es: "@{of} no tiene ningún intento de reparación que recomprobar; {again}", en: "@{of} has no repair attempt to recheck; {again}"),
            ));
        };
        if !recheckable(last) {
            return Err(refuse(
                of,
                "not_recheckable",
                tr!(es: "el último intento de @{of} (el {}) terminó como «{}»{}: no hay un resultado del modelo que el servidor haya rechazado y se pueda recomprobar; {again}", en: "the last attempt of @{of} (number {}) ended as “{}”{}: there is no result of the model that the server rejected and that can be rechecked; {again}", last.attempt,
                last.reason,
                match last.verdict.as_deref() {
                    Some(v) => tr!(es: " con veredicto «{v}»", en: " with verdict “{v}”"),
                    None => tr!(es: " sin veredicto «resuelto»", en: " without a “resolved” verdict"),
                }),
            ));
        }
        let origin = last.recheck_of.unwrap_or(last.attempt);
        let Some(dir) = self.kept_package(of, origin) else {
            return Err(refuse(
                of,
                "no_package",
                tr!(es: "el paquete del intento {origin} de @{of} ya no existe (keep_failed = false, o se limpió): no hay resultado que recomprobar; {again}", en: "the package of attempt {origin} of @{of} no longer exists (keep_failed = false, or it was cleaned up): there is no result to recheck; {again}"),
            ));
        };
        let id = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let rdir = dir.join(REPAIR_DIR);
        let package: Value = std::fs::read(rdir.join("repair.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or(Value::Null);
        let (Some(package_tip), true) = (
            package["tip_tx"].as_u64(),
            package["change"]["tx"].as_u64() == Some(of),
        ) else {
            return Err(refuse(
                of,
                "bad_package",
                tr!(es: "el paquete {id} no es legible o no es el de @{of}; {again}", en: "package {id} cannot be read or is not the one of @{of}; {again}"),
            ));
        };
        match read_verdict_at(&rdir.join("verdict.json")) {
            Ok(v) if v.verdict == Verdict::Resolved => {}
            _ => {
                return Err(refuse(
                    of,
                    "bad_package",
                    tr!(es: "el paquete {id} ya no trae el veredicto «resuelto»; {again}", en: "package {id} no longer carries the “resolved” verdict; {again}"),
                ));
            }
        }
        let package_tip_manifest = self.store.manifest(TxId(package_tip)).map_err(|e| {
            refuse(
                of,
                "bad_package",
                tr!(es: "el tronco @{package_tip} del paquete no se pudo leer: {}", en: "trunk @{package_tip} of the package could not be read: {}", e.message),
            )
        })?;
        let mut cache = StatCache::default();
        let redone = self.store.manifest(TxId(of))?;
        self.set_secret_brakes(&mut cache, &[&package_tip_manifest, &redone])?;
        let tree = scan(&dir, &self.store, &mut cache)
            .map_err(|e| {
                refuse(
                    of,
                    "bad_package",
                    tr!(es: "no se pudo leer el paquete {id}: {}", en: "could not read package {id}: {}", e.message),
                )
            })?
            .manifest;
        // The result was made on `package_tip`; the trunk may have moved since.
        let kit = MergeKit::new(&self.store, cfg)?;
        let redo = redo_change(&package_tip_manifest, &tree, tip_manifest, &kit.merger());
        if !redo.conflicts.is_empty() {
            let paths: Vec<&str> = redo.conflicts.iter().map(|c| c.path.as_str()).collect();
            return Err(refuse(
                of,
                "trunk_moved",
                tr!(es: "el tronco avanzó de @{package_tip} a @{} y el resultado conservado ya no aplica sin choque en {}; no se recomprueba. {again}", en: "the trunk moved from @{package_tip} to @{} and the kept result no longer applies without a clash in {}; it is not rechecked. {again}", tip.0,
                    paths.join(", ")),
            ));
        }
        if diff(tip_manifest, &redo.tree).is_empty() {
            return Err(refuse(
                of,
                "already_in_trunk",
                tr!(es: "el tronco @{} ya contiene el resultado conservado de @{of}", en: "trunk @{} already contains the kept result of @{of}", tip.0),
            ));
        }
        Ok(Opened {
            dir,
            id,
            origin,
            package_tip,
            package_tip_manifest,
            cache,
        })
    }
    // lang:end

    /// The job of a recheck: one attempt, without the repairer.
    pub(super) fn recheck_loop(&self, job: &Job, rec: &mut JobRecord) -> Result<()> {
        let cfg = self.tip_config()?;
        let attempt = rec.attempts.last().map_or(1, |a| a.attempt + 1);
        rec.attempt = attempt;
        rec.max_attempts = rec.max_attempts.max(attempt);
        rec.status = "running".into();
        self.save_job(rec)?;
        let Attempted { log, step } = self.repair_recheck(job, rec, attempt, &cfg)?;
        rec.attempts.push(log.clone());
        match step {
            Step::Entered(tx) => {
                rec.status = "entered".into();
                rec.tx = Some(tx);
                rec.clean_copy = self.repair_used_clean_copy(tx);
            }
            Step::Held => rec.status = "held".into(),
            Step::Retry | Step::Stop => {
                rec.status = "failed".into();
                rec.reason = log.reason;
                rec.detail = log.detail;
            }
        }
        Ok(())
    }

    /// The acceptance of the server, again, on the result kept from the last attempt; if it passes, the
    /// result enters through the normal `land` (the same links, the same dossier).
    fn repair_recheck(
        &self,
        job: &Job,
        rec: &JobRecord,
        attempt: u32,
        cfg: &ProjectConfig,
    ) -> Result<Attempted> {
        let started = Instant::now();
        let started_ms = now_ms();
        let of = job.of;
        let last = rec.attempts.last().cloned().ok_or_else(|| {
            JigError::internal(
                tr!(es: "no hay intento que recomprobar", en: "there is no attempt to recheck"),
            )
        })?;
        let origin = last.recheck_of.unwrap_or(last.attempt);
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
            // What the model's run cost is what the original attempt spent: nothing new was spent.
            diag: last.diag.clone(),
            recheck_of: Some(origin),
        };
        let stop = |reason: &str, detail: String| Attempted {
            log: log(
                "rejected",
                reason,
                detail,
                last.verdict.clone(),
                last.explanation.clone(),
                Vec::new(),
            ),
            step: Step::Stop,
        };
        let (tip, tip_manifest, _) = self.tip_state()?;
        let rs = &cfg.repair;
        let opened = match self.recheck_open(rec, tip, &tip_manifest, cfg) {
            Ok(o) => o,
            Err(e) => return Ok(stop("recheck_refused", e.message)),
        };
        let Opened {
            dir,
            id,
            package_tip,
            package_tip_manifest,
            mut cache,
            ..
        } = opened;
        // The package stays unless the result enters.
        let mut pkg = PackageDir {
            path: dir,
            keep: true,
        };
        let original = self.store.record(TxId(of))?;
        let before = self.store.manifest(TxId(of - 1))?;
        let after = self.store.manifest(TxId(of))?;
        let Inputs {
            failure,
            rerun,
            rerun_scope,
            ..
        } = match self.repair_inputs(job.revert_tx, of, cfg) {
            Ok(i) => i,
            Err(detail) => return Ok(stop("no_tests", detail)),
        };
        // What the package was before the repairer touched it: the change laid over its trunk.
        let kit = MergeKit::new(&self.store, cfg)?;
        let redo = redo_change(&before, &after, &package_tip_manifest, &kit.merger());
        if !redo.conflicts.is_empty() {
            return Ok(stop(
                "package_failed",
                format!(
                    "no se pudo reconstruir la base del intento {origin}: @{of} ya no se reaplica sobre @{package_tip}"
                ),
            ));
        }
        let prepared = redo.tree;
        let mut rules_before: BTreeMap<String, jig_types::Hash> = BTreeMap::new();
        for (path, entry) in &prepared.entries {
            if is_rule_file(path.as_str())
                && let Ok(bytes) = self.store.read(&entry.hash)
            {
                rules_before.insert(path.as_str().to_string(), jig_types::Hash::of(&bytes));
            }
        }
        // The `.ignore` the package builder generates when the project does not track one.
        if let Ok(name) = RelPath::new(".ignore")
            && prepared.get(&name).is_none()
        {
            rules_before.insert(
                ".ignore".to_string(),
                jig_types::Hash::of(
                    crate::resolve::package_ignore_text(cfg, &package_tip_manifest)?.as_bytes(),
                ),
            );
        }
        let globs = rs
            .test_globs(&cfg.resolver)
            .unwrap_or_else(default_test_globs);
        let protected = self.protected_tests(&prepared, failure.as_ref(), &globs);
        let change_paths: BTreeSet<String> = diff(&before, &after)
            .iter()
            .map(|c| c.path.as_str().to_string())
            .collect();
        let wait = rs
            .timeout()
            .saturating_mul(2)
            .min(Duration::from_secs(3600));
        let Some(slot) = self.resolver.acquire(rs.max_parallel(&cfg.resolver), wait) else {
            return Ok(stop(
                "repairers_busy",
                "no hubo cupo para recomprobar en el plazo".into(),
            ));
        };
        let env = package_env(self, cfg, &id, slot.index);
        let check = cfg.commands.check.clone();
        let acceptance = self.repair_accept(
            &Accept {
                permit: self.exec_permit()?,
                dir: &pkg.path,
                cfg,
                env: &env,
                prepared: &prepared,
                tip_manifest: &package_tip_manifest,
                tip_tx: package_tip,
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
                return Ok(Attempted {
                    log: log(
                        "rejected",
                        r.reason,
                        r.detail,
                        last.verdict.clone(),
                        last.explanation.clone(),
                        r.checks,
                    ),
                    step: Step::Stop,
                });
            }
        };
        // It enters through the normal `land`, laid over the trunk as it is now.
        pkg.keep = false;
        self.repair_enter(Enter {
            job,
            original: &original,
            package_tip: &package_tip_manifest,
            accepted: &accepted,
            cfg,
            attempt,
            max_attempts: rec.max_attempts,
            command: &rec.command,
            verdict_name: last.verdict.clone(),
            explanation: last.explanation.clone(),
            rerun: &rerun,
            rerun_scope,
            failure: failure.as_ref(),
            protected: &protected,
            package_tip_tx: package_tip,
            started,
            keep: true,
            dir: &mut pkg,
            log: &log,
            cost_usd: last.diag.as_ref().and_then(|d| d.cost_usd),
            recheck_of: Some(origin),
        })
    }
}
