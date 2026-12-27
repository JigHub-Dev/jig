//! Tests only (feature `test-rig`): makes a server answer an operation as a hostile one would.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::server::Server;
use crate::util::lock;

static ANSWERS: Mutex<Option<HashMap<(PathBuf, String), Value>>> = Mutex::new(None);
static RECEIVED: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
/// Operations that answer `reply` once so many of them went through.
static AFTER: Mutex<Vec<(PathBuf, String, u64, Value)>> = Mutex::new(Vec::new());
static STALLS: Mutex<Vec<(PathBuf, Duration, Duration)>> = Mutex::new(Vec::new());
static STALLED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// By server: how long each load of the Git mirror lasts longer, how many run and the most at once.
static LOADS: Mutex<Option<Loads>> = Mutex::new(None);
type Loads = HashMap<PathBuf, (Duration, u64, u64)>;

static LOADED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// One `git_mirror` loading what it needs, until this is dropped.
pub(crate) struct Load(PathBuf);

impl Drop for Load {
    fn drop(&mut self) {
        if let Some(load) = lock(&LOADS).get_or_insert_default().get_mut(&self.0) {
            load.1 -= 1;
        }
    }
}

pub(crate) fn mirror_load(home: &Path) -> Load {
    lock(&LOADED).push(home.to_path_buf());
    let each = {
        let mut loads = lock(&LOADS);
        let load = (loads.get_or_insert_default().entry(home.to_path_buf())).or_default();
        load.1 += 1;
        load.2 = load.2.max(load.1);
        load.0
    };
    std::thread::sleep(each);
    Load(home.to_path_buf())
}

/// The turn of an apply, taken until this is dropped.
pub struct ApplyTurn<'a> {
    _slot: crate::gitcaps::ApplySlot<'a>,
}

impl Server {
    /// Takes the turn of an apply, as an upload being applied for long would.
    pub fn hold_apply_turn(&self) -> ApplyTurn<'_> {
        let slot = self.applies.enter("test-rig", &self.intake);
        ApplyTurn {
            _slot: slot.unwrap_or_else(|e| panic!("the turn is taken: {e}")),
        }
    }

    /// The next apply lasts `during` longer, and its answer leaves `after` it has finished.
    pub fn stall_apply(&self, during: Duration, after: Duration) {
        lock(&STALLS).push((self.home().to_path_buf(), during, after));
    }

    /// Whether an apply is, or was, held by [`Server::stall_apply`].
    pub fn apply_stalled(&self) -> bool {
        lock(&STALLED).iter().any(|home| home == self.home())
    }

    /// From now on every `git_mirror` that loads something lasts `each` longer.
    pub fn slow_mirror_loads(&self, each: Duration) {
        let mut loads = lock(&LOADS);
        let load = (loads
            .get_or_insert_default()
            .entry(self.home().to_path_buf()))
        .or_default();
        load.0 = each;
    }

    /// How many requests wait for the turn of the Git mirrors.
    pub fn turn_waiting(&self) -> usize {
        self.turn.waiting()
    }

    /// How many loads there have been.
    pub fn mirror_loads(&self) -> usize {
        lock(&LOADED).iter().filter(|h| *h == self.home()).count()
    }

    /// The most `git_mirror` that were ever loading at once.
    pub fn mirror_loads_peak(&self) -> u64 {
        let loads = lock(&LOADS);
        (loads.as_ref().and_then(|l| l.get(self.home()))).map_or(0, |l| l.2)
    }

    /// Every request this server was given, as it came.
    pub fn received(&self) -> Vec<String> {
        lock(&RECEIVED)
            .iter()
            .filter(|(home, _)| home == self.home())
            .map(|(_, request)| request.clone())
            .collect()
    }

    /// The next `passes` requests of `op` are answered for real, and the ones after them with
    /// `reply`; `None` takes that away.
    pub fn rig_after(&self, op: &str, passes: u64, reply: Option<Value>) {
        let mut after = lock(&AFTER);
        after.retain(|(home, of, ..)| home != self.home() || of != op);
        if let Some(reply) = reply {
            after.push((self.home().to_path_buf(), op.to_string(), passes, reply));
        }
    }

    /// From now on `op` is answered with `reply`; `None` puts the real answer back.
    pub fn rig(&self, op: &str, reply: Option<Value>) {
        let mut answers = lock(&ANSWERS);
        let answers = answers.get_or_insert_default();
        let key = (self.home().to_path_buf(), op.to_string());
        match reply {
            Some(reply) => answers.insert(key, reply),
            None => answers.remove(&key),
        };
    }
}

/// Holds the apply that has its turn; answers how long to hold its answer once it has finished.
pub(crate) fn stall(home: &Path) -> Duration {
    let mut stalls = lock(&STALLS);
    let Some(at) = stalls.iter().position(|(h, ..)| h == home) else {
        return Duration::ZERO;
    };
    let (home, during, after) = stalls.remove(at);
    drop(stalls);
    lock(&STALLED).push(home);
    std::thread::sleep(during);
    after
}

pub(crate) fn rigged(home: &Path, request: &Value) -> Option<Value> {
    lock(&RECEIVED).push((home.to_path_buf(), request.to_string()));
    let op = request.get("op")?.as_str()?;
    let key = (home.to_path_buf(), op.to_string());
    let late = {
        let mut after = lock(&AFTER);
        let found = after.iter_mut().find(|(h, of, ..)| h == home && of == op);
        match found {
            Some((.., passes, reply)) if *passes == 0 => Some(reply.clone()),
            Some((.., passes, _)) => {
                *passes -= 1;
                None
            }
            None => None,
        }
    };
    let mut reply = match late {
        Some(reply) => reply,
        None => lock(&ANSWERS).as_ref()?.get(&key)?.clone(),
    };
    reply["id"] = request.get("id").cloned().unwrap_or(Value::Null);
    Some(reply)
}
