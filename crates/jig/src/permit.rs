// lang:file
//! The permission rules `jig` proposes, for Claude Code and Cursor, so that agents are not asked about
//! each working command. It only reads settings and prints: the person adds the rules, `jig` never
//! writes them.

use std::path::{Path, PathBuf};

use jig_types::{msg, tr};
use serde_json::Value;

use crate::style;

/// Those that write, on the folder they run in: the only ones proposed. Never `start` (it runs the
/// project's setup, and is rare), `test` (it runs any command), `trust` or `revert`. Never one that
/// reads either: `agent_reads` does not hold outside a folder, so such a rule would let any agent
/// read every project without asking.
const WRITES: [&str; 3] = ["sync", "land", "release"];

/// The commands of the daily cycle, the ones the hook puts `--folder-path` on.
pub(crate) const COMMANDS: [&str; 10] = [
    "start", "sync", "status", "log", "show", "diff", "cat", "why", "land", "release",
];

/// How a command names the installed `jig`: with `~` when it is under `home`, and by its full path.
/// A rule matches the text as it was written, so both are needed. None for a path a rule cannot say.
fn spellings(bin: &Path, home: Option<&Path>) -> Vec<String> {
    let plain = |p: &str| !p.contains([' ', '*', '(', ')', '\'', '"', '\\', '$', ';', '&', '|']);
    let Some(full) = bin.to_str().filter(|p| plain(p)) else {
        return Vec::new();
    };
    let mut all = Vec::new();
    if let Some(rest) = home.and_then(|h| bin.strip_prefix(h).ok()) {
        all.push(format!("~/{}", rest.display()));
    }
    all.push(full.to_string());
    all
}

/// The proposal for the settings texts found (`None` for one that cannot be read): nothing when no
/// hook of `jig` is installed, or when every command already has its rule.
fn proposal(settings: &[Option<String>], bins: &[String]) -> Option<String> {
    let mut hooked = false;
    let mut allowed: Vec<String> = Vec::new();
    let mut unsure = false;
    for text in settings {
        let Some(v) = text
            .as_deref()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
        else {
            unsure = true;
            continue;
        };
        hooked |= v["hooks"]["PreToolUse"]
            .to_string()
            .contains("hook pre-tool-use");
        allowed.extend(
            v["permissions"]["allow"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|r| r.replace(":*)", " *)")),
        );
    }
    let covered = WRITES.iter().all(|c| {
        bins.iter()
            .any(|b| allowed.contains(&format!("Bash({b} {c} *)")))
    });
    if bins.is_empty() || covered || !(hooked || unsure) {
        return None;
    }
    let rules: Vec<String> = bins
        .iter()
        .flat_map(|b| {
            WRITES
                .iter()
                .map(move |c| format!("    \"Bash({b} {c} *)\""))
        })
        .collect();
    Some(tr!(
        es: "\nSugerencia: para que tus agentes no pidan permiso al entrar su trabajo, puedes añadir a mano estas reglas a ~/.claude/settings.json (jig no las escribe):\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\nNo van las de lectura (status, log, show, diff, cat, why): `agent_reads` solo limita a los agentes que trabajan dentro de una carpeta, así que esa regla dejaría a cualquiera leer todos los proyectos de esta máquina sin preguntar.\n", en: "\nTip: so your agents do not ask for permission when they land their work, you can add these rules by hand to ~/.claude/settings.json (jig does not write them):\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\nThe read ones are not included (status, log, show, diff, cat, why): `agent_reads` only limits the agents that work inside a folder, so that rule would let anyone read every project on this machine without asking.\n",
        rules.join(",\n")
    ))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The installed `jig`, else the one running.
fn installed_bin(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|h| h.join(".jig/bin/jig"))
        .filter(|p| p.is_file())
        .or_else(|| std::env::current_exe().ok())
}

/// The text of `jig agent-kit install --print-permissions`. `folder` is the project and root of the
/// jig folder it runs in.
pub fn print(folder: Option<(&str, &Path)>, project: Option<&str>) -> String {
    let home = home_dir();
    let project = project
        .or(folder.map(|f| f.0))
        .unwrap_or(msg!(es: "<proyecto>", en: "<project>").get());
    let folders = folder
        .filter(|f| f.0 == project)
        .and_then(|f| f.1.parent().map(Path::to_path_buf))
        .or_else(|| home.as_ref().map(|h| h.join("jig-work").join(project)))
        .unwrap_or_else(|| PathBuf::from("~/jig-work").join(project));
    let bins =
        installed_bin(home.as_deref()).map_or_else(Vec::new, |b| spellings(&b, home.as_deref()));
    suggestion(&bins, &folders, home.as_deref())
}

