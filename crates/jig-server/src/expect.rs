//! `expect_project_id`: a request meant for one project is not served by another one born later
//! under the same name (a client that remembers a deleted project, such as a web client).

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::Result;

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
                    "'expect_project_id' debe ser el project_id, un texto",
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
                            format!("hay peticiones en curso sobre {name}: vuelve a intentar"),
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
            return Err(JigError::invalid(format!(
                "{op}: 'expect_project_id' pide también 'project' o 'folder'"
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
                    "es otro, creado después con el mismo nombre"
                } else {
                    "no existe"
                };
                return Err(JigError::new(
                    ErrorCode::ProjectMismatch,
                    format!(
                        "el proyecto {name} no es el que se esperaba: {what}. No se hizo nada."
                    ),
                )
                .with_details(json!({"expected": expected, "actual": actual})));
            }
        }
        Ok(())
    }
}
