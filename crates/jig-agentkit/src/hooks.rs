//! Claude Code hooks, in the format of the current documentation (https://code.claude.com/docs/en/hooks):
//! `PreToolUse` input has `tool_name`, `tool_input.command`, `cwd`; output is
//! `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":...}}`;
//! `SessionStart` output is `hookSpecificOutput.additionalContext`; `Stop` warns with `systemMessage`.

use jig_types::tr;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::gitcmd::{Verdict, git_uses, matched_test_patterns, verdict};
use crate::settings::Lang;

/// The hook events jig installs, with the subcommand each runs.
/// The last field marks the events only the sub-agent isolation of P14 installs.
pub const EVENTS: [(&str, &str, Option<&str>, bool); 6] = [
    ("PreToolUse", "pre-tool-use", Some("Bash"), false),
    ("SessionStart", "session-start", None, false),
    ("Stop", "stop", None, false),
    ("SubagentStart", "subagent-start", None, true),
    ("SubagentStop", "subagent-stop", None, true),
    (
        "PostToolUse",
        "post-tool-use",
        Some("Edit|Write|NotebookEdit"),
        true,
    ),
];
/// The tools `PostToolUse` watches when clash notices are on.
pub const CLASH_POST_MATCHER: &str = "Bash|Edit|Write|NotebookEdit";
/// The tools `PreToolUse` watches when sub-agent isolation is on.
pub const EXTENDED_PRE_MATCHER: &str = "Bash|Edit|Write|NotebookEdit|Agent";
/// Seconds Claude Code waits for a jig hook before giving up.
pub const HOOK_TIMEOUT_S: u64 = 5;

pub(crate) fn quote(bin: &str) -> String {
    // `C:/...` is read the same by the shells hooks run in on Windows; `\` is not.
    let bin = &*if cfg!(windows) {
        bin.replace('\\', "/")
    } else {
        bin.to_string()
    };
    if bin
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@:".contains(c))
    {
        bin.to_string()
    } else {
        format!("'{}'", bin.replace('\'', "'\\''"))
    }
}

fn is_ours(command: &str) -> bool {
    EVENTS
        .iter()
        .any(|(_, sub, _, _)| command.ends_with(&format!(" hook {sub}")))
        && command.contains("jig")
}

/// The settings text with jig's hooks installed (or removed), keeping everything that is not jig's.
/// `Ok(None)` means the result is empty and the file can go. `Err` when `existing` is not a JSON object:
/// a file jig cannot read is never overwritten.
pub fn merge_settings(
    existing: Option<&str>,
    jig_bin: &str,
    install: bool,
) -> Result<Option<String>, String> {
    merge_settings_with(existing, jig_bin, install, false)
}

/// Like [`merge_settings`]; with `extended` it also installs the hooks of sub-agent isolation (P14).
pub fn merge_settings_with(
    existing: Option<&str>,
    jig_bin: &str,
    install: bool,
    extended: bool,
) -> Result<Option<String>, String> {
    merge_settings_for(existing, jig_bin, install, extended, false, false)
}

