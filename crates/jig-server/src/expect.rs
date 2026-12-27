//! `expect_project_id`: a request meant for one project is not served by another one born later
//! under the same name (a client that remembers a deleted project, such as a web client).

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError, trunk::PRINCIPAL};
use serde_json::{Value, json};

use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result};

/// The argument every operation accepts.
const EXPECT: &str = "expect_project_id";
/// How long `project_delete` waits for the requests that are using the project's name.
const DELETE_WAIT: Duration = Duration::from_secs(5);
/// How many locks the project names share; a fixed number, whatever names clients send.
const STRIPES: usize = 32;

/// Holds a name on its project: a checked request reads, `project_delete` writes. A name changes
/// hands only through `project_delete`, so while one is read the check stays true.
#[derive(Default)]
pub(crate) struct NameLocks([RwLock<()>; STRIPES]);

impl NameLocks {
    fn stripe(name: &str) -> usize {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        (hasher.finish() % STRIPES as u64) as usize
    }

    fn read(&self, names: &[String]) -> Vec<RwLockReadGuard<'_, ()>> {
        let mut stripes: Vec<usize> = names.iter().map(|n| Self::stripe(n)).collect();
        stripes.sort_unstable();
        stripes.dedup();
        stripes
            .into_iter()
            .map(|i| self.0[i].read().unwrap_or_else(|e| e.into_inner()))
            .collect()
    }
}

/// The projects a request acts on: the one it names and the one its folder belongs to. Both count,
/// since an operation on a folder serves the folder's project whatever `project` says.
fn named(args: &Value) -> Vec<String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let project = text("project");
    let folder = text("folder").and_then(|f| f.rsplit_once('-').map(|(name, _)| name));
    let mut names: Vec<String> = [project, folder]
        .into_iter()
        .flatten()
        .map(|n| n.split_once('~').map_or(n, |(base, _)| base).to_string())
        .collect();
    names.dedup();
    names
}

/// `project_delete`'s `expect_head`: the tips the caller saw before deciding to delete.
pub(crate) enum ExpectHead {
    /// The tip of `principal`, only for a project with that one trunk.
    Principal(u64),
    /// The tip of every trunk, by name.
    Trunks(BTreeMap<String, u64>),
}

impl ExpectHead {
    pub(crate) fn parse(args: &Args<'_>) -> Result<Option<ExpectHead>> {
        let invalid = || {
            JigError::invalid(
                msg!(
                    es: "'expect_head' debe ser el @N de la punta (un número) o {\"<tronco>\": N, …}",
                    en: "'expect_head' must be the @N of the tip (a number) or {\"<trunk>\": N, …}"
                ).get(),
            )
        };
        match args.0.get("expect_head") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(map)) => map
                .iter()
                .map(|(trunk, tip)| -> Result<(String, u64)> {
                    Ok((trunk.clone(), tip.as_u64().ok_or_else(invalid)?))
                })
                .collect::<Result<BTreeMap<_, _>>>()
                .map(|tips| Some(ExpectHead::Trunks(tips))),
            Some(tip) => Ok(Some(ExpectHead::Principal(
                tip.as_u64().ok_or_else(invalid)?,
            ))),
        }
    }
}

