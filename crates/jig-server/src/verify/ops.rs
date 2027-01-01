//! The protocol side of F4: new operations, and what the existing ones gain (contract §10).

use jig_types::tr;
use std::time::Duration;

use jig_heal::redo_change;
use jig_types::{Change, ChangeOp, ErrorCode, Hash, JigError, TxId, TxKind};
use serde_json::{Value, json};

use super::receipts::{self, RunReceipt};
use super::settings::GreenLevel;
use super::state::clip;
use crate::gc::GcOptions;
use crate::project::{FolderCtx, Photo, Project};
use crate::rulemerge::MergeKit;
use crate::server::{Server, tx_arg};
use crate::util::{Args, Result, lock};

// lang:begin
/// Runs `core` (the server's own dispatch) around F4: handles the new operations and annotates the
/// answers of the old ones.
pub(crate) fn around(
    server: &Server,
    op: &str,
    args: &Args<'_>,
    core: impl FnOnce(&Args<'_>) -> Result<Value>,
) -> Result<Value> {
    match op {
        "verify_status" => return server.project(args.str("project")?)?.panel(),
        "verify_dismiss" => {
            let person = args.opt_str("person")?;
            if let Some(tx) = args.opt_u64("held")? {
                return server.project(args.str("project")?)?.dismiss_hold(
                    tx,
                    args.opt_str("agent")?.unwrap_or("desconocido"),
                    person,
                    args.str("reason")?,
                );
            }
            let id = args.opt_u64("incident")?.ok_or_else(|| {
                JigError::invalid(tr!(es: "falta 'incident'", en: "'incident' is missing"))
            })?;
            return server.project(args.str("project")?)?.dismiss_incident(
                id,
                args.opt_str("agent")?.unwrap_or("desconocido"),
                person,
                args.str("reason")?,
            );
        }
        "verify_accept_rules" => {
            let tx = tx_arg(args)?
                .ok_or_else(|| JigError::invalid(tr!(es: "falta 'tx'", en: "'tx' is missing")))?;
            let project = server.project(args.str("project")?)?;
            if args.flag("preview") {
                return project.accept_preview(tx);
            }
            return project.accept_rules(
                tx,
                args.opt_str("agent")?,
                args.opt_str("person")?,
                args.str("reason")?,
            );
        }
        "verify_forget" => {
            return server
                .project(args.str("project")?)?
                .forget_receipts(tx_arg(args)?);
        }
        "verify_cancel" => return server.project(args.str("project")?)?.cancel_run(),
        "verify_now" => {
            let project = server.project(args.str("project")?)?;
            project.cfg_cached()?.verify.removed_keys()?;
            let full = args.flag("full");
            if full {
                project.ext.verify.force_full();
            } else {
                project.ext.verify.force();
            }
            return Ok(json!({
                "queued": true,
                "full": full,
                "tip": project.store.tip().0,
                "rounds": project.ext.verify.rounds.load(std::sync::atomic::Ordering::SeqCst),
            }));
        }
        "repair" => {
            let tx = tx_arg(args)?
                .ok_or_else(|| JigError::invalid(tr!(es: "falta 'tx'", en: "'tx' is missing")))?;
            return server.project(args.str("project")?)?.repair_request(
                TxId(tx),
                args.flag("once"),
                args.flag("recheck"),
            );
        }
        "reapply" => {
            let tx = tx_arg(args)?
                .ok_or_else(|| JigError::invalid(tr!(es: "falta 'tx'", en: "'tx' is missing")))?;
            return server.project(args.str("project")?)?.reapply(
                TxId(tx),
                args.opt_str("agent")?,
                args.opt_str("model")?,
            );
        }
        "gc" => {
            let mut options = GcOptions {
                dry_run: args.flag("dry_run"),
                ..GcOptions::default()
            };
            if let Some(s) = args.opt_u64("grace_s")? {
                options.grace = Duration::from_secs(s);
            }
            if let Some(d) = args.opt_u64("receipts_days")? {
                options.receipts_days = d;
            }
            if let Some(d) = args.opt_u64("stale_days")? {
                options.stale_days = d;
            }
            if let Some(w) = args.opt_u64("wait_s")? {
                options.wait = Duration::from_secs(w.min(3600));
            }
            options.repack = args.flag("repack");
            options.verify = args.flag("verify");
            if let Some(d) = args.opt_u64("max_depth")? {
                options.max_depth = d.clamp(1, 200) as u8;
            }
            return server.project(args.str("project")?)?.gc(&options);
        }
        "export" | "git_export" if args.flag("green") => {
            let project = server.project(args.str("project")?)?;
            let cfg = project.cfg_cached()?;
            cfg.verify.removed_keys()?;
            // `None` in `want` is any green at all (`--green=fast`).
            let want = match args.opt_str("level")? {
                Some("full") => Some(GreenLevel::Full),
                Some("fast" | "any") => None,
                Some(other) => {
                    return Err(JigError::invalid(
                        tr!(es: "--green={other} no existe: usa --green=full (verde completo) o --green=fast (cualquier verde, también el rápido)", en: "--green={other} does not exist: use --green=full (full green) or --green=fast (any green, fast ones too)"),
                    ));
                }
                None => Some(project.effective_rules(&cfg.rules()).green),
            };
            if args.flag("verify") {
                let wait = args.opt_u64("queue_timeout_s")?.unwrap_or(QUEUE_TIMEOUT_S);
                project.verify_for_export(want, Duration::from_secs(wait))?;
            }
            let (green, full, chosen) = project.vstate(|s| {
                (
                    s.green.clone(),
                    s.green_full.clone(),
                    marker_for(s, want).cloned(),
                )
            });
            let tip = project.store.tip().0;
            let Some(chosen) = chosen else {
                let mut error = missing_green(want, green.as_ref(), tip);
                if let Some(b) = project.vstate(|s| s.blocked.clone()) {
                    error.message = format!("{} {}", error.message, b.why);
                }
                return Err(error);
            };
            let mut with_tx = args.0.clone();
            with_tx["tx"] = json!(chosen.tx);
            let mut out = core(&Args(&with_tx))?;
            out["green"] = json!(true);
            out["level"] = json!(want.map_or("any", GreenLevel::name));
            out["green_kind"] = json!(chosen.kind);
            out["not_run"] = json!(chosen.not_run);
            out["tip"] = json!(tip);
            out["green_tx"] = json!(green.as_ref().map(|g| g.tx));
            out["green_full_tx"] = json!(full.as_ref().map(|g| g.tx));
            out["green_scope"] = json!(chosen.scope);
            return Ok(out);
        }
        _ => {}
    }
    let mut result = core(args)?;
    decorate(server, op, args, &mut result);
    Ok(result)
}
// lang:end

/// Adds `trunk`, `notices`, the reversion links and `no_land` to the answers that carry them.
fn decorate(server: &Server, op: &str, args: &Args<'_>, result: &mut Value) {
    let agent = args.0.get("agent").and_then(Value::as_str);
    let project = match op {
        "start" | "folders" | "log" | "show" => args.str("project").and_then(|p| server.project(p)),
        // A `land` by files, with no folder, names its project (and trunk).
        "land" if args.0.get("folder").is_none() => {
            args.str("project")
                .and_then(|p| match args.0.get("trunk").and_then(Value::as_str) {
                    Some(trunk) => server.trunk_project(p, trunk),
                    None => server.project(p),
                })
        }
        // A `child` asked about by its path names only the project.
        "child" if args.0.get("folder").is_none() => {
            args.str("project").and_then(|p| server.project(p))
        }
        "status" | "sync" | "land" | "resolve" | "adopt" | "child" => {
            args.str("folder").and_then(|f| server.folder_project(f))
        }
        _ => return,
    };
    let Ok(project) = project else {
        return;
    };
    if matches!(op, "start" | "status")
        && project.cfg_cached().is_ok_and(|c| !c.verify.agents_test())
    {
        result["agents_test"] = json!(false);
    }
    // What the next step of these answers is depends on it.
    if matches!(
        op,
        "start" | "status" | "sync" | "resolve" | "adopt" | "child"
    ) && result.is_object()
        && let Some(no_land) = project.no_land()
    {
        result["no_land"] = no_land;
    }
    // The step `adopt` names is a `land`.
    if op == "adopt"
        && let Some(step) = jig_types::refusal::propose_step(result)
    {
        result["next"] = json!(step);
    }
    match op {
        "start" | "status" | "sync" | "land" | "folders" => {
            // On a replica only its server knows: what a `land` brought from there is kept.
            if !project.ext.hooks.upstream.written_elsewhere(&project) {
                result["will_verify"] = json!(project.will_verify());
            }
            match project.replica() {
                // A copy verifies nothing: what is green is asked of its server. A `land` already
                // brings it, and who only looks (a hook) is not made to wait for the network.
                Some(replica) => {
                    if (matches!(op, "start" | "sync") || (op == "status" && args.flag("follow")))
                        && let Some(trunk) = project.server_trunk_view(&replica)
                    {
                        result["trunk"] = trunk;
                    }
                }
                None => {
                    if let Some(trunk) = project.trunk_view(agent) {
                        result["trunk"] = trunk;
                    }
                }
            }
            if matches!(op, "start" | "status")
                && let Some(agent) = agent
            {
                let concerns = project.concerns_view(Some(agent), 10);
                if !concerns.is_empty() {
                    result["concerns"] = Value::Array(concerns);
                }
            }
            if op != "folders"
                && let Some(agent) = agent
                && let Ok(notices) = project.notices_for(agent)
                && !notices.is_empty()
            {
                result["reverted"] = Value::Array(notices);
            }
        }
        "log" => {
            if let Some(g) = project.vstate(|s| s.green.clone()) {
                result["verde"] = json!({"tx": g.tx, "kind": g.kind});
            }
            let Ok(list) = project.revert_list() else {
                return;
            };
            if let Some(records) = result["records"].as_array_mut() {
                for record in records {
                    let tx = record["tx"].as_u64().unwrap_or(0);
                    if let Some((r, _)) = list.iter().find(|(_, of)| *of == tx) {
                        record["reverted_by"] = json!(r);
                    }
                    if let Some(of) = record["kind"]["of"].as_u64() {
                        record["revert_of"] = json!(of);
                    }
                }
            }
        }
        "show" => {
            let Some(tx) = result["tx"].as_u64() else {
                return;
            };
            let Ok(list) = project.revert_list() else {
                return;
            };
            if let Some((r, _)) = list.iter().find(|(_, of)| *of == tx) {
                result["reverted_by"] = json!(r);
                if let Some(report) = project.verifier_report(*r, tx).ok().flatten() {
                    result["report"] = report;
                }
            }
            if let Some(of) = result["kind"]["of"].as_u64() {
                result["revert_of"] = json!(of);
                let report = project.verifier_report(tx, of).ok().flatten();
                let by_verifier = project.store.record(TxId(tx)).is_ok_and(|r| r.by_verifier);
                result["by_verifier"] = json!(by_verifier);
                if let Some(report) = report {
                    result["report"] = report;
                }
            }
        }
        _ => {}
    }
}

/// The marker that satisfies `want` (`None`: any green).
fn marker_for(s: &super::state::State, want: Option<GreenLevel>) -> Option<&super::state::Green> {
    match want {
        Some(GreenLevel::Full) => s.green_full.as_ref(),
        Some(GreenLevel::Affected) => s.tested(),
        Some(GreenLevel::Check) | None => s.green.as_ref(),
    }
}

// lang:begin
/// The error of `export --green` when the level it needs has no green yet (F13).
fn missing_green(
    want: Option<GreenLevel>,
    green: Option<&super::state::Green>,
    tip: u64,
) -> JigError {
    let want_full = want == Some(GreenLevel::Full);
    let details = json!({
        "reason": if want_full { "full_green_missing" } else { "green_missing" },
        "tip": tip,
        "green": green.map(|g| g.tx),
        "green_scope": green.map(|g| g.scope.clone()),
    });
    let message = if want_full {
        match green {
            Some(g) => {
                tr!(es: "todavía no hay @verde-completo que exportar: el único verde es rápido (@{}, {}). Pide uno completo con jig verify --now --full --wait (tarda lo que dura la batería), o exporta el verde rápido con jig export --green=fast <carpeta>", en: "there is no @verde-completo (full green) to export yet: the only green is a fast one (@{}, {}). Ask for a full one with jig verify --now --full --wait (it takes as long as the test suite), or export the fast green with jig export --green=fast <folder>", g.tx, g.scope)
            }
            None => {
                tr!(es: "todavía no hay @verde-completo que exportar. Pídelo con jig verify --now --full --wait (tarda lo que dura la batería)", en: "there is no @verde-completo (full green) to export yet. Ask for one with jig verify --now --full --wait (it takes as long as the test suite)")
            }
        }
    } else {
        match green {
            Some(g) => {
                tr!(es: "todavía no hay un verde con pruebas que exportar: el único es @{} ({}). Pide uno con jig verify --now --wait", en: "there is no green with tests to export yet: the only one is @{} ({}). Ask for one with jig verify --now --wait", g.tx, g.kind)
            }
            None => {
                tr!(es: "todavía no hay @verde que exportar", en: "there is no @verde to export yet")
            }
        }
    };
    JigError::not_found(message).with_details(details)
}
// lang:end

/// How many times the verification of an export is asked again after a reversion moved the tip.
const EXPORT_FORCES: usize = 4;
/// How long an export waits, by default, for a connected runner to take its verification.
const QUEUE_TIMEOUT_S: u64 = 600;

fn left_queued(message: impl Into<String>, reason: &str) -> JigError {
    JigError::new(ErrorCode::Busy, message).with_details(json!({"reason": reason}))
}

impl Project {
    // lang:begin
    /// `export --green --verify`: runs the battery on the tip when it is not verified yet and waits for
    /// the answer; an error when the tip does not pass (contract F6 §3), when nothing can run it, or
    /// when no runner takes it within `queue_timeout`.
    pub(crate) fn verify_for_export(
        &self,
        want: Option<GreenLevel>,
        queue_timeout: Duration,
    ) -> Result<()> {
        let full = want == Some(GreenLevel::Full);
        let green_at = || self.vstate(|s| marker_for(s, want).map(|g| g.tx));
        let ask = |rt: &super::Runtime| {
            if full {
                rt.force_full();
            } else {
                rt.force();
            }
        };
        let rt = &self.ext.verify;
        let cfg = self.cfg_cached()?;
        let Some(v) = self.resolved(&cfg) else {
            return Err(JigError::invalid(
                tr!(es: "no hay con qué verificar: el verificador está apagado ([verify] enabled = false) o falta [commands] test (o [commands] check con [verify] green = \"check\")", en: "there is nothing to verify with: the verifier is off ([verify] enabled = false) or [commands] test is missing (or [commands] check with [verify] green = \"check\")"),
            )
            .with_details(json!({"reason": "verify_unavailable"})));
        };
        // A full round after a reversion can run twice (the search, then the new tip): the wait allows it.
        let deadline = std::time::Instant::now()
            + v.timeout.saturating_mul(if full { 3 } else { 2 })
            + Duration::from_secs(300);
        let mut forces = 0;
        let cancelled = rt.cancelled.load(std::sync::atomic::Ordering::SeqCst);
        let mut waiting_for: Option<(u64, u64)> = None;
        let mut unclaimed_since: Option<std::time::Instant> = None;
        loop {
            let tip = self.store.tip().0;
            if green_at().is_some_and(|g| g >= tip) {
                return Ok(());
            }
            let rounds = rt.rounds.load(std::sync::atomic::Ordering::SeqCst);
            if rt.cancelled.load(std::sync::atomic::Ordering::SeqCst) != cancelled {
                return Err(JigError::new(
                    ErrorCode::Busy,
                    tr!(es: "la verificación se canceló (jig verify --cancel); no se exporta", en: "the verification was cancelled (jig verify --cancel); nothing is exported"),
                ));
            }
            match waiting_for {
                None => {
                    forces = 1;
                    waiting_for = Some((rounds, tip));
                    ask(rt);
                }
                Some((before, asked_at)) if rounds > before => {
                    // The round ended without a green: when the tip did not move it is final; when a
                    // reversion moved it, the new tip is verified too.
                    if tip == asked_at || forces >= EXPORT_FORCES {
                        break;
                    }
                    forces += 1;
                    waiting_for = Some((rounds, tip));
                    ask(rt);
                }
                Some(_) => {}
            }
            // Asked first: the request stays queued for whoever connects later.
            if lock(&rt.running).is_none() && !self.can_verify(&cfg) {
                return Err(if self.exec_off() == Some("windows") {
                    left_queued(
                        tr!(es: "jig en Windows todavía no verifica y no hay runner: la verificación queda en cola", en: "jig on Windows does not verify yet and there is no runner: the verification stays queued"),
                        "windows",
                    )
                } else if self.exec_off() == Some("server_exec_off") {
                    left_queued(
                        tr!(es: "este servidor no ejecuta comandos de este proyecto (server_exec; `jig project server-exec <proyecto> on`, quien administra) y no hay runner: la verificación queda en cola", en: "this server does not run commands for this project (server_exec; `jig project server-exec <project> on`, by whoever administers it) and there is no runner: the verification stays queued"),
                        "server_exec_off",
                    )
                } else {
                    left_queued(
                        tr!(es: "no hay runner: la verificación queda en cola; `jig runner list`", en: "there is no runner: the verification stays queued; `jig runner list`"),
                        "no_runner",
                    )
                });
            }
            if !self.job_unclaimed() {
                unclaimed_since = None;
            } else if unclaimed_since
                .get_or_insert_with(std::time::Instant::now)
                .elapsed()
                >= queue_timeout
            {
                return Err(left_queued(
                    tr!(es: "ningún runner tomó la verificación a tiempo: queda en cola; `jig runner list` (--queue-timeout <segundos> cambia la espera)", en: "no runner took the verification in time: it stays queued; `jig runner list` (--queue-timeout <seconds> changes the wait)"),
                    "queue_timeout",
                ));
            }
            if std::time::Instant::now() > deadline {
                return Err(JigError::new(
                    ErrorCode::Busy,
                    tr!(es: "la verificación tarda más de lo esperado; vuelve a intentar jig export --green --verify", en: "the verification is taking longer than expected; try jig export --green --verify again"),
                ).with_next(tr!(es: "jig export --green --verify <carpeta>", en: "jig export --green --verify <folder>")));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let tip = self.store.tip().0;
        Err(JigError::new(
            ErrorCode::CheckFailed,
            tr!(es: "el tronco @{tip} no pasa las pruebas; no se exporta. jig verify da el estado y jig show @{tip} el informe", en: "trunk @{tip} does not pass the tests; nothing is exported. jig verify shows the state and jig show @{tip} the report"),
        )
        .with_details(json!({"reason": "not_verified", "tip": tip, "green": green_at()})).with_next("jig verify"))
    }

    /// `reapply(tx)`: a folder whose draft is the reverted change `tx` laid over the tip (contract §3.2).
    pub fn reapply(&self, tx: TxId, agent: Option<&str>, model: Option<&str>) -> Result<Value> {
        // A copy keeps no history: its server has it.
        let remote = match self.replica() {
            Some(replica) => Some(self.fetch_change(&replica, tx.0)?),
            None => None,
        };
        let (record, list) = match &remote {
            Some((records, ..)) => {
                let record = records.first().cloned().ok_or_else(|| {
                    JigError::not_found(tr!(es: "{tx}: ese cambio no existe en el tronco", en: "{tx}: that change does not exist on the trunk"))
                })?;
                let reverts = records.iter().filter_map(|r| match r.kind {
                    TxKind::Revert { of } => Some((r.id.0, of.0)),
                    _ => None,
                });
                (record, reverts.collect::<Vec<_>>())
            }
            None => (self.store.record(tx)?, self.revert_list()?),
        };
        let (of, reverted_by) = match record.kind {
            // A revert that was reverted is reapplied like any other change.
            TxKind::Revert { of } => match list.iter().rev().find(|(_, x)| *x == tx.0) {
                Some((r, _)) => (tx.0, *r),
                None => (of.0, tx.0),
            },
            TxKind::Land => match list.iter().find(|(_, of)| *of == tx.0) {
                Some((r, _)) => (tx.0, *r),
                None => {
                    return Err(JigError::invalid(
                        tr!(es: "@{} no fue revertido; solo se reaplican cambios revertidos", en: "@{} was not reverted; only reverted changes can be reapplied", tx.0),
                    ));
                }
            },
            TxKind::Import | TxKind::Origin => {
                return Err(JigError::new(
                    ErrorCode::InvalidArgument,
                    tr!(es: "el primer cambio de un tronco (importación o nacimiento) no se reaplica", en: "the first change of a trunk (import or birth) cannot be reapplied"),
                ));
            }
        };
        let (original, before, after) = match (&self.replica(), remote) {
            (Some(_), Some((records, before, after))) if of == tx.0 => {
                let original = records.first().cloned();
                let original = original
                    .ok_or_else(|| JigError::internal(tr!(es: "sin registro", en: "no record")))?;
                (original, before, after)
            }
            (Some(replica), _) => {
                let (records, before, after) = self.fetch_change(replica, of)?;
                let original = records.first().cloned();
                let original = original
                    .ok_or_else(|| JigError::internal(tr!(es: "sin registro", en: "no record")))?;
                (original, before, after)
            }
            (None, _) => (
                self.store.record(TxId(of))?,
                self.store.manifest(TxId(of - 1))?,
                self.store.manifest(TxId(of))?,
            ),
        };
        let task = format!("reaplicar @{of}: {}", clip(&original.motive, 120));
        let started = self.start(&task, agent, model)?;
        let folder = started["folder"]
            .as_str()
            .ok_or_else(|| {
                JigError::internal(
                    tr!(es: "start no devolvió la carpeta", en: "start did not return the folder"),
                )
            })?
            .to_string();
        self.note_reapply(&folder, &task, of);
        self.with_folder(&folder, |ctx| {
            let cfg = self.cfg_cached()?;
            let kit = MergeKit::new(&self.store, &cfg)?;
            // The folder holds its base (the tip it started from): lay the change over exactly that.
            let base = ctx.base()?;
            let redo = redo_change(&before, &after, &base, &kit.merger());
            let from = ctx.scan()?.manifest;
            ctx.apply(&from, &redo.tree)?;
            let photo = ctx.photo("reapply")?;
            let applied = jig_core::diff(&base, &redo.tree).len();
            Ok(json!({
                "folder": folder,
                "path": ctx.card.path,
                "tx": of,
                "reverted_by": reverted_by,
                "motive": original.motive,
                "applied": applied,
                "conflicts": redo.conflicts.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
                "photo": photo.id.0,
            }))
        })
    }
    // lang:end
}

/// How many of the latest reversions a `land` looks at for content that comes back.
const REVERTS_CHECKED: usize = 500;

impl Project {
    /// The reverted changes whose very content `mine` puts back in some path.
    pub(crate) fn reverted_hits(&self, mine: &[Change]) -> Result<std::collections::BTreeSet<u64>> {
        let mut hits = std::collections::BTreeSet::new();
        let list = self.reverts_in_force()?;
        if list.is_empty() || mine.is_empty() {
            return Ok(hits);
        }
        let mut wanted: std::collections::BTreeMap<(String, Hash), u64> = Default::default();
        for (_, of) in list.iter().rev().take(REVERTS_CHECKED) {
            let Ok(record) = self.store.record(TxId(*of)) else {
                continue;
            };
            for change in &record.changes {
                if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &change.op {
                    wanted.insert((change.path.as_str().to_string(), e.hash), *of);
                }
            }
        }
        for change in mine {
            if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &change.op
                && let Some(of) = wanted.get(&(change.path.as_str().to_string(), e.hash))
            {
                hits.insert(*of);
            }
        }
        Ok(hits)
    }
}

impl FolderCtx<'_> {
    // lang:begin
    /// A content the verifier reverted does not enter again without passing the test that failed
    /// (contract F4 §3.2, review): when the draft holds, for any path, the very content a reverted
    /// change had put there, the server runs the project's battery on the folder before the change
    /// enters. The run is the server's (it photographed the folder and checks it did not move), and a
    /// pass is stored as a receipt of its own.
    pub(crate) fn require_test_for_reverted(
        &mut self,
        mine: &[Change],
        photo: &Photo,
    ) -> Result<()> {
        // A repair the server vetted itself (check, the failing tests, what they affect) is the content
        // the gate would ask a test for.
        if self.p.ext.repair.is_vetted(&self.card.id) {
            return Ok(());
        }
        let hits = self.p.reverted_hits(mine)?;
        // Where the server runs no command it enters untested like any other: the runner tests it afterwards.
        if hits.is_empty() || !self.p.runs_commands() {
            return Ok(());
        }
        let cfg = self.p.tip_config()?;
        let verify = self.p.resolved(&cfg);
        let (command, timeout) = match &verify {
            Some(v) => (v.whole(), v.timeout),
            None => match cfg.commands.test.clone() {
                Some(test) => (test, std::time::Duration::from_secs(cfg.test_timeout_s())),
                None => return Ok(()),
            },
        };
        // What the verifier would run for this change, not the whole battery (contract F12 §2): the tests
        // the reversion failed on, and the ones `affected` picks; the full battery only when nothing
        // narrower exists (or `affected` says ALL and no failed test could be named).
        let steps = self.gate_steps(&cfg, verify.as_ref(), &hits, &command, photo)?;
        let receipts_dir = self.p.receipts_dir();
        for (what, step, env) in steps {
            if what == "full" && self.p.green_receipt(&photo.hash, &step).is_some() {
                continue;
            }
            let line = crate::affected::with_env(&env, &step);
            let out =
                crate::affected::run_steps(&line, timeout, |l, t| self.run(l, &cfg, Some(t)))?;
            if self.scan()?.hash != photo.hash {
                return Err(crate::util::busy(
                    tr!(es: "la carpeta cambió mientras corrían las pruebas del contenido revertido; repite jig land", en: "the folder changed while the tests of the reverted content ran; run jig land again"),
                ).with_next("jig land"));
            }
            receipts::store_run(
                &receipts_dir,
                &RunReceipt {
                    manifest: &photo.hash,
                    command: &step,
                    exit_code: out.exit_code,
                    duration_ms: out.duration_ms,
                    timed_out: out.timed_out,
                    scope: "land_gate",
                    tests_failed: &[],
                    runner: &super::provenance::local(),
                },
            )?;
            if out.success() {
                continue;
            }
            return Err(self.gate_refusal(&hits, what, &step, &out));
        }
        Ok(())
    }
    // lang:end

    /// The commands the gate runs, as `(what, command)`.
    fn gate_steps(
        &mut self,
        cfg: &crate::config::ProjectConfig,
        verify: Option<&super::Verify>,
        hits: &std::collections::BTreeSet<u64>,
        full: &str,
        photo: &Photo,
    ) -> Result<Vec<(&'static str, String, String)>> {
        let Some(v) = verify else {
            return Ok(vec![("full", full.to_string(), String::new())]);
        };
        let mut steps: Vec<(&'static str, String, String)> = Vec::new();
        // 1. The tests the reversion failed on, from its report.
        let mut failure = jig_heal::Failure::default();
        let reverts = self.p.revert_list()?;
        for of in hits {
            if let Some(f) = reverts
                .iter()
                .filter(|(_, reverted)| reverted == of)
                .find_map(|(revert, _)| self.p.verifier_report(*revert, *of).ok().flatten())
                .and_then(|r| r.get("failure").map(super::failure_from_json))
            {
                super::runner::merge_failure(&mut failure, f);
            }
        }
        let narrow = match (&v.rerun, &v.format) {
            (Some(t), Some(fmt)) if !failure.is_empty() => jig_heal::expand_rerun(t, &failure, fmt),
            _ => None,
        };
        let narrowed = narrow.is_some();
        if let Some(c) = narrow {
            steps.push(("rerun", c, String::new()));
        }
        // 2. What `affected` picks for the draft against the trunk.
        let mut need_full = !narrowed;
        if let Some(affected) = &v.affected {
            let tip = self.p.store.tip();
            let tip_manifest = self.p.store.manifest(tip)?;
            let changed = super::runner::changed_lines(&tip_manifest, &photo.manifest);
            let select = super::runner::Select {
                v,
                changed: &changed,
                base_tx: tip.0,
                tip_tx: tip.0,
                full_due: false,
                groups: v.rules.groups.iter().map(|g| g.command.clone()).collect(),
            };
            let zones = cfg.zone_list().unwrap_or_default();
            let env = crate::affected::zone_exports(&zones, &changed, false);
            match crate::local_exec::pick_affected(self, cfg, &select, affected, &env) {
                Ok(crate::affected::Picked::Run(sel)) => {
                    if let Some(plan) = v.templates().plan(&env, &sel) {
                        steps.push(("affected", plan.command, plan.env));
                        need_full = false;
                    }
                }
                Ok(crate::affected::Picked::Nothing) => need_full = false,
                Ok(crate::affected::Picked::Full) | Err(_) => {}
            }
        }
        if need_full {
            steps.push(("full", full.to_string(), String::new()));
        } else if !v.rules.groups.is_empty() {
            // `affected` knows nothing about the test groups: a narrow gate runs them too.
            let groups: Vec<String> = v.rules.groups.iter().map(|g| g.command.clone()).collect();
            let line = crate::affected::compose(None, &groups);
            steps.push(("groups", line, String::new()));
        }
        Ok(steps)
    }

    /// The refusal of the gate: the same report a reversion gives (the tests that failed, the stretch of
    /// the output) and the next step.
    fn gate_refusal(
        &self,
        hits: &std::collections::BTreeSet<u64>,
        what: &str,
        command: &str,
        out: &crate::run::CommandOutcome,
    ) -> JigError {
        let culprits: Vec<String> = hits.iter().map(|t| format!("@{t}")).collect();
        let reverts: Vec<u64> = self
            .p
            .reverts_in_force()
            .unwrap_or_default()
            .iter()
            .filter(|(_, of)| hits.contains(of))
            .map(|(r, _)| *r)
            .collect();
        let inconclusive = super::runner::no_signal(out);
        let tests = if inconclusive {
            Vec::new()
        } else {
            jig_heal::failing_tests(&out.output)
        };
        let summary = if inconclusive {
            if out.timed_out {
                "las pruebas superaron su plazo".to_string()
            } else {
                format!("las pruebas no dieron resultado (código {})", out.exit_code)
            }
        } else {
            jig_heal::summarize(&out.output, &tests)
        };
        let mut message = tr!(es: "este cambio vuelve a poner contenido que el verificador revirtió ({}) y {}", en: "this change brings back content that the verifier reverted ({}) and {}", culprits.join(", "),
        if inconclusive {
            tr!(es: "las pruebas no dieron resultado", en: "the tests gave no result")
        } else {
            tr!(es: "la prueba que falló sigue fallando", en: "the test that failed still fails")
        });
        if let Some(t) = tests.first() {
            message.push_str(&format!(": {t}"));
        }
        JigError::new(ErrorCode::CheckFailed, message).with_details(json!({
            "reason": "reverted_content_needs_test",
            "reverted": hits.iter().collect::<Vec<_>>(),
            "reverted_by": reverts,
            "ran": what,
            "command": command,
            "exit_code": out.exit_code,
            "timed_out": out.timed_out,
            "tests": tests,
            "summary": summary,
            "output_tail": super::runner::excerpt_of(&out.output),
            "next_step": "arregla el contenido (el informe de la reversión dice qué falló) y repite jig land; jig show @<reversión> lo trae",
        }))
    }
}
