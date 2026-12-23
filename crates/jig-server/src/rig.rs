//! Tests only (feature `test-rig`): makes a server answer an operation as a hostile one would.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::server::Server;
use crate::util::lock;

static ANSWERS: Mutex<Option<HashMap<(PathBuf, String), Value>>> = Mutex::new(None);
static RECEIVED: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

impl Server {
    /// Every request this server was given, as it came.
    pub fn received(&self) -> Vec<String> {
        lock(&RECEIVED)
            .iter()
            .filter(|(home, _)| home == self.home())
            .map(|(_, request)| request.clone())
            .collect()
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

pub(crate) fn rigged(home: &Path, request: &Value) -> Option<Value> {
    lock(&RECEIVED).push((home.to_path_buf(), request.to_string()));
    let op = request.get("op")?.as_str()?;
    let key = (home.to_path_buf(), op.to_string());
    let mut reply = lock(&ANSWERS).as_ref()?.get(&key)?.clone();
    reply["id"] = request.get("id").cloned().unwrap_or(Value::Null);
    Some(reply)
}