fn quoted_list(items: &[String]) -> String {
    items
        .iter()
        .map(|r| format!("    {}", Value::from(r.as_str())))
        .collect::<Vec<_>>()
        .join(",\n")
}

fn suggestion(bins: &[String], folders: &Path, home: Option<&Path>) -> String {
    let full = folders.display().to_string();
    // Claude Code writes a path under the home with `~/` and any other absolute one with `//`.
    let claude_dir = match home.and_then(|h| folders.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None if full.starts_with('/') => format!("/{full}"),
        None => full.clone(),
    };
    let commands: Vec<String> = bins
        .iter()
        .flat_map(|b| WRITES.iter().map(move |c| format!("{b} {c}")))
        .collect();
    let mut claude = vec![format!("Edit({claude_dir}/**)")];
    claude.extend(commands.iter().map(|c| format!("Bash({c} *)")));
    let word = msg!(es: "Reglas propuestas", en: "Proposed rules").get();
    let mut text = style::head(
        style::good(word),
        msg!(es: "jig no las escribe: revísalas y añade a mano las que quieras", en: "jig does not write them: review them and add by hand the ones you want").get(),
    );
    text.push_str(&tr!(
        es: "\nClaude Code, ~/.claude/settings.json:\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\n", en: "\nClaude Code, ~/.claude/settings.json:\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\n",
        quoted_list(&claude)
    ));
    if !commands.is_empty() {
        text.push_str(&tr!(
            es: "\nCursor (editor), ~/.cursor/permissions.json. Ojo: esta clave sustituye a la lista que tengas en los ajustes del editor:\n  {{ \"terminalAllowlist\": [\n{}\n  ] }}\n", en: "\nCursor (editor), ~/.cursor/permissions.json. Note: this key replaces the list you have in the editor settings:\n  {{ \"terminalAllowlist\": [\n{}\n  ] }}\n",
            quoted_list(&commands)
        ));
    }
    text.push_str(&tr!(
        es: "\nCursor CLI, ~/.cursor/cli-config.json:\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\n  No se propone ninguna regla Shell(...): la forma documentada solo mira la primera palabra y dejaría pasar cualquier orden de jig, también trust y approve.\n", en: "\nCursor CLI, ~/.cursor/cli-config.json:\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\n  No Shell(...) rule is proposed: the documented form only looks at the first word and would let any jig command through, trust and approve too.\n",
        quoted_list(&[format!("Write({full}/**)")])
    ));
    if bins.is_empty() {
        text.push_str(msg!(es: "\nLa ruta de jig tiene caracteres que una regla no puede expresar: no se proponen reglas de órdenes.\n", en: "\nThe path of jig has characters a rule cannot express: no command rules are proposed.\n").get());
    }
    text.push_str(msg!(es: "\nLas reglas de escritura cubren todas las carpetas de este proyecto, también las de otros agentes.\n", en: "\nThe write rules cover all the folders of this project, those of other agents too.\n").get());
    text
}

