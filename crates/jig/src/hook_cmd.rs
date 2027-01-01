// lang:file
//! `jig hook <evento>`: the commands Claude Code runs (contract F6 §1.3). They must never hang, never
//! start `jigd` and never break the session: any failure ends in exit code 0 with no output.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jig_agentkit::Lang;
use jig_agentkit::agents::Tool;
use jig_agentkit::hooks::{self, PreCtx};
use jig_agentkit::scope::{self, ScopeCtx};
use jig_agentkit::texts;
use jig_types::{RelPath, msg, tr};
use serde_json::{Value, json};

use crate::discover::{FolderInfo, find_folder};

/// The whole hook, from start to output.
const BUDGET: Duration = Duration::from_millis(1500);
/// `SubagentStart` makes a folder (a reflink clone): it may take longer; Claude Code waits 5 s.
const START_BUDGET: Duration = Duration::from_millis(4500);
/// The most standard input a hook reads.
const INPUT_MAX: u64 = 4 * 1024 * 1024;

fn read_input(budget: Duration) -> String {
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

/// What `.jig/agent-kit.json` tells the hooks about sub-agent isolation (P14).
#[derive(Debug, Clone, Default)]
struct Subagents {
    enabled: bool,
    isolated: bool,
    inherit: Option<String>,
    read_only: Vec<String>,
    inject: bool,
    /// Shared mode: what to do when an agent edits a file another one claimed (`allow`, `warn`, `block`).
    on_foreign_edit: String,
    /// The project asked for clash notices (`[clash] notices`).
    clash: bool,
}

fn subagent_settings(root: &Path) -> Subagents {
    let v: Value = std::fs::read(root.join(".jig").join("agent-kit.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    let s = &v["subagents"];
    Subagents {
        enabled: s["enabled"] == true,
        isolated: s["mode"] != "shared",
        inherit: s["inherit"].as_str().map(str::to_string),
        read_only: s["read_only_types"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect(),
        inject: v["inject_identity"] == true,
        on_foreign_edit: s["on_foreign_edit"].as_str().unwrap_or("warn").to_string(),
        clash: v["clash_notices"] == true,
    }
}

fn kit_info(root: &Path) -> (Lang, Vec<String>) {
    let v: Value = std::fs::read(root.join(".jig").join("agent-kit.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    let lang = if v["language"] == "en" {
        Lang::En
    } else {
        Lang::Es
    };
    let patterns = v["block_test_commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    (lang, patterns)
}

/// Whether the kit of the folder at `root` says it is the person's main folder.
fn is_main(root: &Path) -> bool {
    std::fs::read(root.join(".jig").join("agent-kit.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["main"] == true)
}

/// In `.jig/` of a main folder: the person turned the guard off there (`jig main --guard off`).
pub(crate) const GUARD_OFF: &str = "guard-off";

/// Whether agents are kept out of the main folder at `root`.
pub(crate) fn guard_on(root: &Path) -> bool {
    !root.join(".jig").join(GUARD_OFF).exists()
}

/// The main folder `path` is in, unless jig ignores the path there: what no agent writes. It goes by
/// the path, not by where the session or the command is.
fn guarded(path: &Path) -> Option<PathBuf> {
    let folder =
        find_folder(path).filter(|f| !f.refused && is_main(&f.root) && guard_on(&f.root))?;
    let rel = path.strip_prefix(&folder.root).ok()?.to_str()?;
    // Ignored by jig, but it says what the folder is.
    if Path::new(rel).starts_with(".jig") {
        return Some(folder.root);
    }
    let mut asked = vec![rel.to_string()];
    // A rule such as `target/` only matches a directory: asked by something inside it.
    if !path.is_file() {
        asked.push(format!("{rel}/_"));
    }
    let paths: Vec<RelPath> = asked.iter().filter_map(|r| RelPath::new(r).ok()).collect();
    let ignored =
        jig_scan::ignored_among(&folder.root, &paths).is_ok_and(|found| !found.is_empty());
    (!ignored).then_some(folder.root)
}

/// Denies, the way `tool` is told no, the call that would write into a main folder.
fn main_guard(tool: Tool, input: &Value, cwd: &Path, home: Option<&Path>) -> Option<String> {
    let ctx = ScopeCtx {
        home,
        mine: Path::new(""),
        jig_root_of: &guarded,
    };
    let call = tool.call(input);
    let root = call
        .files
        .iter()
        .find_map(|file| scope::edit_violation(file, cwd, &ctx))
        .or_else(|| {
            let dir = call
                .dir
                .as_deref()
                .map_or_else(|| cwd.to_path_buf(), |d| hooks::resolve_dir(cwd, d, home));
            scope::main_write(call.command.as_deref()?, &dir, &ctx)
        })
        // A write whose file jig cannot tell, from a session in a main folder.
        .or_else(|| {
            (call.writes && call.files.is_empty())
                .then(|| guarded(cwd))
                .flatten()
        })?;
    Some(tool.deny(texts::main_folder(kit_info(&root).0)))
}

/// Speaks the language of the project's kit on this thread: what an agent reads from a hook is all in
/// it, whatever the client speaks, and the server is asked in it.
fn speak(lang: Lang) -> jig_types::lang::Entered {
    jig_types::lang::enter(Some(match lang {
        Lang::Es => jig_types::lang::Lang::Es,
        Lang::En => jig_types::lang::Lang::En,
    }))
}

/// One request to the server, one attempt, bounded by `deadline`; `None` on any failure.
pub(crate) fn ask(folder: &FolderInfo, op: &str, args: Value, deadline: Instant) -> Option<Value> {
    let v = reply(folder, op, args, deadline)?;
    (v["ok"] == true).then(|| {
        let mut result = v["result"].clone();
        crate::term::flatten(&mut result);
        result
    })
}

/// The whole answer of one request, as the server wrote it.
pub(crate) fn reply(
    folder: &FolderInfo,
    op: &str,
    args: Value,
    deadline: Instant,
) -> Option<Value> {
    let left = deadline.checked_duration_since(Instant::now())?;
    let mut args = args;
    if args["folder"] == json!(folder.folder) {
        args["folder_root"] = json!(folder.root);
    }
    let stream = jig_fs::connect_socket(&folder.socket).ok()?;
    stream.set_write_timeout(Some(left)).ok()?;
    stream.set_read_timeout(Some(left)).ok()?;
    let mut writer = stream.try_clone().ok()?;
    let mut request =
        json!({"id": format!("hook-{}-{op}", std::process::id()), "op": op, "args": args});
    jig_types::lang::stamp(&mut request);
    let line = format!("{request}\n");
    writer.write_all(line.as_bytes()).ok()?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok()?;
    serde_json::from_str(&reply).ok()
}

pub(crate) fn status_of(folder: &FolderInfo, deadline: Instant) -> Option<Value> {
    let agent = std::env::var("JIG_AGENT")
        .ok()
        .filter(|a| !a.trim().is_empty());
    ask(
        folder,
        "status",
        json!({"folder": folder.folder, "agent": agent}),
        deadline,
    )
    .or_else(|| ask(folder, "status", json!({"folder": folder.folder}), deadline))
}

/// The strings of a hook's answer are shown by the harness: escaped, but the rewritten input, which
/// is run as it is.
fn escape_shown(value: &mut Value) {
    match value {
        Value::String(text) => *text = crate::term::text(text),
        Value::Object(map) => map
            .iter_mut()
            .filter(|(key, _)| *key != "updatedInput")
            .for_each(|(_, v)| escape_shown(v)),
        Value::Array(items) => items.iter_mut().for_each(escape_shown),
        _ => {}
    }
}

fn print(text: &str) {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) => {
            escape_shown(&mut value);
            crate::out(&format!("{value}\n"));
        }
        Err(_) => crate::out(&format!("{text}\n")),
    }
}

/// Puts the session's identity in `CLAUDE_ENV_FILE`, so the Bash commands of the root agent carry it (P14).
fn export_identity(session_id: Option<&str>) {
    let (Some(session_id), Some(file)) = (
        session_id,
        std::env::var_os("CLAUDE_ENV_FILE").filter(|p| !p.is_empty()),
    ) else {
        return;
    };
    let mut lines = format!("export JIG_SESSION={}\n", scope::short_hash(session_id));
    if std::env::var("JIG_AGENT").is_ok_and(|a| !a.trim().is_empty()) {
        // The user named the agent: that name is the root of the tree.
    } else {
        lines.push_str(&format!(
            "export JIG_AGENT={}\n",
            scope::session_root(session_id)
        ));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
    {
        let _ = f.write_all(lines.as_bytes());
    }
}

/// The root of the agent tree: the agent of the folder the session works in, else the session's own name.
fn root_agent(input: &Value, folder: &FolderInfo, deadline: Instant) -> String {
    ask(
        folder,
        "child",
        json!({"folder": folder.folder, "action": "list", "agent_path": ""}),
        deadline,
    )
    .and_then(|v| v["agent"].as_str().map(str::to_string))
    .or_else(|| folder.agent.clone())
    .or_else(|| {
        std::env::var("JIG_AGENT")
            .ok()
            .filter(|a| !a.trim().is_empty())
    })
    .unwrap_or_else(|| scope::session_root(input["session_id"].as_str().unwrap_or("")))
}

fn agent_path_of(
    input: &Value,
    folder: &FolderInfo,
    agent_type: &str,
    agent_id: &str,
    deadline: Instant,
) -> String {
    scope::subagent_path(&root_agent(input, folder, deadline), agent_type, agent_id)
}

/// The agent path of whoever runs a tool: a sub-agent's, or the root's.
fn caller_path(input: &Value, folder: &FolderInfo, deadline: Instant) -> String {
    match input["agent_id"].as_str() {
        Some(agent_id) => {
            let agent_type = input["agent_type"].as_str().unwrap_or("agent");
            agent_path_of(input, folder, agent_type, agent_id, deadline)
        }
        None => root_agent(input, folder, deadline),
    }
}

/// The file an editing tool writes, relative to the folder; `None` for other tools or files elsewhere.
fn edited_file(input: &Value, folder: &FolderInfo) -> Option<String> {
    if !matches!(
        input["tool_name"].as_str()?,
        "Edit" | "Write" | "NotebookEdit"
    ) {
        return None;
    }
    let target = input["tool_input"]["file_path"]
        .as_str()
        .or_else(|| input["tool_input"]["notebook_path"].as_str())?;
    let rel = Path::new(target).strip_prefix(&folder.root).ok()?;
    Some(rel.to_string_lossy().to_string())
}

/// Shared mode (P14 §4.3): before an edit, says who already touched the file, or denies it (`block`).
fn shared_claim(
    input: &Value,
    folder: &FolderInfo,
    sub: &Subagents,
    deadline: Instant,
) -> Option<String> {
    if sub.on_foreign_edit == "allow" {
        return None;
    }
    let rel = edited_file(input, folder)?;
    let me = caller_path(input, folder, deadline);
    let checked = ask(
        folder,
        "authorship",
        json!({"folder": folder.folder, "action": "check", "agent_path": me, "paths": [rel]}),
        deadline,
    )?;
    let first = checked["foreign"].as_array()?.first()?;
    let owner = first["owner"].as_str().unwrap_or("?");
    let step =
        answer_for_denial(folder, deadline).and_then(|a| jig_types::refusal::propose_step(&a));
    let text = match step {
        None => tr!(
            es: "jig: {rel} ya lo tocó {owner} en esta carpeta compartida. Si sigues, tu cambio y el suyo irán juntos en ese archivo: usa `jig land --mine --with-shared` para entrarlos, o edita otro archivo.",
            en: "jig: {rel} was already touched by {owner} in this shared folder. If you go on, your change and theirs share that file: use `jig land --mine --with-shared` to enter them, or edit another file."
        ),
        Some(step) => tr!(
            es: "jig: {rel} ya lo tocó {owner} en esta carpeta compartida. Si sigues, tu cambio y el suyo irán juntos en ese archivo; si no, edita otro archivo. Cuando termines, {step}",
            en: "jig: {rel} was already touched by {owner} in this shared folder. If you go on, your change and theirs share that file; otherwise edit another file. When you finish, {step}"
        ),
    };
    if sub.on_foreign_edit == "block" {
        return Some(hooks::deny_output(&text));
    }
    Some(
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": text}})
            .to_string(),
    )
}

/// What `jigd` says of `folder`, asked only to word a denial: `None` when it does not answer before
/// `deadline`, and the denial is said in its usual words.
fn answer_for_denial(folder: &FolderInfo, deadline: Instant) -> Option<Value> {
    ask(
        folder,
        "status",
        json!({"folder": folder.folder, "no_photo": true}),
        deadline,
    )
}

/// The folder of `cwd`, unless its marker names a home this user did not.
fn trusted_folder(cwd: &Path) -> Option<FolderInfo> {
    find_folder(cwd).filter(|f| !f.refused)
}

/// Makes (or finds) the folder of a sub-agent.
fn start_child(
    input: &Value,
    folder: &FolderInfo,
    sub: &Subagents,
    agent_type: &str,
    agent_id: &str,
    deadline: Instant,
) -> Option<Value> {
    let root = root_agent(input, folder, deadline);
    let path = scope::subagent_path(&root, agent_type, agent_id);
    ask(
        folder,
        "child",
        json!({
            "action": "start",
            "folder": folder.folder,
            "agent": Value::Null,
            "agent_path": path,
            "agent_parent": root,
            "session": scope::short_hash(input["session_id"].as_str().unwrap_or("")),
            "inherit": sub.inherit,
        }),
        deadline,
    )
}

/// What a sub-agent may do (and what the root may do to its children's folders): `Some(output)` denies or
/// rewrites. Everything that goes wrong lets the call through.
fn isolation(
    input: &Value,
    cwd: &Path,
    folder: &FolderInfo,
    sub: &Subagents,
    lang: Lang,
    home: Option<&Path>,
    deadline: Instant,
) -> Option<String> {
    let tool = input["tool_name"].as_str()?;
    if !matches!(tool, "Bash" | "Edit" | "Write" | "NotebookEdit") {
        return None;
    }
    let target = input["tool_input"]["file_path"]
        .as_str()
        .or_else(|| input["tool_input"]["notebook_path"].as_str());
    let command = input["tool_input"]["command"].as_str();
    let jig_root = |p: &Path| find_folder(p).map(|f| f.root);
    if let Some(agent_id) = input["agent_id"].as_str() {
        let agent_type = input["agent_type"].as_str().unwrap_or("agent");
        if sub.read_only.iter().any(|t| t == agent_type) {
            return None;
        }
        let own = start_child(input, folder, sub, agent_type, agent_id, deadline)?;
        let (own_root, agent) = (
            PathBuf::from(own["path"].as_str()?),
            own["agent"].as_str()?.to_string(),
        );
        let ctx = ScopeCtx {
            home,
            mine: &own_root,
            jig_root_of: &jig_root,
        };
        let foreign = match (tool, target, command) {
            ("Bash", _, Some(c)) => scope::bash_violation(c, cwd, &ctx),
            (_, Some(f), _) => scope::edit_violation(f, cwd, &ctx),
            _ => None,
        };
        if let Some(foreign) = foreign {
            return Some(hooks::deny_output(&scope::deny_reason(
                lang, &own_root, &foreign, &agent, &own,
            )));
        }
        // A closing `2>&1` moves nothing: the line is read without it and keeps it.
        let split = command.map(|c| match c.trim_end().strip_suffix(" 2>&1") {
            Some(core) => (c, core, " 2>&1"),
            None => (c, c, ""),
        });
        if sub.inject
            && let Some((c, core, tail)) = split
            && !c.contains("JIG_FOLDER_PATH")
            && !c.contains("--folder-path")
            && jig_only(core)
        {
            let rewritten = match with_folder_flag(core, &own_root) {
                Some(line) => format!("{line}{tail}"),
                // Every `jig` runs inside the folder, whose marker names the agent: nothing to add.
                None if runs_inside(core, &own_root) => return None,
                None => format!(
                    "export JIG_AGENT={} JIG_FOLDER_PATH={}; {c}",
                    quoted(&agent),
                    quoted(&own_root.to_string_lossy())
                ),
            };
            let mut tool_input = input["tool_input"].clone();
            tool_input["command"] = json!(rewritten);
            // No decision: whether the command runs is for the normal permission flow to say.
            return Some(
                json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "updatedInput": tool_input,
                }})
                .to_string(),
            );
        }
        return None;
    }
    // The root agent does not write into the folders of its active children.
    let listed = ask(
        folder,
        "child",
        json!({"folder": folder.folder, "action": "list", "agent_path": ""}),
        deadline,
    )?;
    let children: Vec<PathBuf> = listed["children"]
        .as_array()?
        .iter()
        .filter_map(|c| c["path"].as_str().map(PathBuf::from))
        .collect();
    if children.is_empty() {
        return None;
    }
    let of_child = |p: &Path| children.iter().find(|c| p.starts_with(c)).cloned();
    let ctx = ScopeCtx {
        home,
        mine: &folder.root,
        jig_root_of: &of_child,
    };
    let foreign = match (tool, target, command) {
        ("Bash", _, Some(c)) => scope::bash_violation(c, cwd, &ctx),
        (_, Some(f), _) => scope::edit_violation(f, cwd, &ctx),
        _ => None,
    }?;
    let text = tr!(
        es: "Bloqueado por jig: {} es la carpeta de un subagente en curso. No escribas ahí: espera a que termine, o usa `jig adopt <carpeta>` para tomar su borrador.",
        en: "Blocked by jig: {} is the folder of a running sub-agent. Do not write there: wait for it to finish, or use `jig adopt <folder>` to take its draft.",
        foreign.display()
    );
    Some(hooks::deny_output(&text))
}

/// Whether every command of the line is a `jig` command (the only ones whose identity is rewritten).
fn jig_only(line: &str) -> bool {
    let commands = jig_agentkit::shell::simple_commands(line);
    !commands.is_empty()
        && commands.iter().all(|c| {
            let words = jig_agentkit::shell::strip_prefix(&c.words);
            words
                .first()
                .is_some_and(|w| w.rsplit('/').next() == Some("jig"))
                || c.words.first().is_some_and(|w| w == "cd")
        })
}

/// Whether every `jig` command of the line comes after a `cd` into `own`.
fn runs_inside(line: &str, own: &Path) -> bool {
    jig_agentkit::shell::simple_commands(line)
        .iter()
        .filter(|c| c.words.first().is_some_and(|w| w != "cd"))
        .all(|c| c.cds.last().is_some_and(|d| Path::new(d) == own))
}

/// The line with `--folder-path` right after the subcommand, when it is one working command of `jig`,
/// alone or after a `cd` into `own`. That keeps the start of the command as a permission rule says it,
/// which neither a variable nor a `cd` in front does.
fn with_folder_flag(line: &str, own: &Path) -> Option<String> {
    let commands = jig_agentkit::shell::simple_commands(line);
    let (jig, text) = match commands.as_slice() {
        [jig] => (jig, line),
        [cd, jig] => {
            let (before, after) = line.split_once("&&")?;
            let alone = jig_agentkit::shell::simple_commands(before);
            let [first] = alone.as_slice() else {
                return None;
            };
            let into_own =
                matches!(first.words.as_slice(), [c, to] if c == "cd" && Path::new(to) == own);
            // Without the `cd`, a relative file named by the line would be another one.
            let head = after.trim_start().lines().next()?;
            if first != cd || !into_own || head.contains('>') || head.contains("--notes-file") {
                return None;
            }
            (jig, after)
        }
        _ => return None,
    };
    let [bin, command, ..] = jig.words.as_slice() else {
        return None;
    };
    if bin.rsplit('/').next() != Some("jig") || !crate::permit::COMMANDS.contains(&command.as_str())
    {
        return None;
    }
    let text = text.trim_start();
    let rest = text.strip_prefix(bin.as_str())?;
    let rest = rest
        .strip_prefix([' ', '\t'])?
        .trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix(command.as_str())?;
    if rest.chars().next().is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    let head = &text[..text.len() - rest.len()];
    Some(format!(
        "{head} --folder-path {}{rest}",
        quoted(own.to_str()?)
    ))
}

/// `value` as one word of a shell, whatever it has.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The answer of a tool hook that only adds to the agent's context.
fn context(event: &str, text: &str) -> String {
    json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}}).to_string()
}

/// Shared mode: the edit is done, so the file is now this agent's (or shared with whoever had it).
fn record_authorship(input: &Value, cwd: &Path, deadline: Instant) -> Option<()> {
    let folder = trusted_folder(cwd)?;
    let sub = subagent_settings(&folder.root);
    if !sub.enabled || sub.isolated {
        return None;
    }
    if let Some(agent_type) = input["agent_type"].as_str()
        && sub.read_only.iter().any(|t| t == agent_type)
    {
        return None;
    }
    let rel = edited_file(input, &folder)?;
    let me = caller_path(input, &folder, deadline);
    ask(
        &folder,
        "authorship",
        json!({"folder": folder.folder, "action": "record", "agent_path": me, "paths": [rel]}),
        deadline,
    );
    Some(())
}

/// Runs the hook `event`; always returns 0.
pub fn run(event: &str) -> u8 {
    crate::term::speak_json();
    let started = Instant::now();
    std::panic::set_hook(Box::new(|_| {}));
    let event = event.to_string();
    let budget = if event == "subagent-start" {
        START_BUDGET
    } else {
        BUDGET
    };
    let deadline = started + budget;
    let worker = std::thread::spawn(move || handle(&event, deadline));
    // The hook answers inside its budget even if the worker is stuck.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(worker.join().unwrap_or(None));
    });
    if let Ok(Some(text)) = rx.recv_timeout(budget + Duration::from_millis(200)) {
        print(&text);
    }
    0
}

