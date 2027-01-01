// lang:file
//! Hand-written argument parsing for `jig`.

use jig_types::lang::Text;
use jig_types::{msg, tr};

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// `jig import <dir> --project <name> [--template]`.
    Import { dir: String, template: bool },
    /// `jig start "task"`.
    /// `--link <dir>`: for a person, a link to the new folder, like the one `jig clone` leaves.
    Start { task: String, link: Option<String> },
    /// `jig status [--no-photo]`.
    Status,
    /// `jig projects`.
    Projects,
    /// `jig test [--full] [-- command...]`.
    Test { command: Vec<String>, full: bool },
    /// `jig land "motive" [--release] [--allow-mass-delete] [--retry-resolver] [--notes-file F] [--follows @N]...`.
    Land {
        motive: String,
        allow_mass_delete: bool,
        retry_resolver: bool,
        /// `--notes-file <path>` or `--notes -` (`-` is the standard input).
        notes_file: Option<String>,
        /// `--follows`, `--fixes`, `--relates`: `(kind, @N)`.
        links: Vec<(String, u64)>,
        /// `--release`: once the change has entered, the folder is released.
        release: bool,
    },
    /// `jig sync`.
    Sync,
    /// `jig watch`: each change that enters, for as long as it runs.
    Watch,
    /// `jig resolve <path>...` (`edited`), `--mine` or `--theirs`.
    Resolve {
        paths: Vec<String>,
        take: &'static str,
    },
    /// `jig undo <photo> [<path>...]`: the whole folder, or only those paths.
    Undo { photo: u64, paths: Vec<String> },
    /// `jig discard <path>...` or `jig discard --all`: files of the folder back to its base.
    Discard { paths: Vec<String>, all: bool },
    /// `jig cat --base <path>`: a file as the folder's base holds it.
    CatBase { path: String },
    /// `jig photos`.
    Photos,
    /// `jig release [<folder>]`: the folder the command runs in, or one of yours named by id or path.
    Release { folder: Option<String> },
    /// `jig config lang [en|es]`: the language of this person's `jig`; `None` asks which it is.
    Config { lang: Option<jig_types::lang::Lang> },
    /// `jig config auto-photos [on|off]`: the automatic photos of the work folders; `None` asks.
    AutoPhotos { on: Option<bool> },
    /// `jig split --paths P… [--task T] --motive M [--then …] [--dry-run]` (P14): a mixed draft enters as
    /// several changes.
    Split {
        groups: Vec<SplitGroupArg>,
        dry_run: bool,
    },
    /// `jig adopt <folder>` (P14): take the draft of a child folder as your own.
    Adopt { child: String },
    /// `jig log [@A..@B] [path] [-n N] [--agent A] [--since S] [--before N] [--after N] ...` (P4.4).
    Log {
        limit: u64,
        path: Option<String>,
        agent: Option<String>,
        since: Option<String>,
        extra: LogExtra,
    },
    /// `jig mark create|move|delete|list|show` (P2): names for a change of the trunk.
    Mark(crate::mark_cmd::MarkCmd),
    /// `jig events [--after N] [-n N] [--wait-ms MS] [--follow]` (P4.1).
    Events {
        after: Option<u64>,
        limit: Option<u64>,
        wait_ms: Option<u64>,
        follow: bool,
    },
    /// `jig blame [@N] <path> [--follow]` (P4.2): `--follow` goes back through renames.
    Blame {
        tx: Option<String>,
        path: String,
        follow: bool,
    },
    /// `jig queue` (P4.3): who waits to enter, the batch in flight and the last ones.
    Queue,
    /// `jig tests [@N] [--detail]` (P4.5): how the verifier covered a change.
    Tests { tx: Option<String>, detail: bool },
    /// `jig runs [--before N] [-n N]` (P4.5): the verifier's runs, newest first.
    Runs {
        before: Option<u64>,
        limit: Option<u64>,
    },
    /// `jig zones [<path>]` (P4.6): the approval policy, or the zones that cover a path.
    Zones { path: Option<String> },
    /// `jig git mirror [--sync]` (P4.7): where the server's Git mirror stands.
    GitMirror { sync: bool },
    /// `jig git index [--from @N] [--to @N]` (P4.7): which commit each `@N` is.
    GitIndex {
        from: Option<String>,
        to: Option<String>,
    },
    /// `jig diff [@N | @A..@B | @A..] [path...] [--stat|--all]` and `jig show @N --diff [path...]`:
    /// unified diffs of a change, of a range of the trunk, or of the draft.
    Diff {
        tx: Option<String>,
        paths: Vec<String>,
        stat: bool,
        all: bool,
    },
    /// `jig show [@N] [--full]`.
    Show { tx: Option<String>, full: bool },
    /// `jig show @N --diff [path...] --json`: the card of the change and its diff as hunks, in one answer.
    ShowDiff {
        tx: String,
        paths: Vec<String>,
        stat: bool,
        all: bool,
    },
    /// `jig note @N "text" [--kind K] [--notes-file F]` or `jig note @N --resolve N3`.
    Note {
        tx: String,
        text: Option<String>,
        kind: String,
        notes_file: Option<String>,
        resolve: Option<String>,
    },
    /// `jig why <path>[:line]`: in a folder, about its draft.
    Why { target: String },
    /// `jig search "question" [--changes|--code] [-n N] [--reindex] [--status]` (contract F10).
    Search {
        query: String,
        mode: &'static str,
        n: Option<u64>,
        reindex: bool,
    },
    /// `jig hook <event>` (run by Claude Code; handled before parsing).
    Hook { event: String },
    /// `jig trust [--hash <huella> | --always | --revoke]`: approve the commands of a cloned project.
    Trust {
        hash: Option<String>,
        always: bool,
        revoke: bool,
    },
    /// `jig agent-kit install [--global] [--cursor] [--print-permissions] | uninstall | show`.
    AgentKit {
        action: String,
        global: bool,
        cursor: bool,
        print_permissions: bool,
    },
    /// `jig cat [@N] <path>`.
    Cat { tx: Option<String>, path: String },
    /// `jig cat [@N] <path> --inline [--offset N] [--length N]`: the content itself (P4 H2).
    CatInline {
        tx: Option<String>,
        path: String,
        offset: Option<u64>,
        length: Option<u64>,
    },
    /// `jig tree [@N] [<path>]`: the entries of a folder of a change (P4 H1).
    Tree {
        tx: Option<String>,
        path: Option<String>,
    },
    /// `jig export [@N|--green[=full|fast] [--verify]] <dir>`.
    Export {
        tx: Option<String>,
        dest: String,
        green: bool,
        /// `--green=full` or `--green=fast`; `None` follows `[verify] green`.
        level: Option<String>,
        verify: bool,
    },
    /// `jig git export [@N|--green[=full|fast]] [--push <remoto>] <dir>`: the outgoing Git mirror.
    GitExport {
        tx: Option<String>,
        dest: String,
        green: bool,
        level: Option<String>,
        push: Option<String>,
        /// `--markers all`: also write the moving markers as branches (`marker/<name>`); fixed ones are always tags.
        markers: Option<String>,
    },
    /// `jig git import [--history] [--branch <rama>] <repositorio> --project <nombre>`: a new project from
    /// a Git repository (one `@N` per commit with `--history`, else one `@1` with the tree).
    /// `jig git upload [--branch <rama>] <repositorio local> --project <nombre>`: the history of a
    /// repository on this machine, sent to the server as a bundle.
    /// `jig push [<url> <destino>] [--new] --dry-run | --check-tip`: what publishing this project
    /// would send and what would stay; nothing is sent.
    Push {
        target: Option<(String, String)>,
        new: bool,
        check_tip: bool,
        allow_tip_omissions: bool,
        /// The id of the rehearsal that was read.
        confirm: Option<String>,
        /// Where the local report goes, instead of `<home>/push/`.
        report: Option<String>,
    },
    GitUpload {
        repo: String,
        branch: Option<String>,
        allow_mass_delete: bool,
        /// Sends secrets to a server that cannot leave them out.
        include_secrets: bool,
    },
    GitImport {
        repo: String,
        branch: Option<String>,
        history: bool,
        include_secrets: bool,
    },
    /// `jig git pull <remoto> [--branch <rama>] [--dry-run]`: the new commits of a Git remote enter
    /// the trunk.
    GitPull {
        remote: String,
        branch: Option<String>,
    },
    /// `jig git mirror set <remoto> [--when land|green] [--branch <rama>]`: only a person at a
    /// terminal, who is shown the destination and asked.
    GitMirrorSet {
        remote: String,
        when: Option<String>,
        branch: Option<String>,
    },
    /// `jig git mirror off`.
    GitMirrorOff,
    /// `jig git mirror status`.
    GitMirrorStatus,
    /// `jig git mirror run`: pushes what is pending.
    GitMirrorRun,
    /// `jig verify [--now [--full] [--wait]]`.
    Verify { now: bool, full: bool, wait: bool },
    /// `jig verify --cancel`.
    VerifyCancel,
    /// `jig verify --forget-receipts [@N]`.
    VerifyForget { tx: Option<String> },
    /// `jig verify --dismiss <n> "reason"`.
    VerifyDismiss { incident: u64, reason: String },
    /// `jig verify --dismiss @N "reason"`: the suspicion on a change nobody confirmed.
    VerifyDismissHeld { tx: u64, reason: String },
    /// `jig verify --accept-rules @N --reason "…"`: a person, at a terminal, stops the older green
    /// rules applying.
    VerifyAccept { tx: u64, reason: String },
    /// `jig reapply @N`.
    Reapply { tx: String },
    /// `jig remove @N [@M | @A..@B]... [--prepare [--grown]] [--all]`: takes an old change out.
    Remove {
        changes: Vec<String>,
        prepare: bool,
        grown: bool,
        all: bool,
    },
    /// `jig revert @N --reason "..." [--dry-run]`.
    Revert {
        tx: String,
        reason: Option<String>,
        allow_mass_delete: bool,
    },
    /// `jig repair @N [--once | --recheck] [--wait]`.
    Repair {
        tx: String,
        once: bool,
        recheck: bool,
        wait: bool,
    },
    /// `jig gc [--dry-run] [--repack [--max-depth N]] [--verify-blobs]`.
    Gc {
        dry_run: bool,
        repack: bool,
        verify: bool,
        max_depth: Option<u64>,
    },
    /// `jig leftovers`.
    Leftovers,
    /// `jig history get`: the history of a copy, brought to this computer.
    HistoryGet,
    /// `jig history drop`: takes it out again.
    HistoryDrop,
    /// `jig runner revoke <iss-url> <sub>`.
    RunnerRevoke { issuer: String, id: String },
    /// `jig runner allow|deny <iss-url> <id>`.
    RunnerAllow {
        issuer: String,
        id: String,
        remove: bool,
    },
    /// `jig folders`.
    Folders,
    /// `jig main [<dir>] | --follow on|off | --guard on|off | --forget`: the main folder of a project.
    Main {
        dir: Option<String>,
        follow: Option<bool>,
        guard: Option<bool>,
        forget: bool,
    },
    /// `jig board`.
    Board,
    /// `jig approvals`, `approve`, `reject`, `reclaim` or `dash` (contract F5).
    Approval(crate::approval_cmd::ApprovalCmd),
    /// `jig copy`, `jig derivatives`, `jig project show|public` (P6, P11).
    Derive(crate::derive_cmd::DeriveCmd),
    /// `jig backup`, `restore`, `health` or `service` (phase 1, operation).
    Ops(crate::ops_cmd::OpsCmd),
    /// `jig disco`: the copy-on-write volume of the home, on Linux.
    Disco(crate::disco::DiscoCmd),
    /// `jig trunk create|list|show|close` and `jig graft` (P1): more than one trunk per project.
    Trunk(crate::trunk_cmd::TrunkCmd),
    /// `jig stats` (reversion rate by agent and model) and `jig cuts` (the stumbles agents had).
    Metrics(crate::metrics_cmd::MetricsCmd),
    /// `jig init [<dir>] [--template]`: a new project from a directory, which is its main folder.
    Init { dir: Option<String>, template: bool },
    /// `jig open [<task or folder>] [--code]`: where a folder is, and open it in an editor.
    Open {
        target: Option<String>,
        editor: bool,
    },
    /// `jig --version` or `jig version`.
    Version,
    /// `jig update [--check]`: a newer `jig` from the configured address.
    Update { check: bool },
    /// `jig help [topic]`, `jig <command> --help` or no command.
    Help { topic: Option<String> },
}

/// One group of `jig split`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SplitGroupArg {
    pub paths: Vec<String>,
    pub task: Option<String>,
    pub motive: Option<String>,
}

