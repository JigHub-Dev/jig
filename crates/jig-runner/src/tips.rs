//! What a client of a remote server remembers about the trunk tips it was told (`docs/PROTOCOLO.md`,
//! «Avisos de cambios nuevos»): one small file per number under `<session dir>/tips/`, and the parser of
//! the server-sent events `jig watch` reads.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The response header with the tip: `Jig-Tip: <project> <trunk> @N`.
pub const TIP_HEADER: &str = "jig-tip";

/// The project, trunk and tip of a `Jig-Tip` value; `None` for anything else. The names end up in
/// file names, so only what a project or trunk name may hold is accepted.
pub fn parse_header(value: &str) -> Option<(&str, &str, u64)> {
    let mut parts = value.split_whitespace();
    let (project, trunk, tip) = (parts.next()?, parts.next()?, parts.next()?);
    let tip = tip.strip_prefix('@')?.parse().ok()?;
    let safe = |name: &str| {
        !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+'))
    };
    (parts.next().is_none() && safe(project) && !project.contains('/') && safe(trunk))
        .then_some((project, trunk, tip))
}

/// The file `what` of `project` and `trunk` in the session directory `dir`.
pub fn file(dir: &Path, project: &str, trunk: &str, what: &str) -> PathBuf {
    dir.join("tips")
        .join(format!("{project}@{}.{what}", trunk.replace('/', "+")))
}

/// The number kept in `path`.
pub fn read_number(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Writes `text` in `path` through a temporary file, so a reader never sees half of it. A failure only
/// means a notice is repeated or late.
pub fn write(path: &Path, text: &str) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(dir) = path.parent() else {
        return;
    };
    let tmp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::create_dir_all(dir).is_ok() && std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Keeps the tip of a `Jig-Tip` value, never going back: answers may arrive out of order.
pub fn record_header(dir: &Path, value: &str) {
    if let Some((project, trunk, tip)) = parse_header(value) {
        let path = file(dir, project, trunk, "seen");
        if read_number(&path).is_none_or(|have| tip > have) {
            write(&path, &tip.to_string());
        }
    }
}

/// One server-sent event. `name` is empty for a frame that only moves the cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    pub id: Option<String>,
    pub name: String,
    pub data: String,
}

/// Cuts a stream of bytes into events.
#[derive(Debug, Default)]
pub struct SseParser {
    pending: Vec<u8>,
}

impl SseParser {
    /// Takes the next bytes and returns the events they complete. Comments (heartbeats) and `retry`
    /// are dropped.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.pending.windows(2).position(|w| w == b"\n\n") {
            let block: Vec<u8> = self.pending.drain(..end + 2).collect();
            let mut event = SseEvent::default();
            for line in String::from_utf8_lossy(&block).lines() {
                let Some((field, value)) = line.split_once(':') else {
                    continue;
                };
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "id" => event.id = Some(value.to_string()),
                    "event" => event.name = value.to_string(),
                    "data" => {
                        if !event.data.is_empty() {
                            event.data.push('\n');
                        }
                        event.data.push_str(value);
                    }
                    _ => {}
                }
            }
            if event != SseEvent::default() {
                events.push(event);
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tip_header_is_read_and_never_goes_back() {
        assert_eq!(
            parse_header("demo principal @41"),
            Some(("demo", "principal", 41))
        );
        for bad in [
            "",
            "demo @41",
            "demo principal 41",
            "../x principal @1",
            "a/b principal @1",
            "demo principal @1 more",
        ] {
            assert_eq!(parse_header(bad), None, "{bad:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        record_header(dir.path(), "demo principal @41");
        record_header(dir.path(), "demo principal @40");
        let seen = file(dir.path(), "demo", "principal", "seen");
        assert_eq!(read_number(&seen), Some(41));
    }

    #[test]
    fn events_come_out_whole_however_the_bytes_arrive() {
        let mut parser = SseParser::default();
        assert!(
            parser
                .push(b"retry: 3000\n\n: keepalive\n\nid: 7\nev")
                .is_empty()
        );
        let events = parser.push(b"ent: land_entered\ndata: {\"tx\":7}\n\nid: v1,p:8\n\n");
        assert_eq!(
            events,
            vec![
                SseEvent {
                    id: Some("7".into()),
                    name: "land_entered".into(),
                    data: "{\"tx\":7}".into(),
                },
                SseEvent {
                    id: Some("v1,p:8".into()),
                    ..SseEvent::default()
                },
            ]
        );
    }
}
