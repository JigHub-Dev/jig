//! `jig health`: the `claude` CLI's Bash tool writes under `/tmp/claude-<uid>`, which the sandbox of a
//! resolver or repairer does not allow, unless `CLAUDE_CODE_TMPDIR` says otherwise. jig does not set a
//! tool's variables; it says when the configured command looks like it needs that one. A read-only
//! heuristic: when unsure, it says nothing.

// lang:file

use jig_types::{msg, tr};
use std::io::Read;
use std::path::PathBuf;

const VARIABLE: &str = "CLAUDE_CODE_TMPDIR";
const ALLOWED_BASH: &str = "JIG_REPAIR_ALLOWED_BASH";
const LINE: &str = r#"export CLAUDE_CODE_TMPDIR="${TMPDIR:-/tmp}""#;
/// A resolver script longer than this is not read.
const MAX_SCRIPT: u64 = 64 * 1024;

/// The warning for `command` (with `passthrough` variables taken from the server's environment).
pub(crate) fn warning(command: &str, passthrough: &[String]) -> Option<String> {
    let env = |name: &str| {
        passthrough
            .iter()
            .any(|p| p == name)
            .then(|| std::env::var(name).ok())
            .flatten()
            .filter(|v| !v.is_empty())
    };
    let scripts: Vec<(PathBuf, String)> = script_paths(command)
        .into_iter()
        .filter_map(|p| read_script(&p).map(|text| (p, text)))
        .collect();
    let texts: Vec<&str> = std::iter::once(command)
        .chain(scripts.iter().map(|(_, t)| t.as_str()))
        .collect();
    let lines: Vec<Vec<String>> = texts.iter().flat_map(|t| lines(t)).collect();
    let claude = lines.iter().any(|l| {
        l.windows(2)
            .any(|w| (w[0] == "claude" || w[0].ends_with("/claude")) && w[1].starts_with('-'))
    });
    let fixed = env(VARIABLE).is_some()
        || lines
            .iter()
            .flatten()
            .any(|w| w.strip_prefix(VARIABLE).is_some_and(|r| r.starts_with('=')));
    if !claude || fixed {
        return None;
    }
    let bash = env(ALLOWED_BASH).is_some_and(|v| v.starts_with("Bash"))
        || lines.iter().any(|l| allows_bash(l));
    if !bash {
        return None;
    }
    let place = match scripts.first() {
        Some((path, _)) => {
            tr!(es: "en {}, antes de llamar a claude", en: "in {}, before calling claude", path.display())
        }
        None => msg!(
            es: "al principio del command de jig.toml",
            en: "at the start of the command in jig.toml"
        )
        .get()
        .to_string(),
    };
    Some(tr!(
            es: "claude tiene la herramienta Bash y nada fija {VARIABLE}: dentro del aislamiento fallará \
         (EPERM en /tmp/claude-<uid>). Añade `{LINE}` {place}",
            en: "claude has the Bash tool and nothing sets {VARIABLE}: inside the sandbox it will fail (EPERM in /tmp/claude-<uid>). Add `{LINE}` {place}"
    ))
}

/// Whether the words of a line give `claude` the Bash tool.
fn allows_bash(words: &[String]) -> bool {
    let bash = |v: &str| v.split(',').any(|t| t.trim_start().starts_with("Bash"));
    let mut listing = false;
    for word in words {
        if let Some(value) = word
            .strip_prefix(ALLOWED_BASH)
            .and_then(|r| r.strip_prefix('='))
        {
            if bash(value) {
                return true;
            }
            continue;
        }
        let (flag, value) = word.split_once('=').unwrap_or((word, ""));
        if flag == "--allowedTools" || flag == "--allowed-tools" {
            if bash(value) {
                return true;
            }
            listing = value.is_empty();
        } else if word.starts_with('-') || matches!(word.as_str(), ";" | "|" | "&&" | "||") {
            listing = false;
        } else if listing && bash(word) {
            return true;
        }
    }
    false
}

/// The words of each command line of a shell text: comments dropped, continued lines joined, quotes
/// removed. Not a shell parser.
fn lines(text: &str) -> Vec<Vec<String>> {
    let joined = text.replace("\\\n", " ");
    joined
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(|line| {
            let (mut words, mut word, mut quote) = (Vec::new(), String::new(), None);
            for c in line.chars() {
                match quote {
                    Some(q) if c == q => quote = None,
                    Some(_) => word.push(c),
                    None if c == '"' || c == '\'' => quote = Some(c),
                    None if c.is_whitespace() || c == ';' => {
                        if !word.is_empty() {
                            words.push(std::mem::take(&mut word));
                        }
                        if c == ';' {
                            words.push(";".to_string());
                        }
                    }
                    None => word.push(c),
                }
            }
            if !word.is_empty() {
                words.push(word);
            }
            words
        })
        .collect()
}

/// The absolute paths of the scripts under a `resolvers/` folder that `command` names.
fn script_paths(command: &str) -> Vec<PathBuf> {
    let home = std::env::var("HOME").ok();
    lines(command)
        .into_iter()
        .flatten()
        .filter(|w| w.contains("/resolvers/"))
        .filter_map(|w| {
            let rest = ["~/", "$HOME/", "${HOME}/"]
                .iter()
                .find_map(|p| w.strip_prefix(p));
            match rest {
                Some(rest) => home.as_ref().map(|h| PathBuf::from(h).join(rest)),
                None => Some(PathBuf::from(&w)).filter(|p| p.is_absolute()),
            }
        })
        .collect()
}

fn read_script(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SCRIPT {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_SCRIPT)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_warns_only_when_claude_gets_bash_and_nothing_sets_its_folder() {
        let warned = |command: &str| warning(command, &[]).is_some();
        assert!(warned(
            "claude -p x --allowedTools Read \"Bash(go test:*)\""
        ));
        assert!(warned("claude -p x --allowed-tools=Read,Bash"));
        assert!(warned(
            "claude -p x \\\n  --allowedTools \"Read\" \\\n  \"Bash\""
        ));
        assert!(!warned(
            "claude -p x --allowedTools Read --disallowedTools Bash"
        ));
        assert!(!warned("codex --allowedTools Bash"));
        assert!(!warned("# claude -p x --allowedTools Bash"));
        assert!(!warned(&format!("{LINE}; claude -p x --allowedTools Bash")));
    }

    #[test]
    fn it_reads_the_script_of_a_resolvers_folder() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("resolvers");
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("claude.sh");
        let body = "claude -p x --allowedTools Read \"$JIG_REPAIR_ALLOWED_BASH\"\n";
        std::fs::write(&script, body).unwrap();
        let command = format!("sh {}", script.display());
        assert_eq!(warning(&command, &[]), None);
        let set = format!("JIG_REPAIR_ALLOWED_BASH='Bash(go test:*)' {command}");
        let text = warning(&set, &[]).unwrap();
        assert!(text.contains(&script.display().to_string()), "{text}");
        std::fs::write(&script, format!("{LINE}\n{body}")).unwrap();
        assert_eq!(warning(&set, &[]), None);
        let shipped = include_str!("../../../resolvers/claude.sh");
        std::fs::write(&script, shipped).unwrap();
        assert_eq!(warning(&set, &[]), None);
    }
}