// lang:begin
/// Like [`merge_settings_with`]; with `clash` it also watches what was just edited or run, to warn of
/// two changes to one function, and with `edits` the `PreToolUse` hook also runs before the editing
/// tools, which the card about a file needs.
pub fn merge_settings_for(
    existing: Option<&str>,
    jig_bin: &str,
    install: bool,
    extended: bool,
    clash: bool,
    edits: bool,
) -> Result<Option<String>, String> {
    let mut root: Value = match existing {
        Some(t) if !t.trim().is_empty() => serde_json::from_str(t).map_err(|e| {
            tr!(es: "el archivo de ajustes local no es JSON válido ({e}); no se toca", en: "the local settings file is not valid JSON ({e}); it is not touched")
        })?,
        _ => json!({}),
    };
    let Some(obj) = root.as_object_mut() else {
        return Err(
            tr!(es: "el archivo de ajustes local no es un objeto JSON; no se toca", en: "the local settings file is not a JSON object; it is not touched"),
        );
    };
    let mut hooks = match obj.remove("hooks") {
        Some(Value::Object(h)) => h,
        Some(_) => {
            return Err(
                tr!(es: "«hooks» del archivo de ajustes local no es un objeto; no se toca", en: "“hooks” in the local settings file is not an object; it is not touched"),
            );
        }
        None => Map::new(),
    };
    for (event, sub, matcher, only_extended) in EVENTS {
        let mut groups = match hooks.remove(event) {
            Some(Value::Array(g)) => g,
            Some(_) => {
                return Err(
                    tr!(es: "«hooks.{event}» no es una lista; no se toca", en: "“hooks.{event}” is not a list; it is not touched"),
                );
            }
            None => Vec::new(),
        };
        for g in &mut groups {
            if let Some(list) = g.get_mut("hooks").and_then(Value::as_array_mut) {
                list.retain(|h| !h["command"].as_str().is_some_and(is_ours));
            }
        }
        groups.retain(|g| g["hooks"].as_array().is_none_or(|l| !l.is_empty()));
        let watches = clash && sub == "post-tool-use";
        if install && (extended || watches || !only_extended) {
            let matcher = if extended && sub == "pre-tool-use" {
                Some(EXTENDED_PRE_MATCHER)
            } else if edits && sub == "pre-tool-use" {
                Some("Bash|Edit|Write|NotebookEdit")
            } else if watches {
                Some(CLASH_POST_MATCHER)
            } else {
                matcher
            };
            let mut group = Map::new();
            if let Some(m) = matcher {
                group.insert("matcher".into(), json!(m));
            }
            group.insert(
                "hooks".into(),
                json!([{"type": "command", "command": format!("{} hook {sub}", quote(jig_bin)), "timeout": HOOK_TIMEOUT_S}]),
            );
            groups.push(Value::Object(group));
        }
        if !groups.is_empty() {
            hooks.insert(event.into(), Value::Array(groups));
        }
    }
    if !hooks.is_empty() {
        obj.insert("hooks".into(), Value::Object(hooks));
    }
    if obj.is_empty() {
        return Ok(None);
    }
    let mut text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(Some(text))
}

// lang:end

/// `path` made absolute against `cwd`, with `.` and `..` resolved by text (no disk access).
pub fn resolve_dir(cwd: &Path, dir: &str, home: Option<&Path>) -> PathBuf {
    let raw = if let Some(rest) = dir.strip_prefix("~/") {
        home.map_or_else(|| PathBuf::from(dir), |h| h.join(rest))
    } else if dir == "~" {
        home.map_or_else(|| PathBuf::from(dir), Path::to_path_buf)
    } else {
        PathBuf::from(dir)
    };
    let joined = if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// What the `PreToolUse` hook needs to know.
pub struct PreCtx<'a> {
    /// Language of the message.
    pub lang: Lang,
    /// `[agent_kit] block_test_commands` of the folder.
    pub test_patterns: &'a [String],
    /// Whether a directory is (inside) a jig working folder.
    pub is_jig_dir: &'a dyn Fn(&Path) -> bool,
    /// The user's home, for `~`.
    pub home: Option<&'a Path>,
    /// What `jigd` says of the folder of a directory, asked only to word a denial that would name a
    /// `land`; `None` when it does not answer.
    pub answer_in: &'a dyn Fn(&Path) -> Option<Value>,
}

