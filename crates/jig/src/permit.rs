//! The Claude Code permission rules `jig` proposes so that agents are not asked about each working
//! command. It only reads settings and prints: the person adds the rules, `jig` never writes them.

use std::path::{Path, PathBuf};

use serde_json::Value;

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
    Some(format!(
        "\nSugerencia: para que tus agentes no pidan permiso al entrar su trabajo, puedes añadir a mano estas reglas a ~/.claude/settings.json (jig no las escribe):\n  \"permissions\": {{ \"allow\": [\n{}\n  ] }}\nNo van las de lectura (status, log, show, diff, cat, why): `agent_reads` solo limita a los agentes que trabajan dentro de una carpeta, así que esa regla dejaría a cualquiera leer todos los proyectos de esta máquina sin preguntar.\n",
        rules.join(",\n")
    ))
}

/// The text `jig health` adds, from the user's settings and those of the current directory.
pub fn hint() -> Option<String> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".claude")))?;
    let installed = home.as_ref().map(|h| h.join(".jig/bin/jig"));
    let bin = installed
        .filter(|p| p.is_file())
        .or_else(|| std::env::current_exe().ok())?;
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

    use super::{proposal, spellings};

    /// Every command that only a person may run: none may be let through by a proposed rule.
    const PERSON_ONLY: [&str; 17] = [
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
        "project org demo https://i o",
        "project server-exec demo on",
        "project public demo",
        "service install",
        "agent-kit install --global",
        "test --full",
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