/// Refuses when a trunk is not where `expected` says, or (unless `force_pending`) when a change
/// still waits to enter. The caller holds every trunk's `commit` and approval locks.
pub(crate) fn check_head(
    name: &str,
    expected: &ExpectHead,
    instances: &[(String, Arc<Project>)],
    force_pending: bool,
) -> Result<()> {
    let actual: BTreeMap<String, u64> = instances
        .iter()
        .map(|(_, p)| (p.trunk().to_string(), p.store.tip().0))
        .collect();
    let single;
    let expected = match expected {
        ExpectHead::Trunks(tips) => tips,
        ExpectHead::Principal(tip) => {
            if actual.len() > 1 {
                let trunks: Vec<&String> = actual.keys().collect();
                return Err(JigError::invalid(tr!(
                        es: "{name} tiene varios troncos: 'expect_head' debe ser {{\"<tronco>\": N, …}} con todos",
                        en: "{name} has several trunks: 'expect_head' must be {{\"<trunk>\": N, …}} with all of them"
                ))
                .with_details(json!({"reason": "expect_head_needs_every_trunk", "trunks": trunks})));
            }
            single = BTreeMap::from([(PRINCIPAL.to_string(), *tip)]);
            &single
        }
    };
    if *expected != actual {
        return Err(JigError::new(
            ErrorCode::Conflict,
            tr!(
                es: "{name} no está donde se esperaba (cambió una punta o los troncos). No se hizo nada.",
                en: "{name} is not where it was expected (a tip or the trunks changed). Nothing was done."),
        )
        .with_details(json!({"reason": "head_moved", "expected": expected, "actual": actual})));
    }
    if force_pending {
        return Ok(());
    }
    let mut lands = BTreeMap::new();
    let mut approvals = Vec::new();
    for (_, p) in instances {
        let (waiting, running, _) = p.batcher.depth();
        if waiting > 0 || running {
            lands.insert(p.trunk().to_string(), waiting + usize::from(running));
        }
        approvals.extend(
            p.list_approvals()
                .iter()
                .filter_map(|a| a.waiting_id())
                .map(|id| format!("{}:{id}", p.trunk())),
        );
    }
    if lands.is_empty() && approvals.is_empty() {
        return Ok(());
    }
    Err(JigError::new(
        ErrorCode::Conflict,
        tr!(
                es: "{name} tiene cambios por entrar o por aprobar: decídelos, o pasa force_pending: true para descartarlos. No se hizo nada.",
                en: "{name} has changes waiting to land or to be approved: decide them, or pass force_pending: true to drop them. Nothing was done."
        ),
    )
    .with_details(json!({
        "reason": "pending",
        "expected": expected,
        "actual": actual,
        "lands": lands,
        "approvals": approvals,
    })))
}

impl Server {
    /// Runs `serve` only if the request's `expect_project_id`, when it has one, is the id of the
    /// project it acts on, and keeps that true until `serve` returns.
    pub(crate) fn with_expected_project<T>(
        &self,
        op: &str,
        args: &Value,
        serve: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let expected = match args.get(EXPECT) {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
            Some(_) => {
                return Err(JigError::invalid(
                    msg!(
                        es: "'expect_project_id' debe ser el project_id, un texto",
                        en: "'expect_project_id' must be the project_id, a string"
                    )
                    .get(),
                ));
            }
        };
        let names = named(args);
        if op == "project_delete" {
            let Some(name) = names.first() else {
                return serve();
            };
            // Tried rather than queued: a writer waiting would hold back every later reader.
            let lock = &self.names.0[NameLocks::stripe(name)];
            let deadline = Instant::now() + DELETE_WAIT;
            let _alone = loop {
                match lock.try_write() {
                    Ok(guard) => break guard,
                    Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                    Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(TryLockError::WouldBlock) => {
                        return Err(JigError::new(
                            ErrorCode::Busy,
                            tr!(
                                es: "hay peticiones en curso sobre {name}: vuelve a intentar",
                                en: "there are requests in progress on {name}: try again"),
                        ));
                    }
                }
            };
            if let Some(expected) = expected {
                self.check_expected(expected, &names)?;
            }
            return serve();
        }
        let Some(expected) = expected else {
            return serve();
        };
        if names.is_empty() {
            // Nothing to check it against: a write is not let through unchecked.
            if crate::net::only_reads(op, args) {
                return serve();
            }
            return Err(JigError::invalid(tr!(
                    es: "{op}: 'expect_project_id' pide también 'project' o 'folder'",
                    en: "{op}: 'expect_project_id' also needs 'project' or 'folder'"
            )));
        }
        let held = self.names.read(&names);
        self.check_expected(expected, &names)?;
        // A long poll would keep `project_delete` out for as long as it waits.
        if op == "events" {
            drop(held);
            return serve();
        }
        serve()
    }

    fn check_expected(&self, expected: &str, names: &[String]) -> Result<()> {
        for name in names {
            let actual = match self.project(name) {
                Ok(project) => project.store.info().project_id.clone(),
                Err(e) if e.code == ErrorCode::NotFound => None,
                Err(e) => return Err(e),
            };
            if actual.as_deref() != Some(expected) {
                let what = if actual.is_some() {
                    msg!(
                        es: "es otro, creado después con el mismo nombre",
                        en: "it is another one, created later with the same name"
                    )
                    .get()
                } else {
                    msg!(es: "no existe", en: "it does not exist").get()
                };
                return Err(JigError::new(
                    ErrorCode::ProjectMismatch,
                    tr!(
                            es: "el proyecto {name} no es el que se esperaba: {what}. No se hizo nada.",
                            en: "project {name} is not the one expected: {what}. Nothing was done."
                    ),
                )
                .with_details(json!({"expected": expected, "actual": actual})));
            }
        }
        Ok(())
    }
}
