// lang:file
//! `jig hook probe [--inject]`: records what Claude Code really hands a hook (P14 criterion P0). It writes one JSON
//! line per call to `$JIG_PROBE_LOG` (default `<tmp>/jig-probe.jsonl`) with the identifiers, the working directory and
//! the relevant environment, and never blocks anything. With `--inject` it also exercises the three channels the
//! agent identity could travel by: `CLAUDE_ENV_FILE` at `SessionStart`, `additionalContext` at `SubagentStart` and
//! `updatedInput` at `PreToolUse(Bash)`, each carrying a marker the test command prints back.
//! Like every hook it ends in exit code 0 and never hangs.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_types::{msg, tr};
use serde_json::{Map, Value, json};

const INPUT_MAX: u64 = 4 * 1024 * 1024;
/// Longest text copied from a field into the log.
const FIELD_MAX: usize = 400;

fn clip(text: &str) -> String {
    if text.chars().count() <= FIELD_MAX {
        return text.to_string();
    }
    let head: String = text.chars().take(FIELD_MAX).collect();
    format!("{head}…")
}

/// The environment that matters to identity. Values are copied only for `JIG_*` and a short list of harmless
/// names; every other `CLAUDE*`/`ANTHROPIC_*` variable (tokens, e-mail, sockets) is listed by name alone.
fn env_view() -> Value {
    const SHOWN: [&str; 6] = [
        "CLAUDE_ENV_FILE",
        "CLAUDE_PROJECT_DIR",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_CHILD_SESSION",
        "PWD",
    ];
    let mut shown = Map::new();
    let mut names = Vec::new();
    for (k, v) in std::env::vars() {
        if k.starts_with("JIG_") || SHOWN.contains(&k.as_str()) {
            shown.insert(k, json!(clip(&v)));
        } else if k.starts_with("CLAUDE") || k.starts_with("ANTHROPIC_") {
            names.push(k);
        }
    }
    names.sort();
    json!({"values": shown, "other_names": names})
}

fn log_path() -> PathBuf {
    std::env::var_os("JIG_PROBE_LOG")
        .filter(|p| !p.is_empty())
        .map_or_else(
            || std::env::temp_dir().join("jig-probe.jsonl"),
            PathBuf::from,
        )
}

fn str_of(v: &Value) -> Value {
    v.as_str().map_or(Value::Null, |s| json!(clip(s)))
}

/// The record of one call: what the hook received and the environment it ran in.
pub fn record(input: &Value, injected: bool) -> Value {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let keys: Vec<&String> = input
        .as_object()
        .map(|o| o.keys().collect())
        .unwrap_or_default();
    let ti = &input["tool_input"];
    let response = match &input["tool_response"] {
        Value::Null => Value::Null,
        Value::String(s) => json!(clip(s)),
        other => json!(clip(&other.to_string())),
    };
    json!({
        "ts_ms": ts,
        "pid": std::process::id(),
        "ppid": jig_fs::os::parent_id(),
        "inject": injected,
        "event": input["hook_event_name"],
        "session_id": input["session_id"],
        "agent_id": input["agent_id"],
        "agent_type": input["agent_type"],
        "tool_name": input["tool_name"],
        "tool_use_id": input["tool_use_id"],
        "cwd": input["cwd"],
        "process_cwd": std::env::current_dir().ok().map(|p| p.display().to_string()),
        "permission_mode": input["permission_mode"],
        "keys": keys,
        "tool_input": {
            "command": str_of(&ti["command"]),
            "file_path": str_of(&ti["file_path"]),
            "subagent_type": str_of(&ti["subagent_type"]),
            "description": str_of(&ti["description"]),
            "prompt": str_of(&ti["prompt"]),
        },
        "tool_response": response,
        "last_assistant_message": str_of(&input["last_assistant_message"]),
        "stop_hook_active": input["stop_hook_active"],
        "env": env_view(),
    })
}

fn append(line: &Value) {
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// What the hook prints back when `--inject` is on, for each event.
pub fn injection(input: &Value) -> Option<Value> {
    let event = input["hook_event_name"].as_str()?;
    let who = input["agent_id"].as_str().unwrap_or("root");
    match event {
        "SessionStart" => {
            if let Some(path) = std::env::var_os("CLAUDE_ENV_FILE").filter(|p| !p.is_empty())
                && let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
            {
                let _ = f.write_all(b"export JIG_PROBE_ENVFILE=from-session-start\n");
            }
            None
        }
        "SubagentStart" => Some(json!({"hookSpecificOutput": {
            "hookEventName": "SubagentStart",
            "additionalContext": format!("JIG_PROBE_CONTEXT_MARKER={who}: if asked, repeat this marker exactly."),
        }})),
        "PreToolUse" if input["tool_name"] == "Bash" => {
            let command = input["tool_input"]["command"].as_str()?;
            if !command.contains("PROBE_ME") {
                return None;
            }
            let mut tool_input = input["tool_input"].clone();
            tool_input["command"] = json!(format!("export JIG_PROBE_INJECTED={who}; {command}"));
            Some(json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "updatedInput": tool_input,
            }}))
        }
        _ => None,
    }
}

