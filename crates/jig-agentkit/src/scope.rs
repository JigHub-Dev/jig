//! P14: what a sub-agent may write, and who it is. Pure functions over command lines and paths: the hook
//! passes in what it knows about folders. A sub-agent shares its parent's directory and process, so the only
//! thing that separates it is the folder it was given; this module says when a tool call leaves that folder.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::gitcmd::from_simple;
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

/// The arguments that are neither options nor redirections; the word after an option of `takes` is
/// its value.
fn operands<'a>(args: &'a [String], takes: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut words = args.iter();
    while let Some(w) = words.next() {
        let bare = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if bare.starts_with(['<', '>']) {
            if bare.trim_start_matches(['<', '>']).is_empty() {
                words.next();
            }
        } else if takes.contains(&w.as_str()) {
            words.next();
        } else if !w.starts_with('-') && !w.is_empty() {
            out.push(w.as_str());
        }
    }
    out
}

fn value_of<'a>(args: &'a [String], flags: &[&str]) -> Option<&'a str> {
    let at = args.iter().position(|a| flags.contains(&a.as_str()))?;
    args.get(at + 1).map(String::as_str)
}

/// The first argument that names what a tool is to do.
fn subcommand(args: &[String]) -> &str {
    args.iter()
        .find(|a| !a.starts_with('-') && !a.starts_with('+'))
        .map_or("", String::as_str)
}

/// What a command known to write files writes: `None` when it is not one, empty when the words do
/// not say and it is the directory it runs in.
fn written<'a>(cmd: &str, args: &'a [String]) -> Option<Vec<&'a str>> {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let short = |c: char| {
        args.iter()
            .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains(c))
    };
    Some(match cmd {
        "rm" | "rmdir" | "touch" | "mkdir" | "tee" | "mv" => operands(args, &[]),
        "patch" => Vec::new(),
        "cp" | "install" | "ln" | "rsync" => operands(args, &[]).pop().into_iter().collect(),
        "chmod" | "chown" | "chgrp" => operands(args, &[]).into_iter().skip(1).collect(),
        "truncate" => operands(args, &["-s", "--size"]),
        "dd" => {
            return args
                .iter()
                .find_map(|a| a.strip_prefix("of="))
                .map(|f| vec![f]);
        }
        "sed" if short('i') || args.iter().any(|a| a.starts_with("--in-place")) => {
            // Without `-e` or `-f` the first operand is the script.
            let script = usize::from(!has("-e") && !has("-f"));
            operands(args, &["-e", "-f"])
                .into_iter()
                .skip(script)
                .collect()
        }
        "perl" if short('i') => operands(args, &["-e", "-E", "-pe", "-ne"]),
        "sort" => return value_of(args, &["-o", "--output"]).map(|f| vec![f]),
        "curl" => match value_of(args, &["-o", "--output"]) {
            Some(file) => vec![file],
            None if short('O') || has("--remote-name") => Vec::new(),
            None => return None,
        },
        "wget" if !has("--spider") => value_of(args, &["-O"]).into_iter().collect(),
        "unzip" if !short('l') && !short('p') && !short('t') => {
            value_of(args, &["-d"]).into_iter().collect()
        }
        "tar" if args.first().is_some_and(|a| a.contains('x')) || has("--extract") => {
            value_of(args, &["-C", "--directory"]).into_iter().collect()
        }
        "find"
            if args.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "-delete" | "-exec" | "-execdir" | "-fprint" | "-fprintf"
                )
            }) =>
        {
            args.iter()
                .take_while(|a| !a.starts_with(['-', '(', '!']))
                .map(String::as_str)
                .collect()
        }
        _ if rewrites_sources(cmd, args) => operands(args, &[])
            .into_iter()
            .filter(|w| looks_like_path(w))
            .collect(),
        _ => return None,
    })
}

/// Whether a build tool is asked to change the sources or what they depend on.
fn rewrites_sources(cmd: &str, args: &[String]) -> bool {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let sub = subcommand(args);
    if has("--write") || has("--fix") {
        return true;
    }
    match cmd {
        "rustfmt" | "black" | "isort" => !has("--check"),
        "gofmt" => has("-w"),
        "ruff" => sub == "format" && !has("--check"),
        "cargo" => match sub {
            "fmt" => !has("--check"),
            _ => matches!(sub, "fix" | "add" | "remove" | "update" | "new" | "init"),
        },
        "go" => matches!(sub, "fmt" | "get") || (sub == "mod" && (has("tidy") || has("init"))),
        "npm" | "pnpm" | "yarn" | "bun" => match sub {
            "install" | "i" => operands(args, &[]).len() > 1,
            _ => matches!(sub, "add" | "remove" | "uninstall" | "update"),
        },
        "ast-grep" | "sg" => has("-U") || has("--update-all") || has("-i"),
        "yq" => has("-i"),
        _ => false,
    }
}