/// The reason to deny `command`, when it must be denied.
pub fn pre_reason(command: &str, cwd: &Path, ctx: &PreCtx<'_>) -> Option<String> {
    for g in git_uses(command) {
        if g.explicit_repo {
            continue;
        }
        let dir = g
            .dir
            .as_deref()
            .map_or_else(|| cwd.to_path_buf(), |d| resolve_dir(cwd, d, ctx.home));
        if !(ctx.is_jig_dir)(&dir) {
            continue;
        }
        if let Verdict::Deny(mut text) = verdict(&g, true) {
            // Some Spanish reasons name no `land`; the English one always does.
            let step = (ctx.lang == Lang::En || text.contains("jig land"))
                .then(|| (ctx.answer_in)(&dir))
                .flatten()
                .and_then(|answer| propose(&answer, ctx.lang));
            let (land, then) = match step {
                None => ("`jig land \"why\"`, ", String::new()),
                Some(step) => {
                    if let Verdict::Deny(without) = verdict(&g, false) {
                        text = without;
                    }
                    let when = match ctx.lang {
                        Lang::Es => "Cuando termines,",
                        Lang::En => "When you finish,",
                    };
                    ("", format!(" {when} {step}"))
                }
            };
            return Some(match ctx.lang {
                Lang::Es => format!(
                    "Bloqueado por jig (git {}): {text} Más: jig help.{then}",
                    g.sub
                ),
                Lang::En => format!(
                    "Blocked by jig (git {}): this folder has no Git repository. Use jig: `jig status`, `jig log`, `jig why <path>[:line]`, {land}`jig sync`, `jig undo <photo>`. More: jig help.{then}",
                    g.sub
                ),
            });
        }
    }
    if !ctx.test_patterns.is_empty() && (ctx.is_jig_dir)(cwd) {
        let hit = matched_test_patterns(command, ctx.test_patterns);
        if let Some(p) = hit.first() {
            let step = (ctx.answer_in)(cwd).and_then(|answer| propose(&answer, ctx.lang));
            return Some(match (ctx.lang, step) {
                (Lang::Es, None) => format!(
                    "Bloqueado por el proyecto ({p}): los agentes no corren la batería completa. Entra con jig land \"por qué\"."
                ),
                (Lang::En, None) => format!(
                    "Blocked by the project ({p}): agents do not run the full battery. Run only the specific test of what you write and enter with jig land \"why\"."
                ),
                (Lang::Es, Some(step)) => format!(
                    "Bloqueado por el proyecto ({p}): los agentes no corren la batería completa. Corre solo la prueba concreta de lo que escribes. Cuando termines, {step}"
                ),
                (Lang::En, Some(step)) => format!(
                    "Blocked by the project ({p}): agents do not run the full battery. Run only the specific test of what you write. When you finish, {step}"
                ),
            });
        }
    }
    None
}

/// The stdout of a `PreToolUse` hook that denies.
pub fn deny_output(reason: &str) -> String {
    json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }})
    .to_string()
}

/// The stdout of a `SessionStart` hook.
pub fn context_output(text: &str) -> String {
    json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}})
        .to_string()
}

