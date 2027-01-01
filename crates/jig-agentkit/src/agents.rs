//! The hooks that run before a tool writes, in other agent tools: what each one hands over, how it is
//! told no, and the configuration that makes it ask. One formats table per tool, from its documentation:
//!
//! - Cursor, `preToolUse`: <https://cursor.com/docs/agent/hooks>
//! - Codex, `PreToolUse`: <https://learn.chatgpt.com/docs/hooks>
//! - Gemini CLI, `BeforeTool`: <https://geminicli.com/docs/hooks/reference/>
//! - GitHub Copilot CLI, `preToolUse`: <https://docs.github.com/en/copilot/reference/hooks-reference>
//! - OpenCode, `execute.before`: <https://opencode.ai/docs/build/plugins/migrate-v1>
//!
//! Claude Code is in [`crate::hooks`]; here it only has its way of being read, for the tools that run
//! its hooks with their own names.

use jig_types::tr;
use serde_json::{Map, Value, json};

use crate::hooks::{self, HOOK_TIMEOUT_S, quote};

/// The first line of the plugin jig writes for OpenCode.
pub const PLUGIN_MARK: &str = "// jig:generated";

/// An agent tool with a hook that can deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// Claude Code, and what runs its hooks.
    Claude,
    /// Cursor.
    Cursor,
    /// Codex CLI.
    Codex,
    /// Gemini CLI.
    Gemini,
    /// GitHub Copilot CLI.
    Copilot,
    /// OpenCode.
    OpenCode,
}

/// What a tool call is about to write.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Call {
    /// The tool is one that writes or edits files, whether or not one could be read.
    pub writes: bool,
    /// The files it names.
    pub files: Vec<String>,
    /// The command line it runs.
    pub command: Option<String>,
    /// Where that runs, when the call says so.
    pub dir: Option<String>,
}

impl Tool {
    /// The tools `jig agent-kit install --global` covers beyond Claude Code.
    pub const OTHERS: [Tool; 5] = [
        Tool::Cursor,
        Tool::Codex,
        Tool::Gemini,
        Tool::Copilot,
        Tool::OpenCode,
    ];