const MAIN_USAGE: Text = msg!(es: "uso: jig main [<carpeta>] [--project P]  ·  jig main --follow on|off  ·  jig main --guard on|off  ·  jig main --forget", en: "usage: jig main [<folder>] [--project P]  ·  jig main --follow on|off  ·  jig main --guard on|off  ·  jig main --forget");

const HOOK_USAGE: Text = msg!(es: "uso: jig hook <pre-tool-use|post-tool-use|session-start|stop|subagent-start|subagent-stop>", en: "usage: jig hook <pre-tool-use|post-tool-use|session-start|stop|subagent-start|subagent-stop>");

/// The filters of `jig log` that combine with the original ones (P4.4); all optional.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LogExtra {
    pub before: Option<String>,
    pub after: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub order: Option<String>,
    pub human: Option<String>,
    pub responsible: Option<String>,
    pub task: Option<String>,
    pub kind: Option<String>,
    pub until: Option<String>,
    pub text: Option<String>,
    pub count: bool,
    /// `--with-markers`: every record carries the markers that point at it (P2).
    pub with_markers: bool,
}

impl LogExtra {
    /// Whether the command line used any of the new filters.
    pub fn is_empty(&self) -> bool {
        *self == LogExtra::default()
    }
}

/// The parsed command line.
#[derive(Debug)]
pub struct Cli {
    /// The command.
    pub command: Command,
    /// Print the protocol object instead of text.
    pub json: bool,
    /// `--home`.
    pub home: Option<String>,
    /// `--server`: another machine's server, over HTTPS.
    pub server: Option<String>,
    /// `--project`.
    pub project: Option<String>,
    /// `--agent`.
    pub agent: Option<String>,
    /// `--model`.
    pub model: Option<String>,
    /// `--human`: the person behind the agent, declared (`JIG_HUMAN` when absent; see [`Cli::human`]
    /// in `main`). For `jig log` it is a filter instead.
    pub human: Option<String>,
    /// `--responsible`: the party answerable for the agent, declared (`JIG_RESPONSIBLE` when absent).
    pub responsible: Option<String>,
    /// `--responsible-kind`: `person` (default) or `org` (`JIG_RESPONSIBLE_KIND` when absent).
    pub responsible_kind: Option<String>,
    /// `--author` of `jig land`: the author of a change someone else wrote (P3 §3.1).
    pub author: Option<String>,
    /// Do not start `jigd` when it does not answer.
    pub no_autostart: bool,
    /// `--paths` of `jig land`: enter only these paths of the draft (P14).
    pub paths: Vec<String>,
    /// `--replace` of `jig land`, repeatable: files whose replacement is confirmed.
    pub replace: Vec<String>,
    /// `--task` of `jig land`: the task the change says it belongs to (P14).
    pub task: Option<String>,
    /// `--folder`: operate on this folder (a parent landing the folder of a child).
    pub folder: Option<String>,
    /// `--folder-path`: the root of the working folder to act in, when the command does not run there.
    pub folder_path: Option<String>,
    /// `--dry-run`.
    pub dry_run: bool,
    /// `--include-private` of `jig export` and `jig git export`.
    pub include_private: bool,
    /// `--skip-export-scan` of `jig export` and `jig git export`.
    pub skip_export_scan: bool,
    /// `--queue-timeout <s>`: how long `verify --now --wait` and `export --green --verify` wait for a runner to
    /// take the verification.
    pub queue_timeout: Option<u64>,
    /// `--trunk`: the trunk the command is about (P1); without it, the one of the folder, or `principal`.
    pub trunk: Option<String>,
    /// `--mine` of `jig land`: enter only what this agent alone wrote (shared mode, P14).
    pub mine: bool,
    /// `--as <ruta>` of `jig land --mine`: the agent path to land for (default: the caller's agent).
    pub as_agent: Option<String>,
    /// `--with-shared` of `jig land --mine`: also the files touched together with other agents.
    pub with_shared: bool,
    /// `status --no-photo`.
    pub no_photo: bool,
    /// `release --discard`: let go of a folder whose draft has not entered.
    pub discard: bool,
    /// `release --drop-pending`: also forget a `land` still waiting for its server's answer.
    pub drop_pending: bool,
    /// `--detail`: print every notice about other agents instead of the one-line summary.
    pub detail: bool,
    /// `--review` of `jig land` and `jig graft`: hold the change until a person approves it.
    pub review: bool,
    /// `--review-reason`: why the review is asked for (implies `--review`); without it, the motive.
    pub review_reason: Option<String>,
}

/// One-line usage summary.
macro_rules! usage {
    ($head:literal, $tail:literal) => {
        concat!(
            $head,
            "<init|start|open|status|projects|land|test|sync|resolve|undo|discard|photos|release|log|events|mark|blame|queue|tests|runs|zones|tree|show|diff|why|search|note|cat|export|git|folders|verify|reapply|repair|gc|board|approvals|approve|reject|reclaim|dash|copy|derivatives|project|backup|restore|health|service|disco|stats|cuts|import|agent-kit|split|adopt|trunk|graft|watch|trust|login|clone|main|history|config|version|update|remove|help>",
            $tail
        )
    };
}

pub const USAGE: &str = usage!("uso: jig ", " [argumentos] [--json]");
/// The same line in English.
pub const USAGE_EN: &str = usage!("usage: jig ", " [arguments] [--json]");

const SPLIT_USAGE: Text = msg!(es: "uso: jig split --paths <ruta>... [--task T] --motive \"por qué\" [--then --paths <ruta>... --task U --motive \"…\"] [--replace <ruta>]... [--dry-run]  (lo que ningún grupo toma queda como borrador)", en: "usage: jig split --paths <path>... [--task T] --motive \"why\" [--then --paths <path>... --task U --motive \"…\"] [--replace <path>]... [--dry-run]  (what no group takes stays as draft)");