/// The text `jig health` adds, from the user's settings and those of the current directory.
pub fn hint() -> Option<String> {
    let home = home_dir();
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".claude")))?;
    let bin = installed_bin(home.as_deref())?;
    let mut files = vec![config.join("settings.json")];
    if let Ok(cwd) = std::env::current_dir() {
        files.push(cwd.join(".claude/settings.json"));
        files.push(cwd.join(".claude/settings.local.json"));
    }
    // A file that is not there says nothing; one that cannot be read leaves us unsure.
    let texts: Vec<Option<String>> = files
        .iter()
        .filter(|f| f.exists())
        .map(|f| std::fs::read_to_string(f).ok())
        .collect();
    proposal(&texts, &spellings(&bin, home.as_deref()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::{proposal, spellings, suggestion};

    #[test]
    fn the_printed_permissions_cover_the_folders_and_only_the_three_commands() {
        let home = Path::new("/u/ana");
        let bins = spellings(Path::new("/u/ana/.jig/bin/jig"), Some(home));
        let text = suggestion(&bins, Path::new("/u/ana/jig-work/demo"), Some(home));
        for wanted in [
            "\"Edit(~/jig-work/demo/**)\"",
            "\"Write(/u/ana/jig-work/demo/**)\"",
            "\"Bash(~/.jig/bin/jig land *)\"",
            "\"~/.jig/bin/jig release\"",
        ] {
            assert!(text.contains(wanted), "{wanted}: {text}");
        }
        for never in [" trust *", "jig trust\"", "Shell(~", "jig *)"] {
            assert!(!text.contains(never), "{never}: {text}");
        }
        let away = suggestion(&bins, Path::new("/srv/work/demo"), Some(home));
        assert!(away.contains("\"Edit(//srv/work/demo/**)\""), "{away}");
    }

    /// Every command that only a person may run: none may be let through by a proposed rule.
    const PERSON_ONLY: [&str; 19] = [
        "trust",
        "trust --always",
        "verify --accept-rules @2 --reason x",
        "verify --dismiss 1 x",
        "verify --dismiss @2 x",
        "approve A1",
        "reject A1 x",
        "login https://jig.example",
        "runner allow https://i r",
        "runner deny https://i r",
        "runner revoke https://i r",
        "project group demo g",
        "project server-exec demo on",
        "project public demo",
        "service install",
        "agent-kit install --global",
        "agent-kit uninstall --global",
        "test --full",
        "git mirror set /r.git",
    ];

    #[test]
    fn the_proposed_rules_never_cover_a_command_only_a_person_runs() {
        let bins = spellings(Path::new("/u/ana/.jig/bin/jig"), Some(Path::new("/u/ana")));
        let hooks =
            json!({"hooks": {"PreToolUse": [{"hooks": [{"command": "jig hook pre-tool-use"}]}]}});
        let text = proposal(&[Some(hooks.to_string())], &bins).unwrap();
        let prefixes: Vec<&str> = text
            .split('"')
            .filter_map(|part| part.strip_prefix("Bash(")?.strip_suffix(" *)"))
            .collect();
        assert_eq!(prefixes.len(), bins.len() * super::WRITES.len(), "{text}");
        for bin in &bins {
            for command in PERSON_ONLY {
                let line = format!("{bin} {command}");
                for prefix in &prefixes {
                    assert!(
                        line != *prefix && !line.starts_with(&format!("{prefix} ")),
                        "{prefix} covers {line}"
                    );
                }
            }
        }
        // Nor can what follows a covered command turn it into one of those.
        for first in super::WRITES {
            for rest in [&["--accept-rules", "@2"][..], &["--always"], &["trust"]] {
                let mut args = vec![first.to_string()];
                args.extend(rest.iter().map(|a| a.to_string()));
                if let Ok(cli) = crate::cli::parse(&args) {
                    let shown = format!("{:?}", cli.command);
                    assert!(
                        ["Sync", "Land", "Release"]
                            .iter()
                            .any(|c| shown.starts_with(c)),
                        "{args:?}: {shown}"
                    );
                }
            }
        }
    }

    #[test]
    fn rules_are_proposed_only_with_the_hook_and_without_them() {
        let bins = spellings(Path::new("/u/ana/.jig/bin/jig"), Some(Path::new("/u/ana")));
        assert_eq!(bins, ["~/.jig/bin/jig", "/u/ana/.jig/bin/jig"]);
        let hooks = json!({"PreToolUse": [{"hooks": [{"command": "/u/ana/.jig/bin/jig hook pre-tool-use"}]}]});
        let with = |allow: Vec<String>| {
            vec![Some(
                json!({"hooks": hooks, "permissions": {"allow": allow}}).to_string(),
            )]
        };
        let rule = |c: &str| format!("\"Bash(~/.jig/bin/jig {c} *)\"");
        let text = proposal(&with(Vec::new()), &bins).unwrap();
        for command in ["sync", "land", "release"] {
            assert!(text.contains(&rule(command)), "{text}");
        }
        for command in [
            "status", "log", "show", "diff", "cat", "why", "start", "test", "trust", "revert",
        ] {
            assert!(!text.contains(&rule(command)), "{command}: {text}");
        }
        assert!(!text.contains("jig *)"), "{text}");
        let have = ["sync", "land", "release"]
            .iter()
            .map(|c| format!("Bash(~/.jig/bin/jig {c}:*)"))
            .collect();
        assert_eq!(proposal(&with(have), &bins), None);
        assert_eq!(proposal(&[Some("{}".into())], &bins), None);
        assert_eq!(proposal(&[], &bins), None);
        // What cannot be read might hold the hook: said as a tip.
        assert!(proposal(&[Some("not json".into())], &bins).is_some());
        assert!(spellings(Path::new("/a b/jig"), None).is_empty());
    }
}
