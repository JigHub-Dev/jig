//! The access record: one line per request that reached the network layer, in `<home>/access.log`
//! (append-only, mode 0600, rotated at 64 MiB). It holds who (`sub`, `human`, `jti`), what and the
//! result; never a token, a proof or any secret. A refused request also says why, here and only here:
//! the client is told only that it is not authenticated.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

use crate::events::cut;
use crate::util::{Result, lock};

/// File name of the record inside the jig home.
pub const ACCESS_LOG: &str = "access.log";
/// Where refused credentials go: anyone can cause them, so they rotate nothing else away.
pub const DENIED_LOG: &str = "access-denied.log";
const MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct Access {
    requests: Log,
    denied: Log,
    window: Mutex<Window>,
    /// Identity -> the last minute one of its refusals was written.
    said: Mutex<HashMap<String, u64>>,
}

/// The refusals of one second.
#[derive(Default)]
struct Window {
    second: u64,
    written: u32,
    by_address: HashMap<String, u32>,
    suppressed: u64,
}

/// Refusals written per second, in all and for one address.
const DENIED_PER_SECOND: u32 = 50;
const DENIED_PER_ADDRESS: u32 = 10;
/// The most bytes of one text of a refusal; `reason` holds a method, a path and why, each cut first.
/// The identities remembered for having been told of once this minute, before the old ones go.
const MOST_SAID: usize = 10_000;
const DENIED_TEXT: usize = 256;
const DENIED_REASON: usize = 640;

struct Log {
    path: PathBuf,
    file: Mutex<File>,
}

fn open_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

impl Log {
    fn write(&self, record: &Value) {
        let mut line = record.to_string().into_bytes();
        line.push(b'\n');
        let mut file = lock(&self.file);
        if file.metadata().is_ok_and(|m| m.len() >= MAX_BYTES) {
            let rotated = PathBuf::from(format!("{}.1", self.path.display()));
            let _ = std::fs::rename(&self.path, rotated);
            if let Ok(fresh) = open_file(&self.path) {
                *file = fresh;
            }
        }
        let _ = file.write_all(&line);
    }
}

impl Access {
    pub(crate) fn open(home: &Path) -> Result<Access> {
        let log = |name: &str| -> Result<Log> {
            let path = home.join(name);
            let file = open_file(&path)?;
            Ok(Log {
                path,
                file: Mutex::new(file),
            })
        };
        Ok(Access {
            requests: log(ACCESS_LOG)?,
            denied: log(DENIED_LOG)?,
            window: Mutex::default(),
            said: Mutex::default(),
        })
    }

    /// The window of the second of `now_ms`; what the one before left out is said once.
    fn turn(&self, now_ms: u64) -> MutexGuard<'_, Window> {
        let mut window = lock(&self.window);
        // Forward only: a record that arrives late from the second before counts in this one.
        if now_ms / 1000 > window.second {
            self.say_suppressed(window.suppressed, now_ms);
            *window = Window {
                second: now_ms / 1000,
                ..Window::default()
            };
        }
        window
    }

    fn say_suppressed(&self, count: u64, now_ms: u64) {
        if count > 0 {
            self.denied.write(&json!({
                "time_unix_ms": now_ms, "suppressed": count,
                "note": format!("{count} suppressed"),
            }));
        }
    }

    fn first_this_minute(&self, record: &Value) -> bool {
        let minute = record["time_unix_ms"].as_u64().unwrap_or(0) / 60_000;
        let identity = format!("{}\n{}", record["issuer"], record["sub"]);
        let mut said = lock(&self.said);
        if said.len() >= MOST_SAID {
            said.retain(|_, when| *when >= minute);
        }
        said.insert(identity, minute) != Some(minute)
    }

    /// Appends one record, `address` being who asked when nobody signed it. A failure to write never
    /// fails the request.
    pub(crate) fn append(&self, record: &Value, address: Option<&str>) {
        // A token with no permission is no member: nothing of it goes in their record. Its reads that
        // went well are not written, and the rest goes apart, once a minute for each identity.
        let outsider = record["reason"] == super::anonymous::OUTSIDER;
        if outsider
            && (record["status"].as_u64().is_some_and(|s| s < 400)
                || !self.first_this_minute(record))
        {
            return;
        }
        // What anyone can cause without an account goes apart, and only so many lines a second.
        let nobodys = outsider
            || record["status"] == 401
            || record["anonymous"] == true && (record["status"] == 413 || record["status"] == 429);
        let mut window = self.turn(record["time_unix_ms"].as_u64().unwrap_or(0));
        if !nobodys {
            drop(window);
            self.requests.write(record);
            return;
        }
        let spent = address.is_some_and(|a| {
            window
                .by_address
                .get(a)
                .is_some_and(|n| *n >= DENIED_PER_ADDRESS)
        });
        if spent || window.written >= DENIED_PER_SECOND {
            window.suppressed += 1;
            return;
        }
        window.written += 1;
        if let Some(address) = address {
            *window.by_address.entry(address.to_string()).or_default() += 1;
        }
        drop(window);
        let mut record = record.clone();
        for (key, most) in [
            ("op", DENIED_TEXT),
            ("project", DENIED_TEXT),
            ("folder", DENIED_TEXT),
            ("reason", DENIED_REASON),
        ] {
            if let Some(Value::String(text)) = record.get_mut(key) {
                *text = cut(std::mem::take(text), most);
            }
        }
        self.denied.write(&record);
    }
}

/// What the last second left out is not lost when the server stops.
impl Drop for Access {
    fn drop(&mut self) {
        let window = lock(&self.window);
        self.say_suppressed(window.suppressed, window.second * 1000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_late_from_the_second_before_does_not_reset_the_window() {
        let home = tempfile::tempdir().unwrap();
        let access = Access::open(home.path()).unwrap();
        access.turn(2_000).written = DENIED_PER_SECOND;
        assert_eq!(access.turn(1_999).written, DENIED_PER_SECOND);
        assert_eq!(access.turn(2_500).written, DENIED_PER_SECOND);
        assert_eq!(access.turn(3_000).written, 0);
    }
}
