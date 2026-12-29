//! P14: what a sub-agent may write, and who it is. Pure functions over command lines and paths: the hook
//! passes in what it knows about folders. A sub-agent shares its parent's directory and process, so the only
//! thing that separates it is the folder it was given; this module says when a tool call leaves that folder.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::hooks::{propose, resolve_dir};
use crate::settings::Lang;
use crate::shell::{simple_commands, strip_prefix};

/// What the check needs to know.
pub struct ScopeCtx<'a> {
    /// The user's home, for `~`.
    pub home: Option<&'a Path>,
    /// Root of the agent's own folder.
    pub mine: &'a Path,
    /// The root of the jig folder that contains a path, if any.
    pub jig_root_of: &'a dyn Fn(&Path) -> Option<PathBuf>,
}

impl ScopeCtx<'_> {
    fn foreign(&self, path: &Path) -> Option<PathBuf> {
        (self.jig_root_of)(path).filter(|root| root != self.mine)
    }
}

/// FNV-1a, 64 bits: stable between processes and releases (the paths it names are stored).
fn fnv(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// An opaque six-digit hash of a client identifier (the raw `session_id` is never stored).
pub fn short_hash(text: &str) -> String {
    format!("{:06x}", fnv(text) & 0xff_ffff)
}

/// `claude-<hash of the session>`: the root of the agent tree when the user named none.
pub fn session_root(session_id: &str) -> String {
    format!("claude-{}", short_hash(session_id))
}

/// `<root>/<type>-<hash of agent id>`: the identity of a sub-agent.
pub fn subagent_path(root: &str, agent_type: &str, agent_id: &str) -> String {
    // With `-` and the hash, one name of the path stays within the server's 64 characters.
    let kind: String = agent_type
        .chars()
        .take(57)
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let kind = if kind.is_empty() {
        "agent".into()
    } else {
        kind
    };
    format!("{root}/{kind}-{}", short_hash(agent_id))
}

/// The foreign jig folder a file edit lands in, when it is not the agent's own.
pub fn edit_violation(file_path: &str, cwd: &Path, ctx: &ScopeCtx<'_>) -> Option<PathBuf> {
    ctx.foreign(&resolve_dir(cwd, file_path, ctx.home))
}

const READ_ONLY: [&str; 36] = [
    "ls", "cat", "head", "tail", "wc", "rg", "grep", "fd", "echo", "printf", "pwd", "cd", "test",
    "[", "true", "false", "sort", "uniq", "diff", "stat", "file", "which", "jaq", "jq", "tree",
    "du", "df", "date", "sleep", "env", "printenv", "cut", "tr", "basename", "dirname", "realpath",
];
const JIG_READ: [&str; 17] = [
    "help", "cat", "log", "show", "search", "why", "tree", "diff", "blame", "events", "board",
    "health", "folders", "export", "version", "photos", "projects",
];

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn only_reads(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return true;
    };
    let cmd = base_name(first);
    match cmd {
        "sed" => !words.iter().skip(1).any(|w| {
            w.starts_with("--in-place")
                || (w.starts_with('-') && !w.starts_with("--") && w.contains('i'))
        }),
        "find" => !words.iter().any(|w| {
            matches!(
                w.as_str(),
                "-delete" | "-exec" | "-execdir" | "-fprint" | "-fprintf"
            )
        }),
        "jig" => words
            .iter()
            .skip(1)
            .find(|w| !w.starts_with('-'))
            .is_none_or(|sub| JIG_READ.contains(&sub.as_str())),
        c => READ_ONLY.contains(&c),
    }
}

/// The targets of `>`, `>>` and `N>` redirections among the words.
fn redirect_targets(words: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let w = words[i].trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if let Some(rest) = w.strip_prefix('>') {
            let rest = rest.trim_start_matches('>');
            if !rest.is_empty() && !rest.starts_with('&') {
                out.push(rest.to_string());
            } else if rest.is_empty()
                && let Some(next) = words.get(i + 1)
            {
                out.push(next.clone());
                i += 1;
            }
        }
        i += 1;
    }
    out
}

fn looks_like_path(w: &str) -> bool {
    w.starts_with('/') || w.starts_with('~') || w.starts_with('.') || w.contains('/')
}

