//! Test receipts (contract F4 §2.3): `receipts/<manifest hash>/<ms>-<who>.json`.

use std::path::Path;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Hash, JigError};
use serde_json::{Value, json};

use crate::util::{Result, now_ms};

/// The file that invalidates the receipts of a tree (contract F12 §1).
pub const MARKER: &str = "invalid.json";

/// Whether a failed run says something about the tree (a time limit, a missing command or a signal do not).
fn is_failure(receipt: &Value) -> bool {
    let code = receipt["exit_code"].as_i64().unwrap_or(0);
    receipt["source"].as_str() == Some("verify")
        && code != 0
        && receipt["timed_out"].as_bool() != Some(true)
        && !matches!(code, 126 | 127)
        && !(code < 0 || (129..=159).contains(&code))
}

/// When a receipt file was made (the milliseconds its name starts with).
pub fn receipt_time(name: &str) -> Option<u64> {
    name.split('-').next()?.parse().ok()
}

/// A stored receipt with a passing result for exactly this tree and this command, if one exists.
///
/// A receipt is not evidence once the tree is known to be bad (contract F12 §1):
/// - a real run of the server that **failed** on this tree invalidates every green receipt made before it;
/// - a tree marked invalid (`invalid.json`) accepts no receipt older than the mark, and one marked
///   `permanent` (a tree that held a reverted change) accepts none, ever: it must run again.
///
/// A failing receipt is never reused as green either: it may have been a flaky run.
pub fn find_green(receipts: &Path, manifest: &Hash, command: &str) -> Option<String> {
    let dir = receipts.join(manifest.to_hex());
    let mut floor = 0u64;
    let mut greens: Vec<(String, u64)> = Vec::new();
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(receipt) = std::fs::read(entry.path())
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        else {
            continue;
        };
        if name == MARKER {
            if receipt["permanent"].as_bool() == Some(true) {
                return None;
            }
            floor = floor.max(receipt["time"].as_u64().unwrap_or(u64::MAX));
            continue;
        }
        let time = receipt["time"].as_u64().unwrap_or(0);
        if is_failure(&receipt) {
            floor = floor.max(time);
            continue;
        }
        // Only what the server itself ran and observed counts: a receipt an agent reports is its
        // word, not evidence (review RB2).
        let passes = receipt["source"].as_str() == Some("verify")
            && receipt["exit_code"].as_i64() == Some(0)
            && receipt["timed_out"].as_bool() != Some(true)
            && receipt["command"].as_str() == Some(command);
        if passes {
            greens.push((name, time));
        }
    }
    greens
        .into_iter()
        .filter(|(_, t)| *t > floor)
        .max_by_key(|(_, t)| *t)
        .map(|(name, _)| name)
}

/// Marks the receipts of `manifest` as no longer evidence: the ones made so far when `permanent` is
/// false (a later real run may leave a new one), every one for good when it is true.
pub fn forget(receipts: &Path, manifest: &Hash, reason: &str, permanent: bool) -> Result<()> {
    let dir = receipts.join(manifest.to_hex());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(MARKER);
    // A permanent mark is never weakened by a later temporary one.
    if !permanent
        && std::fs::read(&path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .is_some_and(|v| v["permanent"].as_bool() == Some(true))
    {
        return Ok(());
    }
    let body = json!({"time": now_ms(), "reason": reason, "permanent": permanent});
    write_atomic(
        &path,
        &serde_json::to_vec_pretty(&body)?,
        WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )
    .map_err(JigError::from)?;
    Ok(())
}

/// Marks every tree that has receipts (the manual `jig verify --forget-receipts`); returns how many.
pub fn forget_all(receipts: &Path, reason: &str) -> Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(receipts)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(hash) = name.parse::<Hash>()
            && entry.path().is_dir()
        {
            forget(receipts, &hash, reason, false)?;
            count += 1;
        }
    }
    Ok(count)
}

/// What a verifier run records.
pub struct RunReceipt<'a> {
    /// The tree that was tested.
    pub manifest: &'a Hash,
    /// The exact command line.
    pub command: &'a str,
    /// Exit code (`-1` when killed).
    pub exit_code: i32,
    /// Wall time.
    pub duration_ms: u64,
    /// Killed for exceeding the limit.
    pub timed_out: bool,
    /// `full`, `affected`.
    pub scope: &'a str,
    /// Failing test names, when known.
    pub tests_failed: &'a [String],
    /// Who ran it (see `provenance`).
    pub runner: &'a serde_json::Value,
}