fn read_stdin(budget: Duration) -> String {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::stdin()
            .lock()
            .take(INPUT_MAX)
            .read_to_string(&mut text);
        let _ = tx.send(text);
    });
    rx.recv_timeout(budget).unwrap_or_default()
}

/// The answers to criterion P0 (a to f), read from a probe log.
pub fn report(lines: &[Value]) -> String {
    let sub: Vec<&Value> = lines.iter().filter(|l| l["agent_id"].is_string()).collect();
    let root_sessions: Vec<&str> = lines
        .iter()
        .filter(|l| l["event"] == "SessionStart")
        .filter_map(|l| l["session_id"].as_str())
        .collect();
    let yes = |b: bool| {
        if b {
            msg!(es: "SÍ", en: "YES").get()
        } else {
            msg!(es: "NO / sin datos", en: "NO / no data").get()
        }
    };
    let pre_bash_sub = sub
        .iter()
        .any(|l| l["event"] == "PreToolUse" && l["tool_name"] == "Bash");
    let post_bash_sub = sub
        .iter()
        .any(|l| l["event"] == "PostToolUse" && l["tool_name"] == "Bash");
    let edit_sub = sub.iter().any(|l| {
        matches!(
            l["tool_name"].as_str(),
            Some("Write" | "Edit" | "NotebookEdit")
        )
    });
    let same_session = !sub.is_empty()
        && sub.iter().all(|l| {
            l["session_id"]
                .as_str()
                .is_some_and(|s| root_sessions.contains(&s))
        });
    let mut out = String::from(msg!(es: "Informe de jig hook probe (criterio P0)\n", en: "jig hook probe report (criterion P0)\n").get());
    out += &tr!(
        es: "  llamadas registradas: {}, de subagentes: {}\n", en: "  calls recorded: {}, from sub-agents: {}\n",
        lines.len(),
        sub.len()
    );
    out += &tr!(
        es: "  (a) agent_id/agent_type en PreToolUse Bash: {}; PostToolUse Bash: {}; Write/Edit: {}\n", en: "  (a) agent_id/agent_type in PreToolUse Bash: {}; PostToolUse Bash: {}; Write/Edit: {}\n",
        yes(pre_bash_sub),
        yes(post_bash_sub),
        yes(edit_sub)
    );
    out += &tr!(
        es: "  (b) session_id del subagente = el del padre: {}\n", en: "  (b) the sub-agent's session_id = the parent's: {}\n",
        yes(same_session)
    );
    let envfile = sub
        .iter()
        .filter(|l| l["event"] == "PostToolUse" && l["tool_name"] == "Bash")
        .any(|l| {
            l["tool_response"]
                .as_str()
                .is_some_and(|r| r.contains("envfile=from-session-start"))
        });
    out += &tr!(
        es: "  (c) el Bash del subagente ve lo escrito en CLAUDE_ENV_FILE: {}\n", en: "  (c) the sub-agent's Bash sees what was written in CLAUDE_ENV_FILE: {}\n",
        yes(envfile)
    );
    let upd = sub
        .iter()
        .filter(|l| l["event"] == "PostToolUse" && l["tool_name"] == "Bash")
        .any(|l| {
            l["tool_response"]
                .as_str()
                .is_some_and(|r| r.contains("inj=agent") || r.contains("inj=a"))
        });
    out += &tr!(
        es: "  (d) updatedInput antepuso el export en el Bash del subagente: {}\n", en: "  (d) updatedInput put the export first in the sub-agent's Bash: {}\n",
        yes(upd)
    );
    let ctx = lines.iter().any(|l| {
        l["event"] == "SubagentStop"
            && l["last_assistant_message"]
                .as_str()
                .is_some_and(|m| m.contains("JIG_PROBE_CONTEXT_MARKER="))
    });
    out += &tr!(
        es: "  (e) additionalContext de SubagentStart llegó al subagente: {}\n", en: "  (e) the additionalContext of SubagentStart reached the sub-agent: {}\n",
        yes(ctx)
    );
    let root_cwd = lines
        .iter()
        .find(|l| l["event"] == "SessionStart")
        .and_then(|l| l["cwd"].as_str());
    let sub_cwds: Vec<&str> = sub.iter().filter_map(|l| l["cwd"].as_str()).collect();
    out += &tr!(es: "  (f) cwd del padre: {root_cwd:?}; cwd en hooks del subagente: {sub_cwds:?}\n", en: "  (f) parent cwd: {root_cwd:?}; cwd in the sub-agent's hooks: {sub_cwds:?}\n");
    out += msg!(es: "  Variables de entorno del proceso del hook en el subagente (primera llamada): ", en: "  Environment variables of the hook process in the sub-agent (first call): ").get();
    out += &sub.first().map_or(
        msg!(es: "sin datos", en: "no data").get().to_string(),
        |l| l["env"].to_string(),
    );
    out.push('\n');
    out
}

