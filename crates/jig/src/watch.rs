// lang:file
//! `jig watch`: prints every change that enters the server's trunk, for as long as it runs. It is the
//! only command that keeps a connection open, and only while it is running.

use crate::style;
use std::path::Path;
use std::time::Duration;

use jig_runner::remote::Remote;
use jig_runner::tips::SseEvent;
use jig_types::{msg, tr};
use serde_json::Value;

use crate::notice::query_value;

/// The longest silence of the stream: the server's heartbeats come well within it.
const IDLE: Duration = Duration::from_secs(120);
/// The longest wait between two attempts to reconnect.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// One line per change.
pub fn line(event: &Value) -> String {
    let tx = event["tx"].as_u64().unwrap_or(0);
    let agent = event["agent"].as_str().unwrap_or("?");
    let task = event["task"].as_str().unwrap_or("");
    format!(
        "@{tx} {}: {}\n",
        crate::term::line(agent),
        crate::term::line(&jig_types::stored::shown_name(task))
    )
}

/// The server's JSON as one line, with nothing in it that may act on the terminal.
fn json_line(data: &str) -> Option<String> {
    let mut data = serde_json::from_str::<Value>(data).ok()?;
    crate::term::flatten(&mut data);
    Some(format!("{data}\n"))
}

/// What `jig watch` says when the server cannot go on from where it was.
fn reset_line(project: &str, data: &str) -> String {
    let data = serde_json::from_str::<Value>(data).unwrap_or_default();
    let why = match data["reason"].as_str().unwrap_or("") {
        "project_gone" => msg!(es: "el proyecto se borró", en: "the project was deleted").get(),
        "diary_new" => msg!(es: "hay un proyecto nuevo con ese nombre", en: "there is a new project with that name").get(),
        "diary_replaced" => msg!(es: "el servidor ya no tiene el mismo registro de avisos", en: "the server no longer has the same notification log").get(),
        _ => msg!(es: "el servidor no puede continuar desde donde iba", en: "the server cannot continue from where it was").get(),
    };
    style::head(
        style::bad(msg!(es: "Se vuelve a empezar", en: "Starting again").get()),
        &tr!(
            es: "{}: {why}; puede haber cambios sin mostrar (jig log)", en: "{}: {why}; there may be changes not shown (jig log)",
            crate::term::line(project)
        ),
    )
}

/// Follows the stream of the server of `url`, with the session of `dir`, until it is interrupted.
pub fn follow(dir: &Path, url: &str, project: &str, trunk: &str, json: bool) -> u8 {
    let remote = match Remote::open(dir, url) {
        Ok(remote) => remote,
        Err(e) => {
            crate::err(&format!("{}\n", e.message));
            return 1;
        }
    };
    let mut path = format!(
        "/v1/events?project={}&types=land_entered",
        query_value(project)
    );
    if trunk != "principal" {
        path.push_str(&format!("&trunk={}", query_value(trunk)));
    }
    if !json {
        crate::err(&style::head(
            style::good(msg!(es: "Esperando", en: "Waiting").get()),
            &tr!(es: "cambios de {project} en {url} (Ctrl-C termina)", en: "for changes of {project} at {url} (Ctrl-C to stop)"),
        ));
    }
    let mut last: Option<String> = None;
    let mut pause = Duration::from_secs(1);
    let mut lost = false;
    loop {
        let cursor = last.clone();
        let mut lapsed = false;
        let mut on_event = |event: SseEvent| {
            if event.id.is_some() {
                last = event.id;
            }
            match event.name.as_str() {
                "land_entered" => {
                    // The server's text: nothing in it may act on the terminal, in JSON either.
                    if json {
                        if let Some(line) = json_line(&event.data) {
                            crate::out(&line);
                        }
                    } else if let Ok(data) = serde_json::from_str::<Value>(&event.data) {
                        crate::out(&line(&data));
                    }
                    true
                }
                // Connect again without the cursor: what it counted in is not there.
                "reset" => {
                    crate::err(&reset_line(project, &event.data));
                    if json && let Some(line) = json_line(&event.data) {
                        crate::out(&line);
                    }
                    last = None;
                    false
                }
                // The token is about to expire, or the cursor is gone: connect again.
                "reauth" => false,
                "error" => {
                    lapsed = true;
                    false
                }
                _ => true,
            }
        };
        match remote.stream(&path, cursor.as_deref(), IDLE, &mut on_event) {
            Ok(200) => {
                pause = Duration::from_secs(1);
                lost = false;
            }
            Ok(status @ (401 | 403 | 404)) => {
                let why = tr!(es: "{url} no deja seguir {project} ({status}): comprueba el nombre", en: "{url} does not let you follow {project} ({status}): check the name");
                let head = style::head(
                    style::bad(msg!(es: "Sin acceso", en: "No access").get()),
                    &why,
                );
                crate::err(&(head + &style::next(&format!("jig login {url}"))));
                return 1;
            }
            Ok(status) => {
                // The cursor is not accepted: asking again with it would never end.
                if status == 400 {
                    lapsed = true;
                }
                if !lost {
                    crate::err(
                        &tr!(es: "{url} respondió {status}; reintentando.\n", en: "{url} answered {status}; retrying.\n"),
                    );
                    lost = true;
                }
            }
            Err(e) => {
                if !lost {
                    crate::err(&tr!(es: "{}; reintentando.\n", en: "{}; retrying.\n", e.message));
                    lost = true;
                }
            }
        }
        if lapsed {
            last = None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(RETRY_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::{json_line, reset_line};

    #[test]
    fn a_json_line_carries_no_control_or_direction_characters() {
        let raw = '\u{9b}';
        let data = serde_json::json!({
            "tx": 1,
            "agent": format!("a{raw}31m\u{85}b"),
            "task": "x\u{202e}y\u{2066}z\u{2069}\u{200f}",
        });
        let line = json_line(&data.to_string()).unwrap();
        for c in [
            raw, '\u{85}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{200f}',
        ] {
            assert!(!line.contains(c), "U+{:04X} in {line:?}", u32::from(c));
        }
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
        assert!(json_line("not json").is_none());
    }

    #[test]
    fn a_reset_says_what_happened_on_one_line() {
        let said = reset_line("demo", r#"{"type":"reset","reason":"project_gone"}"#);
        assert!(said.contains("se borró"), "{said}");
        assert_eq!(reset_line("demo\nx", "?").matches('\n').count(), 1);
    }
}