    /// The name people know it by.
    pub fn name(self) -> &'static str {
        match self {
            Tool::Claude => "Claude Code",
            Tool::Cursor => "Cursor",
            Tool::Codex => "Codex",
            Tool::Gemini => "Gemini CLI",
            Tool::Copilot => "GitHub Copilot CLI",
            Tool::OpenCode => "OpenCode",
        }
    }

    /// The `jig hook` event its hook runs.
    pub fn event(self) -> &'static str {
        match self {
            Tool::Claude => "pre-tool-use",
            Tool::Cursor => "guard-cursor",
            Tool::Codex => "guard-codex",
            Tool::Gemini => "guard-gemini",
            Tool::Copilot => "guard-copilot",
            Tool::OpenCode => "guard-opencode",
        }
    }

    /// The tool whose hook runs `event`.
    pub fn of_event(event: &str) -> Option<Tool> {
        Tool::OTHERS.into_iter().find(|t| t.event() == event)
    }

    /// Reads what the tool hands its hook; a call that writes nothing comes out empty.
    pub fn call(self, input: &Value) -> Call {
        let args = match self {
            Tool::OpenCode => input["input"].clone(),
            // A JSON text in some events and an object in others.
            Tool::Copilot => match &input["toolArgs"] {
                Value::String(text) => {
                    serde_json::from_str(text).unwrap_or_else(|_| input["toolArgs"].clone())
                }
                other => other.clone(),
            },
            _ => input["tool_input"].clone(),
        };
        let name = match self {
            Tool::OpenCode => input["tool"].as_str(),
            Tool::Copilot => input["toolName"].as_str(),
            _ => input["tool_name"].as_str(),
        };
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| args[*k].as_str())
                .map(str::to_string)
        };
        let file = |keys: &[&str]| Call {
            writes: true,
            files: text(keys).into_iter().collect(),
            ..Call::default()
        };
        let run = |dir: &str| Call {
            command: text(&["command"]),
            dir: text(&[dir]),
            ..Call::default()
        };
        let patch = |text: Option<&str>| Call {
            writes: true,
            files: text.map(patched).unwrap_or_default(),
            ..Call::default()
        };
        match (self, name) {
            (Tool::Claude, None | Some("Bash" | "Shell")) => run("working_directory"),
            (Tool::Claude, Some("Edit" | "Write" | "NotebookEdit" | "Delete")) => {
                file(&["file_path", "notebook_path", "path"])
            }
            (Tool::Cursor, Some("Shell")) => run("working_directory"),
            (Tool::Cursor, Some("Write" | "Delete")) => file(&["file_path", "path"]),
            (Tool::Codex, Some("Bash")) => run("workdir"),
            (Tool::Codex, Some("apply_patch")) => patch(args["command"].as_str()),
            (Tool::Gemini, Some("write_file" | "replace")) => file(&["file_path"]),
            (Tool::Gemini, Some("run_shell_command")) => run("dir_path"),
            (Tool::Copilot, Some("bash" | "powershell")) => run("cwd"),
            (Tool::Copilot, Some("edit" | "create" | "str_replace_editor"))
                if args["command"] != "view" =>
            {
                file(&["path", "file_path"])
            }
            (Tool::Copilot, Some("apply_patch")) => patch(
                args.as_str()
                    .or_else(|| args["input"].as_str())
                    .or_else(|| args["patch"].as_str()),
            ),
            (Tool::OpenCode, Some("edit" | "write")) => file(&["path"]),
            (Tool::OpenCode, Some("patch")) => patch(args["patchText"].as_str()),
            (Tool::OpenCode, Some("shell")) => run("workdir"),
            _ => Call::default(),
        }
    }

    /// The stdout that denies the call, saying `reason`.
    pub fn deny(self, reason: &str) -> String {
        match self {
            Tool::Claude | Tool::Codex => hooks::deny_output(reason),
            Tool::Cursor => {
                json!({"permission": "deny", "user_message": reason, "agent_message": reason})
                    .to_string()
            }
            Tool::Gemini => json!({"decision": "deny", "reason": reason}).to_string(),
            Tool::Copilot => {
                json!({"permissionDecision": "deny", "permissionDecisionReason": reason})
                    .to_string()
            }
            // Read by jig's own plugin, which throws it.
            Tool::OpenCode => reason.to_string(),
        }
    }
}

/// The files a patch in the `*** Begin Patch` format adds, changes, deletes or moves to.
fn patched(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|line| {
            [
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|head| line.strip_prefix(head))
        })
        .map(|path| path.trim().to_string())
        .collect()
}

/// The whole file of a tool whose hooks go in a file of jig's own; `None` for the others.
pub fn own_file(tool: Tool, jig_bin: &str) -> Option<String> {
    let event = tool.event();
    match tool {
        Tool::Copilot => {
            // A hook that fails denies there: without jig it has to say nothing.
            let bin = quote(jig_bin);
            let native = jig_bin.replace('\'', "''");
            let value = json!({"version": 1, "hooks": {"preToolUse": [{
                "type": "command",
                "bash": format!("[ ! -x {bin} ] || {bin} hook {event}"),
                "powershell": format!("if (Test-Path '{native}') {{ & '{native}' hook {event} }}"),
                "timeoutSec": HOOK_TIMEOUT_S,
            }]}});
            Some(format!("{value:#}\n"))
        }
        Tool::OpenCode => {
            let bin = Value::from(jig_bin);
            let ms = HOOK_TIMEOUT_S * 1000;
            Some(format!(
                r#"{PLUGIN_MARK} by `jig agent-kit install --global`; `uninstall --global` removes it.
// Stops an agent from writing into a person's main folder.
import {{ spawnSync }} from "node:child_process"

const jig = {bin}

export default {{
  id: "jig-main-folder",
  async setup(ctx) {{
    await ctx.tool.hook("execute.before", (event) => {{
      if (!["edit", "write", "patch", "shell"].includes(event.tool)) return
      const input = JSON.stringify({{ tool: event.tool, input: event.input, cwd: ctx.location.directory }})
      const run = spawnSync(jig, ["hook", "{event}"], {{ input, encoding: "utf8", timeout: {ms} }})
      const why = (run.stdout || "").trim()
      if (why) throw new Error(why)
    }})
  }},
}}
"#
            ))
        }
        _ => None,
    }
}