/// Stores a verifier receipt and returns its file name.
pub fn store_run(receipts: &Path, r: &RunReceipt<'_>) -> Result<String> {
    let dir = receipts.join(r.manifest.to_hex());
    std::fs::create_dir_all(&dir)?;
    let time = now_ms();
    let name = format!("{time}-verify.json");
    let body = json!({
        "source": "verify",
        "command": r.command,
        "exit_code": r.exit_code,
        "duration_ms": r.duration_ms,
        "timed_out": r.timed_out,
        "scope": r.scope,
        "tests_failed": r.tests_failed,
        "manifest": r.manifest,
        "time": time,
        "runner": r.runner,
    });
    write_atomic(
        &dir.join(&name),
        &serde_json::to_vec_pretty(&body)?,
        WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )
    .map_err(JigError::from)?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(dir: &Path, hash: &Hash, command: &str, code: i32, timed_out: bool) {
        let name = store_run(
            dir,
            &RunReceipt {
                manifest: hash,
                command,
                exit_code: code,
                duration_ms: 5,
                timed_out,
                scope: "full",
                tests_failed: &[],
                runner: &serde_json::Value::Null,
            },
        )
        .unwrap();
        assert!(name.ends_with("-verify.json"));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    #[test]
    fn only_a_passing_receipt_of_the_same_tree_and_command_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (Hash([1; 32]), Hash([2; 32]));
        assert!(
            find_green(dir.path(), &a, "t").is_none(),
            "no receipts at all"
        );
        receipt(dir.path(), &a, "t", 1, false);
        receipt(dir.path(), &a, "t", 0, true);
        receipt(dir.path(), &a, "other", 0, false);
        assert!(
            find_green(dir.path(), &a, "t").is_none(),
            "failed, timed out and another command"
        );
        receipt(dir.path(), &a, "t", 0, false);
        assert!(find_green(dir.path(), &a, "t").is_some());
        assert!(find_green(dir.path(), &b, "t").is_none(), "another tree");
        assert!(
            find_green(dir.path(), &a, "t ").is_none(),
            "the command must match exactly"
        );
    }

    #[test]
    fn a_receipt_an_agent_reports_never_counts_as_green() {
        let dir = tempfile::tempdir().unwrap();
        let h = Hash([9; 32]);
        let folder = dir.path().join(h.to_hex());
        std::fs::create_dir_all(&folder).unwrap();
        // The shape `jig test` reports, with and without a declared source: neither is evidence.
        for (n, extra) in [
            ("1-jig-01.json", ""),
            ("2-jig-02.json", r#""source":"agent","#),
        ] {
            std::fs::write(
                folder.join(n),
                format!(
                    r#"{{{extra}"folder":"jig-01","command":"cargo test","exit_code":0,"duration_ms":10,"manifest":"x","time":1}}"#
                ),
            )
            .unwrap();
        }
        assert!(
            find_green(dir.path(), &h, "cargo test").is_none(),
            "an agent's word is not a green run"
        );
        // The receipt the verifier itself writes (`store_run`) does count.
        receipt(dir.path(), &h, "cargo test", 0, false);
        assert!(find_green(dir.path(), &h, "cargo test").is_some());
    }
    #[test]
    fn a_real_failure_on_a_tree_invalidates_the_greens_made_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let a = Hash([3; 32]);
        receipt(dir.path(), &a, "t", 0, false);
        assert!(find_green(dir.path(), &a, "t").is_some());
        receipt(dir.path(), &a, "t", 1, false);
        assert!(
            find_green(dir.path(), &a, "t").is_none(),
            "the lucky pass is gone"
        );
        receipt(dir.path(), &a, "t", 0, false);
        assert!(
            find_green(dir.path(), &a, "t").is_some(),
            "a later real pass counts"
        );
        // A time limit or a missing command says nothing about the tree.
        receipt(dir.path(), &a, "t", 1, true);
        receipt(dir.path(), &a, "t", 127, false);
        assert!(find_green(dir.path(), &a, "t").is_some());
    }

    #[test]
    fn forgetting_is_temporary_and_a_permanent_mark_is_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let a = Hash([4; 32]);
        receipt(dir.path(), &a, "t", 0, false);
        std::thread::sleep(std::time::Duration::from_millis(2));
        forget(dir.path(), &a, "a mano", false).unwrap();
        assert!(find_green(dir.path(), &a, "t").is_none());
        std::thread::sleep(std::time::Duration::from_millis(2));
        receipt(dir.path(), &a, "t", 0, false);
        assert!(
            find_green(dir.path(), &a, "t").is_some(),
            "a new run counts again"
        );
        forget(dir.path(), &a, "revertido", true).unwrap();
        receipt(dir.path(), &a, "t", 0, false);
        assert!(find_green(dir.path(), &a, "t").is_none(), "never again");
        forget(dir.path(), &a, "a mano", false).unwrap();
        assert!(
            find_green(dir.path(), &a, "t").is_none(),
            "a temporary mark does not undo it"
        );
        // `forget_all` marks every tree that has receipts.
        let b = Hash([5; 32]);
        receipt(dir.path(), &b, "t", 0, false);
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(forget_all(dir.path(), "todo").unwrap(), 2);
        assert!(find_green(dir.path(), &b, "t").is_none());
        assert_eq!(
            receipt_time("1700000000000-verify.json"),
            Some(1_700_000_000_000)
        );
    }
}