/// The stdout of a `Stop` hook that only warns (it never blocks).
pub fn warn_output(text: &str) -> String {
    json!({"systemMessage": text}).to_string()
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let cut: String = flat.chars().take(max).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// [`jig_types::refusal::propose_step`] in the language of a hook: `Some` where the `answer` of
/// `jigd` says nothing can land from the copy.
pub(crate) fn propose(answer: &Value, lang: Lang) -> Option<String> {
    let lang = match lang {
        Lang::Es => jig_types::lang::Lang::Es,
        Lang::En => jig_types::lang::Lang::En,
    };
    let _spoken = jig_types::lang::enter(Some(lang));
    jig_types::refusal::propose_step(answer)
}

/// The facts the `SessionStart` hook gives the agent, from the `status` answer (contract F6 §1.3).
pub fn session_context(status: &Value, lang: Lang) -> String {
    let es = lang == Lang::Es;
    let mut out = Vec::new();
    let task = status["task"].as_str().unwrap_or("");
    let step = propose(status, lang);
    // Where nothing can land the cycle ends otherwise, and no land of this copy is ever tested.
    let will_verify = status["will_verify"].as_bool().filter(|_| step.is_none());
    let end = match (&step, es) {
        (None, true) => "jig land \"por qué\"",
        (None, false) => "jig land \"why\"",
        (Some(_), true) => "proponer el cambio",
        (Some(_), false) => "propose the change",
    };
    out.push(if es {
        format!(
            "Estás en la carpeta de jig {} (proyecto {}). Tarea asignada: \"{}\". Base @{}, tronco @{}. Aquí no hay Git: el ciclo es jig start / editar / {end}.{}",
            s(status, "folder"),
            s(status, "project"),
            one_line(task, 200),
            n(status, "base_tx"),
            n(status, "tip"),
            match will_verify {
                Some(true) => " El servidor prueba después, según el modo del proyecto.",
                Some(false) => " Este proyecto no tiene pruebas automáticas.",
                None => "",
            },
        )
    } else {
        format!(
            "You are in jig folder {} (project {}). Assigned task: \"{}\". Base @{}, trunk @{}. There is no Git here: the cycle is jig start / edit / {end}.{}",
            s(status, "folder"),
            s(status, "project"),
            one_line(task, 200),
            n(status, "base_tx"),
            n(status, "tip"),
            match will_verify {
                Some(true) => " The server tests afterwards, according to the project's mode.",
                Some(false) => " This project has no automatic tests.",
                None => "",
            },
        )
    });
    if let Some(step) = &step {
        out.push(if es {
            format!("Cuando el trabajo esté listo: {step}")
        } else {
            format!("When the work is ready: {step}")
        });
    }
    let draft = n(&status["draft"], "total");
    out.push(if es {
        format!("Borrador: {draft} archivos sin entrar.")
    } else {
        format!("Draft: {draft} files not entered yet.")
    });
    let behind = n(status, "behind_total");
    if behind > 0 {
        out.push(if es {
            format!(
                "El tronco tiene {behind} archivos que tu carpeta no tiene (jig sync los trae)."
            )
        } else {
            format!("The trunk has {behind} files your folder lacks (jig sync brings them).")
        });
    }
    if let Some(c) = status["conflicts"].as_array().filter(|c| !c.is_empty()) {
        let paths: Vec<&str> = c
            .iter()
            .filter_map(|x| x["path"].as_str())
            .take(8)
            .collect();
        out.push(if es {
            format!(
                "Choques con el tronco: {} (jig sync, luego jig resolve <ruta> --mine|--theirs).",
                paths.join(", ")
            )
        } else {
            format!(
                "Conflicts with the trunk: {} (jig sync, then jig resolve <path> --mine|--theirs).",
                paths.join(", ")
            )
        });
    }
    let trunk = &status["trunk"];
    if let Some(inc) = trunk.get("incident").filter(|i| i.is_object()) {
        let mine = trunk["you_are_responsible"] == true;
        out.push(if es {
            format!(
                "El tronco tiene un incidente abierto (#{}): {}. {}",
                n(inc, "id"),
                one_line(s(inc, "summary"), 200),
                if mine {
                    "Lo causó un cambio tuyo."
                } else {
                    "No es tuyo."
                }
            )
        } else {
            format!(
                "The trunk has an open incident (#{}): {}. {}",
                n(inc, "id"),
                one_line(s(inc, "summary"), 200),
                if mine {
                    "One of your changes caused it."
                } else {
                    "It is not yours."
                }
            )
        });
    }
    for r in status["reverted"].as_array().into_iter().flatten().take(5) {
        out.push(if es {
            format!(
                "Tu cambio @{} fue revertido en @{}: {}. Para recuperarlo: {}.",
                n(r, "tx"),
                n(r, "revert_tx"),
                one_line(s(r, "summary"), 200),
                s(r, "recover")
            )
        } else {
            format!(
                "Your change @{} was reverted in @{}: {}. To recover it: {}.",
                n(r, "tx"),
                n(r, "revert_tx"),
                one_line(s(r, "summary"), 200),
                s(r, "recover")
            )
        });
    }
    for a in status["approvals"].as_array().into_iter().flatten().take(5) {
        out.push(if es {
            format!(
                "Aprobación {}: {} («{}»).",
                s(a, "id"),
                s(a, "state"),
                one_line(s(a, "motive"), 120)
            )
        } else {
            format!(
                "Approval {}: {} (\"{}\").",
                s(a, "id"),
                s(a, "state"),
                one_line(s(a, "motive"), 120)
            )
        });
    }
    for c in status["concerns"].as_array().into_iter().flatten().take(5) {
        out.push(if es {
            format!(
                "Nota de revisión abierta {} sobre tu cambio @{}: «{}». Se cierra con jig note @{} --resolve {}.",
                s(c, "id"),
                n(c, "tx"),
                one_line(s(c, "text"), 200),
                n(c, "tx"),
                s(c, "id")
            )
        } else {
            format!(
                "Open review note {} on your change @{}: \"{}\". Close it with jig note @{} --resolve {}.",
                s(c, "id"),
                n(c, "tx"),
                one_line(s(c, "text"), 200),
                n(c, "tx"),
                s(c, "id")
            )
        });
    }
    let zones: Vec<String> = status["overlaps"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|o| {
            let zone = s(o, "zone").to_string();
            o["others"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |w| format!("{zone}: {}", s(w, "agent")))
                .collect::<Vec<_>>()
        })
        .take(6)
        .collect();
    if !zones.is_empty() {
        out.push(if es {
            format!(
                "Otras carpetas ocupan zonas donde editas: {}.",
                zones.join("; ")
            )
        } else {
            format!("Other folders occupy zones you edit: {}.", zones.join("; "))
        });
    }
    out.join("\n")
}

/// The `Stop` warning, when the folder holds changes that never entered.
pub fn stop_message(status: &Value, lang: Lang) -> Option<String> {
    let draft = n(&status["draft"], "total");
    if draft == 0 || status["state"].as_str() == Some("free") {
        return None;
    }
    // No full stop after a step that ends in an address.
    let step = propose(status, lang);
    let folder = s(status, "folder");
    Some(match lang {
        Lang::Es => format!(
            "jig: quedan {draft} archivos sin entrar en {folder}. Cuando el trabajo esté listo: {}",
            step.as_deref().unwrap_or("jig land \"por qué\".")
        ),
        Lang::En => format!(
            "jig: {draft} files are not entered in {folder}. When the work is ready: {}",
            step.as_deref().unwrap_or("jig land \"why\".")
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_subagent_hooks_are_installed_only_when_asked_and_removed_cleanly() {
        let base = merge_settings(None, "/b/jig", true).unwrap().unwrap();
        assert!(base.contains("hook pre-tool-use") && !base.contains("subagent-start"));
        assert!(base.contains("\"Bash\"") && !base.contains("NotebookEdit"));
        let edits = merge_settings_for(Some(&base), "/b/jig", true, false, false, true)
            .unwrap()
            .unwrap();
        assert!(edits.contains("\"Bash|Edit|Write|NotebookEdit\""));
        let ext = merge_settings_with(Some(&base), "/b/jig", true, true)
            .unwrap()
            .unwrap();
        for sub in [
            "subagent-start",
            "subagent-stop",
            "pre-tool-use",
            "session-start",
            "stop",
        ] {
            assert_eq!(
                ext.matches(&format!("hook {sub}")).count(),
                1,
                "{sub}: {ext}"
            );
        }
        assert!(ext.contains(EXTENDED_PRE_MATCHER));
        // Turning the option off again goes back to the base set; removing leaves nothing of jig's.
        let back = merge_settings_with(Some(&ext), "/b/jig", true, false)
            .unwrap()
            .unwrap();
        assert_eq!(back, base);
        assert!(
            merge_settings_with(Some(&ext), "/b/jig", false, true)
                .unwrap()
                .is_none()
        );
    }

    fn ctx<'a>(patterns: &'a [String], jig: &'a dyn Fn(&Path) -> bool) -> PreCtx<'a> {
        PreCtx {
            lang: Lang::Es,
            test_patterns: patterns,
            is_jig_dir: jig,
            home: Some(Path::new("/home/u")),
            answer_in: &|_| None,
        }
    }

    fn in_folder(p: &Path) -> bool {
        p.starts_with("/work/jig-01")
    }

    #[test]
    fn git_is_denied_inside_a_folder_and_left_alone_outside() {
        let c = ctx(&[], &in_folder);
        let cwd = Path::new("/work/jig-01/crates");
        assert!(
            pre_reason("git commit -m x", cwd, &c)
                .unwrap()
                .contains("jig land")
        );
        assert!(
            pre_reason("cd /tmp && git commit", cwd, &c).is_none(),
            "cd leaves the folder"
        );
        assert!(pre_reason("git -C /other/repo push", cwd, &c).is_none());
        assert!(
            pre_reason("git -C .. add .", cwd, &c).is_some(),
            "..: still the folder"
        );
        assert!(pre_reason("git -C ../../.. add .", cwd, &c).is_none());
        assert!(pre_reason("git commit", Path::new("/other"), &c).is_none());
        assert!(pre_reason("echo git commit", cwd, &c).is_none());
        assert!(pre_reason("rg 'git push' .", cwd, &c).is_none());
        assert!(pre_reason("git --version", cwd, &c).is_none());
        assert!(pre_reason("cd ~/x && git add .", Path::new("/other"), &c).is_none());
        assert!(pre_reason("cd /work/jig-01 && git add .", Path::new("/other"), &c).is_some());
    }

    #[test]
    fn test_batteries_are_blocked_only_when_the_project_asks() {
        let cwd = Path::new("/work/jig-01");
        let none: Vec<String> = vec![];
        assert!(pre_reason("make test", cwd, &ctx(&none, &in_folder)).is_none());
        let p = vec![
            "make test".to_string(),
            "cargo test --workspace".to_string(),
        ];
        let c = ctx(&p, &in_folder);
        assert!(
            pre_reason("make test", cwd, &c)
                .unwrap()
                .contains("batería completa")
        );
        assert!(pre_reason("cargo test --workspace -j 4", cwd, &c).is_some());
        assert!(pre_reason("cargo test -p jig-core parses", cwd, &c).is_none());
        assert!(pre_reason("make test", Path::new("/other"), &c).is_none());
    }

    #[test]
    fn output_shapes_follow_the_documented_format() {
        let v: Value = serde_json::from_str(&deny_output("no")).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(v["hookSpecificOutput"]["permissionDecisionReason"], "no");
        let v: Value = serde_json::from_str(&context_output("hechos")).unwrap();
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], "hechos");
        let v: Value = serde_json::from_str(&warn_output("ojo")).unwrap();
        assert_eq!(v["systemMessage"], "ojo");
        assert!(v.get("decision").is_none(), "the Stop hook never blocks");
    }

    #[test]
    fn settings_merge_keeps_foreign_hooks_and_is_idempotent() {
        let theirs = r#"{"permissions":{"allow":["Bash(ls)"]},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"./mine.sh"}]}]}}"#;
        let once = merge_settings(Some(theirs), "/h/.jig/bin/jig", true)
            .unwrap()
            .unwrap();
        let twice = merge_settings(Some(&once), "/h/.jig/bin/jig", true)
            .unwrap()
            .unwrap();
        assert_eq!(once, twice);
        let v: Value = serde_json::from_str(&once).unwrap();
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert!(pre.iter().any(|g| g["hooks"][0]["command"] == "./mine.sh"));
        assert!(
            pre.iter()
                .any(|g| g["hooks"][0]["command"] == "/h/.jig/bin/jig hook pre-tool-use")
        );
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["timeout"], HOOK_TIMEOUT_S);
        // Removing leaves exactly what was not jig's.
        let back = merge_settings(Some(&once), "/h/.jig/bin/jig", false)
            .unwrap()
            .unwrap();
        let b: Value = serde_json::from_str(&back).unwrap();
        assert_eq!(b["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert!(b["hooks"].get("Stop").is_none() && b["hooks"].get("SessionStart").is_none());
        // Only jig's: the file can go.
        let fresh = merge_settings(None, "jig", true).unwrap().unwrap();
        assert_eq!(merge_settings(Some(&fresh), "jig", false).unwrap(), None);
        // A path with spaces is quoted.
        assert!(
            merge_settings(None, "/a b/jig", true)
                .unwrap()
                .unwrap()
                .contains("'/a b/jig' hook stop")
        );
    }

    #[test]
    fn an_unreadable_settings_file_is_never_overwritten() {
        assert!(merge_settings(Some("{not json"), "jig", true).is_err());
        assert!(merge_settings(Some("[1]"), "jig", true).is_err());
        assert!(merge_settings(Some(r#"{"hooks":[]}"#), "jig", true).is_err());
    }

    #[test]
    fn session_context_states_facts() {
        let status = json!({
            "folder": "jig-02", "project": "jig", "task": "arreglar\nlo que sea", "base_tx": 30, "tip": 33,
            "draft": {"total": 2}, "behind_total": 3,
            "conflicts": [{"path": "a.rs"}],
            "trunk": {"incident": {"id": 4, "summary": "falla x"}, "you_are_responsible": false},
            "reverted": [{"tx": 29, "revert_tx": 31, "summary": "roto", "recover": "jig reapply @29"}],
            "approvals": [{"id": "A3", "state": "pending", "motive": "m"}],
            "concerns": [{"id": "N2", "tx": 28, "text": "falta una prueba"}],
            "overlaps": [{"zone": "backend", "others": [{"agent": "otro"}]}],
        });
        let t = session_context(&status, Lang::Es);
        for needle in [
            "jig-02",
            "arreglar lo que sea",
            "@30",
            "@33",
            "2 archivos",
            "a.rs",
            "incidente",
            "No es tuyo",
            "jig reapply @29",
            "A3",
            "N2",
            "backend: otro",
        ] {
            assert!(t.contains(needle), "{needle}\n{t}");
        }
        assert!(!t.contains('\n') || t.lines().count() > 3);
        assert!(
            stop_message(&status, Lang::Es)
                .unwrap()
                .contains("jig land")
        );
        assert!(stop_message(&json!({"draft": {"total": 0}}), Lang::Es).is_none());
    }

    #[test]
    fn where_nothing_can_land_the_hooks_ask_to_propose_the_change() {
        let url = "https://a.dev";
        let answer = |session: bool| {
            json!({
                "folder": "jig-02", "project": "jig", "draft": {"total": 2}, "will_verify": true,
                "no_land": {"server": url, "session": session},
            })
        };
        let own = Path::new("/work/jig-03");
        for (lang, step, with_account) in [
            (
                Lang::Es,
                "propón tu cambio a quien lleva el proyecto (jig diff lo muestra); con permiso de escritura: jig login https://a.dev",
                "con una cuenta que tenga permiso de escritura: jig login https://a.dev",
            ),
            (
                Lang::En,
                "propose your change to whoever runs the project (jig diff shows it); with write permission: jig login https://a.dev",
                "with an account that has write permission: jig login https://a.dev",
            ),
        ] {
            let status = answer(false);
            let said = [
                session_context(&status, lang),
                stop_message(&status, lang).unwrap(),
                crate::scope::subagent_context(lang, own, "a", "t", false, &status),
                crate::scope::stop_reason(lang, own, 2, &status),
            ];
            for text in &said {
                assert!(text.contains(step), "{text}");
                assert!(!text.contains("jig land"), "{text}");
            }
            assert!(!said[0].contains("servidor prueba") && !said[0].contains("server tests"));
            let text = stop_message(&answer(true), lang).unwrap();
            assert!(text.ends_with(with_account), "{text}");
        }
        for lang in [Lang::Es, Lang::En] {
            let may = json!({"folder": "jig-02", "draft": {"total": 2}});
            for text in [
                stop_message(&may, lang).unwrap(),
                crate::scope::subagent_context(lang, own, "a", "t", false, &may),
                crate::scope::stop_reason(lang, own, 2, &may),
            ] {
                assert!(text.contains("jig land"), "{text}");
            }
        }
    }
}