/// `A3`: a change held for a person (`jig diff A3`).
pub(crate) fn approval_token(s: &str) -> bool {
    s.strip_prefix('A')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `args` (without `jig`) as a command line to copy, quoted where the shell needs it.
pub fn command_line<S: AsRef<str>>(args: &[S]) -> String {
    let mut line = String::from("jig");
    for arg in args {
        let arg = arg.as_ref();
        let plain = |c: char| c.is_alphanumeric() || "@%_+=:,./-".contains(c);
        line.push(' ');
        // zsh reads a leading `=` as the path of a command.
        if !arg.is_empty() && !arg.starts_with('=') && arg.chars().all(plain) {
            line.push_str(arg);
        } else {
            line.push('\'');
            line.push_str(&arg.replace('\'', "'\\''"));
            line.push('\'');
        }
    }
    line
}

/// Several options that reached jig as one argument (zsh does not split `$VAR`). They are not
/// split here: the answer is the command written as it should have been typed.
fn glued_options(args: &[String], flag: &str) -> Option<String> {
    const TAKE_A_VALUE: [&str; 7] = [
        "--server",
        "--project",
        "--home",
        "--agent",
        "--model",
        "--trunk",
        "--folder",
    ];
    let glued = |a: &str| {
        let mut words = a.split_whitespace();
        a.starts_with("--")
            && words.next().is_some_and(|w| TAKE_A_VALUE.contains(&w))
            && words.next().is_some()
    };
    if !glued(flag) {
        return None;
    }
    let fixed: Vec<&str> = args
        .iter()
        .flat_map(|a| match glued(a) {
            true => a.split_whitespace().collect(),
            false => vec![a.as_str()],
        })
        .collect();
    let line = command_line(&fixed);
    Some(tr!(
        es: "«{flag}» llegó como un solo argumento (zsh no parte $VAR): van separados. Escribe:\n{line}",
        en: "“{flag}” arrived as a single argument (zsh does not split $VAR): they go apart. Type:\n{line}"
    ))
}

/// The file and the version of `path` written as `file@N` or `@N:file`; jig says it `@N file`.
pub fn glued_version(path: &str) -> Option<(String, String)> {
    if path.starts_with('@') {
        let (tx, file) = path.split_once(':')?;
        return (tx_token(tx) && !file.is_empty()).then(|| (tx.to_string(), file.to_string()));
    }
    let (file, n) = path.rsplit_once('@')?;
    let number = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    (number && !file.is_empty() && !file.ends_with('/'))
        .then(|| (format!("@{n}"), file.to_string()))
}

/// A `land` reason over the limit: what fits, cut at the end of a sentence (else of a word), and
/// the rest whole, for the notes.
pub fn split_reason(reason: &str) -> (&str, Option<&str>) {
    let reason = reason.trim();
    let max = jig_types::limits::REASON_MAX;
    let Some((limit, _)) = reason.char_indices().nth(max) else {
        return (reason, None);
    };
    let (mut sentence, mut word) = (None, None);
    let mut last = ' ';
    for (at, c) in reason.char_indices().take_while(|(at, _)| *at <= limit) {
        if c.is_whitespace() {
            word = Some(at);
            if c == '\n' || matches!(last, '.' | '!' | '?' | ';') {
                sentence = Some(at);
            }
        }
        last = c;
    }
    // A sentence that ends too early would leave a reason that says little.
    let cut = sentence
        .filter(|at| *at >= limit / 2)
        .or(word.filter(|at| *at > 0))
        .unwrap_or(limit);
    let (head, rest) = reason.split_at(cut);
    (head.trim_end(), Some(rest.trim_start()))
}

fn tx_token(s: &str) -> bool {
    // `v1@12`, `propuesta/ana-3@verde`: a trunk before the `@` (P1).
    if let Some((trunk, rest)) = s.split_once('@')
        && !trunk.is_empty()
    {
        return jig_types::trunk::valid_name(trunk).is_ok() && tx_token(&format!("@{rest}"));
    }
    let t = s.trim_start_matches('@');
    t == "tip"
        || (!t.is_empty() && t.chars().all(|c| c.is_ascii_digit()))
        // A marker: `@produccion`, `@v1.4` (always with the `@`, so a path is never taken for one).
        || (s.starts_with('@')
            && t.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && t.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')))
}

/// `@A..@B` or `@A..` (up to the tip of the trunk).
fn range_token(s: &str) -> bool {
    s.split_once("..")
        .is_some_and(|(a, b)| tx_token(a) && (b.is_empty() || tx_token(b)))
}

use crate::newcomer::{git_hint, git_short};

/// Whether `s` among the paths of a diff is a change or a range put in the wrong place.
fn misplaced_tx(s: &str) -> bool {
    s.starts_with('@') && !s.contains('/') && (tx_token(s) || range_token(s))
}

/// The arguments of `jig diff`: `[@N | @A..@B | @A..] [path...]`.
fn diff_command(rest: &[String], stat: bool, all: bool, usage: &str) -> Result<Command, String> {
    if stat && all {
        return Err(
            msg!(es: "--stat y --all se excluyen: --stat es solo el resumen, --all todo el texto", en: "--stat and --all exclude each other: --stat is only the summary, --all the whole text").get().into(),
        );
    }
    if let Some(bad) = rest
        .first()
        .filter(|t| t.starts_with('@') && t.contains("..") && !range_token(t))
    {
        return Err(tr!(
            es: "rango inválido: {bad} (usa @A..@B o @A..)",
            en: "invalid range: {bad} (use @A..@B or @A..)"));
    }
    let (tx, paths) = match rest {
        [t, paths @ ..] if tx_token(t) || range_token(t) || approval_token(t) => {
            (Some(t.clone()), paths)
        }
        paths => (None, paths),
    };
    if paths.iter().any(|p| misplaced_tx(p)) {
        return Err(usage.into());
    }
    Ok(Command::Diff {
        tx,
        paths: paths.to_vec(),
        stat,
        all,
    })
}

const UNKNOWN_COMMAND: Text = msg!(es: "comando desconocido: ", en: "unknown command: ");

/// Whether `message`, what [`parse`] said of `args`, is that there is no such command.
pub fn is_unknown_command(args: &[String], message: &str) -> bool {
    message.starts_with(UNKNOWN_COMMAND.get()) || args.iter().any(|a| git_hint(a) == Some(message))
}

/// `message` of [`parse`] as it is shown to whoever reads text. What is no command says so in the
/// shape of every answer; `--json` keeps the message of [`parse`].
pub fn shown(args: &[String], message: &str) -> String {
    let hinted = |a: &&String| git_hint(a) == Some(message);
    if let Some(short) = args.iter().find(hinted).and_then(|a| git_short(a)) {
        return short.to_string();
    }
    // A refusal that ends with the command to copy: that command is the next step.
    let next = msg!(es: "siguiente:", en: "next:").get();
    let typed = message
        .split_once(". Escribe:\n")
        .or_else(|| message.split_once(". Type:\n"));
    if let Some((said, line)) = typed {
        let word = msg!(es: "Argumento inválido", en: "Invalid argument").get();
        return format!("{word}  {said}\n  {next} {line}");
    }
    let unknown = message
        .strip_prefix(UNKNOWN_COMMAND.get())
        .and_then(|rest| rest.strip_suffix("; jig help"));
    match unknown {
        Some(name) => {
            let word = UNKNOWN_COMMAND.get().trim_end_matches(": ");
            format!("{word}  {name}\n  {next} jig help")
        }
        None => message.to_string(),
    }
}

/// Parses `args` (without the program name); the error is a one-line message.
pub fn parse(args: &[String]) -> Result<Cli, String> {
    // Before the options: `git commit -m x` or `git pull --rebase` get the hint, not a complaint.
    // `push` as Git says it is a habit; with a jig address or a flag of ours it is `jig push`.
    let ours = args.iter().any(|a| {
        matches!(a.as_str(), "--dry-run" | "--check-tip" | "--confirm") || a.starts_with("https://")
    });
    let hinted = args.first().filter(|verb| *verb != "push" || !ours);
    if let Some(hint) = hinted.and_then(|verb| git_hint(verb)) {
        return Err(hint.into());
    }
    let (mut help_flag, mut version_flag) = (false, false);
    let mut json = false;
    let mut home = None;
    let mut server = None;
    let mut project = None;
    let mut agent = None;
    let mut model = None;
    let mut human_flag: Option<String> = None;
    let mut author_flag: Option<String> = None;
    let mut responsible_flag: Option<String> = None;
    let mut responsible_kind_flag: Option<String> = None;
    let mut extra = LogExtra::default();
    let (mut wait_ms_flag, mut follow_flag): (Option<u64>, bool) = (None, false);
    let (mut inline_flag, mut offset_flag, mut length_flag): (bool, Option<u64>, Option<u64>) =
        (false, None, None);
    let mut no_autostart = std::env::var_os("JIG_NO_AUTOSTART").is_some_and(|v| !v.is_empty());
    let mut template = false;
    let mut trust_hash: Option<String> = None;
    let (mut trust_always, mut trust_revoke) = (false, false);
    let mut allow_mass_delete = false;
    let mut include_private = false;
    let mut skip_export_scan = false;
    let mut queue_timeout = None;
    let mut retry_resolver = false;
    let mut mine = false;
    let mut theirs = false;
    let mut limit = 20u64;
    let mut approval_flags = crate::approval_cmd::Flags::default();
    let mut derive_flags = crate::derive_cmd::Flags::default();
    let mut ops_flags = crate::ops_cmd::Flags::default();
    let mut disco_flags = crate::disco::Flags::default();
    let mut trunk_flags = crate::trunk_cmd::Flags::default();
    let mut trunk_flag: Option<String> = None;
    let mut link_flag: Option<String> = None;
    let (mut main_follow, mut main_forget): (Option<bool>, bool) = (None, false);
    let mut main_guard: Option<bool> = None;
    let mut metrics_flags = crate::metrics_cmd::Flags::default();
    let mut green = false;
    let mut push_remote: Option<String> = None;
    let mut green_level: Option<String> = None;
    let mut diff_flag = false;
    let mut base_flag = false;
    let mut no_photo = false;
    let mut discard_flag = false;
    let mut drop_pending_flag = false;
    let mut release_flag = false;
    let mut stat_flag = false;
    let mut dry_run = false;
    let mut mark_flags = crate::mark_cmd::Flags::default();
    let (mut detail_flag, mut sync_flag) = (false, false);
    let mut markers_flag: Option<String> = None;
    let mut land_paths: Vec<String> = Vec::new();
    let mut replace: Vec<String> = Vec::new();
    let mut as_flag: Option<String> = None;
    let mut with_shared_flag = false;
    let mut review_flag = false;
    let mut review_reason_flag: Option<String> = None;
    let mut task_cli: Option<String> = None;
    let mut folder_flag: Option<String> = None;
    let mut folder_path: Option<String> = None;
    let mut groups: Vec<SplitGroupArg> = Vec::new();
    let mut cur_group = SplitGroupArg::default();
    let (mut repack_flag, mut verify_flag) = (false, false);
    let mut max_depth_flag: Option<u64> = None;
    let mut history_flag = false;
    let mut include_secrets = false;
    let [mut push_new, mut check_tip, mut allow_tip_omissions] = [false; 3];
    let (mut prepare_flag, mut grown_flag) = (false, false);
    let mut confirm = None;
    let mut confirm_given = false;
    let mut report = None;
    let mut when_flag: Option<String> = None;
    let mut branch_flag: Option<String> = None;
    let mut notes_file: Option<String> = None;
    let mut links: Vec<(String, u64)> = Vec::new();
    let mut kind: Option<String> = None;
    let mut resolve_note: Option<String> = None;
    let mut since: Option<String> = None;
    let mut dismiss: Option<String> = None;
    let mut accept_rules: Option<String> = None;
    let mut reason_flag: Option<String> = None;
    let mut forget = false;
    let mut cancel = false;
    let (mut only_changes, mut only_code, mut reindex, mut status_flag) =
        (false, false, false, false);
    let mut n_given: Option<u64> = None;
    let (mut full, mut now, mut verify, mut global) = (false, false, false, false);
    let (mut once, mut wait, mut recheck) = (false, false, false);
    let (mut cursor_flag, mut print_permissions) = (false, false);
    let mut positional: Vec<String> = Vec::new();
    let mut passthrough: Vec<String> = Vec::new();
    let mut iter = args.iter();
    let value = |iter: &mut std::slice::Iter<'_, String>, flag: &str| {
        iter.next().cloned().ok_or_else(|| {
            tr!(
                es: "{flag} necesita un valor",
                en: "{flag} needs a value")
        })
    };
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                passthrough = iter.by_ref().cloned().collect();
            }
            "--json" => json = true,
            "--hash" => trust_hash = Some(value(&mut iter, "--hash")?),
            "--always" => trust_always = true,
            "--revoke" => trust_revoke = true,
            "--help" | "-h" => help_flag = true,
            "--version" => version_flag = true,
            "--home" => home = Some(value(&mut iter, "--home")?),
            "--server" => server = Some(value(&mut iter, "--server")?),
            "--project" => project = Some(value(&mut iter, "--project")?),
            "--agent" => agent = Some(value(&mut iter, "--agent")?),
            "--model" => model = Some(value(&mut iter, "--model")?),
            "--human" => human_flag = Some(value(&mut iter, "--human")?),
            "--responsible" => responsible_flag = Some(value(&mut iter, "--responsible")?),
            "--responsible-kind" => {
                responsible_kind_flag = Some(value(&mut iter, "--responsible-kind")?)
            }
            "--author" => author_flag = Some(value(&mut iter, "--author")?),
            "--trunk" => trunk_flag = Some(value(&mut iter, "--trunk")?),
            "--link" => link_flag = Some(value(&mut iter, "--link")?),
            "--before" => extra.before = Some(value(&mut iter, "--before")?),
            "--after" => extra.after = Some(value(&mut iter, "--after")?),
            "--from" => extra.from = Some(value(&mut iter, "--from")?),
            "--to" => extra.to = Some(value(&mut iter, "--to")?),
            "--order" => extra.order = Some(value(&mut iter, "--order")?),
            "--task" => {
                let v = value(&mut iter, "--task")?;
                cur_group.task = Some(v.clone());
                task_cli = Some(v.clone());
                extra.task = Some(v);
            }
            "--paths" => {
                while let Some(next) = iter.clone().next()
                    && !next.starts_with("--")
                    && next.as_str() != "-h"
                {
                    let path = iter.next().cloned().unwrap_or_default();
                    land_paths.push(path.clone());
                    cur_group.paths.push(path);
                }
                if cur_group.paths.is_empty() {
                    return Err(msg!(es: "--paths necesita al menos una ruta", en: "--paths needs at least one path").get().into());
                }
            }
            "--replace" => replace.push(value(&mut iter, "--replace")?),
            "--motive" => cur_group.motive = Some(value(&mut iter, "--motive")?),
            "--then" => groups.push(std::mem::take(&mut cur_group)),
            "--folder" => folder_flag = Some(value(&mut iter, "--folder")?),
            "--folder-path" => folder_path = Some(value(&mut iter, "--folder-path")?),
            "--as" => {
                // `land --mine --as <agent path>` and `copy <from> --as <new project>` share the flag.
                let v = value(&mut iter, "--as")?;
                derive_flags.set_to(v.clone());
                as_flag = Some(v);
            }
            "--with-shared" => with_shared_flag = true,
            "--review" => review_flag = true,
            "--review-reason" => {
                review_reason_flag = Some(value(&mut iter, "--review-reason")?);
                review_flag = true;
            }
            "--until" => extra.until = Some(value(&mut iter, "--until")?),
            "--text" => extra.text = Some(value(&mut iter, "--text")?),
            "--count" => extra.count = true,
            "--with-markers" => extra.with_markers = true,
            "--detail" => detail_flag = true,
            "--sync" => sync_flag = true,
            "--fixed" => mark_flags.fixed = true,
            "--moving" => mark_flags.moving = true,
            "--allow-protected" => mark_flags.allow_protected = true,
            "--markers" => markers_flag = Some(value(&mut iter, "--markers")?),
            "--inline" => inline_flag = true,
            flag @ ("--offset" | "--length") => {
                let v = value(&mut iter, flag)?.parse::<u64>().map_err(|_| {
                    tr!(
                        es: "{flag} necesita un número de bytes",
                        en: "{flag} needs a number of bytes")
                })?;
                if flag == "--offset" {
                    offset_flag = Some(v);
                } else {
                    length_flag = Some(v);
                }
                inline_flag = true;
            }
            "--follow" if positional.first().is_some_and(|c| c == "main") => {
                main_follow = Some(match value(&mut iter, "--follow")?.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return Err(MAIN_USAGE.get().into()),
                });
            }
            "--follow" => follow_flag = true,
            "--guard" if positional.first().is_some_and(|c| c == "main") => {
                main_guard = Some(match value(&mut iter, "--guard")?.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return Err(MAIN_USAGE.get().into()),
                });
            }
            "--forget" if positional.first().is_some_and(|c| c == "main") => main_forget = true,
            "--wait-ms" => {
                wait_ms_flag = Some(
                    value(&mut iter, "--wait-ms")?
                        .parse()
                        .map_err(|_| msg!(es: "--wait-ms necesita un número de milisegundos", en: "--wait-ms needs a number of milliseconds").get().to_string())?,
                );
            }
            "--no-autostart" => no_autostart = true,
            "--template" => template = true,
            "--allow-mass-delete" => allow_mass_delete = true,
            "--retry-resolver" => retry_resolver = true,
            "--mine" => mine = true,
            "--theirs" => theirs = true,
            "-n" => {
                limit = value(&mut iter, "-n")?.parse().map_err(|_| {
                    msg!(es: "-n necesita un número", en: "-n needs a number")
                        .get()
                        .to_string()
                })?;
                n_given = Some(limit);
            }
            "--changes" => only_changes = true,
            "--code" => only_code = true,
            "--reindex" => reindex = true,
            "--status" => status_flag = true,
            "--green" => green = true,
            flag if flag.starts_with("--green=") => {
                green = true;
                let level = flag.trim_start_matches("--green=");
                if !matches!(level, "full" | "fast" | "any") {
                    return Err(tr!(
                        es: "{flag} no existe: usa --green (lo que pide el proyecto), --green=full o --green=fast (también el verde rápido)",
                        en: "{flag} does not exist: use --green (what the project asks for), --green=full or --green=fast (also fast green)"
                    ));
                }
                green_level = Some(if level == "full" { "full" } else { "fast" }.to_string());
            }
            "--dry-run" => dry_run = true,
            "--include-private" => include_private = true,
            "--skip-export-scan" => skip_export_scan = true,
            "--queue-timeout" => {
                queue_timeout =
                    Some(value(&mut iter, "--queue-timeout")?.parse().map_err(|_| {
                        msg!(es: "--queue-timeout necesita un número de segundos", en: "--queue-timeout needs a number of seconds").get().to_string()
                    })?);
            }
            "--repack" => repack_flag = true,
            "--verify-blobs" => verify_flag = true,
            "--max-depth" => {
                max_depth_flag = Some(value(&mut iter, "--max-depth")?.parse().map_err(|_| {
                    msg!(es: "--max-depth necesita un número", en: "--max-depth needs a number")
                        .get()
                        .to_string()
                })?);
            }
            "--push" => push_remote = Some(value(&mut iter, "--push")?),
            "--history" => history_flag = true,
            "--include-secrets" => include_secrets = true,
            "--new" => push_new = true,
            "--informe" => {
                report = Some(value(&mut iter, "--informe")?);
                confirm_given = true;
            }
            "--confirm" => {
                confirm = Some(value(&mut iter, "--confirm")?);
                confirm_given = true;
            }
            "--check-tip" => check_tip = true,
            "--allow-tip-omissions" => allow_tip_omissions = true,
            "--when" if positional.first().is_some_and(|c| c == "git") => {
                when_flag = Some(value(&mut iter, "--when")?)
            }
            "--branch" => branch_flag = Some(value(&mut iter, "--branch")?),
            "--notes-file" => notes_file = Some(value(&mut iter, "--notes-file")?),
            "--notes" => {
                let v = value(&mut iter, "--notes")?;
                if v != "-" {
                    return Err(msg!(es: "--notes solo acepta - (entrada estándar); para un archivo usa --notes-file <ruta>", en: "--notes only accepts - (standard input); for a file use --notes-file <path>").get().into());
                }
                notes_file = Some(v);
            }
            flag @ ("--follows" | "--fixes" | "--relates") => {
                let v = value(&mut iter, flag)?;
                let n = v.trim_start_matches('@').parse::<u64>().map_err(|_| {
                    tr!(
                        es: "{flag} necesita un cambio, por ejemplo {flag} @12",
                        en: "{flag} needs a change, for example {flag} @12")
                })?;
                links.push((flag.trim_start_matches("--").to_string(), n));
            }
            "--kind" => kind = Some(value(&mut iter, "--kind")?),
            "--resolve" => resolve_note = Some(value(&mut iter, "--resolve")?),
            "--path" => {
                return Err(msg!(es: "--path ya no existe: jig log <ruta>", en: "--path is gone: jig log <path>").get().into());
            }
            "--since" => since = Some(value(&mut iter, "--since")?),
            "--dismiss" => dismiss = Some(value(&mut iter, "--dismiss")?),
            "--accept-rules" => accept_rules = Some(value(&mut iter, "--accept-rules")?),
            "--reason" => {
                let text = value(&mut iter, "--reason")?;
                trunk_flags.reason = Some(text.clone());
                reason_flag = Some(text);
            }
            "--forget-receipts" => forget = true,
            "--cancel" => cancel = true,
            "--full" => full = true,
            "--diff" => diff_flag = true,
            "--base" => base_flag = true,
            "--no-photo" => no_photo = true,
            "--discard" => discard_flag = true,
            "--drop-pending" => drop_pending_flag = true,
            "--release" => release_flag = true,
            "--stat" => stat_flag = true,
            "--now" => now = true,
            "--verify" => verify = true,
            "--global" => global = true,
            "--cursor" => cursor_flag = true,
            "--print-permissions" => print_permissions = true,
            "--prepare" => prepare_flag = true,
            "--grown" => grown_flag = true,
            "--once" => once = true,
            "--recheck" => recheck = true,
            "--wait" => wait = true,
            flag if approval_flags.accept(flag, &mut iter)? => {}
            flag if derive_flags.accept(flag, &mut iter)? => {}
            flag if trunk_flags.accept(flag, &mut iter)? => {}
            flag if ops_flags.accept(flag, &mut iter)? => {}
            flag if disco_flags.accept(flag, &mut iter)? => {}
            flag if metrics_flags.accept(flag, &mut iter)? => {}
            flag if flag.starts_with("--") => {
                if let Some(refused) = glued_options(args, flag) {
                    return Err(refused);
                }
                return Err(tr!(
                es: "opción desconocida: {flag}",
                en: "unknown option: {flag}"));
            }
            _ => positional.push(arg.clone()),
        }
    }
    let mut positional = positional.into_iter();
    let name = positional.next();
    let rest: Vec<String> = positional.collect();
    // `--help` wins over whatever else the line says of a command that exists.
    let asked_help = name
        .as_deref()
        .filter(|n| help_flag && crate::help::command(n).is_some());
    let command = match name.as_deref() {
        _ if asked_help.is_some() => Command::Help {
            topic: asked_help.map(str::to_string),
        },
        None if version_flag && !help_flag => Command::Version,
        None => Command::Help { topic: None },
        Some(_) if version_flag => return Err(msg!(es: "uso: jig --version (va solo)", en: "usage: jig --version (on its own)").get().into()),
        Some("version") => no_args(&rest, Command::Version, "version")?,
        Some("config") => {
            let usage = msg!(es: "uso: jig config lang [en|es] | jig config auto-photos [on|off]", en: "usage: jig config lang [en|es] | jig config auto-photos [on|off]").get();
            match rest.as_slice() {
                [key] if key == "auto-photos" => Command::AutoPhotos { on: None },
                [key, value] if key == "auto-photos" && matches!(value.as_str(), "on" | "off") => {
                    Command::AutoPhotos {
                        on: Some(value == "on"),
                    }
                }
                [key] if key == "lang" => Command::Config { lang: None },
                [key, value] if key == "lang" => Command::Config {
                    lang: Some(jig_types::lang::Lang::parse(value).ok_or(usage)?),
                },
                _ => return Err(usage.into()),
            }
        }
        Some("init") => match rest.as_slice() {
            [] => Command::Init {
                dir: None,
                template,
            },
            [dir] => Command::Init {
                dir: Some(dir.clone()),
                template,
            },
            _ => return Err(msg!(es: "uso: jig init [<carpeta>] [--project <nombre>] [--template]", en: "usage: jig init [<folder>] [--project <name>] [--template]").get().into()),
        },
        Some("update") => no_args(
            &rest,
            Command::Update {
                check: ops_flags.wants_check(),
            },
            "update [--check] [--json]",
        )?,
        Some("open") => match rest.as_slice() {
            [] => Command::Open {
                target: None,
                editor: only_code,
            },
            [target] => Command::Open {
                target: Some(target.clone()),
                editor: only_code,
            },
            _ => return Err(msg!(es: "uso: jig open [<carpeta o tarea>] [--code]", en: "usage: jig open [<folder or task>] [--code]").get().into()),
        },
        Some("help") => Command::Help {
            topic: rest.first().cloned(),
        },
        Some("import") => match rest.as_slice() {
            [dir] => Command::Import {
                dir: dir.clone(),
                template,
            },
            _ => return Err(msg!(es: "uso: jig import <carpeta> --project <nombre> [--template]", en: "usage: jig import <folder> --project <name> [--template]").get().into()),
        },
        Some("start") => {
            if rest.is_empty() {
                return Err(msg!(es: "uso: jig start \"tarea\"", en: "usage: jig start \"task\"").get().into());
            }
            Command::Start {
                task: rest.join(" "),
                link: link_flag.take(),
            }
        }
        Some("status") => no_args(&rest, Command::Status, "status")?,
        Some("projects") => no_args(&rest, Command::Projects, "projects")?,
        Some("sync") => no_args(&rest, Command::Sync, "sync")?,
        Some("watch") => no_args(&rest, Command::Watch, "watch")?,
        Some("split") => {
            if !rest.is_empty() {
                return Err(SPLIT_USAGE.get().into());
            }
            if cur_group != SplitGroupArg::default() {
                groups.push(std::mem::take(&mut cur_group));
            }
            if groups.is_empty()
                || groups
                    .iter()
                    .any(|g| g.paths.is_empty() || g.motive.as_deref().is_none_or(str::is_empty))
            {
                return Err(SPLIT_USAGE.get().into());
            }
            Command::Split {
                groups,
                dry_run,
            }
        }
        Some("adopt") => match rest.as_slice() {
            [child] => Command::Adopt {
                child: child.clone(),
            },
            _ => return Err(msg!(es: "uso: jig adopt <carpeta-hija>  (jig status lista las hijas)", en: "usage: jig adopt <child-folder>  (jig status lists the children)").get().into()),
        },
        Some("photos") => no_args(&rest, Command::Photos, "photos")?,
        Some("release") => match rest.as_slice() {
            [] => Command::Release { folder: None },
            [folder] if folder_flag.is_none() => Command::Release {
                folder: Some(folder.clone()),
            },
            _ => return Err(msg!(es: "uso: jig release [<carpeta>]  (una: su identificador o su ruta)", en: "usage: jig release [<folder>]  (one: its id or its path)").get().into()),
        },
        Some("runner") => match rest.as_slice() {
            [verb, issuer, id] if verb == "revoke" && !issuer.is_empty() => Command::RunnerRevoke {
                issuer: issuer.clone(),
                id: id.clone(),
            },
            [verb, issuer, id] if verb == "allow" || verb == "deny" => Command::RunnerAllow {
                issuer: issuer.clone(),
                id: id.clone(),
                remove: verb == "deny",
            },
            _ => return Err(msg!(es: "uso: jig runner allow|deny <iss-url> <id del runner> · jig runner revoke <iss-url> <sub>", en: "usage: jig runner allow|deny <iss-url> <runner id> · jig runner revoke <iss-url> <sub>").get().into()),
        },
        Some("trust") => {
            if trust_revoke && (trust_always || trust_hash.is_some()) {
                return Err(msg!(es: "uso: jig trust [--hash <huella> | --always | --revoke]", en: "usage: jig trust [--hash <hash> | --always | --revoke]").get().into());
            }
            let trust = Command::Trust {
                hash: trust_hash,
                always: trust_always,
                revoke: trust_revoke,
            };
            no_args(&rest, trust, "trust")?
        }
        Some("folders") => no_args(&rest, Command::Folders, "folders")?,
        Some("main") => match (rest.as_slice(), main_follow, main_forget) {
            ([], follow, forget)
                if u8::from(follow.is_some())
                    + u8::from(main_guard.is_some())
                    + u8::from(forget)
                    <= 1 =>
            {
                Command::Main {
                    dir: None,
                    follow,
                    guard: main_guard,
                    forget,
                }
            }
            ([dir], None, false) if main_guard.is_none() => Command::Main {
                dir: Some(dir.clone()),
                follow: None,
                guard: None,
                forget: false,
            },
            _ => return Err(MAIN_USAGE.get().into()),
        },
        Some("board") => no_args(&rest, Command::Board, "board")?,
        Some("test") => {
            if !rest.is_empty() {
                return Err(msg!(es: "uso: jig test [--full] [-- comando]", en: "usage: jig test [--full] [-- command]").get().into());
            }
            Command::Test {
                command: passthrough,
                full,
            }
        }
        Some("land") => {
            if rest.is_empty() {
                return Err(msg!(es: "uso: jig land \"motivo\" (el motivo es obligatorio)", en: "usage: jig land \"reason\" (the reason is required)").get().into());
            }
            Command::Land {
                motive: rest.join(" "),
                allow_mass_delete,
                retry_resolver,
                notes_file,
                links,
                release: release_flag,
            }
        }
        Some("resolve") if !rest.is_empty() && !(mine && theirs) => {
            let mut paths: Vec<String> = Vec::new();
            for path in &rest {
                if !paths.contains(path) {
                    paths.push(path.clone());
                }
            }
            Command::Resolve {
                paths,
                take: if mine {
                    "mine"
                } else if theirs {
                    "theirs"
                } else {
                    "edited"
                },
            }
        }
        Some("resolve") => {
            return Err(msg!(es: "uso: jig resolve <ruta>...  (cierra el archivo ya editado)  ·  jig resolve <ruta>... --theirs|--mine (descarta una de las dos versiones)", en: "usage: jig resolve <path>...  (closes the file you edited)  ·  jig resolve <path>... --theirs|--mine (discards one of the two versions)").get().into());
        }
        Some("undo") => match rest.as_slice() {
            [photo, paths @ ..] => Command::Undo {
                paths: paths.iter().map(|p| p.to_string()).collect(),
                photo: photo.trim_start_matches('#').parse().map_err(|_| {
                    msg!(es: "uso: jig undo <número de foto> [<ruta>...] (jig photos las lista)", en: "usage: jig undo <snapshot number> [<path>...] (jig photos lists them)").get().to_string()
                })?,
            },
            _ => return Err(msg!(es: "uso: jig undo <número de foto> [<ruta>...] (jig photos las lista)", en: "usage: jig undo <snapshot number> [<path>...] (jig photos lists them)").get().into()),
        },
        Some("discard") => {
            let all = approval_flags.all();
            if all != rest.is_empty() {
                return Err(msg!(es: "uso: jig discard <ruta>...  ·  jig discard --all  (devuelve a tu base; rutas relativas a la raíz de la carpeta)", en: "usage: jig discard <path>...  ·  jig discard --all  (puts back to your base; paths relative to the folder root)").get().into());
            }
            Command::Discard {
                paths: rest.clone(),
                all,
            }
        }
        Some("mark") => Command::Mark(crate::mark_cmd::parse(&rest, &mark_flags)?),
        Some("log") => {
            extra.human = human_flag.clone();
            extra.responsible = responsible_flag.clone();
            extra.kind = kind.clone();
            // `jig log @v1.4..@v1.5`, `@v1.4..` or `..@v1.5`: a range of the trunk, markers included.
            // What is not a range is the path.
            const LOG_USAGE: Text = msg!(es: "uso: jig log [@A..@B | @A.. | ..@B] [ruta] [filtros] (@A y @B son @N o marcadores)", en: "usage: jig log [@A..@B | @A.. | ..@B] [path] [filters] (@A and @B are @N or markers)");
            let mut args = rest.as_slice();
            let end = |t: &str| t.is_empty() || tx_token(t);
            // A path may hold `..` too; a trunk before the `@` may hold `/`.
            if let [range, others @ ..] = args
                && let Some((a, b)) = range.split_once("..")
                && (!range.contains('/') || (end(a) && end(b)))
            {
                if !end(a) || !end(b) || (a.is_empty() && b.is_empty()) {
                    return Err(LOG_USAGE.get().into());
                }
                if !a.is_empty() {
                    extra.from = Some(a.to_string());
                }
                if !b.is_empty() {
                    extra.to = Some(b.to_string());
                }
                args = others;
            }
            let path = match args {
                [] => None,
                // `dir/` is how a shell completes a folder: the trailing slash says nothing more.
                [path] if !path.starts_with('@') && !tx_token(path) => {
                    let dir = path.trim_end_matches('/');
                    Some(if dir.is_empty() { path } else { dir }.to_string())
                }
                _ => return Err(LOG_USAGE.get().into()),
            };
            Command::Log {
                limit,
                path,
                agent: agent.take(),
                since,
                extra,
            }
        }
        Some("events") => {
            let after = match extra.after.as_deref() {
                None => None,
                Some("now" | "tip") => None,
                Some(n) => Some(
                    n.trim_start_matches('@')
                        .parse::<u64>()
                        .map_err(|_| msg!(es: "--after necesita el número del último evento visto (o now)", en: "--after needs the number of the last event seen (or now)").get().to_string())?,
                ),
            };
            Command::Events {
                after,
                limit: n_given,
                wait_ms: wait_ms_flag,
                follow: follow_flag,
            }
        }
        Some("blame") => match rest.as_slice() {
            [path] => Command::Blame {
                tx: None,
                path: path.clone(),
                follow: follow_flag,
            },
            [tx, path] if tx_token(tx) => Command::Blame {
                tx: Some(tx.clone()),
                path: path.clone(),
                follow: follow_flag,
            },
            _ => return Err(msg!(es: "uso: jig blame [@N] <ruta> [--follow]", en: "usage: jig blame [@N] <path> [--follow]").get().into()),
        },
        Some("queue") => no_args(&rest, Command::Queue, "queue")?,
        Some("tests") => match rest.as_slice() {
            [] => Command::Tests { tx: None, detail: detail_flag },
            [tx] if tx_token(tx) => Command::Tests { tx: Some(tx.clone()), detail: detail_flag },
            _ => return Err(msg!(es: "uso: jig tests [@N] [--detail]", en: "usage: jig tests [@N] [--detail]").get().into()),
        },
        Some("runs") => {
            let before = match extra.before.as_deref() {
                None => None,
                Some(n) => Some(
                    n.parse::<u64>()
                        .map_err(|_| msg!(es: "--before necesita el número de una corrida (run_id)", en: "--before needs the number of a run (run_id)").get().to_string())?,
                ),
            };
            no_args(&rest, Command::Runs { before, limit: n_given }, "runs")?
        }
        Some("zones") => match rest.as_slice() {
            [] => Command::Zones { path: None },
            [path] => Command::Zones { path: Some(path.clone()) },
            _ => return Err(msg!(es: "uso: jig zones [<ruta>]", en: "usage: jig zones [<path>]").get().into()),
        },
        Some("diff") => diff_command(
            &rest,
            stat_flag,
            approval_flags.all(),
            msg!(es: "uso: jig diff [@N | @A..@B | @A..] [ruta...] [--stat | --all]  (sin @N: tu borrador contra su base)", en: "usage: jig diff [@N | @A..@B | @A..] [path...] [--stat | --all]  (without @N: your draft against its base)").get(),
        )?,
        Some("show") if diff_flag && json && rest.first().is_some_and(|t| tx_token(t)) && !rest.iter().skip(1).any(|p| misplaced_tx(p)) => {
            if stat_flag && approval_flags.all() {
                return Err(msg!(es: "--stat y --all se excluyen: --stat es solo el resumen, --all todo el texto", en: "--stat and --all exclude each other: --stat is only the summary, --all the whole text").get().into());
            }
            Command::ShowDiff {
                tx: rest[0].clone(),
                paths: rest[1..].to_vec(),
                stat: stat_flag,
                all: approval_flags.all(),
            }
        }
        Some("show") if diff_flag => diff_command(
            &rest,
            stat_flag,
            approval_flags.all(),
            msg!(es: "uso: jig show @N --diff [ruta...]", en: "usage: jig show @N --diff [path...]").get(),
        )?,
        Some("show") => match rest.as_slice() {
            [] => Command::Show { tx: None, full },
            [tx] if tx_token(tx) => Command::Show {
                tx: Some(tx.clone()),
                full,
            },
            _ => return Err(msg!(es: "uso: jig show [@N] [--full]", en: "usage: jig show [@N] [--full]").get().into()),
        },
        Some("note") => match rest.as_slice() {
            [tx, text @ ..]
                if tx_token(tx)
                    && (resolve_note.is_some() || notes_file.is_some() || !text.is_empty()) =>
            {
                Command::Note {
                    tx: tx.clone(),
                    text: (!text.is_empty()).then(|| text.join(" ")),
                    kind: kind.unwrap_or_else(|| "info".into()),
                    notes_file,
                    resolve: resolve_note,
                }
            }
            _ => {
                return Err(
                    msg!(es: "uso: jig note @N \"texto\" [--kind review-ok|review-concern|info] [--notes-file F]  ·  jig note @N --resolve N3", en: "usage: jig note @N \"text\" [--kind review-ok|review-concern|info] [--notes-file F]  ·  jig note @N --resolve N3").get()
                        .into(),
                );
            }
        },
        Some("why") => match rest.as_slice() {
            [target] => Command::Why {
                target: target.clone(),
            },
            _ => return Err(msg!(es: "uso: jig why <ruta>[:línea]", en: "usage: jig why <path>[:line]").get().into()),
        },
        Some("search") => {
            // What follows `--` is the question, even when it looks like an option.
            let query = [rest, passthrough].concat().join(" ");
            if only_changes && only_code {
                return Err(msg!(es: "uso: jig search \"pregunta\" [--changes|--code]: elige una de las dos", en: "usage: jig search \"question\" [--changes|--code]: pick one of the two").get().into());
            }
            if query.trim().is_empty() && !reindex && !status_flag {
                return Err(msg!(es: "uso: jig search \"pregunta\" [--changes|--code] [-n N] [--json]  ·  jig search --status  ·  jig search --reindex", en: "usage: jig search \"question\" [--changes|--code] [-n N] [--json]  ·  jig search --status  ·  jig search --reindex").get().into());
            }
            Command::Search {
                query,
                mode: if only_changes {
                    "changes"
                } else if only_code {
                    "code"
                } else {
                    "both"
                },
                n: n_given,
                reindex,
            }
        }
        Some("hook") => match rest.as_slice() {
            [event] => Command::Hook {
                event: event.clone(),
            },
            _ => return Err(HOOK_USAGE.get().into()),
        },
        Some("agent-kit") => match rest.as_slice() {
            [a] if (a == "install" && !(global && (cursor_flag || print_permissions)))
                || (a == "uninstall" && !(cursor_flag || print_permissions))
                || (a == "show" && !(global || cursor_flag || print_permissions)) =>
            {
                Command::AgentKit {
                    action: a.clone(),
                    global,
                    cursor: cursor_flag,
                    print_permissions,
                }
            }
            _ => {
                return Err(msg!(es: "uso: jig agent-kit install [--global | --cursor | --print-permissions] | uninstall [--global] | show", en: "usage: jig agent-kit install [--global | --cursor | --print-permissions] | uninstall [--global] | show").get().into());
            }
        },
        Some("cat") if base_flag => match rest.as_slice() {
            [path] if !inline_flag => Command::CatBase { path: path.clone() },
            _ => return Err(msg!(es: "uso: jig cat --base <ruta>", en: "usage: jig cat --base <path>").get().into()),
        },
        Some("cat") if inline_flag => match rest.as_slice() {
            [path] => Command::CatInline {
                tx: None,
                path: path.clone(),
                offset: offset_flag,
                length: length_flag,
            },
            [tx, path] if tx_token(tx) => Command::CatInline {
                tx: Some(tx.clone()),
                path: path.clone(),
                offset: offset_flag,
                length: length_flag,
            },
            _ => return Err(msg!(es: "uso: jig cat [@N] <ruta> --inline [--offset N] [--length N]", en: "usage: jig cat [@N] <path> --inline [--offset N] [--length N]").get().into()),
        },
        Some("tree") => match rest.as_slice() {
            [] => Command::Tree { tx: None, path: None },
            [tx] if tx_token(tx) => Command::Tree { tx: Some(tx.clone()), path: None },
            [path] => Command::Tree { tx: None, path: Some(path.clone()) },
            [tx, path] if tx_token(tx) => Command::Tree {
                tx: Some(tx.clone()),
                path: Some(path.clone()),
            },
            _ => return Err(msg!(es: "uso: jig tree [@N] [<carpeta>]", en: "usage: jig tree [@N] [<folder>]").get().into()),
        },
        Some("cat") => match rest.as_slice() {
            [path] => Command::Cat {
                tx: None,
                path: path.clone(),
            },
            [tx, path] if tx_token(tx) => Command::Cat {
                tx: Some(tx.clone()),
                path: path.clone(),
            },
            _ => return Err(msg!(es: "uso: jig cat [@N] <ruta>", en: "usage: jig cat [@N] <path>").get().into()),
        },
        Some("export") => match rest.as_slice() {
            [_] | [_, _] if verify && !green => {
                return Err(
                    msg!(es: "--verify va con --green: jig export --green --verify <carpeta>", en: "--verify goes with --green: jig export --green --verify <folder>").get().into(),
                );
            }
            [dest] => Command::Export {
                tx: None,
                dest: dest.clone(),
                green,
                level: green_level,
                verify,
            },
            [tx, dest] if tx_token(tx) && !green => Command::Export {
                tx: Some(tx.clone()),
                dest: dest.clone(),
                green,
                level: None,
                verify,
            },
            _ => return Err(msg!(es: "uso: jig export [@N | --green] <carpeta destino>", en: "usage: jig export [@N | --green] <destination folder>").get().into()),
        },
        Some("push") => {
            let target = match rest.as_slice() {
                [] => None,
                [url, dest] => Some((url.clone(), dest.clone())),
                _ => return Err(msg!(es: "uso: jig push [<url> <destino>] [--new] [--dry-run | --check-tip | --confirm <id>] [--allow-tip-omissions]", en: "usage: jig push [<url> <destination>] [--new] [--dry-run | --check-tip | --confirm <id>] [--allow-tip-omissions]").get().into()),
            };
            Command::Push {
                target,
                new: push_new,
                check_tip,
                allow_tip_omissions,
                confirm,
                report,
            }
        }
        Some("git") => {
            const USO: Text = msg!(es: "uso: jig git export [@N | --green[=full|fast]] [--push <remoto>] [--markers all] <carpeta del repositorio>\n     jig git import [--history] [--branch <rama>] <repositorio> --project <nombre>\n     jig git upload [--branch <rama>] [--allow-mass-delete] [--dry-run [--json]] <repositorio local> --project <nombre>\n     jig git pull <remoto> [--branch <rama>] [--dry-run]\n     jig git mirror set <remoto> [--when land|green] [--branch <rama>] (solo una persona, en su terminal) · jig git mirror off|status|run", en: "usage: jig git export [@N | --green[=full|fast]] [--push <remote>] [--markers all] <repository folder>\n     jig git import [--history] [--branch <branch>] <repository> --project <name>\n     jig git upload [--branch <branch>] [--allow-mass-delete] [--dry-run [--json]] <local repository> --project <name>\n     jig git pull <remote> [--branch <branch>] [--dry-run]\n     jig git mirror set <remote> [--when land|green] [--branch <branch>] (only a person, in their terminal) · jig git mirror off|status|run");
            let setting = matches!(rest.as_slice(), [a, b, _] if a == "mirror" && b == "set");
            if when_flag.is_some() && !setting {
                return Err(msg!(es: "--when solo va con jig git mirror set", en: "--when only goes with jig git mirror set").get().into());
            }
            if dry_run && rest.first().is_some_and(|c| c == "mirror") {
                return Err(msg!(es: "jig git mirror no tiene --dry-run", en: "jig git mirror has no --dry-run").get().into());
            }
            match rest.as_slice() {
                [sub, remote] if sub == "pull" => Command::GitPull {
                    remote: remote.clone(),
                    branch: branch_flag,
                },
                [sub, verb, remote] if sub == "mirror" && verb == "set" => Command::GitMirrorSet {
                    remote: remote.clone(),
                    when: when_flag,
                    branch: branch_flag,
                },
                [sub, verb] if sub == "mirror" && verb == "off" => Command::GitMirrorOff,
                [sub, verb] if sub == "mirror" && verb == "status" => Command::GitMirrorStatus,
                [sub, verb] if sub == "mirror" && verb == "run" => Command::GitMirrorRun,
                [sub] if sub == "mirror" => Command::GitMirror { sync: sync_flag },
                [sub] if sub == "index" => Command::GitIndex {
                    from: extra.from.clone(),
                    to: extra.to.clone(),
                },
                [sub, repo] if sub == "upload" => Command::GitUpload {
                    repo: repo.clone(),
                    branch: branch_flag,
                    allow_mass_delete,
                    include_secrets,
                },
                [sub, repo] if sub == "import" => Command::GitImport {
                    repo: repo.clone(),
                    branch: branch_flag,
                    history: history_flag,
                    include_secrets,
                },
                [sub, dest] if sub == "export" => Command::GitExport {
                    tx: None,
                    dest: dest.clone(),
                    green,
                    level: green_level,
                    push: push_remote,
                    markers: markers_flag,
                },
                [sub, tx, dest] if sub == "export" && tx_token(tx) && !green => {
                    Command::GitExport {
                        tx: Some(tx.clone()),
                        dest: dest.clone(),
                        green,
                        level: None,
                        push: push_remote,
                        markers: markers_flag,
                    }
                }
                _ => return Err(USO.get().into()),
            }
        }
        Some("verify") if cancel => {
            if now || full || wait || forget || dismiss.is_some() {
                return Err(msg!(es: "uso: jig verify --cancel (va solo)", en: "usage: jig verify --cancel (on its own)").get().into());
            }
            no_args(&rest, Command::VerifyCancel, "verify --cancel")?
        }
        Some("verify") if accept_rules.is_some() => {
            let usage = msg!(es: "uso: jig verify --accept-rules @N --reason \"motivo\" (solo una persona, en su terminal)", en: "usage: jig verify --accept-rules @N --reason \"reason\" (only a person, in their terminal)").get();
            let tx = accept_rules
                .as_deref()
                .and_then(|n| n.trim_start_matches('@').parse::<u64>().ok());
            let reason = trunk_flags.reason.clone().unwrap_or_default();
            let alone = !now && !forget && dismiss.is_none() && rest.is_empty();
            match tx {
                Some(tx) if alone && !reason.trim().is_empty() => {
                    Command::VerifyAccept { tx, reason }
                }
                _ => return Err(usage.into()),
            }
        }
        Some("verify") if forget => match rest.as_slice() {
            [] if dismiss.is_none() && !now => Command::VerifyForget { tx: None },
            [tx] if tx_token(tx) && dismiss.is_none() && !now => Command::VerifyForget {
                tx: Some(tx.clone()),
            },
            _ => return Err(msg!(es: "uso: jig verify --forget-receipts [@N]", en: "usage: jig verify --forget-receipts [@N]").get().into()),
        },
        Some("verify") => match dismiss {
            Some(n) if n.starts_with('@') => {
                let usage = msg!(es: "uso: jig verify --dismiss @N \"motivo\" (cierra la sospecha sobre ese cambio)", en: "usage: jig verify --dismiss @N \"reason\" (closes the suspicion on that change)").get();
                let tx = n[1..].parse::<u64>().map_err(|_| usage.to_string())?;
                let reason = rest.join(" ");
                if now || reason.trim().is_empty() {
                    return Err(usage.into());
                }
                Command::VerifyDismissHeld { tx, reason }
            }
            Some(n) => {
                let incident = n
                    .trim_start_matches('#')
                    .parse::<u64>()
                    .map_err(|_| msg!(es: "uso: jig verify --dismiss <n> \"motivo\" (n es el número del incidente)", en: "usage: jig verify --dismiss <n> \"reason\" (n is the number of the incident)").get().to_string())?;
                let reason = rest.join(" ");
                if now || reason.trim().is_empty() {
                    return Err(msg!(es: "uso: jig verify --dismiss <n> \"motivo\" (el motivo es obligatorio)", en: "usage: jig verify --dismiss <n> \"reason\" (the reason is required)").get().into());
                }
                Command::VerifyDismiss { incident, reason }
            }
            None if (full || wait) && !now => {
                return Err(msg!(es: "--full y --wait van con --now: jig verify --now [--full] [--wait]", en: "--full and --wait go with --now: jig verify --now [--full] [--wait]").get().into());
            }
            None => no_args(
                &rest,
                Command::Verify { now, full, wait },
                msg!(es: "verify [--now [--full] [--wait] | --dismiss <n> \"motivo\"]", en: "verify [--now [--full] [--wait] | --dismiss <n> \"reason\"]").get(),
            )?,
        },
        Some("reapply") => match rest.as_slice() {
            [tx] if tx_token(tx) => Command::Reapply { tx: tx.clone() },
            _ => return Err(msg!(es: "uso: jig reapply @N (un cambio que fue revertido)", en: "usage: jig reapply @N (a change that was reverted)").get().into()),
        },
        Some("remove") => {
            if rest.is_empty() || !rest.iter().all(|t| tx_token(t) || range_token(t)) {
                return Err(msg!(es: "uso: jig remove @N [@M | @A..@B]... [--prepare [--grown]] [--all]", en: "usage: jig remove @N [@M | @A..@B]... [--prepare [--grown]] [--all]").get().into());
            }
            Command::Remove {
                changes: rest.clone(),
                prepare: prepare_flag,
                grown: grown_flag,
                all: approval_flags.all(),
            }
        }
        Some("revert") => match rest.as_slice() {
            [tx] if tx_token(tx) => Command::Revert {
                tx: tx.clone(),
                reason: reason_flag,
                allow_mass_delete,
            },
            _ => return Err(msg!(es: "uso: jig revert @N --reason \"motivo\" [--dry-run]", en: "usage: jig revert @N --reason \"reason\" [--dry-run]").get().into()),
        },
        Some("repair") => match rest.as_slice() {
            [_] if recheck && once => {
                return Err(
                    msg!(es: "jig repair @N --recheck no lleva --once: no llama a ningún modelo, solo vuelve a comprobar el resultado conservado", en: "jig repair @N --recheck does not take --once: it calls no model, it only checks the kept result again").get().into(),
                );
            }
            [tx] if tx_token(tx) => Command::Repair {
                tx: tx.clone(),
                once,
                recheck,
                wait,
            },
            _ => {
                return Err(
                    msg!(es: "uso: jig repair @N [--once | --recheck] [--wait] (un cambio que el verificador revirtió; --once lo intenta aunque [repair] esté apagado; --recheck vuelve a comprobar, sin modelo, el resultado conservado de un intento rechazado por el servidor)", en: "usage: jig repair @N [--once | --recheck] [--wait] (a change the verifier reverted; --once tries even with [repair] off; --recheck checks again, without a model, the kept result of an attempt the server rejected)").get().into(),
                );
            }
        },
        Some("history") => match rest.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["get"] => Command::HistoryGet,
            ["drop"] => Command::HistoryDrop,
            _ => {
                return Err(
                    msg!(es: "uso: jig history get | drop (la historia de una copia: bajarla a este equipo o quitarla)", en: "usage: jig history get | drop (the history of a copy: bring it to this computer or take it out)").get().into(),
                );
            }
        },
        Some("leftovers") => no_args(&rest, Command::Leftovers, "leftovers")?,
        Some("gc") => no_args(
            &rest,
            Command::Gc {
                dry_run,
                repack: repack_flag,
                verify: verify_flag,
                max_depth: max_depth_flag,
            },
            "gc [--dry-run] [--repack [--max-depth N]] [--verify-blobs]",
        )?,
        Some(name) if crate::derive_cmd::is_ours(name, &rest) => {
            Command::Derive(crate::derive_cmd::parse(name, &rest, derive_flags, extra.until.clone())?)
        }
        Some(name) if crate::approval_cmd::is_ours(name) => {
            Command::Approval(crate::approval_cmd::parse(name, &rest, &approval_flags)?)
        }
        Some(name) if crate::trunk_cmd::is_ours(name) => {
            trunk_flags.notes_file = notes_file.clone();
            Command::Trunk(crate::trunk_cmd::parse(
                name,
                &rest,
                trunk_flags,
                extra.from.clone(),
                extra.to.clone(),
            )?)
        }
        Some("disco") => Command::Disco(crate::disco::parse(
            &rest,
            disco_flags,
            ops_flags.work(),
        )?),
        Some(name) if crate::ops_cmd::is_ours(name) => {
            Command::Ops(crate::ops_cmd::parse(name, &rest, ops_flags, full)?)
        }
        Some(name) if crate::metrics_cmd::is_ours(name) => Command::Metrics(crate::metrics_cmd::parse(
            name,
            &rest,
            crate::metrics_cmd::Inputs {
                flags: metrics_flags,
                since: since.clone(),
                agent: agent.clone(),
                model: model.clone(),
                human: human_flag.clone(),
                task: extra.task.clone(),
                from: extra.from.clone(),
                to: extra.to.clone(),
                order: extra.order.clone(),
                by: approval_flags.by().map(str::to_string),
                all: approval_flags.all(),
                detail: detail_flag,
                limit: n_given,
            },
        )?),
        Some(other) => {
            return Err(git_hint(other).map_or_else(
                || format!("{}{other}; jig help", UNKNOWN_COMMAND.get()),
                str::to_string,
            ));
        }
    };
    if (prepare_flag || grown_flag)
        && !matches!(command, Command::Remove { .. } | Command::Help { .. })
    {
        return Err(msg!(es: "--prepare y --grown son de jig remove", en: "--prepare and --grown belong to jig remove").get().into());
    }
    if discard_flag && matches!(command, Command::Release { folder: Some(_) }) {
        return Err(msg!(es: "jig release <carpeta> nunca descarta un borrador: --discard solo va desde dentro de la carpeta", en: "jig release <folder> never discards a draft: --discard only goes from inside the folder").get().into());
    }
    if discard_flag && command != (Command::Release { folder: None }) {
        return Err(msg!(es: "--discard solo va con jig release", en: "--discard only goes with jig release").get().into());
    }
    if drop_pending_flag && command != (Command::Release { folder: None }) {
        return Err(msg!(es: "--drop-pending solo va con jig release desde dentro de la carpeta", en: "--drop-pending only goes with jig release from inside the folder").get().into());
    }
    if release_flag && !matches!(command, Command::Land { .. }) {
        return Err(
            msg!(es: "--release solo va con jig land", en: "--release only goes with jig land")
                .get()
                .into(),
        );
    }
    if no_photo && command != Command::Status {
        return Err(msg!(es: "--no-photo solo va con jig status", en: "--no-photo only goes with jig status").get().into());
    }
    if review_flag
        && !matches!(
            command,
            Command::Land { .. } | Command::Trunk(crate::trunk_cmd::TrunkCmd::Graft { .. })
        )
    {
        return Err(msg!(es: "--review solo va con jig land y jig graft", en: "--review only goes with jig land and jig graft").get().into());
    }
    let extra_task_for_land = task_cli;
    if (push_new || check_tip || allow_tip_omissions || confirm_given)
        && !matches!(command, Command::Push { .. })
    {
        return Err(msg!(es: "--new, --check-tip, --confirm y --allow-tip-omissions son de jig push", en: "--new, --check-tip, --confirm and --allow-tip-omissions belong to jig push").get().into());
    }
    let dry_run_for_cli = dry_run;
    Ok(Cli {
        command,
        json,
        home,
        server,
        project,
        agent,
        model,
        human: human_flag,
        author: author_flag,
        responsible: responsible_flag,
        responsible_kind: responsible_kind_flag,
        no_autostart,
        paths: land_paths,
        replace,
        task: extra_task_for_land,
        folder: folder_flag,
        folder_path,
        dry_run: dry_run_for_cli,
        include_private,
        skip_export_scan,
        queue_timeout,
        trunk: trunk_flag,
        mine,
        as_agent: as_flag,
        with_shared: with_shared_flag,
        no_photo,
        discard: discard_flag,
        drop_pending: drop_pending_flag,
        detail: detail_flag,
        review: review_flag,
        review_reason: review_reason_flag,
    })
}

