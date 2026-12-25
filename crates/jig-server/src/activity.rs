//! The activity log (`activity.log`): one JSON object per line, rotated by size (contract F4 §9.2).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::util::{Result, lock, now_ms};

/// Size at which the log rotates by default (64 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// How many rotated files are kept (`activity.log.1` is the newest).
const KEEP: usize = 5;
/// The smallest limit accepted (so a typo cannot rotate on every line).
const MIN_MAX_BYTES: u64 = 1024;
/// How long equal successful reads are counted instead of written one by one.
const REPEAT_WINDOW: Duration = Duration::from_secs(60);
/// The reads a polling client repeats: nothing reads their lines one by one.
const POLLED: [&str; 3] = ["cat", "show", "ping"];
/// A read this slow keeps its own line.
const SLOW_MS: u64 = 100;

/// The open log and its rotation state.
#[derive(Debug)]
pub struct ActivityLog {
    path: PathBuf,
    file: Mutex<File>,
    written: AtomicU64,
    max: AtomicU64,
    repeats: Mutex<Repeats>,
}

/// Successful reads equal to one already written in this window, by who and what.
#[derive(Debug)]
struct Repeats {
    since: Instant,
    window: Duration,
    seen: HashMap<[Value; 4], (u64, u64)>,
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
            repeats: Mutex::new(Repeats {
                since: Instant::now(),
                window: REPEAT_WINDOW,
                seen: HashMap::new(),
            }),
        })
    }

    /// Sets the size at which the log rotates.
    pub fn set_max_bytes(&self, bytes: u64) {
        self.max.store(bytes.max(MIN_MAX_BYTES), Ordering::Relaxed);
    }

    /// Appends `event` with the current time; rotates first when the file is full.
    ///
    /// A fast successful `cat`, `show` or `ping` equal in `op`, `project`, `folder` and `agent` to
    /// one written in the last minute is counted instead: one line with `repeated` and `ms_total`
    /// says how many there were, written with the next event after that minute or on closing. No
    /// timer: an idle server writes nothing.
    pub fn event(&self, event: Value) {
        let mut repeats = lock(&self.repeats);
        if repeats.since.elapsed() >= repeats.window {
            self.flush(&mut repeats);
        }
        let ms = event["ms"].as_u64().unwrap_or(SLOW_MS);
        let polled = event["ok"] == true
            && ms < SLOW_MS
            && event["op"].as_str().is_some_and(|op| POLLED.contains(&op));
        if polled {
            let key = ["op", "project", "folder", "agent"].map(|k| event[k].clone());
            match repeats.seen.get_mut(&key) {
                Some(counted) => {
                    counted.0 += 1;
                    counted.1 += ms;
                    return;
                }
                None => {
                    repeats.seen.insert(key, (0, 0));
                }
            }
        }
        drop(repeats);
        self.append(event);
    }

    /// Writes the reads counted so far: before the process ends.
    pub fn flush_repeats(&self) {
        self.flush(&mut lock(&self.repeats));
    }

    /// Writes how many reads were counted and starts another window.
    fn flush(&self, repeats: &mut Repeats) {
        for ([op, project, folder, agent], (repeated, ms_total)) in repeats.seen.drain() {
            if repeated > 0 {
                self.append(json!({
                    "op": op,
                    "project": project,
                    "folder": folder,
                    "agent": agent,
                    "ok": true,
                    "repeated": repeated,
                    "ms_total": ms_total,
                }));
            }
        }
        repeats.since = Instant::now();
    }

    fn append(&self, mut event: Value) {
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

impl Drop for ActivityLog {
    fn drop(&mut self) {
        self.flush_repeats();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(op: &str, project: &str, id: u64) -> Value {
        json!({"op": op, "id": format!("jig-{id}"), "project": project, "folder": null,
               "agent": null, "ok": true, "code": null, "ms": 2})
    }

    #[test]
    fn a_polling_client_does_not_grow_the_log_by_its_requests() {
        let home = tempfile::tempdir().unwrap();
        let log = ActivityLog::open(home.path()).unwrap();
        let path = home.path().join("activity.log");
        for i in 0..1000 {
            log.event(read("cat", "a", i));
            log.event(read("show", "b", i));
        }
        assert!(std::fs::metadata(&path).unwrap().len() < 400);
        // What is not a fast successful read keeps its line.
        let mut slow = read("cat", "a", 1);
        slow["ms"] = json!(SLOW_MS);
        let mut failed = read("cat", "a", 2);
        failed["ok"] = json!(false);
        for event in [slow, failed, read("land", "a", 3), read("land", "a", 4)] {
            log.event(event);
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 6);
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        let counted: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|l| l["repeated"] == 999)
            .collect();
        assert_eq!(counted.len(), 2, "{text}");
        assert_eq!(counted[0]["ms_total"], 1998);
    }

    #[test]
    fn the_count_is_written_when_its_window_ends() {
        let home = tempfile::tempdir().unwrap();
        let log = ActivityLog::open(home.path()).unwrap();
        log.event(read("ping", "a", 1));
        log.event(read("ping", "a", 2));
        lock(&log.repeats).window = Duration::ZERO;
        log.event(read("ping", "a", 3));
        let text = std::fs::read_to_string(home.path().join("activity.log")).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(text.lines().nth(1).unwrap().contains("\"repeated\":1"));
    }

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
