//! Responses of completed requests, so a retried `request_id` returns the same result.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Hash, JigError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::Result;

/// How long a remembered response is kept: a client retries within seconds, not days.
pub const LEDGER_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// How long the answer of a `land` is kept: a copy that lost its connection sends the same request
/// again when it is back, which may be weeks later, and it must not enter twice.
pub const LAND_TTL: Duration = Duration::from_secs(jig_types::LAND_ANSWERS_KEPT_DAYS * 24 * 3600);
/// What the answers of `land` older than [`LEDGER_TTL`] may take on disk; past it the oldest go.
/// An answer takes one 4 KiB block, two when its lists are long: 4 to 8 MiB per thousand lands.
pub const LAND_MAX_BYTES: u64 = 256 << 20;
const DISK_BLOCK: u64 = 4096;

/// How long the answer of a `start` or a `sync` is kept: they are two thirds of the bytes, and their
/// client gives up retrying after minutes (`land` and the rest may be asked for days later).
const SHORT_TTL: Duration = Duration::from_secs(24 * 3600);
/// What `requests/` may take before the oldest answers of those two go early.
pub const LEDGER_MAX_BYTES: u64 = 64 << 20;
/// No answer younger than this goes to make room.
const KEPT_AT_LEAST: Duration = Duration::from_secs(3600);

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

/// Whether the answer at `path` is of one of `ops`. `op` is the first field written.
fn answers(path: &Path, ops: &[&[u8]]) -> bool {
    let mut head = [0u8; 16];
    let read = std::fs::File::open(path).and_then(|mut f| f.read(&mut head));
    let head = &head[..read.unwrap_or(0)];
    ops.iter().any(|op| head.starts_with(op))
}