/// The foreign jig folder a command line would write to (or run in, when it is not read-only), if any. The
/// agent's default directory is its parent's folder, so a command that builds or writes without first going
/// to the agent's own folder is a violation too.
pub fn bash_violation(command: &str, cwd: &Path, ctx: &ScopeCtx<'_>) -> Option<PathBuf> {
    for simple in simple_commands(command) {
        let mut dir = cwd.to_path_buf();
        for cd in &simple.cds {
            dir = resolve_dir(&dir, cd, ctx.home);
        }
        let words = strip_prefix(&simple.words);
        for target in redirect_targets(words) {
            if let Some(root) = ctx.foreign(&resolve_dir(&dir, &target, ctx.home)) {
                return Some(root);
            }
        }
        if only_reads(words) {
            continue;
        }
        if let Some(root) = ctx.foreign(&dir) {
            return Some(root);
        }
        let cmd = words.first().map_or("", |w| base_name(w));
        let operands: Vec<&String> = words
            .iter()
            .skip(1)
            .filter(|w| !w.starts_with('-') && looks_like_path(w))
            .collect();
        let checked: Vec<&String> = if matches!(cmd, "cp" | "rsync" | "install" | "ln") {
            operands.last().copied().into_iter().collect()
        } else {
            operands
        };
        for operand in checked {
            if let Some(root) = ctx.foreign(&resolve_dir(&dir, operand, ctx.home)) {
                return Some(root);
            }
        }
    }
    None
}

/// The reason a sub-agent is denied, with its own folder and the way to work in it; `found` is the
/// answer of `jigd` about that folder, which says whether its work can land.
pub fn deny_reason(lang: Lang, own: &Path, foreign: &Path, agent: &str, found: &Value) -> String {
    let own = own.display();
    let foreign = foreign.display();
    let end = match (propose(found, lang), lang) {
        (None, Lang::Es) => format!("Para entrar tu trabajo: `cd {own} && jig land \"por qué\"`."),
        (None, Lang::En) => format!("To enter your work: `cd {own} && jig land \"why\"`."),
        (Some(step), Lang::Es) => format!("Cuando termines, {step}"),
        (Some(step), Lang::En) => format!("When you finish, {step}"),
    };
    match lang {
        Lang::Es => format!(
            "Bloqueado por jig: eres {agent} y tu carpeta es {own}; esto toca {foreign}, que es de otro agente. Trabaja solo en tu carpeta con rutas absolutas, y en cada comando Bash empieza con `cd {own} && …` (el cd no persiste entre comandos). {end}"
        ),
        Lang::En => format!(
            "Blocked by jig: you are {agent} and your folder is {own}; this touches {foreign}, which belongs to another agent. Work only in your folder with absolute paths, and start every Bash command with `cd {own} && …` (cd does not persist between commands). {end}"
        ),
    }
}

/// What `SubagentStart` tells the new sub-agent; `started` is the answer that made its folder.
pub fn subagent_context(
    lang: Lang,
    own: &Path,
    agent: &str,
    task: &str,
    draft_inherited: bool,
    started: &Value,
) -> String {
    let own = own.display();
    // How to finish: before the rules of the folder where it can land, after them where it cannot.
    let (enter, then) = match (propose(started, lang), lang) {
        (None, Lang::Es) => (
            format!(
                " Entra tu trabajo con `cd {own} && jig land \"por qué\"` (solo entra lo que cambias tú)."
            ),
            String::new(),
        ),
        (None, Lang::En) => (
            format!(
                " Enter your work with `cd {own} && jig land \"why\"` (only what you change enters)."
            ),
            String::new(),
        ),
        (Some(step), Lang::Es) => (String::new(), format!(" Cuando termines, {step}")),
        (Some(step), Lang::En) => (String::new(), format!(" When you finish, {step}")),
    };
    match lang {
        Lang::Es => format!(
            "jig te dio una carpeta propia: {own}. Tu identidad es {agent}; la tarea es «{task}».{} Trabaja SOLO ahí, con rutas absolutas bajo {own}; en cada comando Bash empieza con `cd {own} && …` porque el cd no persiste.{enter} Escribir en otra carpeta de jig se bloquea. Si usas jig fuera de esa carpeta, pasa `--agent {agent}`.{then}",
            if draft_inherited {
                " La carpeta parte de lo que tenía tu padre sin entrar."
            } else {
                ""
            }
        ),
        Lang::En => format!(
            "jig gave you a folder of your own: {own}. Your identity is {agent}; the task is \"{task}\".{} Work ONLY there, with absolute paths under {own}; start every Bash command with `cd {own} && …` because cd does not persist.{enter} Writing in another jig folder is blocked. If you run jig outside that folder, pass `--agent {agent}`.{then}",
            if draft_inherited {
                " The folder starts from what your parent had not landed yet."
            } else {
                ""
            }
        ),
    }
}

