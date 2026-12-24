//! Responses of completed requests, so a retried `request_id` returns the same result.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Hash, JigError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::Result;

/// How long a remembered response is kept: a client retries within seconds, not days.
pub const LEDGER_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// A remembered response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    /// The operation that produced it.
    pub op: String,
    /// The response `result` object.
    pub response: Value,
    /// What an operation that verifies its own replays needs to check against the current state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<Value>,
}

fn entry_path(home: &Path, request_id: &str) -> PathBuf {
    let hex = Hash::of(request_id.as_bytes()).to_hex();
    home.join("requests")
        .join(&hex[..2])
        .join(format!("{hex}.json"))
}

/// The remembered response of `request_id`, if any.
pub fn lookup(home: &Path, request_id: &str) -> Result<Option<LedgerEntry>> {
    match std::fs::read(entry_path(home, request_id)) {
        Ok(raw) => Ok(serde_json::from_slice(&raw).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Remembers the response of `request_id`; `durable` makes it survive a power cut (for the
/// operations whose retry would otherwise do the work twice or fail).
pub fn store(home: &Path, request_id: &str, entry: &LedgerEntry, durable: bool) -> Result<()> {
    let path = entry_path(home, request_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec(entry)?;
    write_atomic(
        &path,
        &bytes,
        WriteOptions {
            mode: 0o600,
            durable,
        },
    )
    .map_err(JigError::from)
}

/// The first remembered response `wanted` accepts. Reads them all: for recovery only.
pub fn find(home: &Path, wanted: impl Fn(&LedgerEntry) -> bool) -> Option<LedgerEntry> {
    let shards = std::fs::read_dir(home.join("requests")).ok()?;
    shards.flatten().find_map(|shard| {
        let files = std::fs::read_dir(shard.path()).ok()?;
        files.flatten().find_map(|file| {
            let raw = std::fs::read(file.path()).ok()?;
            serde_json::from_slice(&raw).ok().filter(|e| wanted(e))
        })
    })
}

/// Forgets the response of `request_id`.
pub fn forget(home: &Path, request_id: &str) {
    let _ = std::fs::remove_file(entry_path(home, request_id));
}

/// Deletes the entries older than `ttl`; returns how many.
pub fn prune(home: &Path, ttl: Duration) -> usize {
    let Some(limit) = SystemTime::now().checked_sub(ttl) else {
        return 0;
    };
    let Ok(shards) = std::fs::read_dir(home.join("requests")) else {
        return 0;
    };
    let mut removed = 0;
    for shard in shards.flatten() {
        let Ok(files) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for file in files.flatten() {
            let old = file
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < limit);
            if old && std::fs::remove_file(file.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(n: u64) -> LedgerEntry {
        LedgerEntry {
            op: "start".into(),
            response: json!({"n": n}),
            check: None,
        }
    }

    #[test]
    fn entries_round_trip_and_forget() {
        let home = tempfile::tempdir().unwrap();
        assert!(lookup(home.path(), "a").unwrap().is_none());
        store(home.path(), "a", &entry(1), true).unwrap();
        assert_eq!(lookup(home.path(), "a").unwrap().unwrap().response["n"], 1);
        forget(home.path(), "a");
        assert!(lookup(home.path(), "a").unwrap().is_none());
    }

    #[test]
    fn prune_removes_only_entries_older_than_the_time_to_live() {
        let home = tempfile::tempdir().unwrap();
        for id in ["old-1", "old-2", "fresh"] {
            store(home.path(), id, &entry(1), false).unwrap();
        }
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let eight_days_ns = 8 * 24 * 3600 * 1_000_000_000_i64;
        for id in ["old-1", "old-2"] {
            jig_fs::set_mtime_ns(&entry_path(home.path(), id), now_ns - eight_days_ns).unwrap();
        }
        assert_eq!(prune(home.path(), LEDGER_TTL), 2);
        assert!(lookup(home.path(), "old-1").unwrap().is_none());
        assert!(lookup(home.path(), "old-2").unwrap().is_none());
        assert!(lookup(home.path(), "fresh").unwrap().is_some());
        assert_eq!(prune(home.path(), LEDGER_TTL), 0);
    }
}