fn no_args(rest: &[String], command: Command, name: &str) -> Result<Command, String> {
    if rest.is_empty() {
        Ok(command)
    } else {
        Err(tr!(
            es: "uso: jig {name} (sin argumentos)",
            en: "usage: jig {name} (no arguments)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Cli, String> {
        let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(&v)
    }

    #[test]
    fn each_git_verb_says_its_jig_way() {
        for (args, want) in [
            (&["add", "."][..], "jig land"),
            (&["commit", "-m", "x"], "jig land"),
            (&["checkout", "-b", "rama"], "jig start"),
            (&["switch", "main"], "jig start"),
            (&["pull", "--rebase"], "jig sync"),
            (&["fetch"], "jig sync"),
            (&["push", "--force"], "jig land"),
            (&["stash", "pop"], "jig undo"),
            (&["reset", "--hard"], "jig discard"),
            (&["branch", "-a"], "jig trunk list"),
            (&["merge", "main"], "jig sync"),
            (&["rebase", "-i"], "jig sync"),
            (&["tag", "v1"], "jig mark"),
            (&["--json", "commit"], "jig land"),
            (&["--json", "clone"], "jig clone"),
        ] {
            let e = p(args).unwrap_err();
            assert!(e.contains(want), "{args:?}: {e}");
            assert!(!e.contains("uso: jig <") && e.lines().count() <= 2, "{e}");
        }
        for args in [
            &["status"][..],
            &["diff"],
            &["log"],
            &["blame", "a"],
            &["why", "a"],
        ] {
            assert!(p(args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn an_unknown_command_is_one_short_line() {
        assert_eq!(
            p(&["frobnicate"]).unwrap_err(),
            "comando desconocido: frobnicate; jig help"
        );
        assert_eq!(
            p(&["frobnicate", "--help"]).unwrap_err(),
            "comando desconocido: frobnicate; jig help"
        );
    }

    #[test]
    fn what_is_shown_for_no_command_has_the_shape_of_every_answer() {
        let shown_for = |args: &[&str]| {
            let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            shown(&v, &parse(&v).unwrap_err())
        };
        assert_eq!(
            shown_for(&["frobnicate"]),
            "comando desconocido  frobnicate\n  siguiente: jig help"
        );
        for (args, want) in [
            (&["add", "."][..], "jig land"),
            (&["commit", "-m", "x"], "jig land"),
            (&["checkout", "-b", "rama"], "jig start"),
            (&["switch", "main"], "jig start"),
            (&["pull", "--rebase"], "jig sync"),
            (&["fetch"], "jig sync"),
            (&["push", "--force"], "jig land"),
            (&["stash", "pop"], "jig undo"),
            (&["reset", "--hard"], "jig discard"),
            (&["branch", "-a"], "jig trunk list"),
            (&["merge", "main"], "jig sync"),
            (&["rebase", "-i"], "jig sync"),
            (&["tag", "v1"], "jig mark"),
            (&["--json", "clone"], "jig clone"),
        ] {
            let e = shown_for(args);
            assert!(e.starts_with("comando desconocido  "), "{args:?}: {e}");
            assert!(e.contains(want) && e.contains("\n  siguiente: "), "{e}");
            assert!(!e.contains("uso: jig <") && e.lines().count() <= 4, "{e}");
        }
    }

    #[test]
    fn help_is_accepted_by_every_command() {
        for args in [
            &["land", "--help"][..],
            &["land", "-h"],
            &["start", "--help"],
            &["split", "--paths", "a", "-h"],
            &["trust", "--help"],
            &["--project", "demo", "status", "-h"],
            &["restore", "--help"],
            &["approve", "--help"],
        ] {
            let command = args.iter().find(|a| crate::help::command(a).is_some());
            assert_eq!(
                p(args).unwrap().command,
                Command::Help {
                    topic: command.map(|c| c.to_string())
                },
                "{args:?}"
            );
        }
        for args in [&["--help"][..], &["-h"], &[]] {
            assert_eq!(p(args).unwrap().command, Command::Help { topic: None });
        }
        // After `--`, it belongs to the command being run.
        assert!(matches!(
            p(&["test", "--", "ls", "--help"]).unwrap().command,
            Command::Test { .. }
        ));
    }

    #[test]
    fn update_parses_with_and_without_check() {
        assert_eq!(
            p(&["update"]).unwrap().command,
            Command::Update { check: false }
        );
        let checking = p(&["update", "--check", "--json"]).unwrap();
        assert_eq!(checking.command, Command::Update { check: true });
        assert!(checking.json && p(&["update", "ya"]).is_err());
    }

    #[test]
    fn main_takes_one_thing_at_a_time() {
        let main = |args: &[&str]| p(args).map(|c| c.command);
        let is = |dir: Option<&str>, follow, forget| Command::Main {
            dir: dir.map(str::to_string),
            follow,
            guard: None,
            forget,
        };
        assert_eq!(
            main(&["main", "--guard", "off"]).unwrap(),
            Command::Main {
                dir: None,
                follow: None,
                guard: Some(false),
                forget: false,
            }
        );
        assert_eq!(main(&["main"]).unwrap(), is(None, None, false));
        assert_eq!(main(&["main", "d"]).unwrap(), is(Some("d"), None, false));
        assert_eq!(
            main(&["main", "--follow", "off"]).unwrap(),
            is(None, Some(false), false)
        );
        assert_eq!(main(&["main", "--forget"]).unwrap(), is(None, None, true));
        for bad in [
            &["main", "a", "b"][..],
            &["main", "d", "--forget"],
            &["main", "--follow", "si"],
            &["main", "--follow", "on", "--forget"],
            &["main", "--guard", "si"],
            &["main", "--guard", "off", "--forget"],
            &["main", "--guard", "off", "--follow", "on"],
            &["main", "d", "--guard", "off"],
        ] {
            assert!(main(bad).is_err(), "{bad:?}");
        }
        assert!(main(&["blame", "a", "--follow"]).is_ok());
        assert!(main(&["status", "--forget"]).is_err());
    }

    #[test]
    fn version_init_and_open_parse() {
        assert_eq!(p(&["--version"]).unwrap().command, Command::Version);
        assert_eq!(p(&["version"]).unwrap().command, Command::Version);
        assert!(p(&["status", "--version"]).is_err());
        assert_eq!(
            p(&["init"]).unwrap().command,
            Command::Init {
                dir: None,
                template: false
            }
        );
        assert!(p(&["init", "a", "b"]).is_err());
        assert_eq!(
            p(&["open", "7", "--code"]).unwrap().command,
            Command::Open {
                target: Some("7".into()),
                editor: true
            }
        );
    }

    #[test]
    fn accepting_rules_takes_one_change_and_a_reason_and_nothing_to_skip_the_question() {
        let got = p(&[
            "verify",
            "--accept-rules",
            "@7",
            "--reason",
            "script borrado",
        ]);
        assert_eq!(
            got.unwrap().command,
            Command::VerifyAccept {
                tx: 7,
                reason: "script borrado".into()
            }
        );
        assert!(p(&["verify", "--accept-rules", "@7"]).is_err());
        assert!(p(&["verify", "--accept-rules", "@7", "--reason", "x", "--now"]).is_err());
        assert!(p(&["verify", "--accept-rules", "@7", "--reason", "x", "--yes"]).is_err());
    }

    #[test]
    fn repair_recheck_is_its_own_mode_and_never_goes_with_once() {
        assert_eq!(
            p(&["repair", "@7", "--recheck", "--wait"]).unwrap().command,
            Command::Repair {
                tx: "@7".into(),
                once: false,
                recheck: true,
                wait: true
            }
        );
        let e = p(&["repair", "@7", "--recheck", "--once"]).unwrap_err();
        assert!(e.contains("--recheck") && e.contains("--once"), "{e}");
        assert!(
            p(&["repair", "--recheck"])
                .unwrap_err()
                .contains("--recheck")
        );
    }

    #[test]
    fn remove_takes_changes_and_ranges() {
        let got = p(&["remove", "@3", "@5..@7", "--prepare", "--grown"])
            .unwrap()
            .command;
        assert!(
            matches!(&got, Command::Remove { changes, prepare: true, grown: true, all: false } if changes == &["@3", "@5..@7"]),
            "{got:?}"
        );
        assert!(p(&["remove"]).is_err());
        assert!(p(&["remove", "src/a.rs"]).is_err());
        assert!(p(&["log", "--prepare"]).is_err());
    }

    #[test]
    fn revert_takes_one_change_and_an_optional_reason() {
        let got = p(&["revert", "@3", "--reason", "rompe"]).unwrap().command;
        assert!(
            matches!(&got, Command::Revert { tx, reason: Some(r), .. } if tx == "@3" && r == "rompe"),
            "{got:?}"
        );
        assert!(p(&["revert"]).is_err());
        assert!(p(&["revert", "@3", "@4"]).is_err());
    }

    #[test]
    fn verify_dismiss_needs_an_incident_number_and_a_reason() {
        assert_eq!(
            p(&["verify", "--dismiss", "1", "era", "el", "candado"])
                .unwrap()
                .command,
            Command::VerifyDismiss {
                incident: 1,
                reason: "era el candado".into()
            }
        );
        assert_eq!(
            p(&["verify", "--dismiss", "#2", "motivo"]).unwrap().command,
            Command::VerifyDismiss {
                incident: 2,
                reason: "motivo".into()
            }
        );
        assert!(
            p(&["verify", "--dismiss", "1"]).is_err(),
            "the reason is required"
        );
        assert!(p(&["verify", "--dismiss", "x", "m"]).is_err());
        assert_eq!(
            p(&["verify", "--now"]).unwrap().command,
            Command::Verify {
                now: true,
                full: false,
                wait: false
            }
        );
        assert_eq!(
            p(&["verify", "--now", "--full", "--wait"]).unwrap().command,
            Command::Verify {
                now: true,
                full: true,
                wait: true
            }
        );
        assert!(p(&["verify", "--full"]).is_err(), "--full needs --now");
        assert!(p(&["verify", "--wait"]).is_err(), "--wait needs --now");
    }

    #[test]
    fn the_responsible_is_a_flag_with_an_optional_kind() {
        let cli = p(&[
            "start",
            "t",
            "--responsible",
            "acme",
            "--responsible-kind",
            "org",
        ])
        .unwrap();
        assert_eq!(cli.responsible.as_deref(), Some("acme"));
        assert_eq!(cli.responsible_kind.as_deref(), Some("org"));
        assert!(p(&["start", "t", "--responsible"]).is_err());
    }

    #[test]
    fn log_takes_the_responsible_as_a_filter() {
        let cli = p(&["log", "--responsible", "acme"]).unwrap();
        let Command::Log { extra, .. } = cli.command else {
            panic!("not log")
        };
        assert_eq!(extra.responsible.as_deref(), Some("acme"));
    }

    #[test]
    fn log_takes_the_path_as_an_argument() {
        for (args, want_from) in [
            (&["log", "src/a.rs"][..], None),
            (&["log", "@1..@3", "src/a.rs"], Some("@1")),
        ] {
            let Command::Log { path, extra, .. } = p(args).unwrap().command else {
                panic!("not log")
            };
            assert_eq!(path.as_deref(), Some("src/a.rs"));
            assert_eq!(extra.from.as_deref(), want_from);
        }
        for wrong in [&["log", "@3"][..], &["log", "a", "b"], &["log", "@1..x"]] {
            assert!(p(wrong).is_err(), "{wrong:?}");
        }
        let old = p(&["log", "--path", "src/a.rs"]).unwrap_err();
        assert!(old.contains("jig log <"), "{old}");
    }

    #[test]
    fn diff_and_resolve_take_several_paths() {
        for args in [&["diff", "a", "b/c"][..], &["diff", "@3", "a", "b/c"]] {
            let Command::Diff { paths, .. } = p(args).unwrap().command else {
                panic!("not diff")
            };
            assert_eq!(paths, ["a", "b/c"]);
        }
        assert!(p(&["diff", "a", "@3"]).is_err());
        let show = p(&["show", "@3", "--diff", "--json", "a", "b"]).unwrap();
        assert!(matches!(show.command, Command::ShowDiff { paths, .. } if paths == ["a", "b"]));
        assert_eq!(
            p(&["resolve", "a", "b", "a", "--mine"]).unwrap().command,
            Command::Resolve {
                paths: vec!["a".into(), "b".into()],
                take: "mine"
            }
        );
        assert!(p(&["resolve"]).is_err());
    }

    #[test]
    fn release_takes_a_folder_and_land_takes_release() {
        assert_eq!(
            p(&["release", "demo-02"]).unwrap().command,
            Command::Release {
                folder: Some("demo-02".into())
            }
        );
        assert!(p(&["release", "demo-02", "--discard"]).is_err());
        assert!(p(&["release", "demo-02", "--drop-pending"]).is_err());
        assert!(
            p(&["release", "--discard", "--drop-pending"])
                .unwrap()
                .drop_pending
        );
        assert!(p(&["release", "a", "b"]).is_err());
        assert!(matches!(
            p(&["land", "x", "--release"]).unwrap().command,
            Command::Land { release: true, .. }
        ));
        assert!(p(&["release", "--release"]).is_err());
    }

    #[test]
    fn diff_takes_a_held_change() {
        assert!(matches!(
            p(&["diff", "A3", "src"]).unwrap().command,
            Command::Diff { tx: Some(id), paths, .. } if id == "A3" && paths == ["src"]
        ));
        assert!(matches!(
            p(&["diff", "Abc"]).unwrap().command,
            Command::Diff { tx: None, .. }
        ));
    }

    #[test]
    fn land_and_graft_take_a_review_request() {
        let cli = p(&["land", "--review", "por qué"]).unwrap();
        assert!(cli.review);
        assert_eq!(cli.review_reason, None);
        assert!(matches!(cli.command, Command::Land { motive, .. } if motive == "por qué"));
        let cli = p(&["land", "x", "--review-reason", "toca pagos"]).unwrap();
        assert!(cli.review);
        assert_eq!(cli.review_reason.as_deref(), Some("toca pagos"));
        assert!(p(&["graft", "v1@3", "arreglo", "--review"]).unwrap().review);
        assert!(!p(&["land", "x"]).unwrap().review);
        assert!(p(&["status", "--review"]).is_err());
        assert!(p(&["land", "x", "--review-reason"]).is_err());
    }

    #[test]
    fn land_takes_the_author_it_enters_on_someone_elses_behalf() {
        let cli = p(&["land", "por ella", "--author", "Ana <ana@e.com>"]).unwrap();
        assert_eq!(cli.author.as_deref(), Some("Ana <ana@e.com>"));
        assert!(p(&["land", "x", "--author"]).is_err());
        assert_eq!(p(&["land", "x"]).unwrap().author, None);
    }

    #[test]
    fn git_import_takes_a_repository_a_branch_and_history() {
        let cli = p(&[
            "git",
            "import",
            "--history",
            "--branch",
            "dev",
            "/r",
            "--project",
            "x",
        ])
        .unwrap();
        assert_eq!(cli.project.as_deref(), Some("x"));
        assert_eq!(
            cli.command,
            Command::GitImport {
                repo: "/r".into(),
                branch: Some("dev".into()),
                history: true,
                include_secrets: false,
            }
        );
        assert!(matches!(
            p(&["git", "import", "/r"]).unwrap().command,
            Command::GitImport {
                history: false,
                branch: None,
                ..
            }
        ));
        assert!(p(&["git", "import"]).is_err());
        assert!(matches!(
            p(&["git", "upload", "--branch", "dev", "/r"]).unwrap().command,
            Command::GitUpload { repo, branch: Some(b), allow_mass_delete: false, .. }
                if repo == "/r" && b == "dev"
        ));
        assert!(p(&["git", "upload"]).is_err());
    }

    #[test]
    fn the_web_commands_parse() {
        assert_eq!(p(&["queue"]).unwrap().command, Command::Queue);
        assert!(p(&["queue", "x"]).is_err());
        assert_eq!(
            p(&["tests", "@v1.4", "--detail"]).unwrap().command,
            Command::Tests {
                tx: Some("@v1.4".into()),
                detail: true
            }
        );
        assert_eq!(
            p(&["runs", "--before", "7", "-n", "5"]).unwrap().command,
            Command::Runs {
                before: Some(7),
                limit: Some(5)
            }
        );
        assert!(p(&["runs", "--before", "x"]).is_err());
        assert_eq!(
            p(&["zones", "money/a.txt"]).unwrap().command,
            Command::Zones {
                path: Some("money/a.txt".into())
            }
        );
        assert_eq!(
            p(&["git", "mirror", "--sync"]).unwrap().command,
            Command::GitMirror { sync: true }
        );
        assert_eq!(
            p(&["git", "index", "--from", "@3"]).unwrap().command,
            Command::GitIndex {
                from: Some("@3".into()),
                to: None
            }
        );
        assert_eq!(
            p(&["blame", "@produccion", "a.rs", "--follow"])
                .unwrap()
                .command,
            Command::Blame {
                tx: Some("@produccion".into()),
                path: "a.rs".into(),
                follow: true
            }
        );
        match p(&["log", "@v1.4..@verde", "--with-markers"])
            .unwrap()
            .command
        {
            Command::Log { extra, .. } => {
                assert_eq!(
                    (
                        extra.from.as_deref(),
                        extra.to.as_deref(),
                        extra.with_markers
                    ),
                    (Some("@v1.4"), Some("@verde"), true)
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(p(&["log", "@v1.4"]).is_err());
        assert!(p(&["show", "@produccion"]).is_ok());
    }

    #[test]
    fn git_export_takes_a_change_a_level_and_a_remote() {
        assert_eq!(
            p(&["git", "export", "--history", "/x"]).unwrap().command,
            Command::GitExport {
                tx: None,
                dest: "/x".into(),
                green: false,
                level: None,
                push: None,
                markers: None
            }
        );
        assert_eq!(
            p(&["git", "export", "@7", "--push", "origin", "/x"])
                .unwrap()
                .command,
            Command::GitExport {
                tx: Some("@7".into()),
                dest: "/x".into(),
                green: false,
                level: None,
                push: Some("origin".into()),
                markers: None
            }
        );
        assert!(p(&["git", "export", "--green=full", "/x"]).is_ok());
        assert!(p(&["git", "export", "@7", "--green", "/x"]).is_err());
        assert!(p(&["git", "status"]).is_err());
    }

    #[test]
    fn export_green_takes_an_optional_level() {
        let level = |args: &[&str]| match p(args).unwrap().command {
            Command::Export { green, level, .. } => (green, level),
            other => panic!("{other:?}"),
        };
        assert_eq!(level(&["export", "--green", "d"]), (true, None));
        assert_eq!(
            level(&["export", "--green=fast", "d"]),
            (true, Some("fast".into()))
        );
        assert_eq!(
            level(&["export", "--green=full", "d"]),
            (true, Some("full".into()))
        );
        assert!(p(&["export", "--green=slow", "d"]).is_err());
    }

    #[test]
    fn verify_forget_receipts_takes_an_optional_change() {
        assert_eq!(
            p(&["verify", "--forget-receipts"]).unwrap().command,
            Command::VerifyForget { tx: None }
        );
        assert_eq!(
            p(&["verify", "--forget-receipts", "@7"]).unwrap().command,
            Command::VerifyForget {
                tx: Some("@7".into())
            }
        );
        assert!(p(&["verify", "--forget-receipts", "x"]).is_err());
        assert!(p(&["verify", "--forget-receipts", "--now"]).is_err());
    }

    #[test]
    fn a_long_reason_is_cut_at_a_sentence_else_a_word_else_the_limit_and_loses_nothing() {
        let short = "a".repeat(500);
        assert_eq!(split_reason(&short), (short.as_str(), None));
        let (one, two) = ("a".repeat(400), "b ".repeat(100));
        let text = format!("{one}. {two}");
        assert_eq!(
            split_reason(&text),
            (format!("{one}.").as_str(), Some(two.trim_end()))
        );
        let words = "palabra ".repeat(80);
        let (head, rest) = split_reason(&words);
        let rest = rest.unwrap();
        assert!(head.chars().count() <= 500 && head.ends_with("palabra"));
        assert_eq!(format!("{head} {rest}"), words.trim_end());
        let solid = "ñ".repeat(600);
        let (head, rest) = split_reason(&solid);
        assert_eq!(head.chars().count(), 500);
        assert_eq!(format!("{head}{}", rest.unwrap()), solid);
    }

    #[test]
    fn a_command_line_to_copy_is_quoted_for_the_shell() {
        let line = command_line(&["land", "it's two words", "--paths", "a.txt", "=x", ""]);
        assert_eq!(line, "jig land 'it'\\''s two words' --paths a.txt '=x' ''");
    }

    #[test]
    fn a_glued_version_is_told_apart_from_a_path() {
        let apart = |tx: &str, file: &str| Some((tx.to_string(), file.to_string()));
        assert_eq!(glued_version("src/a.rs@12"), apart("@12", "src/a.rs"));
        assert_eq!(glued_version("@12:src/a.rs"), apart("@12", "src/a.rs"));
        assert_eq!(glued_version("@verde:a"), apart("@verde", "a"));
        for plain in [
            "a.rs",
            "@types/node",
            "node_modules/@12",
            "ana@x.com",
            "@12:",
        ] {
            assert_eq!(glued_version(plain), None, "{plain}");
        }
    }

    #[test]
    fn parses_core_commands() {
        assert_eq!(
            p(&["start", "arreglar", "el", "bug"]).unwrap().command,
            Command::Start {
                task: "arreglar el bug".into(),
                link: None
            }
        );
        assert_eq!(
            p(&["test", "--", "cargo", "test"]).unwrap().command,
            Command::Test {
                command: vec!["cargo".into(), "test".into()],
                full: false
            }
        );
        assert_eq!(
            p(&["resolve", "a.rs", "--theirs"]).unwrap().command,
            Command::Resolve {
                paths: vec!["a.rs".into()],
                take: "theirs"
            }
        );
        assert_eq!(
            p(&["cat", "@12", "a/b.rs"]).unwrap().command,
            Command::Cat {
                tx: Some("@12".into()),
                path: "a/b.rs".into()
            }
        );
        assert!(p(&["land"]).is_err());
        let rich = p(&[
            "land",
            "por qué",
            "--notes-file",
            "n.md",
            "--follows",
            "@78",
            "--fixes",
            "79",
            "--relates",
            "@3",
        ])
        .unwrap()
        .command;
        assert_eq!(
            rich,
            Command::Land {
                motive: "por qué".into(),
                allow_mass_delete: false,
                retry_resolver: false,
                notes_file: Some("n.md".into()),
                links: vec![
                    ("follows".into(), 78),
                    ("fixes".into(), 79),
                    ("relates".into(), 3)
                ],
                release: false,
            }
        );
        assert!(p(&["land", "x", "--follows", "abc"]).is_err());
        let replaced = p(&["land", "x", "--replace", "a.go", "--replace", "b.go"]).unwrap();
        assert_eq!(replaced.replace, ["a.go", "b.go"]);
        assert!(p(&["land", "x", "--replace"]).is_err());
        assert!(p(&["land", "x", "--notes", "f.md"]).is_err());
        let graft = p(&["graft", "t@2", "m", "--notes", "-"]).unwrap();
        assert!(format!("{:?}", graft.command).contains("notes_file: Some(\"-\")"));
        assert!(
            matches!(p(&["land", "x", "--notes", "-"]).unwrap().command, Command::Land { notes_file: Some(n), .. } if n == "-")
        );
        assert_eq!(
            p(&["land", "borrar", "todo", "--allow-mass-delete"])
                .unwrap()
                .command,
            Command::Land {
                motive: "borrar todo".into(),
                allow_mass_delete: true,
                retry_resolver: false,
                notes_file: None,
                links: vec![],
                release: false,
            }
        );
        assert_eq!(
            p(&["land", "motivo"]).unwrap().command,
            Command::Land {
                motive: "motivo".into(),
                allow_mass_delete: false,
                retry_resolver: false,
                notes_file: None,
                links: vec![],
                release: false,
            }
        );
        assert_eq!(
            p(&["land", "otra vez", "--retry-resolver"])
                .unwrap()
                .command,
            Command::Land {
                motive: "otra vez".into(),
                allow_mass_delete: false,
                retry_resolver: true,
                notes_file: None,
                links: vec![],
                release: false,
            }
        );
        assert!(p(&["resolve", "a", "--mine", "--theirs"]).is_err());
        assert!(p(&["nope"]).is_err());
        assert!(p(&["status", "--json"]).unwrap().json);
    }
}