/// Why a stopping sub-agent is asked to continue once.
pub fn stop_reason(lang: Lang, own: &Path, files: usize, found: &Value) -> String {
    let own = own.display();
    if let Some(step) = propose(found, lang) {
        return match lang {
            Lang::Es => format!(
                "Tu carpeta {own} tiene {files} archivo(s) sin entrar. Para descartarlos: `cd {own} && jig release --discard`. Si no, {step}"
            ),
            Lang::En => format!(
                "Your folder {own} has {files} file(s) not landed. To drop them: `cd {own} && jig release --discard`. Otherwise {step}"
            ),
        };
    }
    match lang {
        Lang::Es => format!(
            "Tu carpeta {own} tiene {files} archivo(s) sin entrar. Entra con `cd {own} && jig land \"por qué\"` o descarta con `cd {own} && jig release --discard`."
        ),
        Lang::En => format!(
            "Your folder {own} has {files} file(s) not landed. Enter them with `cd {own} && jig land \"why\"` or discard with `cd {own} && jig release --discard`."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(mine: &'a Path, roots: &'a dyn Fn(&Path) -> Option<PathBuf>) -> ScopeCtx<'a> {
        ScopeCtx {
            home: None,
            mine,
            jig_root_of: roots,
        }
    }

    fn roots(p: &Path) -> Option<PathBuf> {
        ["/w/p-01", "/w/p-02", "/w/p-03"]
            .iter()
            .map(PathBuf::from)
            .find(|r| p.starts_with(r))
    }

    #[test]
    fn identities_are_stable_opaque_and_hierarchical() {
        let a = subagent_path("claude-3f9a2c", "general-purpose", "agent-1");
        assert_eq!(
            a,
            subagent_path("claude-3f9a2c", "general-purpose", "agent-1")
        );
        assert_ne!(
            a,
            subagent_path("claude-3f9a2c", "general-purpose", "agent-2")
        );
        assert!(a.starts_with("claude-3f9a2c/general-purpose-"));
        assert!(!session_root("raw-session-id").contains("raw"));
    }

    #[test]
    fn edits_in_the_own_folder_and_outside_jig_pass_and_others_do_not() {
        let own = PathBuf::from("/w/p-02");
        let c = ctx(&own, &roots);
        let cwd = Path::new("/w/p-01");
        assert!(edit_violation("/w/p-02/src/a.rs", cwd, &c).is_none());
        assert!(edit_violation("/tmp/x.txt", cwd, &c).is_none());
        assert_eq!(
            edit_violation("/w/p-01/src/a.rs", cwd, &c),
            Some(PathBuf::from("/w/p-01"))
        );
        assert_eq!(
            edit_violation("/w/p-03/x", cwd, &c),
            Some(PathBuf::from("/w/p-03"))
        );
        assert_eq!(
            edit_violation("../../p-01/x", Path::new("/w/p-02/src"), &c),
            Some(PathBuf::from("/w/p-01"))
        );
    }

    #[test]
    fn bash_is_checked_by_where_it_runs_and_what_it_writes() {
        let own = PathBuf::from("/w/p-02");
        let c = ctx(&own, &roots);
        let parent = Path::new("/w/p-01");
        // Reading the parent's files is fine; building or writing there is not.
        assert!(bash_violation("rg foo /w/p-01/src", parent, &c).is_none());
        assert!(bash_violation("ls", parent, &c).is_none());
        assert!(bash_violation("cargo build", parent, &c).is_some());
        assert!(bash_violation("cd /w/p-02 && cargo build", parent, &c).is_none());
        assert!(bash_violation("sed -i s/a/b/ /w/p-01/x.rs", Path::new("/tmp"), &c).is_some());
        assert!(bash_violation("sed -n 1,3p /w/p-01/x.rs", Path::new("/tmp"), &c).is_none());
        assert!(bash_violation("echo hi > /w/p-01/x.txt", Path::new("/tmp"), &c).is_some());
        assert!(bash_violation("echo hi >/w/p-03/x.txt", own.as_path(), &c).is_some());
        assert!(bash_violation("mv /w/p-02/a /w/p-01/a", own.as_path(), &c).is_some());
        // Copying out of the parent into the own folder is the normal way to bring a file.
        assert!(bash_violation("cp /w/p-01/a /w/p-02/a", own.as_path(), &c).is_none());
        assert!(bash_violation("rm -rf /w/p-03/target", own.as_path(), &c).is_some());
        assert!(bash_violation("cd /w/p-02 && jig land \"x\"", parent, &c).is_none());
        assert!(bash_violation("jig land \"x\"", parent, &c).is_some());
        assert!(bash_violation("jig log", parent, &c).is_none());
        assert!(bash_violation("cargo build", Path::new("/tmp/not-jig"), &c).is_none());
    }
}
