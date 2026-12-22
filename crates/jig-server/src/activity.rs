//! The activity log (`activity.log`): one JSON object per line, rotated by size (contract F4 §9.2).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::util::{Result, lock, now_ms};

/// Size at which the log rotates by default (64 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// How many rotated files are kept (`activity.log.1` is the newest).
const KEEP: usize = 5;
/// The smallest limit accepted (so a typo cannot rotate on every line).
const MIN_MAX_BYTES: u64 = 1024;

/// The open log and its rotation state.
#[derive(Debug)]
pub struct ActivityLog {
    path: PathBuf,
    file: Mutex<File>,
    written: AtomicU64,
    max: AtomicU64,
}

impl ActivityLog {
    /// Opens (creating) `<home>/activity.log` for appending.
    pub fn open(home: &Path) -> Result<ActivityLog> {
        let path = home.join("activity.log");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(ActivityLog {
            path,
            file: Mutex::new(file),
            written: AtomicU64::new(written),
            max: AtomicU64::new(DEFAULT_MAX_BYTES),
        })
    }

    /// Sets the size at which the log rotates.
    pub fn set_max_bytes(&self, bytes: u64) {
        self.max.store(bytes.max(MIN_MAX_BYTES), Ordering::Relaxed);
    }

    /// Appends `event` with the current time; rotates first when the file is full.
    pub fn event(&self, mut event: Value) {
        event["time"] = json!(now_ms());
        let line = format!("{event}\n");
        let mut file = lock(&self.file);
        if self.written.load(Ordering::Relaxed) >= self.max.load(Ordering::Relaxed) {
            self.rotate(&mut file);
        }
        if file.write_all(line.as_bytes()).is_ok() {
            self.written.fetch_add(line.len() as u64, Ordering::Relaxed);
        }
    }

    fn rotated(&self, n: usize) -> PathBuf {
        PathBuf::from(format!("{}.{n}", self.path.display()))
    }

    /// `activity.log.4 -> .5`, …, `activity.log -> .1`, then a new empty log. A failure leaves the
    /// current file in use: losing a rotation is better than losing events.
    fn rotate(&self, file: &mut File) {
        for n in (1..KEEP).rev() {
            let _ = std::fs::rename(self.rotated(n), self.rotated(n + 1));
        }
        if std::fs::rename(&self.path, self.rotated(1)).is_err() {
            return;
        }
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(fresh) => {
                *file = fresh;
                self.written.store(0, Ordering::Relaxed);
            }
            Err(_) => {
                // The rename already happened; keep writing to the (renamed) open handle.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_rotates_when_full_and_keeps_a_bounded_number_of_files() {
        let home = tempfile::tempdir().unwrap();
        let log = ActivityLog::open(home.path()).unwrap();
        log.set_max_bytes(MIN_MAX_BYTES);
        for i in 0..400 {
            log.event(json!({"event": "x", "i": i, "pad": "................................"}));
        }
        let names: Vec<String> = std::fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("activity.log"))
            .collect();
        assert!(names.contains(&"activity.log".to_string()));
        assert!(names.contains(&"activity.log.1".to_string()), "{names:?}");
        assert!(names.len() <= KEEP + 1, "{names:?}");
        let current = std::fs::read_to_string(home.path().join("activity.log")).unwrap();
        assert!(
            current
                .lines()
                .all(|l| serde_json::from_str::<Value>(l).is_ok())
        );
        assert!(
            current.contains("\"i\":399"),
            "the newest event is in the current file"
        );
    }
}