/// `jig hook probe --setup <dir>`: writes a local `.claude/settings.json` with the probe on every event, and says how
/// to run the test (never touches the user's own settings).
fn setup(dir: &str) -> String {
    let bin = std::env::current_exe().map_or_else(|_| "jig".into(), |p| p.display().to_string());
    let hook = json!([{"type": "command", "command": format!("{bin} hook probe --inject"), "timeout": 10}]);
    let mut hooks = Map::new();
    for event in [
        "SessionStart",
        "PreToolUse",
        "PostToolUse",
        "SubagentStart",
        "SubagentStop",
        "Stop",
    ] {
        let mut group = Map::new();
        if matches!(event, "PreToolUse" | "PostToolUse") {
            group.insert("matcher".into(), json!("*"));
        }
        group.insert("hooks".into(), hook.clone());
        hooks.insert(event.into(), json!([Value::Object(group)]));
    }
    let path = PathBuf::from(dir).join(".claude").join("settings.json");
    if let Some(d) = path.parent()
        && std::fs::create_dir_all(d).is_err()
    {
        return tr!(es: "no se pudo crear {}\n", en: "could not create {}\n", d.display());
    }
    let text = serde_json::to_string_pretty(&json!({"hooks": hooks})).unwrap_or_default();
    if let Err(e) = std::fs::write(&path, text) {
        return format!("{}: {e}\n", path.display());
    }
    tr!(
        es: "Escrito {}.\nDesde esa carpeta, en una terminal con sesión de Claude Code:\n  export JIG_PROBE_LOG={dir}/probe.jsonl\n  claude -p \"Lanza con la herramienta Agent un subagente general-purpose que ejecute con Bash: echo PROBE_ME inj=$JIG_PROBE_INJECTED envfile=$JIG_PROBE_ENVFILE pwd=$(pwd); que cree {dir}/sub.txt con Write; y que repita cualquier texto JIG_PROBE_CONTEXT_MARKER que vea en su contexto. Luego ejecuta tú el mismo echo.\" --allowedTools \"Bash,Agent,Write\"\ny después:  jig hook probe --report {dir}/probe.jsonl\n", en: "Wrote {}.\nFrom that folder, in a terminal with a Claude Code session:\n  export JIG_PROBE_LOG={dir}/probe.jsonl\n  claude -p \"With the Agent tool, launch a general-purpose sub-agent that runs with Bash: echo PROBE_ME inj=$JIG_PROBE_INJECTED envfile=$JIG_PROBE_ENVFILE pwd=$(pwd); creates {dir}/sub.txt with Write; and repeats any JIG_PROBE_CONTEXT_MARKER text it sees in its context. Then run the same echo yourself.\" --allowedTools \"Bash,Agent,Write\"\nand then:  jig hook probe --report {dir}/probe.jsonl\n",
        path.display()
    )
}

/// Runs the probe; always returns 0.
pub fn run(args: &[String]) -> u8 {
    if let Some(i) = args.iter().position(|a| a == "--setup") {
        print!("{}", setup(args.get(i + 1).map_or(".", String::as_str)));
        return 0;
    }
    if let Some(i) = args.iter().position(|a| a == "--report") {
        let path = args.get(i + 1).map_or_else(log_path, PathBuf::from);
        let lines: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        print!("{}", report(&lines));
        return 0;
    }
    let started = Instant::now();
    let inject = args.iter().any(|a| a == "--inject");
    let input: Value =
        serde_json::from_str(&read_stdin(Duration::from_millis(800))).unwrap_or(Value::Null);
    let mut line = record(&input, inject);
    let reply = if inject { injection(&input) } else { None };
    line["took_ms"] = json!(started.elapsed().as_millis() as u64);
    line["replied"] = json!(reply.is_some());
    append(&line);
    if let Some(r) = reply {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(format!("{r}\n").as_bytes());
        let _ = out.flush();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_keeps_the_identifiers_and_clips_long_text() {
        let input = json!({"hook_event_name": "PreToolUse", "session_id": "s1", "agent_id": "a1", "agent_type": "general-purpose",
            "tool_name": "Bash", "cwd": "/x", "tool_input": {"command": "x".repeat(1000)}});
        let r = record(&input, false);
        assert_eq!(r["session_id"], "s1");
        assert_eq!(r["agent_id"], "a1");
        assert!(r["tool_input"]["command"].as_str().unwrap().chars().count() <= FIELD_MAX + 1);
    }

    #[test]
    fn injection_only_touches_marked_bash_commands_and_subagent_starts() {
        let bash = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "agent_id": "a1",
            "tool_input": {"command": "echo PROBE_ME"}});
        let out = injection(&bash).unwrap();
        let cmd = out["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.starts_with("export JIG_PROBE_INJECTED=a1; "));
        let plain = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}});
        assert!(injection(&plain).is_none());
        let start = json!({"hook_event_name": "SubagentStart", "agent_id": "a2"});
        assert!(
            injection(&start).unwrap()["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("a2")
        );
    }
}