fn handle(event: &str, deadline: Instant) -> Option<String> {
    let input: Value =
        serde_json::from_str(&read_input(Duration::from_millis(800))).unwrap_or(Value::Null);
    // Cursor names its events in lower camel case and may give the workspace instead of `cwd`.
    let from_cursor = input["hook_event_name"] == "sessionStart";
    let cwd: PathBuf = input["cwd"]
        .as_str()
        .or_else(|| input["workspace_roots"][0].as_str())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(tool) = Tool::of_event(event) {
        return main_guard(tool, &input, &cwd, home.as_deref());
    }
    match event {
        "pre-tool-use" => {
            if let Some(denied) = main_guard(Tool::Claude, &input, &cwd, home.as_deref()) {
                return Some(denied);
            }
            // In a main folder the rules of a working folder do not hold: no land is asked there.
            let folder = find_folder(&cwd).filter(|f| !is_main(&f.root));
            let (lang, patterns) = folder
                .as_ref()
                .map_or((Lang::Es, Vec::new()), |f| kit_info(&f.root));
            // A command that goes into a folder from outside one speaks that folder's language.
            let lang = match &folder {
                Some(_) => lang,
                None => crate::clash::folder_of(&input, &cwd).map_or(lang, |f| kit_info(&f.root).0),
            };
            let _spoken = speak(lang);
            if let Some(command) = input["tool_input"]["command"].as_str()
                && input["tool_name"].as_str().is_none_or(|t| t == "Bash")
            {
                let is_jig = |p: &Path| find_folder(p).is_some_and(|f| !is_main(&f.root));
                let answer_in =
                    |p: &Path| trusted_folder(p).and_then(|f| answer_for_denial(&f, deadline));
                let ctx = PreCtx {
                    lang,
                    test_patterns: &patterns,
                    is_jig_dir: &is_jig,
                    home: home.as_deref(),
                    answer_in: &answer_in,
                };
                if let Some(r) = hooks::pre_reason(command, &cwd, &ctx) {
                    return Some(hooks::deny_output(&r));
                }
            }
            let clash = || crate::clash::hook(&input, &cwd, "PreToolUse");
            // A command that goes into a folder from outside one is that folder's work.
            let Some(folder) = folder.filter(|f| !f.refused) else {
                return clash().map(|text| context("PreToolUse", &text));
            };
            let sub = subagent_settings(&folder.root);
            let verdict = if !sub.enabled {
                None
            } else if !sub.isolated {
                shared_claim(&input, &folder, &sub, deadline)
            } else {
                isolation(&input, &cwd, &folder, &sub, lang, home.as_deref(), deadline)
            };
            // With nothing else to say: new changes on the server of a clone, if any, and whoever
            // is changing the same function.
            verdict.or_else(|| {
                let news = crate::notice::for_hook(&folder)
                    .map(|text| format!("jig: {}", text.trim_end()));
                // Switched off, nothing more is read or run.
                let card = crate::file_card::for_hook(&input, &cwd, &folder);
                let clashes = sub.clash.then(clash).flatten();
                let said: Vec<String> = news.into_iter().chain(card).chain(clashes).collect();
                (!said.is_empty()).then(|| context("PreToolUse", &said.join("\n")))
            })
        }
        "post-tool-use" => {
            record_authorship(&input, &cwd, deadline);
            let text = crate::clash::hook(&input, &cwd, "PostToolUse")?;
            Some(context("PostToolUse", &text))
        }
        "subagent-start" => {
            let folder = trusted_folder(&cwd)?;
            let sub = subagent_settings(&folder.root);
            if !sub.enabled {
                return None;
            }
            let (lang, _) = kit_info(&folder.root);
            let _spoken = speak(lang);
            let (agent_type, agent_id) =
                (input["agent_type"].as_str()?, input["agent_id"].as_str()?);
            if sub.read_only.iter().any(|t| t == agent_type) {
                return None;
            }
            if !sub.isolated {
                // Shared mode: one folder for everyone; what each agent edits is recorded, and each lands its own.
                let path = agent_path_of(&input, &folder, agent_type, agent_id, deadline);
                let root = folder.root.display();
                // Without a photo: all that is asked is whether anything can land from here.
                let asked = json!({"folder": folder.folder, "no_photo": true});
                let status = ask(&folder, "status", asked, deadline).unwrap_or_default();
                let text = match jig_types::refusal::propose_step(&status) {
                    Some(step) => tr!(
                        es: "jig (carpeta compartida): trabajas en {root} junto con otros agentes. Tu identidad es {path}. Lo que editas con Edit/Write queda anotado a tu nombre. Cuando termines, {step}",
                        en: "jig (shared folder): you work in {root} together with other agents. Your identity is {path}. What you edit with Edit/Write is recorded under your name. When you finish, {step}"
                    ),
                    None => tr!(
                    es: "jig (carpeta compartida): trabajas en {root} junto con otros agentes. Tu identidad es {path}. Lo que editas con Edit/Write queda anotado a tu nombre. Cuando termines: `cd {root} && jig land --mine --as {path} \"por qué\"` (entra solo lo tuyo; `--dry-run` muestra qué entraría). Lo que escribas con comandos Bash no se atribuye: pásalo con `jig land --paths <ruta>`.",
                    en: "jig (shared folder): you work in {root} together with other agents. Your identity is {path}. What you edit with Edit/Write is recorded under your name. When you finish: `cd {root} && jig land --mine --as {path} \"why\"` (only your files enter; `--dry-run` shows what would). What Bash commands write is not attributed: enter it with `jig land --paths <path>`."
                    ),
                };
                return Some(
                    json!({"hookSpecificOutput": {"hookEventName": "SubagentStart", "additionalContext": text}})
                        .to_string(),
                );
            }
            let started = start_child(&input, &folder, &sub, agent_type, agent_id, deadline)?;
            let own = started["path"].as_str()?;
            let text = scope::subagent_context(
                lang,
                Path::new(own),
                started["agent"].as_str()?,
                started["task"].as_str().unwrap_or(""),
                started["baseline"] == true,
                &started,
            );
            Some(
                json!({"hookSpecificOutput": {"hookEventName": "SubagentStart", "additionalContext": text}})
                    .to_string(),
            )
        }
        "subagent-stop" => {
            let folder = trusted_folder(&cwd)?;
            let sub = subagent_settings(&folder.root);
            if !sub.enabled || !sub.isolated {
                return None;
            }
            let (lang, _) = kit_info(&folder.root);
            let _spoken = speak(lang);
            let (agent_type, agent_id) =
                (input["agent_type"].as_str()?, input["agent_id"].as_str()?);
            let path = agent_path_of(&input, &folder, agent_type, agent_id, deadline);
            let found = ask(
                &folder,
                "child",
                json!({"project": folder.project, "action": "find", "agent_path": path}),
                deadline,
            )?;
            found["folder"].as_str()?;
            let draft = found["draft_total"].as_u64().unwrap_or(0);
            if draft > 0 {
                // Asked once to land or discard; a second stop is let through and the parent sees the folder.
                if input["stop_hook_active"] == true {
                    return None;
                }
                let own = Path::new(found["path"].as_str()?);
                let reason = scope::stop_reason(lang, own, draft as usize, &found);
                return Some(json!({"decision": "block", "reason": reason}).to_string());
            }
            ask(
                &folder,
                "child",
                json!({"project": folder.project, "action": "finish", "agent_path": path}),
                deadline,
            );
            None
        }
        "session-start" => {
            let folder = trusted_folder(&cwd)?;
            let (lang, _) = kit_info(&folder.root);
            let _spoken = speak(lang);
            let said = |text: &str| {
                if from_cursor {
                    jig_agentkit::cursor::context_output(text)
                } else {
                    hooks::context_output(text)
                }
            };
            if is_main(&folder.root) {
                return guard_on(&folder.root).then(|| said(texts::main_folder(lang)));
            }
            if subagent_settings(&folder.root).enabled {
                export_identity(input["session_id"].as_str());
            }
            let text = match status_of(&folder, deadline) {
                Some(status) => {
                    let mut text = hooks::session_context(&status, lang);
                    // One notice per session (this hook runs once per session); it never blocks.
                    let declared = std::env::var("JIG_MODEL").is_ok_and(|m| !m.trim().is_empty());
                    if status.get("model").is_some_and(Value::is_null) && !declared {
                        text.push_str(
                            msg!(es: "\nAviso: tu cambio no dirá qué modelo lo escribió. Declara JIG_MODEL=<modelo> (y JIG_HUMAN=<persona> si lo conoces) antes de jig start, o pasa --model/--human; quedan registrados como declarados.", en: "\nNotice: your change will not say which model wrote it. Declare JIG_MODEL=<model> (and JIG_HUMAN=<person> when you know it) before jig start, or pass --model/--human; they are recorded as declared.").get(),
                        );
                    }
                    text
                }
                None => tr!(
                    es: "Estás en la carpeta de jig {} (proyecto {}). Aquí no hay Git: el ciclo es jig start / editar / jig land \"por qué\". jigd no respondió ahora: jig status dará el estado.",
                    en: "You are in jig folder {} (project {}). There is no Git here: the cycle is jig start / edit / jig land \"why\". jigd did not answer just now: jig status will give the state.",
                    folder.folder, folder.project
                ),
            };
            Some(said(&text))
        }
        "stop" => {
            let folder = trusted_folder(&cwd)?;
            if is_main(&folder.root) {
                return None;
            }
            let (lang, _) = kit_info(&folder.root);
            let _spoken = speak(lang);
            let status = status_of(&folder, deadline)?;
            hooks::stop_message(&status, lang).map(|m| hooks::warn_output(&m))
        }
        _ => None,
    }
}