/// Whether `text`, the configuration of `tool`, already runs jig's hook.
pub fn has_guard(tool: Tool, text: &str) -> bool {
    match tool {
        Tool::OpenCode => text.starts_with(PLUGIN_MARK),
        _ => text.contains(&format!(" hook {}", tool.event())),
    }
}

// lang:begin
/// The configuration of a tool that shares its file with the person, with jig's hook installed or
/// removed and everything else kept. `Ok(None)` when nothing is left. `Err` when `existing` is not what
/// it should be, or the tool has no such file: it is not touched.
pub fn merge(
    tool: Tool,
    existing: Option<&str>,
    jig_bin: &str,
    install: bool,
) -> Result<Option<String>, String> {
    let bad = || tr!(es: "no tiene la forma esperada (JSON sin comentarios); no se toca", en: "does not have the expected shape (JSON without comments); it is not touched");
    let (event, grouped, matcher) = match tool {
        Tool::Cursor => ("preToolUse", false, "Shell|Write|Delete"),
        Tool::Codex => ("PreToolUse", true, "Bash|apply_patch"),
        Tool::Gemini => ("BeforeTool", true, "write_file|replace|run_shell_command"),
        _ => return Err(bad()),
    };
    let ours = |hook: &Value| {
        hook["command"]
            .as_str()
            .is_some_and(|c| c.ends_with(&format!(" hook {}", tool.event())) && c.contains("jig"))
    };
    let mut root: Value = match existing {
        Some(t) if !t.trim().is_empty() => serde_json::from_str(t).map_err(|_| bad())?,
        _ => json!({}),
    };
    let obj = root.as_object_mut().ok_or_else(bad)?;
    let mut all = match obj.remove("hooks") {
        Some(Value::Object(h)) => h,
        Some(_) => return Err(bad()),
        None => Map::new(),
    };
    let mut list = match all.remove(event) {
        Some(Value::Array(l)) => l,
        Some(_) => return Err(bad()),
        None => Vec::new(),
    };
    if grouped {
        for group in &mut list {
            if let Some(inner) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                inner.retain(|h| !ours(h));
            }
        }
        list.retain(|g| g["hooks"].as_array().is_none_or(|l| !l.is_empty()));
    } else {
        list.retain(|h| !ours(h));
    }
    if install {
        let command = format!("{} hook {}", quote(jig_bin), tool.event());
        list.push(match tool {
            Tool::Cursor => {
                json!({"command": command, "matcher": matcher, "timeout": HOOK_TIMEOUT_S})
            }
            // Gemini counts its timeouts in milliseconds.
            Tool::Gemini => json!({"matcher": matcher, "hooks": [{
                "name": "jig-main-folder",
                "type": "command",
                "command": command,
                "timeout": HOOK_TIMEOUT_S * 1000,
            }]}),
            _ => json!({"matcher": matcher, "hooks": [{
                "type": "command",
                "command": command,
                "timeout": HOOK_TIMEOUT_S,
            }]}),
        });
    }
    if !list.is_empty() {
        all.insert(event.into(), Value::Array(list));
    }
    if !all.is_empty() {
        obj.insert("hooks".into(), Value::Object(all));
    }
    if tool == Tool::Cursor {
        if obj.keys().all(|k| k == "version") {
            return Ok(None);
        }
        obj.entry("version").or_insert(json!(1));
    }
    if obj.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!("{root:#}\n")))
}

// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tool_says_what_it_writes() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n*** Add File: c\n";
        let files = |tool: Tool, input: Value| tool.call(&input).files;
        assert_eq!(
            files(
                Tool::Codex,
                json!({"tool_name": "apply_patch", "tool_input": {"command": patch}})
            ),
            ["a.rs", "b.rs", "c"]
        );
        assert_eq!(
            files(
                Tool::OpenCode,
                json!({"tool": "patch", "input": {"patchText": patch}})
            ),
            ["a.rs", "b.rs", "c"]
        );
        assert_eq!(
            files(
                Tool::Copilot,
                json!({"toolName": "edit", "toolArgs": "{\"path\":\"p\"}"})
            ),
            ["p"]
        );
        for (tool, input) in [
            (
                Tool::Gemini,
                json!({"tool_name": "replace", "tool_input": {"file_path": "p"}}),
            ),
            (
                Tool::Cursor,
                json!({"tool_name": "Write", "tool_input": {"file_path": "p"}}),
            ),
            (
                Tool::Claude,
                json!({"tool_name": "Write", "tool_input": {"file_path": "p"}}),
            ),
        ] {
            assert_eq!(files(tool, input), ["p"], "{tool:?}");
        }
        let shell = Tool::Gemini.call(
            &json!({"tool_name": "run_shell_command", "tool_input": {"command": "rm x", "dir_path": "d"}}),
        );
        assert_eq!(
            (shell.command.as_deref(), shell.dir.as_deref()),
            (Some("rm x"), Some("d"))
        );
        // A field nobody documented: still a write.
        let odd = json!({"tool_name": "Write", "tool_input": {"target": "p"}});
        let odd = Tool::Cursor.call(&odd);
        assert!(odd.writes && odd.files.is_empty());
        let view = json!({"toolName": "str_replace_editor", "toolArgs": {"command": "view"}});
        assert!(!Tool::Copilot.call(&view).writes);
        // Reading is nobody's business.
        let read = json!({"tool_name": "read_file", "tool_input": {"file_path": "p"}});
        assert_eq!(Tool::Gemini.call(&read), Call::default());
    }

    #[test]
    fn a_shared_configuration_keeps_what_is_the_persons() {
        for (tool, event) in [
            (Tool::Cursor, "preToolUse"),
            (Tool::Codex, "PreToolUse"),
            (Tool::Gemini, "BeforeTool"),
        ] {
            let mine = format!(
                r#"{{"theme": "x", "hooks": {{"{event}": [{{"command": "mine", "hooks": [{{"command": "mine"}}]}}]}}}}"#
            );
            let both = merge(tool, Some(&mine), "/b/jig", true).unwrap().unwrap();
            assert!(has_guard(tool, &both), "{both}");
            assert_eq!(
                merge(tool, Some(&both), "/b/jig", true).unwrap().unwrap(),
                both
            );
            let rest = merge(tool, Some(&both), "/b/jig", false).unwrap().unwrap();
            assert!(!has_guard(tool, &rest), "{rest}");
            assert!(rest.contains("\"mine\"") && rest.contains("\"theme\""));
            let alone = merge(tool, None, "/b/jig", true).unwrap().unwrap();
            assert_eq!(merge(tool, Some(&alone), "/b/jig", false), Ok(None));
            assert!(merge(tool, Some("// c\n{}"), "/b/jig", true).is_err());
        }
    }

    #[test]
    fn copilot_says_nothing_without_jig() {
        let text = own_file(Tool::Copilot, "/b/jig").unwrap();
        assert!(has_guard(Tool::Copilot, &text));
        assert!(
            text.contains("[ ! -x /b/jig ] || /b/jig hook guard-copilot"),
            "{text}"
        );
    }
}
