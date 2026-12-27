//! The stumbles only the client sees: a socket that does not connect, a server that stops answering, a command
//! used wrong. The server records every error it answers (`jig cuts`); these never reach it, so they are written
//! to `<hogar>/cuts-pending.jsonl` and handed over (`cuts_report`) the next time the client talks to the server.
//!
//! The file is bounded ([`MAX_BYTES`]; past it the older half goes) and holds one short line per event: no
//! arguments, no file contents, only the operation, the code, a clipped message and who and when.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};

use crate::client::Client;

/// File name of what is waiting to be reported, inside the jig home.
const PENDING: &str = "cuts-pending.jsonl";
/// The claim a `flush` makes on the file while it sends it.
const SENDING: &str = "cuts-pending.sending";
/// The most bytes of events kept waiting.
const MAX_BYTES: u64 = 64 * 1024;
/// The most events one report carries (the server's own limit).
const BATCH: usize = 50;
/// The longest message kept.
const MESSAGE_CHARS: usize = 300;

fn clip(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{cut}…")
}

/// The build of this binary: a hash of it, shortened. Computed once, only when something went wrong.
fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::env::current_exe()
            .and_then(std::fs::read)
            .map(|bytes| jig_types::Hash::of(&bytes).to_hex()[..16].to_string())
            .unwrap_or_else(|_| "desconocido".into())
    })
}

/// The project and the agent a request was about, as far as its arguments say.
fn who(args: &Value) -> (Option<String>, Option<String>) {
    let text = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let project = text("project")
        .or_else(|| text("folder").and_then(|f| f.rsplit_once('-')).map(|p| p.0))
        .map(str::to_string);
    let agent = text("agent")
        .map(str::to_string)
        .or_else(|| std::env::var("JIG_AGENT").ok().filter(|a| !a.is_empty()))
        .map(|a| jig_types::limits::cut_agent(&a));
    (project, agent)
}

fn append(home: &Path, line: &str) {
    let path = home.join(PENDING);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES)
        && let Ok(raw) = std::fs::read_to_string(&path)
    {
        let lines: Vec<&str> = raw.lines().collect();
        let keep = lines[lines.len() / 2..].join("\n");
        let _ = std::fs::write(&path, format!("{keep}\n"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// Writes down that `op` failed on this side with `code` and `message`. Never fails and never prints.
pub fn record(home: &Path, op: &str, args: &Value, code: &str, message: &str) {
    if matches!(op, "health" | "ping" | "cuts_report") || !home.is_dir() {
        return;
    }
    let (project, agent) = who(args);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let event = json!({
        "op": clip(op, 40),
        "code": code,
        "message": clip(&crate::stored::to_spanish(message), MESSAGE_CHARS),
        "project": project,
        "agent": agent,
        "version": env!("CARGO_PKG_VERSION"),
        "build": build_id(),
        "ms": ms,
    });
    append(home, &event.to_string());
}

/// Writes down a command line the client itself refused (an unknown option, a folder that is not one).
/// Only the command word is kept, never the arguments.
pub fn record_usage(home: &Path, command: Option<&str>, message: &str) {
    let op: String = command
        .unwrap_or("(sin comando)")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(24)
        .collect();
    let op = if op.is_empty() {
        "(sin comando)".to_string()
    } else {
        format!("jig {op}")
    };
    record(home, &op, &json!({}), "InvalidArgument", message);
}

/// The jig home of a request is where the file lives.
pub fn pending_path(home: &Path) -> PathBuf {
    home.join(PENDING)
}

/// Hands over what is waiting, if anything, now that the server answered. A failure leaves it for the next time.
pub fn flush(client: &Client) {
    let pending = pending_path(&client.home);
    if !pending.exists() {
        return;
    }
    let sending = client.home.join(SENDING);
    // Only one process takes the file: a rename that fails means another one has it, or it is gone.
    if std::fs::rename(&pending, &sending).is_err() {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(&sending) else {
        let _ = std::fs::remove_file(&sending);
        return;
    };
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let (now, later) = lines.split_at(lines.len().min(BATCH));
    let events: Vec<Value> = now
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let delivered = events.is_empty()
        || client
            .call_once(
                &crate::client::new_request_id(),
                "cuts_report",
                json!({"events": events}),
            )
            .is_ok_and(|r| r["ok"] == true);
    let _ = std::fs::remove_file(&sending);
    // What was not delivered, and what did not fit in this report, waits for the next time.
    let mut back: Vec<&str> = Vec::new();
    if !delivered {
        back.extend(now);
    }
    back.extend(later);
    for line in back {
        append(&client.home, line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_one_short_line_with_who_when_and_what_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        record(
            home.path(),
            "land",
            &json!({"folder": "demo-03", "agent": "s1/sub", "notes": "no debe salir"}),
            "Unavailable",
            &format!("jigd no responde\n{}", "x".repeat(1000)),
        );
        let raw = std::fs::read_to_string(pending_path(home.path())).unwrap();
        assert_eq!(raw.lines().count(), 1, "{raw}");
        let v: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(v["op"], "land");
        assert_eq!(v["code"], "Unavailable");
        assert_eq!(v["project"], "demo");
        assert_eq!(v["agent"], "s1/sub");
        assert!(v["message"].as_str().unwrap().chars().count() <= MESSAGE_CHARS + 1);
        assert!(!raw.contains("no debe salir"), "{raw}");
        assert!(v["ms"].as_u64().unwrap() > 0);
    }

    #[test]
    fn health_checks_and_a_missing_home_leave_nothing() {
        let home = tempfile::tempdir().unwrap();
        record(home.path(), "health", &json!({}), "Unavailable", "caído");
        record(home.path(), "ping", &json!({}), "Unavailable", "caído");
        assert!(!pending_path(home.path()).exists());
        let nowhere = home.path().join("no-existe");
        record(&nowhere, "land", &json!({}), "Unavailable", "caído");
        assert!(!nowhere.exists());
    }

    #[test]
    fn the_file_is_bounded_and_keeps_the_newest() {
        let home = tempfile::tempdir().unwrap();
        for n in 0..1_000 {
            record(
                home.path(),
                "land",
                &json!({}),
                "Unavailable",
                &format!("intento {n} {}", "y".repeat(200)),
            );
        }
        let path = pending_path(home.path());
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_BYTES + 1024);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("intento 999"), "the newest is kept");
        assert!(!raw.contains("intento 0 "), "the oldest went");
    }

    #[test]
    fn a_usage_error_keeps_the_command_word() {
        let home = tempfile::tempdir().unwrap();
        record_usage(home.path(), Some("land"), "opción desconocida: --x");
        let raw = std::fs::read_to_string(pending_path(home.path())).unwrap();
        let v: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(v["op"], "jig land");
        assert_eq!(v["code"], "InvalidArgument");
    }
}