/// Whether the answer at `path` is one that goes early.
fn short_lived(path: &Path) -> bool {
    answers(path, &[br#"{"op":"sync","#, br#"{"op":"start","#])
}

/// Deletes the entries older than `ttl` (those of `land` last [`LAND_TTL`], up to
/// [`LAND_MAX_BYTES`]), those of `start` and `sync` older than a day, and the oldest of those two
/// while the rest takes more than `max_bytes`; returns how many.
///
/// `since_last` is the time since the previous call of this process: only the entries that turned a
/// day old meanwhile are opened. `None` looks at all of them.
pub fn prune(home: &Path, ttl: Duration, max_bytes: u64, since_last: Option<Duration>) -> usize {
    prune_within(home, ttl, max_bytes, LAND_MAX_BYTES, since_last)
}

fn prune_within(
    home: &Path,
    ttl: Duration,
    max_bytes: u64,
    land_max_bytes: u64,
    since_last: Option<Duration>,
) -> usize {
    let Ok(shards) = std::fs::read_dir(home.join("requests")) else {
        return 0;
    };
    let mut removed = 0;
    let mut total = 0;
    let mut kept: Vec<(Duration, u64, PathBuf)> = Vec::new();
    // The `land`s kept past `ttl`, counted apart: they never push the rest out.
    let mut lands: Vec<(Duration, u64, PathBuf)> = Vec::new();
    for shard in shards.flatten() {
        let Ok(files) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for file in files.flatten() {
            let Ok(meta) = file.metadata() else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let age = modified.elapsed().unwrap_or_default();
            let path = file.path();
            if age > ttl && age <= LAND_TTL && answers(&path, &[br#"{"op":"land","#]) {
                let on_disk = meta.len().div_ceil(DISK_BLOCK) * DISK_BLOCK;
                lands.push((age, on_disk, path));
                continue;
            }
            let turned = since_last.is_none_or(|since| age <= SHORT_TTL + since);
            let gone = age > ttl || (age > SHORT_TTL && turned && short_lived(&path));
            if gone && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            } else {
                total += meta.len();
                if age > KEPT_AT_LEAST {
                    kept.push((age, meta.len(), path));
                }
            }
        }
    }
    if total > max_bytes {
        kept.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, len, path) in kept {
            if total <= max_bytes {
                break;
            }
            if short_lived(&path) && std::fs::remove_file(&path).is_ok() {
                total -= len;
                removed += 1;
            }
        }
    }
    let mut held: u64 = lands.iter().map(|(_, len, _)| len).sum();
    if held > land_max_bytes {
        lands.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, len, path) in lands {
            if held <= land_max_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                held -= len;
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
        assert_eq!(prune(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, None), 2);
        assert!(lookup(home.path(), "old-1").unwrap().is_none());
        assert!(lookup(home.path(), "old-2").unwrap().is_none());
        assert!(lookup(home.path(), "fresh").unwrap().is_some());
        assert_eq!(prune(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, None), 0);
    }

    fn aged(home: &Path, id: &str, op: &str, hours: i64) {
        let entry = LedgerEntry {
            op: op.into(),
            response: json!({"pad": "x".repeat(1000)}),
            check: None,
        };
        store(home, id, &entry, false).unwrap();
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        jig_fs::set_mtime_ns(&entry_path(home, id), now_ns - hours * 3600 * 1_000_000_000).unwrap();
    }

    #[test]
    fn start_and_sync_answers_go_after_a_day_and_the_others_stay() {
        let home = tempfile::tempdir().unwrap();
        for op in ["start", "sync", "land", "resolve", "release"] {
            aged(home.path(), op, op, 25);
        }
        aged(home.path(), "new-sync", "sync", 23);
        // A later pass opens only what turned a day old since the one before.
        let hour = Some(Duration::from_secs(2 * 3600));
        assert_eq!(prune(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, hour), 2);
        for id in ["land", "resolve", "release", "new-sync"] {
            assert!(lookup(home.path(), id).unwrap().is_some(), "{id}");
        }
        aged(home.path(), "older", "sync", 90);
        assert_eq!(prune(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, hour), 0);
        assert_eq!(prune(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, None), 1);
    }

    #[test]
    fn the_answer_of_a_land_outlives_the_rest_up_to_its_own_ceiling() {
        let home = tempfile::tempdir().unwrap();
        let day = 24;
        aged(home.path(), "resolve", "resolve", 8 * day);
        aged(home.path(), "land-8", "land", 8 * day);
        aged(home.path(), "land-89", "land", 89 * day);
        aged(home.path(), "land-91", "land", 91 * day);
        assert_eq!(prune(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, None), 2);
        for id in ["land-8", "land-89"] {
            assert!(lookup(home.path(), id).unwrap().is_some(), "{id}");
        }
        // Room for one: the oldest goes, and a young one is not counted.
        aged(home.path(), "young", "land", 1);
        assert_eq!(
            prune_within(home.path(), LEDGER_TTL, LEDGER_MAX_BYTES, DISK_BLOCK, None),
            1
        );
        assert!(lookup(home.path(), "land-89").unwrap().is_none());
        for id in ["land-8", "young"] {
            assert!(lookup(home.path(), id).unwrap().is_some(), "{id}");
        }
    }

    #[test]
    fn past_the_ceiling_the_oldest_start_and_sync_answers_go() {
        let home = tempfile::tempdir().unwrap();
        aged(home.path(), "land", "land", 20);
        for hours in [2, 3, 4, 5] {
            aged(home.path(), &format!("sync-{hours}"), "sync", hours);
        }
        aged(home.path(), "young", "sync", 0);
        let one = std::fs::metadata(entry_path(home.path(), "young"))
            .unwrap()
            .len();
        assert_eq!(prune(home.path(), LEDGER_TTL, 4 * one, None), 2);
        for id in ["land", "sync-2", "sync-3", "young"] {
            assert!(lookup(home.path(), id).unwrap().is_some(), "{id}");
        }
        // Nothing of the last hour goes, whatever the ceiling.
        assert_eq!(prune(home.path(), LEDGER_TTL, 0, None), 2);
        assert!(lookup(home.path(), "young").unwrap().is_some());
        assert!(lookup(home.path(), "land").unwrap().is_some());
    }
}