/// The folder a command line would write into, among those `ctx.jig_root_of` answers for: a person's
/// main folder, less what jig ignores there. Unlike [`bash_violation`], only what is known to write
/// is found: the guard points the way, it does not fence, and any other program runs.
pub fn main_write(command: &str, cwd: &Path, ctx: &ScopeCtx<'_>) -> Option<PathBuf> {
    // The reader of command lines splits at `&`: duplicated descriptors go before it reads.
    let line = command
        .replace("2>&1", "")
        .replace("1>&2", "")
        .replace(">&2", "")
        .replace("&>", ">");
    for simple in simple_commands(&line) {
        // `None` after a `cd` to somewhere only the shell knows.
        let mut dir = Some(cwd.to_path_buf());
        for cd in &simple.cds {
            dir = if cd.is_empty() || cd.contains('$') {
                None
            } else if cd.starts_with(['/', '~']) {
                Some(resolve_dir(cwd, cd, ctx.home))
            } else {
                dir.map(|d| resolve_dir(&d, cd, ctx.home))
            };
        }
        let at = |word: &str| -> Option<PathBuf> {
            if word.contains('$') {
                None
            } else if word.starts_with(['/', '~']) {
                Some(resolve_dir(cwd, word, ctx.home))
            } else {
                dir.as_ref().map(|d| resolve_dir(d, word, ctx.home))
            }
        };
        let into = |word: &str| at(word).and_then(|p| ctx.foreign(&p));
        let here = || dir.as_deref().and_then(|d| ctx.foreign(d));
        let mut words = strip_prefix(&simple.words);
        if let Some(root) = redirect_targets(words).iter().find_map(|t| into(t)) {
            return Some(root);
        }
        if words
            .first()
            .is_some_and(|w| matches!(base_name(w), "timeout" | "gtimeout"))
        {
            let skip = words
                .iter()
                .skip(1)
                .position(|w| w.starts_with(|c: char| c.is_ascii_digit()))
                .map_or(words.len(), |i| i + 2);
            words = &words[skip.min(words.len())..];
        }
        let Some(first) = words.first() else {
            continue;
        };
        let cmd = base_name(first);
        if cmd == "jig" {
            continue;
        }
        if cmd == "git" {
            // Only what changes the files of the folder; `add`, `commit` or `log` do not.
            if let Some(g) = from_simple(&simple) {
                let lists = g.sub == "stash"
                    && g.args
                        .first()
                        .is_some_and(|a| matches!(a.as_str(), "list" | "show"));
                let changes = matches!(
                    g.sub.as_str(),
                    "checkout"
                        | "switch"
                        | "restore"
                        | "reset"
                        | "clean"
                        | "stash"
                        | "merge"
                        | "rebase"
                        | "pull"
                        | "cherry-pick"
                        | "revert"
                        | "apply"
                        | "am"
                        | "mv"
                        | "rm"
                );
                if changes && !lists {
                    let root = match &g.dir {
                        Some(d) => into(d),
                        None => here(),
                    };
                    if root.is_some() {
                        return root;
                    }
                }
            }
            continue;
        }
        let root = match written(cmd, &words[1..]) {
            Some(files) if files.is_empty() => here(),
            Some(files) => files.into_iter().find_map(into),
            None => None,
        };
        if root.is_some() {
            return root;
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

    #[test]
    fn a_main_folder_refuses_only_what_is_known_to_write() {
        // `/m` is the person's folder, where `target` is ignored.
        let guarded = |p: &Path| {
            (p.starts_with("/m") && !p.starts_with("/m/target")).then(|| PathBuf::from("/m"))
        };
        let c = ctx(Path::new(""), &guarded);
        let main = Path::new("/m");
        for line in [
            "echo x > a.rs",
            "cat <<EOF > src/a.rs\nx\nEOF",
            "rm a.rs",
            "sed -i '' s/a/b/ a.rs",
            "cp /tmp/x .",
            "cargo fmt",
            "git checkout .",
            "cd /w && cp a /m/a",
            "bash -c 'echo x > a.rs'",
        ] {
            assert!(main_write(line, main, &c).is_some(), "{line}");
        }
        for line in [
            "rg foo src",
            "jig start \"t\"",
            "cargo build 2>&1 | tail -5",
            "cargo test > /tmp/log",
            "echo x > target/log",
            "rm -rf target/debug",
            "git status && git commit -m x",
            "cd /w && echo x > a.rs",
            "python3 guion.py",
            "./guion.sh",
            "gh pr list",
            "docker ps",
            "echo x > /w/a.rs",
            "cp a.rs /w/a.rs",
            "sed -i '' s/a/b/ /w/a.rs",
            "cd \"$(jig start t | head -1)\" && cargo fmt",
            "timeout 60 cargo test",
        ] {
            assert!(main_write(line, main, &c).is_none(), "{line}");
        }
    }
}
