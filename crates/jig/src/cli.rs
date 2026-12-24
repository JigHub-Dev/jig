//! Hand-written argument parsing for `jig`.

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
    /// `jig land "motive" [--allow-mass-delete] [--retry-resolver] [--notes-file F] [--follows @N]...`.
    Land {
        motive: String,
        allow_mass_delete: bool,
        retry_resolver: bool,
        /// `--notes-file <path>` or `--notes -` (`-` is the standard input).
        notes_file: Option<String>,
        /// `--follows`, `--fixes`, `--relates`: `(kind, @N)`.
        links: Vec<(String, u64)>,
    },
    /// `jig sync`.
    Sync,
    /// `jig watch`: each change that enters, for as long as it runs.
    Watch,
    /// `jig resolve <path>` (`edited`), `--mine` or `--theirs`.
    Resolve { path: String, take: &'static str },
    /// `jig undo <photo>`.
    Undo { photo: u64 },
    /// `jig discard <path>...` or `jig discard --all`: files of the folder back to its base.
    Discard { paths: Vec<String>, all: bool },
    /// `jig cat --base <path>`: a file as the folder's base holds it.
    CatBase { path: String },
    /// `jig photos`.
    Photos,
    /// `jig release`.
    Release,
    /// `jig split --paths P… [--task T] --motive M [--then …] [--dry-run]` (P14): a mixed draft enters as
    /// several changes.
    Split {
        groups: Vec<SplitGroupArg>,
        dry_run: bool,
    },
    /// `jig adopt <folder>` (P14): take the draft of a child folder as your own.
    Adopt { child: String },
    /// `jig log [-n N] [--path P] [--agent A] [--since S] [--before N] [--after N] ...` (P4.4).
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
    /// `jig diff [@N | @A..@B | @A..] [path] [--stat|--all]` and `jig show @N --diff [path]`: unified
    /// diffs of a change, of a range of the trunk, or of the draft.
    Diff {
        tx: Option<String>,
        path: Option<String>,
        stat: bool,
        all: bool,
    },
    /// `jig show [@N] [--full]`.
    Show { tx: Option<String>, full: bool },
    /// `jig show @N --diff [path] --json`: the card of the change and its diff as hunks, in one answer.
    ShowDiff {
        tx: String,
        path: Option<String>,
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
    /// `jig init [<dir>] [--template]`: a new project from a directory, and a folder of it.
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

const HOOK_USAGE: &str =
    "uso: jig hook <pre-tool-use|post-tool-use|session-start|stop|subagent-start|subagent-stop>";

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
    /// `--detail`: print every notice about other agents instead of the one-line summary.
    pub detail: bool,
    /// `--review` of `jig land` and `jig graft`: hold the change until a person approves it.
    pub review: bool,
    /// `--review-reason`: why the review is asked for (implies `--review`); without it, the motive.
    pub review_reason: Option<String>,
}

/// One-line usage summary.
pub const USAGE: &str = "uso: jig <init|start|open|status|projects|land|test|sync|resolve|undo|discard|photos|release|log|events|mark|blame|queue|tests|runs|zones|tree|show|diff|why|search|note|cat|export|git|folders|verify|reapply|repair|gc|board|approvals|approve|reject|reclaim|dash|copy|derivatives|project|backup|restore|health|service|disco|stats|cuts|import|agent-kit|split|adopt|trunk|graft|watch|trust|login|clone|version|update|help> [argumentos] [--json]";

const SPLIT_USAGE: &str = "uso: jig split --paths <ruta>... [--task T] --motive \"por qué\" [--then --paths <ruta>... --task U --motive \"…\"] [--replace <ruta>]... [--dry-run]  (lo que ningún grupo toma queda como borrador)";

/// `A3`: a change held for a person (`jig diff A3`).
pub(crate) fn approval_token(s: &str) -> bool {
    s.strip_prefix('A')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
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

use crate::newcomer::git_hint;

/// The arguments of `jig diff`: `[@N | @A..@B | @A..] [path]`.
fn diff_command(rest: &[String], stat: bool, all: bool, usage: &str) -> Result<Command, String> {
    if stat && all {
        return Err(
            "--stat y --all se excluyen: --stat es solo el resumen, --all todo el texto".into(),
        );
    }
    if let Some(bad) = rest
        .first()
        .filter(|t| t.starts_with('@') && t.contains("..") && !range_token(t))
    {
        return Err(format!("rango inválido: {bad} (usa @A..@B o @A..)"));
    }
    let (tx, path) = match rest {
        [] => (None, None),
        [t] if tx_token(t) || range_token(t) || approval_token(t) => (Some(t.clone()), None),
        [t, p] if tx_token(t) || range_token(t) || approval_token(t) => {
            (Some(t.clone()), Some(p.clone()))
        }
        [p] => (None, Some(p.clone())),
        _ => return Err(usage.into()),
    };
    Ok(Command::Diff {
        tx,
        path,
        stat,
        all,
    })
}

/// Parses `args` (without the program name); the error is a one-line Spanish message.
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
    let mut metrics_flags = crate::metrics_cmd::Flags::default();
    let mut green = false;
    let mut push_remote: Option<String> = None;
    let mut green_level: Option<String> = None;
    let mut diff_flag = false;
    let mut base_flag = false;
    let mut no_photo = false;
    let mut discard_flag = false;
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
    let mut confirm = None;
    let mut confirm_given = false;
    let mut report = None;
    let mut when_flag: Option<String> = None;
    let mut branch_flag: Option<String> = None;
    let mut notes_file: Option<String> = None;
    let mut links: Vec<(String, u64)> = Vec::new();
    let mut kind: Option<String> = None;
    let mut resolve_note: Option<String> = None;
    let mut path_filter: Option<String> = None;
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
        iter.next()
            .cloned()
            .ok_or_else(|| format!("{flag} necesita un valor"))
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
                    return Err("--paths necesita al menos una ruta".into());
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
                let v = value(&mut iter, flag)?
                    .parse::<u64>()
                    .map_err(|_| format!("{flag} necesita un número de bytes"))?;
                if flag == "--offset" {
                    offset_flag = Some(v);
                } else {
                    length_flag = Some(v);
                }
                inline_flag = true;
            }
            "--follow" => follow_flag = true,
            "--wait-ms" => {
                wait_ms_flag = Some(
                    value(&mut iter, "--wait-ms")?
                        .parse()
                        .map_err(|_| "--wait-ms necesita un número de milisegundos".to_string())?,
                );
            }
            "--no-autostart" => no_autostart = true,
            "--template" => template = true,
            "--allow-mass-delete" => allow_mass_delete = true,
            "--retry-resolver" => retry_resolver = true,
            "--mine" => mine = true,
            "--theirs" => theirs = true,
            "-n" => {
                limit = value(&mut iter, "-n")?
                    .parse()
                    .map_err(|_| "-n necesita un número".to_string())?;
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
                    return Err(format!(
                        "{flag} no existe: usa --green (lo que pide el proyecto), --green=full o --green=fast (también el verde rápido)"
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
                        "--queue-timeout necesita un número de segundos".to_string()
                    })?);
            }
            "--repack" => repack_flag = true,
            "--verify-blobs" => verify_flag = true,
            "--max-depth" => {
                max_depth_flag = Some(
                    value(&mut iter, "--max-depth")?
                        .parse()
                        .map_err(|_| "--max-depth necesita un número".to_string())?,
                );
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
                    return Err("--notes solo acepta - (entrada estándar); para un archivo usa --notes-file <ruta>".into());
                }
                notes_file = Some(v);
            }
            flag @ ("--follows" | "--fixes" | "--relates") => {
                let v = value(&mut iter, flag)?;
                let n = v
                    .trim_start_matches('@')
                    .parse::<u64>()
                    .map_err(|_| format!("{flag} necesita un cambio, por ejemplo {flag} @12"))?;
                links.push((flag.trim_start_matches("--").to_string(), n));
            }
            "--kind" => kind = Some(value(&mut iter, "--kind")?),
            "--resolve" => resolve_note = Some(value(&mut iter, "--resolve")?),
            "--path" => path_filter = Some(value(&mut iter, "--path")?),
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
            "--stat" => stat_flag = true,
            "--now" => now = true,
            "--verify" => verify = true,
            "--global" => global = true,
            "--cursor" => cursor_flag = true,
            "--print-permissions" => print_permissions = true,
            "--once" => once = true,
            "--recheck" => recheck = true,
            "--wait" => wait = true,
            flag if approval_flags.accept(flag, &mut iter)? => {}
            flag if derive_flags.accept(flag, &mut iter)? => {}
            flag if trunk_flags.accept(flag, &mut iter)? => {}
            flag if ops_flags.accept(flag, &mut iter)? => {}
            flag if disco_flags.accept(flag, &mut iter)? => {}
            flag if metrics_flags.accept(flag, &mut iter)? => {}
            flag if flag.starts_with("--") => return Err(format!("opción desconocida: {flag}")),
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
        Some(_) if version_flag => return Err("uso: jig --version (va solo)".into()),
        Some("version") => no_args(&rest, Command::Version, "version")?,
        Some("init") => match rest.as_slice() {
            [] => Command::Init {
                dir: None,
                template,
            },
            [dir] => Command::Init {
                dir: Some(dir.clone()),
                template,
            },
            _ => return Err("uso: jig init [<carpeta>] [--project <nombre>] [--template]".into()),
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
            _ => return Err("uso: jig open [<carpeta o tarea>] [--code]".into()),
        },
        Some("help") => Command::Help {
            topic: rest.first().cloned(),
        },
        Some("import") => match rest.as_slice() {
            [dir] => Command::Import {
                dir: dir.clone(),
                template,
            },
            _ => return Err("uso: jig import <carpeta> --project <nombre> [--template]".into()),
        },
        Some("start") => {
            if rest.is_empty() {
                return Err("uso: jig start \"tarea\"".into());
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
                return Err(SPLIT_USAGE.into());
            }
            if cur_group != SplitGroupArg::default() {
                groups.push(std::mem::take(&mut cur_group));
            }
            if groups.is_empty()
                || groups
                    .iter()
                    .any(|g| g.paths.is_empty() || g.motive.as_deref().is_none_or(str::is_empty))
            {
                return Err(SPLIT_USAGE.into());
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
            _ => return Err("uso: jig adopt <carpeta-hija>  (jig status lista las hijas)".into()),
        },
        Some("photos") => no_args(&rest, Command::Photos, "photos")?,
        Some("release") => no_args(&rest, Command::Release, "release")?,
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
            _ => return Err("uso: jig runner allow|deny <iss-url> <id del runner> · jig runner revoke <iss-url> <sub>".into()),
        },
        Some("trust") => {
            if trust_revoke && (trust_always || trust_hash.is_some()) {
                return Err("uso: jig trust [--hash <huella> | --always | --revoke]".into());
            }
            let trust = Command::Trust {
                hash: trust_hash,
                always: trust_always,
                revoke: trust_revoke,
            };
            no_args(&rest, trust, "trust")?
        }
        Some("folders") => no_args(&rest, Command::Folders, "folders")?,
        Some("board") => no_args(&rest, Command::Board, "board")?,
        Some("test") => {
            if !rest.is_empty() {
                return Err("uso: jig test [--full] [-- comando]".into());
            }
            Command::Test {
                command: passthrough,
                full,
            }
        }
        Some("land") => {
            if rest.is_empty() {
                return Err("uso: jig land \"motivo\" (el motivo es obligatorio)".into());
            }
            Command::Land {
                motive: rest.join(" "),
                allow_mass_delete,
                retry_resolver,
                notes_file,
                links,
            }
        }
        Some("resolve") => match (rest.as_slice(), mine, theirs) {
            ([path], true, false) => Command::Resolve {
                path: path.clone(),
                take: "mine",
            },
            ([path], false, true) => Command::Resolve {
                path: path.clone(),
                take: "theirs",
            },
            ([path], false, false) => Command::Resolve {
                path: path.clone(),
                take: "edited",
            },
            _ => return Err("uso: jig resolve <ruta>  (cierra el archivo ya editado)  ·  jig resolve <ruta> --theirs|--mine (descarta una de las dos versiones)".into()),
        },
        Some("undo") => match rest.as_slice() {
            [photo] => Command::Undo {
                photo: photo.trim_start_matches('#').parse().map_err(|_| {
                    "uso: jig undo <número de foto> (jig photos las lista)".to_string()
                })?,
            },
            _ => return Err("uso: jig undo <número de foto> (jig photos las lista)".into()),
        },
        Some("discard") => {
            let all = approval_flags.all();
            if all != rest.is_empty() {
                return Err("uso: jig discard <ruta>...  ·  jig discard --all  (devuelve a tu base; rutas relativas a la raíz de la carpeta)".into());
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
            match rest.as_slice() {
                [] => {}
                [range] if range.contains("..") => {
                    let (a, b) = range.split_once("..").unwrap_or_default();
                    let end = |t: &str| t.is_empty() || tx_token(t);
                    if !end(a) || !end(b) || (a.is_empty() && b.is_empty()) {
                        return Err("uso: jig log [@A..@B | @A.. | ..@B] [filtros] (@A y @B son @N o marcadores)".into());
                    }
                    if !a.is_empty() {
                        extra.from = Some(a.to_string());
                    }
                    if !b.is_empty() {
                        extra.to = Some(b.to_string());
                    }
                }
                _ => return Err("uso: jig log [@A..@B | @A.. | ..@B] [filtros]".into()),
            }
            Command::Log {
                limit,
                path: path_filter,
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
                        .map_err(|_| "--after necesita el número del último evento visto (o now)".to_string())?,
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
            _ => return Err("uso: jig blame [@N] <ruta> [--follow]".into()),
        },
        Some("queue") => no_args(&rest, Command::Queue, "queue")?,
        Some("tests") => match rest.as_slice() {
            [] => Command::Tests { tx: None, detail: detail_flag },
            [tx] if tx_token(tx) => Command::Tests { tx: Some(tx.clone()), detail: detail_flag },
            _ => return Err("uso: jig tests [@N] [--detail]".into()),
        },
        Some("runs") => {
            let before = match extra.before.as_deref() {
                None => None,
                Some(n) => Some(
                    n.parse::<u64>()
                        .map_err(|_| "--before necesita el número de una corrida (run_id)".to_string())?,
                ),
            };
            no_args(&rest, Command::Runs { before, limit: n_given }, "runs")?
        }
        Some("zones") => match rest.as_slice() {
            [] => Command::Zones { path: None },
            [path] => Command::Zones { path: Some(path.clone()) },
            _ => return Err("uso: jig zones [<ruta>]".into()),
        },
        Some("diff") => diff_command(
            &rest,
            stat_flag,
            approval_flags.all(),
            "uso: jig diff [@N | @A..@B | @A..] [ruta] [--stat | --all]  (sin @N: tu borrador contra su base)",
        )?,
        Some("show") if diff_flag && json && rest.len() <= 2 && rest.first().is_some_and(|t| tx_token(t)) => {
            if stat_flag && approval_flags.all() {
                return Err("--stat y --all se excluyen: --stat es solo el resumen, --all todo el texto".into());
            }
            Command::ShowDiff {
                tx: rest[0].clone(),
                path: rest.get(1).cloned(),
                stat: stat_flag,
                all: approval_flags.all(),
            }
        }
        Some("show") if diff_flag => diff_command(
            &rest,
            stat_flag,
            approval_flags.all(),
            "uso: jig show @N --diff [ruta]",
        )?,
        Some("show") => match rest.as_slice() {
            [] => Command::Show { tx: None, full },
            [tx] if tx_token(tx) => Command::Show {
                tx: Some(tx.clone()),
                full,
            },
            _ => return Err("uso: jig show [@N] [--full]".into()),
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
                    "uso: jig note @N \"texto\" [--kind review-ok|review-concern|info] [--notes-file F]  ·  jig note @N --resolve N3"
                        .into(),
                );
            }
        },
        Some("why") => match rest.as_slice() {
            [target] => Command::Why {
                target: target.clone(),
            },
            _ => return Err("uso: jig why <ruta>[:línea]".into()),
        },
        Some("search") => {
            let query = rest.join(" ");
            if only_changes && only_code {
                return Err("uso: jig search \"pregunta\" [--changes|--code]: elige una de las dos".into());
            }
            if query.trim().is_empty() && !reindex && !status_flag {
                return Err("uso: jig search \"pregunta\" [--changes|--code] [-n N] [--json]  ·  jig search --status  ·  jig search --reindex".into());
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
            _ => return Err(HOOK_USAGE.into()),
        },
        Some("agent-kit") => match rest.as_slice() {
            [a] if (a == "install" && !(global && (cursor_flag || print_permissions)))
                || ((a == "show" || a == "uninstall")
                    && !(global || cursor_flag || print_permissions)) =>
            {
                Command::AgentKit {
                    action: a.clone(),
                    global,
                    cursor: cursor_flag,
                    print_permissions,
                }
            }
            _ => {
                return Err("uso: jig agent-kit install [--global | --cursor | --print-permissions] | uninstall | show".into());
            }
        },
        Some("cat") if base_flag => match rest.as_slice() {
            [path] if !inline_flag => Command::CatBase { path: path.clone() },
            _ => return Err("uso: jig cat --base <ruta>".into()),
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
            _ => return Err("uso: jig cat [@N] <ruta> --inline [--offset N] [--length N]".into()),
        },
        Some("tree") => match rest.as_slice() {
            [] => Command::Tree { tx: None, path: None },
            [tx] if tx_token(tx) => Command::Tree { tx: Some(tx.clone()), path: None },
            [path] => Command::Tree { tx: None, path: Some(path.clone()) },
            [tx, path] if tx_token(tx) => Command::Tree {
                tx: Some(tx.clone()),
                path: Some(path.clone()),
            },
            _ => return Err("uso: jig tree [@N] [<carpeta>]".into()),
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
            _ => return Err("uso: jig cat [@N] <ruta>".into()),
        },
        Some("export") => match rest.as_slice() {
            [_] | [_, _] if verify && !green => {
                return Err(
                    "--verify va con --green: jig export --green --verify <carpeta>".into(),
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
            _ => return Err("uso: jig export [@N | --green] <carpeta destino>".into()),
        },
        Some("push") => {
            let target = match rest.as_slice() {
                [] => None,
                [url, dest] => Some((url.clone(), dest.clone())),
                _ => return Err("uso: jig push [<url> <destino>] [--new] [--dry-run | --check-tip | --confirm <id>] [--allow-tip-omissions]".into()),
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
            const USO: &str = "uso: jig git export [@N | --green[=full|fast]] [--push <remoto>] [--markers all] <carpeta del repositorio>\n     jig git import [--history] [--branch <rama>] <repositorio> --project <nombre>\n     jig git upload [--branch <rama>] [--allow-mass-delete] [--dry-run [--json]] <repositorio local> --project <nombre>\n     jig git pull <remoto> [--branch <rama>] [--dry-run]\n     jig git mirror set <remoto> [--when land|green] [--branch <rama>] (solo una persona, en su terminal) · jig git mirror off|status|run";
            let setting = matches!(rest.as_slice(), [a, b, _] if a == "mirror" && b == "set");
            if when_flag.is_some() && !setting {
                return Err("--when solo va con jig git mirror set".into());
            }
            if dry_run && rest.first().is_some_and(|c| c == "mirror") {
                return Err("jig git mirror no tiene --dry-run".into());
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
                _ => return Err(USO.into()),
            }
        }
        Some("verify") if cancel => {
            if now || full || wait || forget || dismiss.is_some() {
                return Err("uso: jig verify --cancel (va solo)".into());
            }
            no_args(&rest, Command::VerifyCancel, "verify --cancel")?
        }
        Some("verify") if accept_rules.is_some() => {
            let usage = "uso: jig verify --accept-rules @N --reason \"motivo\" (solo una persona, en su terminal)";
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
            _ => return Err("uso: jig verify --forget-receipts [@N]".into()),
        },
        Some("verify") => match dismiss {
            Some(n) if n.starts_with('@') => {
                let usage = "uso: jig verify --dismiss @N \"motivo\" (cierra la sospecha sobre ese cambio)";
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
                    .map_err(|_| "uso: jig verify --dismiss <n> \"motivo\" (n es el número del incidente)".to_string())?;
                let reason = rest.join(" ");
                if now || reason.trim().is_empty() {
                    return Err("uso: jig verify --dismiss <n> \"motivo\" (el motivo es obligatorio)".into());
                }
                Command::VerifyDismiss { incident, reason }
            }
            None if (full || wait) && !now => {
                return Err("--full y --wait van con --now: jig verify --now [--full] [--wait]".into());
            }
            None => no_args(
                &rest,
                Command::Verify { now, full, wait },
                "verify [--now [--full] [--wait] | --dismiss <n> \"motivo\"]",
            )?,
        },
        Some("reapply") => match rest.as_slice() {
            [tx] if tx_token(tx) => Command::Reapply { tx: tx.clone() },
            _ => return Err("uso: jig reapply @N (un cambio que fue revertido)".into()),
        },
        Some("revert") => match rest.as_slice() {
            [tx] if tx_token(tx) => Command::Revert {
                tx: tx.clone(),
                reason: reason_flag,
                allow_mass_delete,
            },
            _ => return Err("uso: jig revert @N --reason \"motivo\" [--dry-run]".into()),
        },
        Some("repair") => match rest.as_slice() {
            [_] if recheck && once => {
                return Err(
                    "jig repair @N --recheck no lleva --once: no llama a ningún modelo, solo vuelve a comprobar el resultado conservado".into(),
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
                    "uso: jig repair @N [--once | --recheck] [--wait] (un cambio que el verificador revirtió; --once lo intenta aunque [repair] esté apagado; --recheck vuelve a comprobar, sin modelo, el resultado conservado de un intento rechazado por el servidor)".into(),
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
            Command::Ops(crate::ops_cmd::parse(name, &rest, ops_flags)?)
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
                || format!("comando desconocido: {other}; jig help"),
                str::to_string,
            ));
        }
    };
    if discard_flag && command != Command::Release {
        return Err("--discard solo va con jig release".into());
    }
    if no_photo && command != Command::Status {
        return Err("--no-photo solo va con jig status".into());
    }
    if review_flag
        && !matches!(
            command,
            Command::Land { .. } | Command::Trunk(crate::trunk_cmd::TrunkCmd::Graft { .. })
        )
    {
        return Err("--review solo va con jig land y jig graft".into());
    }
    let extra_task_for_land = task_cli;
    if (push_new || check_tip || allow_tip_omissions || confirm_given)
        && !matches!(command, Command::Push { .. })
    {
        return Err("--new, --check-tip, --confirm y --allow-tip-omissions son de jig push".into());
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
        detail: detail_flag,
        review: review_flag,
        review_reason: review_reason_flag,
    })
}

fn no_args(rest: &[String], command: Command, name: &str) -> Result<Command, String> {
    if rest.is_empty() {
        Ok(command)
    } else {
        Err(format!("uso: jig {name} (sin argumentos)"))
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
    fn diff_takes_a_held_change() {
        assert!(matches!(
            p(&["diff", "A3", "src"]).unwrap().command,
            Command::Diff { tx: Some(id), path: Some(path), .. } if id == "A3" && path == "src"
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
                path: "a.rs".into(),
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
                links: vec![]
            }
        );
        assert_eq!(
            p(&["land", "motivo"]).unwrap().command,
            Command::Land {
                motive: "motivo".into(),
                allow_mass_delete: false,
                retry_resolver: false,
                notes_file: None,
                links: vec![]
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
                links: vec![]
            }
        );
        assert!(p(&["resolve", "a", "--mine", "--theirs"]).is_err());
        assert!(p(&["nope"]).is_err());
        assert!(p(&["status", "--json"]).unwrap().json);
    }
}
