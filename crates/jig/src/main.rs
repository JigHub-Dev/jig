#![forbid(unsafe_code)]
//! `jig`: the agent-facing client of the jig server.

mod approval_cmd;
mod clash;
mod cli;
mod client;
mod client_config;
mod clone_cmd;
mod compound_cmd;
mod cuts_local;
mod derive_cmd;
mod disco;
mod discover;
mod dossier_cmd;
mod file_card;
mod file_card_cache;
mod git_cmd;
mod git_history;
mod git_remote_export;
mod help;
mod history_cmd;
mod hook_cmd;
mod hook_install;
mod hook_probe;
mod language;
mod link;
mod login_cmd;
mod main_cmd;
mod mark_cmd;
mod metrics_cmd;
mod newcomer;
mod notice;
mod ops_cmd;
mod pending_land;
mod permit;
mod push_cmd;
mod push_content;
mod push_fichas;
mod push_limits;
mod push_manifests;
mod push_paths;
mod push_walk;
mod remote_helper;
mod remove_cmd;
mod render;
mod render_board;
mod render_verify;
mod run;
mod runner_cmd;
mod search_cmd;
mod service;
mod stale;
mod stored;
mod style;
mod term;
mod trunk_cmd;
mod trust_cmd;
mod update_cmd;
mod upload_pack;
mod watch;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_runner::remote::{Remote, server_url, session_dir};
use std::path::PathBuf;
use std::process::{Command as Process, ExitCode};
use std::time::{Duration, Instant};
use term::{err, out};

use jig_types::lang::{self, Lang, Text};
use jig_types::{msg, tr};
use serde_json::{Value, json};

use cli::{Cli, Command};
use client::{Client, new_request_id};
use discover::{FolderInfo, default_home, explicit_home, find_folder, member, read_env};
use run::run_with_timeout;

// lang:begin

/// Exit code for invalid arguments.
const EXIT_USAGE: u8 = 2;
/// Exit code of `jig test` where `[verify] agents_test = false` (the same as `Unsupported`).
const EXIT_NO_AGENT_TESTS: u8 = 8;
/// What `jig test` and `jig start` say there.
pub(crate) const NO_AGENT_TESTS: Text = msg!(
    es: "no corras pruebas; las corre el servidor antes del release",
    en: "do not run tests; the server runs them before the release",
);
/// Exit code for retryable failures (busy, server unavailable).
const EXIT_RETRY: u8 = 5;
/// Default limit of `jig test` in seconds when the server does not send one.
const DEFAULT_TEST_TIMEOUT_S: u64 = 1800;
/// Exit code of a `jig land` with nothing of its own to enter (contract F7 §2.3).
const EXIT_NOTHING: u8 = 7;
/// The commands of a cloned project wait for the person at this machine (`jig trust`).
const EXIT_UNTRUSTED: u8 = 14;
/// Exit code for everything else.
const EXIT_OTHER: u8 = 1;

/// A failed request.
enum Fail {
    /// The server answered with an error object (and the whole response).
    Server { error: Value, response: Value },
    /// The server could not be reached.
    Down(String),
}

/// Set once this command has printed that its `land` left the folder behind the tip.
static SAID_BEHIND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct App {
    cli: Cli,
    client: Client,
    folder: Option<FolderInfo>,
}

fn main() -> ExitCode {
    // Before any thread: the environment is only changed now.
    jig_fs::ensure_home();
    // Before any process is started: a `jigd` must not hold the pipes of whoever called `jig`.
    #[cfg(windows)]
    jig_fs::keep_std_handles();
    let args: Vec<String> = std::env::args().skip(1).collect();
    language::apply(None);
    // Git runs its remote helpers by name: `git-remote-jig` is this binary under another name.
    let called_as = std::env::args_os()
        .next()
        .and_then(|a| PathBuf::from(a).file_name().map(|n| n.to_os_string()));
    let helper = format!("git-remote-jig{}", std::env::consts::EXE_SUFFIX);
    if called_as.is_some_and(|n| n == "git-remote-jig" || n == helper.as_str()) {
        return ExitCode::from(remote_helper::run(&args));
    }
    // A runner is not a client of the local server: it has its own connection and arguments.
    // `runner allow|deny|revoke` are the exception: they ask this machine's server.
    let admits = args
        .get(1)
        .is_some_and(|a| matches!(a.as_str(), "allow" | "deny" | "revoke"));
    if args.first().is_some_and(|a| a == "runner") && !admits {
        if cfg!(windows) {
            return ExitCode::from(not_on_windows("jig runner"));
        }
        return ExitCode::from(runner_cmd::run(&args[1..]));
    }
    if args.first().is_some_and(|a| a == "clone") {
        return ExitCode::from(clone_cmd::run(&args[1..]));
    }
    // What the hooks start apart so they never wait for the network.
    if args.first().is_some_and(|a| a == "file-card-refresh") {
        return ExitCode::from(file_card_cache::refresh_apart(&args[1..]));
    }
    if args.first().is_some_and(|a| a == "tip-refresh") {
        return ExitCode::from(notice::refresh_apart(&args[1..]));
    }
    if args.first().is_some_and(|a| a == "clash-refresh") {
        return ExitCode::from(clash::refresh_apart(&args[1..]));
    }
    // Nor is logging in to another machine's server.
    if args.first().is_some_and(|a| a == "login") {
        return ExitCode::from(login_cmd::run(&args[1..]));
    }
    ExitCode::from(run(&args))
}

/// Says that `what` is not in jig for Windows.
fn not_on_windows(what: &str) -> u8 {
    err(&refusal(
        &tr!(es: "{what} todavía no está en jig para Windows: hazlo desde macOS, Linux o WSL2", en: "{what} is not in jig for Windows yet: do it from macOS, Linux or WSL2"),
    ));
    EXIT_OTHER
}

/// `file` (relative to the current directory or absolute) as a path inside `root`, when it is one.
fn path_inside(root: &std::path::Path, file: &str) -> Option<String> {
    let abs = jig_fs::canonicalize(file).ok()?;
    let root = jig_fs::canonicalize(root).ok()?;
    let rel = abs.strip_prefix(&root).ok()?;
    rel.to_str().map(str::to_string).filter(|r| !r.is_empty())
}

/// With `--json`, an error said here (not by a server) as data too.
pub(crate) fn json_error(code: &str, message: &str, details: serde_json::Value) {
    out(&format!(
        "{}\n",
        json!({"ok": false, "error": {"code": code, "message": message, "details": details}})
    ));
}

fn run(args: &[String]) -> u8 {
    // The hooks of Claude Code: nothing may delay or break them (contract F6 §1.3).
    if args.first().map(String::as_str) == Some("hook")
        && !matches!(args.get(1).map(String::as_str), Some("--help" | "-h"))
    {
        if args.get(1).map(String::as_str) == Some("probe") {
            return hook_probe::run(&args[2..]);
        }
        return hook_cmd::run(args.get(1).map_or("", String::as_str));
    }
    let mut cli = match cli::parse(args) {
        Ok(c) => c,
        Err(message) => {
            // With `--json`, both streams say what they always said.
            let json = args.iter().any(|a| a == "--json");
            let said = match json {
                true => message.clone(),
                false => cli::shown(args, &message),
            };
            err(&format!("{said}\n"));
            if json && cli::is_unknown_command(args, &message) {
                json_error(
                    "InvalidArgument",
                    &message,
                    json!({"reason": "unknown_command"}),
                );
            }
            if let Some(home) = default_home(None) {
                // What is written down is in Spanish: the line is read again in it.
                let kept = {
                    let _spanish = lang::enter(Some(Lang::Es));
                    cli::parse(args).err().unwrap_or(message)
                };
                cuts_local::record_usage(&home, args.first().map(String::as_str), &kept);
            }
            return EXIT_USAGE;
        }
    };
    if cli.json {
        term::speak_json();
    }
    // The saved choice of the home named on the line, not only of the usual one.
    if cli.home.is_some() {
        language::apply(cli.home.as_deref());
    }
    if let Command::Help { topic } = &cli.command {
        out(&help::text(topic.as_deref()));
        return 0;
    }
    if let Command::Config { lang } = &cli.command {
        return language::run(*lang, cli.home.as_deref(), cli.json);
    }
    if let Command::AutoPhotos { on } = &cli.command {
        return language::auto_photos(*on, cli.home.as_deref(), cli.json);
    }
    let here = std::env::current_dir().ok().and_then(|d| find_folder(&d));
    if cli.command == Command::Version {
        let home = explicit_home(cli.home.as_deref())
            .or_else(|| here.as_ref().map(|f| f.home.clone()))
            .or_else(|| default_home(None));
        let Some(home) = home else {
            err(msg!(es: "No se pudo determinar JIG_HOME (define JIG_HOME)\n", en: "Could not determine JIG_HOME (set JIG_HOME)\n").get());
            return EXIT_USAGE;
        };
        return newcomer::version(&home, cli.json);
    }
    // Works on the files and the mounts of the home, with `jigd` stopped: no server.
    if let Command::Disco(cmd) = &cli.command {
        return disco::run_cmd(cmd, cli.home.as_deref(), cli.json);
    }
    // A link of `jig start --link` whose folder is gone: from inside it, or `status` next to it.
    if link::for_people()
        && let Some(base) = default_home(cli.home.as_deref())
    {
        let at = std::env::var_os("PWD").map(std::path::PathBuf::from);
        let beside = (cli.command == Command::Status && here.is_none())
            .then(|| std::env::current_dir().ok())
            .flatten();
        if let Some(message) = link::broken(&base, at.as_deref(), beside.as_deref()) {
            err(&format!("{message}\n"));
            return EXIT_USAGE;
        }
    }
    // `JIG_FOLDER_PATH=<path>` names the folder (`JIG_FOLDER` is the folder's id, set for the project's own commands) when the command runs somewhere else (P14: a sub-agent's commands
    // start in its parent's directory).
    let folder = std::env::var_os("JIG_FOLDER_PATH")
        .filter(|p| !p.is_empty())
        .and_then(|p| find_folder(std::path::Path::new(&p)))
        .or_else(|| here.clone());
    let folder = match &cli.folder_path {
        Some(path) => match named_folder(path, here.as_ref()) {
            Ok(f) => Some(f),
            Err(message) => {
                err(&refusal(&message));
                return EXIT_USAGE;
            }
        },
        None => folder,
    };
    let folder = match compound_cmd::release_target(&mut cli, folder) {
        Ok(folder) => folder,
        Err(message) => {
            err(&refusal(&message));
            return EXIT_USAGE;
        }
    };
    // Checked again where `jigd` is reached; here for the commands that do not get that far.
    if let Err(message) = discover::check_home_flag(cli.home.as_deref()) {
        err(&format!("{message}\n"));
        return EXIT_USAGE;
    }
    // An explicit home (`--home`, `JIG_HOME`) wins over the folder marker, which names the home it was created for:
    // a harness that runs `jig` against its own home from a directory inside a folder must not reach the real server.
    let explicit_home = explicit_home(cli.home.as_deref());
    // The working commands of a folder reach the server of that folder and no other.
    let bound = folder.as_ref().filter(|_| is_working(&cli.command));
    if let Some(message) =
        bound.and_then(|f| elsewhere(f, explicit_home.as_deref(), cli.server.as_deref()))
    {
        err(&refusal(&message));
        return EXIT_USAGE;
    }
    if let Some(message) = folder.as_ref().and_then(|f| not_yours(f, &cli)) {
        err(&refusal(&message));
        return EXIT_USAGE;
    }
    // A folder of a server's clone lives in that server's home, inside whichever home was asked for.
    // Without one, the marker's home counts only when it is one of the user's (see `discover`).
    let home = match (explicit_home, &folder) {
        (Some(asked), Some(f)) => member(&f.marker_home, &asked).unwrap_or(asked),
        (Some(asked), None) => asked,
        (None, Some(f)) if f.refused => {
            err(
                &tr!(es: "{} dice que su servidor está en {}, que no es ~/.jig ni uno de ~/.jig/remotes/: no se usa (¿viene de un archivo descargado?); si es un hogar de jig tuyo, dilo con JIG_HOME=<ruta>\n", en: "{} says its server is at {}, which is not ~/.jig or one of ~/.jig/remotes/: it is not used (does it come from a downloaded file?); if it is a jig home of yours, say it with JIG_HOME=<path>\n",
                    term::line(&f.root.join(".jig/folder.json").to_string_lossy()),
                    term::line(&f.marker_home.to_string_lossy())
                ),
            );
            return EXIT_USAGE;
        }
        (None, Some(f)) => f.home.clone(),
        (None, None) => {
            let Some(home) = default_home(None) else {
                err(msg!(es: "No se pudo determinar JIG_HOME (define JIG_HOME)\n", en: "Could not determine JIG_HOME (set JIG_HOME)\n").get());
                return EXIT_USAGE;
            };
            home
        }
    };
    let socket = jig_fs::socket_path(&home);
    // A working folder knows its server: the variable only counts outside one.
    // In a folder, the server was checked above to be the folder's own, which `home` already is.
    let server = cli.server.clone().filter(|_| bound.is_none()).or_else(|| {
        std::env::var("JIG_REMOTE")
            .ok()
            .filter(|u| !u.is_empty() && folder.is_none())
    });
    // An upload writes the trunk and the history is only the server's: from a folder of a clone both
    // go to the server the clone came from.
    let upstream = matches!(
        cli.command,
        Command::GitUpload { .. } | Command::GitExport { .. }
    );
    let server = server.or_else(|| {
        let project = (cli.project.as_deref()).or(folder.as_ref().map(|f| f.project.as_str()));
        saved_server(&home)
            .filter(|_| upstream && project.is_some_and(|p| clone_cmd::cloned(&home, Some(p))))
    });
    // A project cloned from that server is served here, by the `jigd` of the server's home; anything
    // else goes to the server itself. What only the server decides goes to it even for a clone.
    let server_decides = matches!(
        cli.command,
        Command::RunnerRevoke { .. }
            | Command::RunnerAllow { .. }
            | Command::Derive(derive_cmd::DeriveCmd::Group { .. })
            | Command::Derive(derive_cmd::DeriveCmd::Public { .. })
            | Command::Derive(derive_cmd::DeriveCmd::ServerExec { .. })
            | Command::GitUpload { .. }
            | Command::GitExport { .. }
            | Command::Ops(ops_cmd::OpsCmd::Health { .. })
    );
    let (mut home, mut socket, mut remote) = (home, socket, None);
    let mut upstream = None;
    if let Some(url) = server {
        let opened = server_url(&url).and_then(|url| {
            // In a folder of a clone, `home` is already the directory with that server's session.
            let dir = if server_decides && saved_server(&home).as_deref() == Some(url.as_str()) {
                home.clone()
            } else {
                session_dir(&home, &url)
            };
            if !server_decides && clone_cmd::cloned(&dir, cli.project.as_deref()) {
                if cli.server.is_some() {
                    upstream = Some((dir.clone(), url));
                }
                Ok((Some(dir), None))
            } else {
                Remote::open(&dir, &url).map(|remote| (None, Some(remote)))
            }
        });
        match opened {
            Ok((Some(dir), _)) => {
                socket = jig_fs::socket_path(&dir);
                home = dir;
            }
            Ok((None, direct)) => remote = direct,
            Err(e) => {
                err(&format!("{}\n", term::line(&e.message)));
                if cli.json && e.details["reason"] == "not_signed_in" {
                    json_error(e.code.as_str(), &e.message, e.details);
                }
                return EXIT_USAGE;
            }
        }
    }
    // A new home on a Windows drive (WSL) is refused before the client writes anything in it.
    if let (None, Err(why)) = (&remote, jig_fs::check_home_mount(&home)) {
        err(&format!("{why}\n"));
        return EXIT_USAGE;
    }
    let app = App {
        client: Client {
            socket,
            home,
            autostart: !cli.no_autostart,
            remote,
            upstream,
        },
        cli,
        folder,
    };
    let code = app.dispatch();
    app.news();
    code
}

/// The commands of the daily cycle: in a folder they stay on the folder's server and read its files only.
fn is_working(command: &Command) -> bool {
    matches!(
        command,
        Command::Start { .. }
            | Command::Sync
            | Command::Status
            | Command::Log { .. }
            | Command::Show { .. }
            | Command::ShowDiff { .. }
            | Command::Diff { .. }
            | Command::Cat { .. }
            | Command::CatInline { .. }
            | Command::CatBase { .. }
            | Command::Why { .. }
            | Command::Land { .. }
            | Command::Release { .. }
            | Command::Remove { .. }
    )
}

/// The commands whose reach `jigd` limits when they run in a folder.
fn is_scoped(command: &Command) -> bool {
    is_working(command)
        || matches!(
            command,
            Command::Test { .. }
                | Command::Resolve { .. }
                | Command::Undo { .. }
                | Command::Discard { .. }
                | Command::Split { .. }
                | Command::Adopt { .. }
        )
}

/// A refusal of this client: the word in red, then why.
fn refusal(why: &str) -> String {
    let word = msg!(es: "No permitido", en: "Not allowed").get();
    style::head(style::bad(word), why)
}

/// Why a command that writes cannot name what it names, as far as the marker tells; `jigd` checks
/// the rest.
fn not_yours(folder: &FolderInfo, cli: &Cli) -> Option<String> {
    let by_name = matches!(cli.command, Command::Release { folder: Some(_) });
    if !is_scoped(&cli.command) || is_read(&cli.command) || by_name {
        return None;
    }
    let only = |what: String| {
        Some(
            tr!(es: "{what} no es de tu carpeta {}: solo se escribe en ella y en las de sus subagentes", en: "{what} is not of your folder {}: you only write in it and in those of its subagents",
                folder.folder
            ),
        )
    };
    let another = |p: &&String| !p.eq_ignore_ascii_case(&folder.project);
    if let Some(project) = cli.project.as_ref().filter(another) {
        return only(tr!(es: "el proyecto {}", en: "project {}", term::line(project)));
    }
    if let Some(other) = cli
        .folder
        .as_ref()
        .filter(|f| f.rsplit_once('-').is_none_or(|(p, _)| p != folder.project))
    {
        return only(tr!(es: "la carpeta {}", en: "folder {}", term::line(other)));
    }
    let owner = folder.agent.as_deref()?;
    let other = cli
        .agent
        .as_deref()
        .filter(|a| *a != owner && !a.starts_with(&format!("{owner}/")))?;
    (!matches!(cli.command, Command::Start { .. })).then(|| {
        tr!(es: "la carpeta {} es de {}: desde ella no se actúa como {}", en: "folder {} belongs to {}: you cannot act as {} from it",
            folder.folder,
            term::line(owner),
            term::line(other)
        )
    })
}

fn is_read(command: &Command) -> bool {
    matches!(
        command,
        Command::Status
            | Command::Log { .. }
            | Command::Show { .. }
            | Command::ShowDiff { .. }
            | Command::Diff { .. }
            | Command::Cat { .. }
            | Command::CatInline { .. }
            | Command::CatBase { .. }
            | Command::Why { .. }
            | Command::Remove { prepare: false, .. }
    )
}

/// Why `--home`, `JIG_HOME` or `--server` cannot be used in `folder`: they name a server that is not its own.
fn elsewhere(
    folder: &FolderInfo,
    home: Option<&std::path::Path>,
    server: Option<&str>,
) -> Option<String> {
    let root = term::line(&folder.root.to_string_lossy());
    let own = match home {
        Some(asked) => match member(&folder.marker_home, asked) {
            Some(own) => own,
            None => {
                return Some(
                    tr!(es: "{root} es una carpeta de jig y su hogar es {}: no se admite otro con --home o JIG_HOME ({}); quítalo, o sal de la carpeta", en: "{root} is a jig folder and its home is {}: no other is accepted with --home or JIG_HOME ({}); remove it, or leave the folder",
                        term::line(&folder.marker_home.to_string_lossy()),
                        term::line(&asked.to_string_lossy())
                    ),
                );
            }
        },
        None => folder.home.clone(),
    };
    let asked = server?;
    let saved = saved_server(&own);
    (server_url(asked).ok().is_none() || server_url(asked).ok() != saved).then(|| {
        tr!(es: "{root} es una carpeta de jig y su servidor es el suyo: no se admite --server {}; quítalo, o sal de la carpeta", en: "{root} is a jig folder and it has its own server: --server {} is not accepted; remove it, or leave the folder",
            term::line(asked)
        )
    })
}

/// The server whose clones `home` holds, when it is the home of one.
fn saved_server(home: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(home.join(client::SERVER_FILE))
        .ok()
        .and_then(|s| server_url(s.trim()).ok())
}

/// The folder `--folder-path` names: the one the command runs in, or one made from it for a sub-agent.
fn named_folder(path: &str, here: Option<&FolderInfo>) -> Result<FolderInfo, String> {
    let real = |p: &std::path::Path| jig_fs::canonicalize(p).ok();
    let named = find_folder(std::path::Path::new(path))
        .filter(|f| real(&f.root) == real(std::path::Path::new(path)));
    match (named, here) {
        (Some(f), Some(here))
            if f.marker_home == here.marker_home
                && (f.folder == here.folder || f.parent.as_ref() == Some(&here.folder)) =>
        {
            Ok(f)
        }
        _ => Err(
            tr!(es: "--folder-path solo admite la carpeta de jig en la que estás o la de un subagente suyo: {} no lo es", en: "--folder-path only takes the jig folder you are in or one of a subagent of it: {} is neither",
                term::line(path)
            ),
        ),
    }
}

/// The notes file a `land` in a folder may read: `-`, or a file that really is inside the folder.
fn notes_source(file: &str, folder: Option<&FolderInfo>) -> Result<String, String> {
    match folder {
        Some(f) if file != "-" => path_inside(&f.root, file)
            .map(|rel| f.root.join(rel).to_string_lossy().into_owned())
            .ok_or_else(|| {
                tr!(es: "--notes-file solo lee archivos de la carpeta, y {} no está en ella (o no existe): usa --notes - con la entrada estándar", en: "--notes-file only reads files of the folder, and {} is not in it (or does not exist): use --notes - with standard input",
                    term::line(file)
                )
            }),
        _ => Ok(file.to_string()),
    }
}

impl App {
    /// The server's project this command is about, when it is a clone's or a `--server`'s.
    fn watched(&self) -> Option<notice::Watched> {
        let project = self
            .cli
            .project
            .clone()
            .or_else(|| self.folder.as_ref().map(|f| f.project.clone()))?;
        let trunk = self
            .trunk_in_context()
            .unwrap_or_else(|| jig_types::trunk::PRINCIPAL.to_string());
        match &self.client.remote {
            Some(remote) => Some(notice::Watched::new(
                remote.dir(),
                remote.url(),
                &project,
                &trunk,
                None,
            )),
            None => {
                // Only the folder of this very clone and project says what is "yours".
                let folder = self
                    .folder
                    .clone()
                    .filter(|f| f.project == project && f.home == self.client.home);
                notice::Watched::of_clone(&self.client.home, &project, &trunk, folder)
            }
        }
    }

    /// After any command: whether the server's trunk has changes not told yet.
    fn news(&self) {
        // Not with `--json`, which a program reads, nor after `start`, whose folder is at the tip.
        if self.cli.json
            || matches!(
                self.cli.command,
                Command::Help { .. }
                    | Command::Hook { .. }
                    | Command::Watch
                    | Command::Start { .. }
                    // Nothing is written back into a folder just detached.
                    | Command::Main { forget: true, .. }
            )
        {
            return;
        }
        let Some(watched) = self.watched() else {
            return;
        };
        if matches!(self.cli.command, Command::Sync | Command::Land { .. }) {
            watched.drop_pending();
        } else if let Some(text) = watched.take_pending() {
            err(&text);
        }
        watched.refresh();
        // A `land` that said the folder stays behind has told it: what the notice would say counts
        // as told.
        let said = SAID_BEHIND.load(std::sync::atomic::Ordering::Relaxed);
        if let Some(text) = watched.compose()
            && !said
        {
            err(&text);
        }
    }

    /// `jig watch`: the server's stream for a clone or `--server`; for this machine's own projects,
    /// the local diary.
    fn run_watch(&self, project: &str) -> u8 {
        let trunk = self
            .trunk_in_context()
            .unwrap_or_else(|| jig_types::trunk::PRINCIPAL.to_string());
        if let Some(remote) = &self.client.remote {
            return watch::follow(remote.dir(), remote.url(), project, &trunk, self.cli.json);
        }
        if let Ok(url) = std::fs::read_to_string(self.client.home.join(client::SERVER_FILE)) {
            return watch::follow(
                &self.client.home,
                url.trim(),
                project,
                &trunk,
                self.cli.json,
            );
        }
        let mut cursor: Option<u64> = None;
        loop {
            let args = json!({"project": project, "after": cursor, "wait_ms": 25_000});
            let response = match self.request("events", args) {
                Ok(r) => r,
                Err(fail) => return self.report(fail),
            };
            let mut result = response["result"].clone();
            term::flatten(&mut result);
            if cursor.is_some() {
                for event in result["events"].as_array().into_iter().flatten() {
                    if event["type"] != "land_entered" {
                        continue;
                    }
                    if self.cli.json {
                        out(&format!("{event}\n"));
                    } else {
                        out(&watch::line(event));
                    }
                }
            }
            cursor = result["cursor"].as_u64().or(cursor);
        }
    }

    fn dispatch(&self) -> u8 {
        if cfg!(windows)
            && matches!(
                self.cli.command,
                Command::GitPull { .. }
                    | Command::GitUpload { .. }
                    | Command::GitExport { .. }
                    | Command::GitImport { .. }
                    | Command::GitIndex { .. }
                    | Command::GitMirror { .. }
                    | Command::GitMirrorSet { .. }
                    | Command::GitMirrorOff
                    | Command::GitMirrorStatus
                    | Command::GitMirrorRun
            )
        {
            return not_on_windows("jig git");
        }
        let needs_folder = matches!(
            self.cli.command,
            Command::Status
                | Command::Test { .. }
                | Command::Land { .. }
                | Command::Sync
                | Command::Split { .. }
                | Command::Adopt { .. }
                | Command::Resolve { .. }
                | Command::Undo { .. }
                | Command::Discard { .. }
                | Command::CatBase { .. }
                | Command::Photos
                | Command::Release { folder: None }
        );
        let folder = self.folder.as_ref();
        if needs_folder && folder.is_none() {
            let message = msg!(es: "esta no tiene .jig/folder.json: no es una carpeta de trabajo de jig", en: "this folder has no .jig/folder.json: it is not a jig work folder");
            let mine = self.start_agent().map(|me| self.own_folders(&me));
            let after = mine.filter(|list| !list.is_empty()).unwrap_or_else(|| {
                style::next(msg!(es: "jig start \"tarea\" (si borraste la tuya a mano, con la misma tarea)", en: "jig start \"task\" (if you deleted yours by hand, with the same task)").get())
            });
            let word = style::bad(msg!(es: "Sin carpeta", en: "No folder").get());
            err(&(style::head(word, message.get()) + &after));
            // The variant's name (`Land`, `Test`…) is all that is kept of the command line.
            let shown = format!("{:?}", self.cli.command);
            let word = shown
                .split(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or("");
            cuts_local::record_usage(&self.client.home, Some(&word.to_lowercase()), message.es);
            return EXIT_USAGE;
        }
        let id = self
            .cli
            .folder
            .as_ref()
            .map(|f| json!(f))
            .or_else(|| folder.map(|f| json!(f.folder)));
        let fid = || id.clone().unwrap_or(Value::Null);
        let agent = self.agent_id();
        match &self.cli.command {
            Command::Help { .. }
            | Command::Hook { .. }
            | Command::Version
            | Command::Config { .. }
            | Command::AutoPhotos { .. }
            | Command::Disco(_) => 0,
            Command::Update { check } => self.update(*check),
            Command::Init { dir, template } => self.init(dir.as_deref(), *template),
            Command::Open { target, editor } => self.open(target.as_deref(), *editor),
            Command::Main {
                dir,
                follow,
                guard,
                forget,
            } => match guard {
                Some(on) => self.main_guard_cmd(*on),
                None => self.main_cmd(dir.as_deref(), *follow, *forget),
            },
            Command::Watch => self.with_project(|p| self.run_watch(p)),
            Command::Approval(cmd) => self.approval(cmd),
            Command::Derive(cmd) => self.derive(cmd),
            Command::Ops(cmd) => self.ops(cmd),
            Command::Metrics(cmd) => self.metrics(cmd),
            Command::Mark(cmd) => self.mark(cmd),
            Command::Trunk(cmd) => self.trunk(cmd),
            Command::Import { dir, template } => {
                let Some(project) = self.cli.project.clone() else {
                    err(msg!(es: "uso: jig import <carpeta> --project <nombre> [--template]\n", en: "usage: jig import <folder> --project <name> [--template]\n").get());
                    return EXIT_USAGE;
                };
                let abs = absolute(dir);
                let r = self.request(
                    "import",
                    json!({"project": project, "dir": abs, "template": template}),
                );
                if r.is_ok() && self.client.remote.is_none() {
                    newcomer::remember_source(&self.client.home, &abs, &project);
                }
                let r = r.map(|mut r| {
                    newcomer::size_left_out(&mut r["result"], &abs);
                    r
                });
                self.finish(r, |v| {
                    style::before_next(
                        render::import(v, &abs.to_string_lossy()),
                        &newcomer::left_out_text(v),
                    )
                })
            }
            Command::Start { task, link } => {
                let project = match self.project() {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                // Before anything is made: what is already there is never touched.
                let link = match link.as_deref().map(link::place).transpose() {
                    Ok(l) => l,
                    Err(message) => {
                        err(&format!("{message}\n"));
                        return EXIT_USAGE;
                    }
                };
                // Without an agent id the server never hands back a busy folder for the same task.
                let agent = self.start_agent();
                let (model, human) = (self.declared_model(), self.declared_human());
                let (responsible, responsible_kind) =
                    (self.declared_responsible(), self.declared_responsible_kind());
                let r = self.request(
                    "start",
                    json!({"project": project, "task": task, "agent": agent, "model": model, "human": human, "responsible": responsible, "responsible_kind": responsible_kind}),
                );
                let folder = r.as_ref().ok().and_then(|v| v["result"]["path"].as_str());
                let folder = folder.map(std::path::PathBuf::from);
                let mode = r
                    .as_ref()
                    .ok()
                    .and_then(|v| v["result"]["clone_mode"].as_str().map(str::to_string));
                let mut extra = String::new();
                let mut unlinked = None;
                if let (Some((path, name)), Some(folder)) = (link, folder) {
                    let again = format!(
                        "jig --project {} start {} --link {}",
                        link::quoted(std::path::Path::new(&project)),
                        link::quoted(std::path::Path::new(task)),
                        link::quoted(std::path::Path::new(&name)),
                    );
                    match link::make(&self.client.home, &path, &folder, &again) {
                        Ok(()) => extra = style::plain(&format!("cd {name}")),
                        Err(e) => unlinked = Some(e),
                    }
                }
                if !self.cli.json
                    && let Some(home) = discover::default_home(self.cli.home.as_deref())
                    && let Some(note) =
                        disco::hint(&home, mode.as_deref(), cfg!(target_os = "linux"))
                {
                    extra.push_str(note);
                }
                if cfg!(windows) {
                    extra.push_str(&style::plain(msg!(es: "en Windows jig no ejecuta los comandos del proyecto (setup, pruebas, verificación)", en: "on Windows jig does not run the project's commands (setup, tests, verification)").get()));
                }
                let code = self.finish(r, |v| style::before_next(render_verify::start(v), &extra));
                if let Some(e) = unlinked {
                    err(&tr!(es: "La carpeta quedó lista, sin enlace: {e}\n", en: "The folder is ready, without a link: {e}\n"));
                    return EXIT_USAGE;
                }
                code
            }
            Command::Status => {
                let r = self.request(
                    "status",
                    json!({"folder": fid(), "agent": agent, "no_photo": self.cli.no_photo, "follow": true}),
                );
                let detail = self.cli.detail;
                let shown = self.finish(
                    r.map(|v| with_detail(v, detail && !self.cli.json)),
                    render_verify::status,
                );
                self.pending_note();
                shown
            }
            Command::Sync => {
                let r = self.request(
                    "sync",
                    json!({"folder": fid(), "agent": agent, "resolve": true}),
                );
                let code = conflict_exit(&r);
                let detail = self.cli.detail && !self.cli.json;
                let shown = self.finish(r.map(|v| with_detail(v, detail)), render_verify::sync);
                self.pending_note();
                if shown == 0 { code } else { shown }
            }
            Command::Land {
                motive,
                allow_mass_delete,
                retry_resolver,
                notes_file,
                links,
                release,
            } => {
                let read = |f: &str| notes_source(f, folder).and_then(|f| dossier_cmd::read_notes(&f));
                let notes = match notes_file.as_deref().map(read) {
                    Some(Ok(text)) => Some(text),
                    Some(Err(message)) => {
                        err(&refusal(&message));
                        return EXIT_USAGE;
                    }
                    None => None,
                };
                // A reason over the limit is not refused: what does not fit opens the notes.
                let (motive, overflow) = cli::split_reason(motive);
                let notes = match (overflow, notes) {
                    (Some(rest), Some(notes)) => Some(format!("{rest}\n\n{notes}")),
                    (Some(rest), None) => Some(rest.to_string()),
                    (None, notes) => notes,
                };
                let links: Vec<Value> = links
                    .iter()
                    .map(|(kind, to)| json!({"kind": kind, "to": to}))
                    .collect();
                // A notes file inside the folder is not part of the change: the server leaves it out.
                let inside = notes_file
                    .as_deref()
                    .filter(|f| *f != "-")
                    .zip(folder)
                    .and_then(|(f, info)| path_inside(&info.root, f));
                let (model, human) = (self.declared_model(), self.declared_human());
                let (responsible, responsible_kind) =
                    (self.declared_responsible(), self.declared_responsible_kind());
                // A `land` still without an answer goes again as written, reason included.
                let waiting = id.as_ref().and_then(Value::as_str).map_or_else(Vec::new, |f| {
                    pending_land::waiting_reasons(&self.pending_land_file(f))
                });
                let r = self.request(
                    "land",
                    json!({"folder": fid(), "agent": agent, "responsible": responsible, "responsible_kind": responsible_kind, "motive": motive, "allow_mass_delete": allow_mass_delete, "retry_resolver": retry_resolver, "notes": notes, "notes_file": inside, "links": links, "model": model, "human": human, "author": self.cli.author, "paths": self.cli.paths, "replace": self.cli.replace, "clobber_guard": true, "task": self.cli.task, "dry_run": self.cli.dry_run, "mine": self.cli.mine, "as": self.cli.as_agent, "with_shared": self.cli.with_shared, "review": self.cli.review, "review_reason": self.cli.review_reason}),
                );
                let r = r.map_err(with_spaced_paths);
                let mut kept = None;
                let r = match r {
                    Ok(mut v) => {
                        kept = self.kept_reason(&mut v, &waiting, motive);
                        // Said only of the reason of this command: another one has none of it.
                        if overflow.is_some() && kept.is_none() {
                            say_reason_moved(&mut v);
                        }
                        Ok(v)
                    }
                    other => other,
                };
                let r = match r {
                    Ok(v) if *release && v["result"]["landed"] == true => {
                        return self.release_landed(v, &fid(), &agent);
                    }
                    other => other,
                };
                let pending = approval_cmd::is_pending(&r);
                let nothing = matches!(&r, Ok(v) if v["result"]["nothing_to_land"] == true);
                // What the first line and the next step say that only the command line knows.
                let dossier = notes.is_some() || !links.is_empty();
                let shown = self.finish(r, |v| {
                    let mut v = v.clone();
                    let reason = kept.as_deref().unwrap_or(motive);
                    v["motive"] = json!(render::short(&term::line(reason), 60));
                    v["with_dossier"] = json!(dossier);
                    if self.cli.folder.is_none()
                        && folder.is_some_and(|f| discover::is_main(&f.root))
                    {
                        v["main"] = json!(true);
                    }
                    if v["landed"] == true && v["base_tx"].is_u64() {
                        SAID_BEHIND.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    if v["queued"] == true && *release {
                        v["release_waits"] = json!(true);
                    }
                    render_verify::land(&v)
                });
                if shown == 0 && pending {
                    approval_cmd::EXIT_PENDING
                } else if shown == 0 && nothing {
                    EXIT_NOTHING
                } else {
                    shown
                }
            }
            Command::Split { groups, dry_run } => {
                let groups: Vec<Value> = groups
                    .iter()
                    .map(|g| json!({"paths": g.paths, "task": g.task, "motive": g.motive}))
                    .collect();
                let r = self.request(
                    "split",
                    json!({"folder": fid(), "agent": agent, "groups": groups, "replace": self.cli.replace, "clobber_guard": true, "dry_run": dry_run}),
                );
                self.finish(r, render_verify::split)
            }
            Command::Adopt { child } => {
                let r = self.request(
                    "adopt",
                    json!({"folder": fid(), "agent": agent, "child": child}),
                );
                self.finish(r, render_verify::adopt)
            }
            Command::Resolve { paths, take } => self.resolve(paths, take, &fid(), &agent),
            Command::Undo { photo, paths } if paths.is_empty() => {
                let r = self.request(
                    "undo",
                    json!({"folder": fid(), "agent": agent, "photo": photo}),
                );
                self.finish(r, render::undo)
            }
            Command::Undo { photo, paths } => self.restore_paths(
                json!({"folder": fid(), "agent": agent, "photo": photo, "paths": paths}),
            ),
            Command::Discard { paths, all } => {
                let r = self.request(
                    "discard",
                    json!({"folder": fid(), "agent": agent, "paths": paths, "all": all}),
                );
                self.finish(r, render::discard)
            }
            Command::CatBase { path } => {
                let args = json!({"folder": fid(), "agent": agent, "path": path});
                let r = self.request("cat", args.clone());
                self.cat(r, args)
            }
            Command::Photos => {
                let r = self.request("photos", json!({"folder": fid(), "agent": agent}));
                self.finish(r, render::photos)
            }
            Command::Release { folder: None } => {
                self.show_released(self.release_request(&fid(), &agent))
            }
            Command::Release { folder: Some(named) } => self.release_named(named),
            Command::Test { command, full } => match folder {
                Some(f) => self.run_test(f, command, *full),
                None => EXIT_USAGE,
            },
            Command::Log {
                limit,
                path,
                agent: by,
                since,
                extra,
            } => self.with_project(|p| {
                let mut args = json!({"project": p, "limit": limit, "path": path, "agent": by, "since": since});
                if !extra.is_empty() {
                    for (key, v) in [
                        ("before", &extra.before),
                        ("after", &extra.after),
                        ("from", &extra.from),
                        ("to", &extra.to),
                        ("order", &extra.order),
                        ("human", &extra.human),
                        ("responsible", &extra.responsible),
                        ("task", &extra.task),
                        ("kind", &extra.kind),
                        ("until", &extra.until),
                        ("text", &extra.text),
                    ] {
                        if let Some(v) = v {
                            args[key] = json!(v);
                        }
                    }
                    if extra.count {
                        args["count"] = json!(true);
                    }
                    if extra.with_markers {
                        args["with_markers"] = json!(true);
                    }
                }
                let mut r = self.request("log", args);
                if let (Ok(answer), Some(path)) = (&mut r, path) {
                    self.warn_folder_log(p, path, answer);
                }
                let filtered = path.is_some() || by.is_some() || since.is_some();
                self.finish(r, |v| {
                    render_verify::log(v, &render_verify::log_cut(v, *limit, filtered))
                        + &compound_cmd::warnings(v)
                })
            }),
            Command::Events {
                after,
                limit,
                wait_ms,
                follow,
            } => self.with_project(|p| self.run_events(p, *after, *limit, *wait_ms, *follow)),
            Command::Queue => self.with_project(|p| {
                let r = self.request("queue", json!({"project": p}));
                self.finish(r, render_verify::queue)
            }),
            Command::Tests { tx, detail } => self.with_project(|p| {
                let r = self.request("tests", json!({"project": p, "tx": tx, "detail": detail}));
                self.finish(r, render_verify::tests)
            }),
            Command::Runs { before, limit } => self.with_project(|p| {
                let r = self.request("runs", json!({"project": p, "before": before, "limit": limit}));
                self.finish(r, render_verify::runs)
            }),
            Command::Zones { path } => self.with_project(|p| match path {
                None => {
                    let r = self.request("approval_policy", json!({"project": p}));
                    self.finish(r, render_verify::policy)
                }
                Some(path) => {
                    let r = self.request("zone_for", json!({"project": p, "path": path}));
                    self.finish(r, render_verify::zone_for)
                }
            }),
            Command::GitMirror { sync } => self.with_project(|p| {
                let r = self.mirror_in_turn("git_mirror", json!({"project": p, "sync": sync}));
                self.finish(r, render_verify::git_mirror)
            }),
            Command::GitIndex { from, to } => self.with_project(|p| {
                let r = self.mirror_in_turn("git_index", json!({"project": p, "from": from.as_deref().map(|f| f.trim_start_matches('@')).and_then(|f| f.parse::<u64>().ok()), "to": to.as_deref().map(|f| f.trim_start_matches('@')).and_then(|f| f.parse::<u64>().ok())}));
                self.finish(r, render_verify::git_index)
            }),
            Command::Blame { tx, path, follow } => self.with_project(|p| {
                let r = self.request("blame", json!({"project": p, "tx": tx, "path": path, "follow_renames": follow}));
                self.finish(r, render_verify::blame)
            }),
            Command::Diff {
                tx: None,
                paths,
                stat,
                all,
            } => match folder {
                Some(f) => self.diff_paths(
                    "diff",
                    json!({"folder": f.folder, "agent": agent}),
                    paths,
                    *all,
                    *stat,
                ),
                None => {
                    err(msg!(es: "jig diff sin @N compara el borrador de una carpeta de jig: córrelo dentro de una, o usa jig diff @N [ruta]\n", en: "jig diff without @N compares the draft of a jig folder: run it inside one, or use jig diff @N [path]\n").get());
                    EXIT_USAGE
                }
            },
            Command::Diff {
                tx, paths, stat, all,
            } => self.with_project(|p| {
                let args = match tx {
                    Some(id) if cli::approval_token(id) => {
                        json!({"project": p, "id": id, "diff": true})
                    }
                    _ => json!({"project": p, "tx": tx}),
                };
                self.diff_paths("diff", args, paths, *all, *stat)
            }),
            Command::Projects => {
                let mut r = self.request("projects", json!({}));
                // Outside a folder and with no `--server`: also those of each server logged in to.
                if self.client.remote.is_none()
                    && self.folder.is_none()
                    && let Ok(reply) = &mut r
                {
                    let servers = login_cmd::projects(&self.client.home);
                    if !servers.is_empty() {
                        reply["result"]["servers"] = Value::Array(servers);
                    }
                }
                self.finish(r, render::projects)
            }
            Command::ShowDiff {
                tx,
                paths,
                stat,
                all,
            } => self.with_project(|p| {
                let args = json!({"project": p, "tx": tx, "diff": true});
                self.diff_paths("show", args, paths, *all, *stat)
            }),
            Command::Show { tx, full } => self.with_project(|p| {
                let r = self.request("show", json!({"project": p, "tx": tx}));
                self.finish(r, |v| dossier_cmd::show(v, *full))
            }),
            Command::Note {
                tx,
                text,
                kind,
                notes_file,
                resolve,
            } => {
                let mut body = text.clone();
                if let Some(source) = notes_file {
                    match dossier_cmd::read_notes(source) {
                        Ok(t) => {
                            body = Some(match body {
                                Some(short) => format!("{short}\n\n{t}"),
                                None => t,
                            });
                        }
                        Err(message) => {
                            err(&format!("{message}\n"));
                            return EXIT_USAGE;
                        }
                    }
                }
                self.with_project(|p| {
                    let who = agent.clone().unwrap_or_else(|| "agent".into());
                    let r = self.request(
                        "note",
                        json!({"project": p, "tx": tx, "text": body, "kind": kind, "agent": who, "resolve": resolve}),
                    );
                    self.finish(r, dossier_cmd::note)
                })
            }
            Command::Why { target } => {
                let (path, line) = match target.rsplit_once(':') {
                    Some((path, line)) if line.chars().all(|c| c.is_ascii_digit()) && !line.is_empty() => {
                        (path, line.parse::<u64>().ok())
                    }
                    _ => (target.as_str(), None),
                };
                let ask = |args: Value| {
                    let r = self.request("why", args);
                    self.finish(r, dossier_cmd::why)
                };
                // In a folder the question is about its draft, unless it names another project or trunk.
                let draft = self.cli.folder.is_some()
                    || folder.is_some_and(|f| {
                        self.cli.project.as_ref().is_none_or(|p| *p == f.project)
                            && self.cli.trunk.as_deref().is_none_or(|t| {
                                t == f.trunk.as_deref().unwrap_or(jig_types::trunk::PRINCIPAL)
                            })
                    });
                if draft {
                    ask(json!({"folder": fid(), "agent": agent, "path": path, "line": line}))
                } else {
                    self.with_project(|p| ask(json!({"project": p, "path": path, "line": line})))
                }
            }
            Command::Search {
                query,
                mode,
                n,
                reindex,
            } => self.with_project(|p| {
                let r = self.request(
                    "search",
                    json!({"project": p, "query": query, "mode": mode, "n": n, "reindex": reindex}),
                );
                self.finish(r, search_cmd::render)
            }),
            Command::AgentKit {
                print_permissions: true,
                ..
            } => {
                out(&permit::print(
                    folder.map(|f| (f.project.as_str(), f.root.as_path())),
                    self.cli.project.as_deref(),
                ));
                0
            }
            Command::AgentKit {
                action,
                global,
                cursor,
                ..
            } => self.agent_kit(action, *global, *cursor, folder, &agent),
            Command::Trust {
                hash,
                always,
                revoke,
            } => self.trust(hash.as_deref(), *always, *revoke),
            Command::Cat { tx, path } => self.with_project(|p| {
                let args = json!({"project": p, "tx": tx, "path": path});
                let r = self.request("cat", args.clone());
                self.cat(with_version_apart(r, tx.is_none(), path), args)
            }),
            Command::CatInline {
                tx,
                path,
                offset,
                length,
            } => self.with_project(|p| {
                let r = self.request(
                    "cat",
                    json!({"project": p, "tx": tx, "path": path, "inline": true, "offset": offset, "length": length}),
                );
                let r = with_version_apart(r, tx.is_none(), path);
                if self.cli.json {
                    return self.finish(r, |_| String::new());
                }
                match r {
                    Ok(response) => {
                        let result = &response["result"];
                        match result["content"].as_str() {
                            Some(text) => {
                                out(text);
                                if result["eof"] != true {
                                    err(&tr!(es: "\nSigue en el byte {}: repite con --offset {}\n", en: "\nContinues at byte {}: run again with --offset {}\n",
                                        result["offset"].as_u64().unwrap_or(0) + result["length"].as_u64().unwrap_or(0),
                                        result["offset"].as_u64().unwrap_or(0) + result["length"].as_u64().unwrap_or(0),
                                    ));
                                }
                            }
                            None => err(msg!(es: "El contenido no es texto UTF-8: usa --json para recibirlo en base64\n", en: "The content is not UTF-8 text: use --json to get it in base64\n").get()),
                        }
                        0
                    }
                    Err(fail) => self.report(fail),
                }
            }),
            Command::Tree { tx, path } => self.with_project(|p| {
                let r = self.request("tree", json!({"project": p, "tx": tx, "path": path}));
                self.finish(r, render_verify::tree)
            }),
            Command::Export {
                tx,
                dest,
                green,
                level,
                verify,
            } => self.with_project(|p| {
                let abs = absolute(dest);
                let r = self.request(
                    "export",
                    json!({"project": p, "tx": tx, "dest": abs, "green": green, "level": level, "verify": verify, "include_private": self.cli.include_private, "skip_export_scan": self.cli.skip_export_scan, "queue_timeout_s": self.cli.queue_timeout}),
                );
                self.finish(r, render_verify::export)
            }),
            Command::Push {
                target,
                new,
                check_tip,
                allow_tip_omissions,
                confirm,
                report,
            } => self.run_push(&push_cmd::Push {
                target: target.as_ref().map(|(url, dest)| (url.as_str(), dest.as_str())),
                new: *new,
                check_tip: *check_tip,
                allow_tip_omissions: *allow_tip_omissions,
                confirm: confirm.as_deref(),
                report: report.as_deref(),
            }),
            Command::GitPull { remote, branch } => {
                self.run_git_pull(remote, branch.as_deref())
            }
            Command::GitUpload {
                repo,
                branch,
                allow_mass_delete,
                include_secrets,
            } => self.run_git_upload(repo, branch.as_deref(), *allow_mass_delete, *include_secrets),
            Command::GitMirrorSet {
                remote,
                when,
                branch,
            } => self.run_mirror_set(remote, when.as_deref(), branch.as_deref()),
            Command::GitMirrorOff => self.run_mirror_off(),
            Command::GitMirrorStatus => self.run_mirror_status(),
            Command::GitMirrorRun => self.run_mirror_run(),
            Command::GitImport {
                repo,
                branch,
                history,
                include_secrets,
            } => {
                let Some(project) = self.cli.project.clone() else {
                    err(msg!(es: "uso: jig git import [--history] [--branch <rama>] <repositorio> --project <nombre>\n", en: "usage: jig git import [--history] [--branch <branch>] <repository> --project <name>\n").get());
                    return EXIT_USAGE;
                };
                if let Some(code) =
                    self.git_import_here(&project, repo, branch.as_deref(), *history, *include_secrets)
                {
                    return code;
                }
                let r = self.request(
                    "git_import",
                    json!({"project": project, "repo": absolute(repo), "branch": branch, "history": history}),
                );
                self.finish(r, render_verify::git_import)
            }
            Command::GitExport {
                tx,
                dest,
                green,
                level,
                push,
                markers,
            } => self.with_project(|p| {
                let abs = absolute(dest);
                if self.client.remote.is_some() {
                    // The server writes nothing of this machine: the history comes as a bundle.
                    let local_only = *green
                        || self.cli.include_private
                        || self.cli.skip_export_scan
                        || markers.as_deref().is_some_and(|m| m != "fixed");
                    if local_only {
                        err(msg!(es: "jig git export contra un servidor remoto no admite --green, --markers all, --include-private ni --skip-export-scan\n", en: "jig git export against a remote server does not take --green, --markers all, --include-private or --skip-export-scan\n").get());
                        return EXIT_USAGE;
                    }
                    return self.remote_git_export(p, tx.as_deref(), &abs, push.as_deref());
                }
                let r = self.request(
                    "git_export",
                    json!({"project": p, "tx": tx, "dest": abs, "green": green, "level": level, "push": push, "markers": markers, "include_private": self.cli.include_private, "skip_export_scan": self.cli.skip_export_scan}),
                );
                self.finish(r, render_verify::git_export)
            }),
            Command::Verify { now, full, wait } => self.with_project(|p| {
                if *now {
                    let r = self.request("verify_now", json!({"project": p, "full": full}));
                    if *wait {
                        return match r {
                            Ok(resp) => self.wait_verify(p, &resp["result"], *full),
                            Err(fail) => self.report(fail),
                        };
                    }
                    let full = *full;
                    return self.finish(r, |_| render_verify::verify_queued(full));
                }
                let r = self.request("verify_status", json!({"project": p}));
                self.finish(r, |panel| {
                    render_verify::verify(panel)
                        + &self.failure_log(p, panel)
                        + &render_verify::verify_next(panel)
                })
            }),
            Command::VerifyCancel => self.with_project(|p| {
                let r = self.request("verify_cancel", json!({"project": p}));
                self.finish(r, render_verify::cancelled)
            }),
            Command::VerifyForget { tx } => self.with_project(|p| {
                let r = self.request("verify_forget", json!({"project": p, "tx": tx}));
                self.finish(r, render_verify::forgotten)
            }),
            Command::VerifyDismiss { incident, reason } => self.with_project(|p| {
                let r = self.request(
                    "verify_dismiss",
                    json!({"project": p, "incident": incident, "reason": reason, "agent": agent}),
                );
                self.finish(r, render_verify::dismissed)
            }),
            Command::VerifyDismissHeld { tx, reason } => self.with_project(|p| {
                let r = self.request(
                    "verify_dismiss",
                    json!({"project": p, "held": tx, "reason": reason, "agent": agent}),
                );
                self.finish(r, render_verify::dismissed_held)
            }),
            Command::VerifyAccept { tx, reason } => {
                self.with_project(|p| self.accept_rules(p, *tx, reason))
            }
            Command::Revert {
                tx,
                reason,
                allow_mass_delete,
            } => self.with_project(|p| self.revert(p, tx, reason.as_deref(), *allow_mass_delete)),
            Command::Reapply { tx } => self.with_project(|p| {
                let r = self.request(
                    "reapply",
                    json!({"project": p, "tx": tx, "agent": agent, "model": self.cli.model}),
                );
                self.finish(r, render_verify::reapply)
            }),
            Command::Repair {
                tx,
                once,
                recheck,
                wait,
            } => self.with_project(|p| {
                let r = self.request(
                    "repair",
                    json!({"project": p, "tx": tx, "agent": agent, "once": once, "recheck": recheck}),
                );
                let waiting_for = match &r {
                    Ok(resp) if *wait && !self.cli.json && resp["result"]["queued"] == true => {
                        resp["result"]["of"].as_u64()
                    }
                    _ => None,
                };
                let code = self.finish(r, render_verify::repair);
                match waiting_for {
                    Some(of) if code == 0 => self.wait_repair(p, of),
                    _ => code,
                }
            }),
            Command::Gc {
                dry_run,
                repack,
                verify,
                max_depth,
            } => self.with_project(|p| {
                let mut args = json!({"project": p, "dry_run": *dry_run});
                if *repack {
                    args["repack"] = json!(true);
                }
                if *verify {
                    args["verify"] = json!(true);
                }
                if let Some(d) = max_depth {
                    args["max_depth"] = json!(*d);
                }
                let r = self.request("gc", args);
                self.finish(r, render_verify::gc)
            }),
            Command::HistoryGet => self.with_project(|p| history_cmd::get(self, p)),
            Command::HistoryDrop => self.with_project(|p| {
                let r = self.request("history_drop", json!({"project": p}));
                self.finish(r, history_cmd::dropped)
            }),
            Command::Leftovers => {
                let r = self.request("leftovers", json!({}));
                self.finish(r, render_verify::leftovers)
            }
            Command::Folders => self.with_project(|p| {
                let r = self.request("folders", json!({"project": p}));
                self.finish(r, render_verify::folders)
            }),
            Command::RunnerRevoke { issuer, id } => {
                let r = self.request("runner_revoke", json!({"issuer": issuer, "id": id}));
                self.finish(r, |v| {
                    let word = style::good(msg!(es: "Revocado", en: "Revoked").get());
                    style::head(word, &tr!(es: "{id} · trabajos que vuelven a la cola: {}", en: "{id} · jobs going back to the queue: {}", v["requeued"]))
                })
            }
            Command::RunnerAllow { issuer, id, remove } => self.with_project(|p| {
                let args = json!({"project": p, "issuer": issuer, "id": id, "remove": remove});
                let r = self.request("runner_allow", args);
                self.finish(r, |v| {
                    let what = if v["allowed"] == true { msg!(es: "admitido", en: "admitted").get() } else { msg!(es: "ya no admitido", en: "no longer admitted").get() };
                    tr!(es: "{id} {what} en {p}\n", en: "{id} {what} in {p}\n")
                })
            }),
            Command::Remove {
                changes,
                prepare,
                grown,
                all,
            } => self.with_project(|p| self.remove(p, changes, *prepare, *grown, *all)),
            Command::Board => self.with_project(|p| {
                let r = self.request("board", json!({"project": p}));
                self.finish(r, render_board::board)
            }),
        }
    }

    /// The model the caller declares: `--model` or `JIG_MODEL`.
    fn declared_model(&self) -> Option<String> {
        self.cli
            .model
            .clone()
            .or_else(|| std::env::var("JIG_MODEL").ok())
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
    }

    /// The person behind the agent the caller declares: `--human` or `JIG_HUMAN`.
    fn declared_human(&self) -> Option<String> {
        self.cli
            .human
            .clone()
            .or_else(|| std::env::var("JIG_HUMAN").ok())
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
    }

    /// The party answerable for the agent the caller declares: `--responsible` or `JIG_RESPONSIBLE`.
    fn declared_responsible(&self) -> Option<String> {
        self.cli
            .responsible
            .clone()
            .or_else(|| std::env::var("JIG_RESPONSIBLE").ok())
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
    }

    /// `person` or `org`: `--responsible-kind` or `JIG_RESPONSIBLE_KIND`.
    fn declared_responsible_kind(&self) -> Option<String> {
        self.cli
            .responsible_kind
            .clone()
            .or_else(|| std::env::var("JIG_RESPONSIBLE_KIND").ok())
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
    }

    /// `jig events`: one page after `after` (without it, just the cursor to start from), or with
    /// `--follow` an endless stream of events, one JSON object (`--json`) or line per event, that
    /// resumes by itself from its cursor.
    fn run_events(
        &self,
        project: &str,
        after: Option<u64>,
        limit: Option<u64>,
        wait_ms: Option<u64>,
        follow: bool,
    ) -> u8 {
        let mut args =
            json!({"project": project, "after": after, "limit": limit, "wait_ms": wait_ms});
        if !follow {
            let r = self.request("events", args);
            return self.finish(r, render_verify::events);
        }
        let mut cursor = after;
        loop {
            args["after"] = json!(cursor);
            args["wait_ms"] = json!(wait_ms.unwrap_or(25_000));
            let response = match self.request("events", args.clone()) {
                Ok(r) => r,
                Err(fail) => return self.report(fail),
            };
            let result = response["result"].clone();
            if cursor.is_none() {
                // `--follow` without a cursor starts from now.
                cursor = result["cursor"].as_u64();
                continue;
            }
            for e in result["events"].as_array().into_iter().flatten() {
                if self.cli.json {
                    out(&format!("{e}\n"));
                } else {
                    let mut e = e.clone();
                    stored::read_answer(&mut e);
                    out(&render_verify::event_line(&e));
                }
            }
            cursor = result["cursor"].as_u64().or(cursor);
        }
    }

    /// The agent id the caller gave (`--agent` or `JIG_AGENT`); the server uses it to refuse requests
    /// on a folder that now belongs to another agent.
    fn agent_id(&self) -> Option<String> {
        self.cli
            .agent
            .clone()
            // The folder of a sub-agent names its agent, and it wins over the environment it inherited.
            .or_else(|| self.folder.as_ref().and_then(|f| f.agent.clone()))
            .or_else(|| std::env::var("JIG_AGENT").ok())
            .filter(|a| !a.trim().is_empty())
    }

    fn with_project(&self, f: impl FnOnce(&str) -> u8) -> u8 {
        match self.project() {
            Ok(p) => f(&p),
            Err(code) => code,
        }
    }

    /// The project: `--project`, the folder's, or the only one the server has.
    fn project(&self) -> Result<String, u8> {
        if let Some(p) = self
            .cli
            .project
            .clone()
            .or_else(|| self.folder.as_ref().map(|f| f.project.clone()))
        {
            return Ok(p);
        }
        let response = match self.request("projects", json!({})) {
            Ok(r) => r,
            Err(fail) => return Err(self.report(fail)),
        };
        let names: Vec<&str> = response["result"]["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        match names.as_slice() {
            [one] => Ok((*one).to_string()),
            [] => {
                err(
                    msg!(es: "No hay proyectos todavía: jig init en la carpeta de tu proyecto (o jig import <carpeta> --project <nombre>) y repite la orden; jig push lo sube\n", en: "There are no projects yet: jig init in your project folder (or jig import <folder> --project <name>), then run the command again; jig push uploads it\n").get(),
                );
                Err(EXIT_USAGE)
            }
            many => {
                // Run from a directory that was imported (or below it): its project.
                if self.client.remote.is_none()
                    && let Some(p) = std::env::current_dir()
                        .ok()
                        .and_then(|d| newcomer::source_project(&self.client.home, &d, many))
                {
                    return Ok(p);
                }
                err(
                    &tr!(es: "Hay varios proyectos ({}): indica uno con --project\n", en: "There are several projects ({}): pick one with --project\n",
                        many.iter()
                            .map(|name| term::line(name))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
                Err(EXIT_USAGE)
            }
        }
    }

    /// Sends a request; `Ok` is the whole response object of a successful reply.
    fn request(&self, op: &str, args: Value) -> Result<Value, Fail> {
        let first = self.request_with_id(&new_request_id(), op, args.clone());
        match first {
            Err(Fail::Server { error, response })
                if error["details"]["reason"] == "untrusted_commands" =>
            {
                // What the first try says entered is kept through the second.
                let said = error["details"]["notices"].clone();
                let mut answer = self.untrusted(op, args, response);
                for text in said.as_array().into_iter().flatten() {
                    pending_land::also_say(&mut answer, text.as_str().unwrap_or_default());
                }
                answer
            }
            // The folder a person started carries their user name: they need not declare it again.
            Err(Fail::Server { error, response })
                if error["details"]["reason"] == "identity_required" =>
            {
                match newcomer::default_person()
                    .filter(|me| error["details"]["owner"].as_str() == Some(me.as_str()))
                {
                    Some(me) => {
                        let mut args = args;
                        args["agent"] = json!(me);
                        self.request_with_id(&new_request_id(), op, args)
                    }
                    None => Err(Fail::Server { error, response }),
                }
            }
            other => other,
        }
    }

    /// The trunk a command is about (P1): `--trunk`, else the trunk of the folder the command runs in.
    /// `None` means the first trunk, which the server assumes when a request names none.
    fn trunk_in_context(&self) -> Option<String> {
        self.cli
            .trunk
            .clone()
            .or_else(|| self.folder.as_ref().and_then(|f| f.trunk.clone()))
            .filter(|t| t != jig_types::trunk::PRINCIPAL)
    }

    fn request_with_id(&self, id: &str, op: &str, mut args: Value) -> Result<Value, Fail> {
        // Reads and settings that name a project are about the trunk of the context; what is about the
        // project as a whole, or about the trunks themselves, is not.
        const WHOLE_PROJECT: [&str; 24] = [
            "history_base",
            "history_missing",
            "history_put",
            "history_pack",
            "history_apply",
            "git_bundle_put",
            "git_bundle_apply",
            "ping",
            "projects",
            "health",
            "import",
            "git_import",
            "gc",
            "dash",
            "project_copy",
            "derivatives",
            "project_info",
            "project_access",
            "project_server_exec",
            "project_group",
            "trunks",
            "trunk_create",
            "trunk_close",
            "main_folder",
        ];
        if let Some(trunk) = self.trunk_in_context()
            && !WHOLE_PROJECT.contains(&op)
            && let Some(map) = args.as_object_mut()
            && map.get("project").is_some_and(|p| !p.is_null())
            && !map.contains_key("trunk")
        {
            map.insert("trunk".into(), json!(trunk));
        }
        // jigd checks what a command run in a folder reaches, and that the folder is where its marker is.
        if let Some(folder) = &self.folder {
            if is_scoped(&self.cli.command) {
                args["from_folder"] = json!(folder.folder);
                args["folder_root"] = json!(folder.root);
            } else if args["folder"] == json!(folder.folder) && self.cli.folder.is_none() {
                args["folder_root"] = json!(folder.root);
            }
        }
        // A `land` or `sync` of a folder first closes the `land` whose answer never came.
        let folder_id = args["folder"].as_str().map(str::to_string);
        let response = match folder_id {
            Some(folder) if op == "land" && args["dry_run"] != true => {
                let file = self.pending_land_file(&folder);
                self.confirm_old_pending(&file.with_file_name("pending.json"));
                pending_land::land(&file, id, args, |id, args| self.send(id, "land", args))?
            }
            Some(folder) if op == "land" => {
                let file = self.pending_land_file(&folder);
                let mut answer = self.send(id, op, args);
                pending_land::say_waiting(&file, &mut answer);
                answer?
            }
            Some(folder) if op == "sync" => {
                let file = self.pending_land_file(&folder);
                self.confirm_old_pending(&file.with_file_name("pending.json"));
                let send = &mut |id: &str, args: Value| self.send(id, "land", args);
                if let Some(earlier) = pending_land::resume(&file, send)? {
                    pending_land::say_entered(&earlier);
                }
                self.send(id, op, args)?
            }
            Some(folder) if op == "release" => {
                // `--drop-pending`: the request saved for the server is set aside, or `jigd` would
                // refuse; a release that fails puts it back.
                let kept = self
                    .pending_land_file(&folder)
                    .with_file_name("pending.json");
                let aside = kept.with_extension("dropped");
                let queue = kept.with_file_name("queue");
                let queue_aside = kept.with_file_name(format!("queue.dropped-{id}"));
                let listed = match self.cli.drop_pending {
                    true => pending_land::queued(queue.parent().unwrap_or(&queue)),
                    false => Vec::new(),
                };
                let dropping = self.cli.drop_pending && std::fs::rename(&kept, &aside).is_ok();
                let dropping_queue =
                    self.cli.drop_pending && std::fs::rename(&queue, &queue_aside).is_ok();
                let mut released = self.send(id, op, args);
                if dropping {
                    let _ = match &released {
                        Ok(_) => std::fs::remove_file(&aside),
                        Err(_) => std::fs::rename(&aside, &kept),
                    };
                }
                if dropping_queue {
                    let _ = match &released {
                        Ok(_) => std::fs::remove_dir_all(&queue_aside),
                        Err(_) => std::fs::rename(&queue_aside, &queue),
                    };
                }
                if released.is_ok() && !listed.is_empty() {
                    let lost = listed
                        .iter()
                        .map(|(n, motive)| tr!(es: "L{n} «{motive}»", en: "L{n} “{motive}”"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let said = tr!(es: "se borraron de la cola, sin entrar al tronco: {lost}", en: "dropped from the queue, never landed: {lost}");
                    pending_land::also_say(&mut released, &said);
                }
                let released = released?;
                pending_land::forget(&self.pending_land_file(&folder));
                released
            }
            _ => self.send(id, op, args)?,
        };
        Ok(response)
    }

    /// The reason recorded for what `r` says it landed, when it is not the `given` one but that of
    /// a `land` that was waiting; a notice in `r` says so.
    fn kept_reason(&self, r: &mut Value, waiting: &[String], given: &str) -> Option<String> {
        // Only when one was waiting with another reason: any other `land` asks nothing more.
        let other = waiting.iter().any(|reason| reason.trim() != given.trim());
        if !other || r["result"]["landed"] != true {
            return None;
        }
        let tx = r["result"]["tx"].as_u64()?;
        let project = &self.folder.as_ref()?.project;
        let shown = self.request("show", json!({"project": project, "tx": tx}));
        let shown = shown.ok()?;
        let recorded = shown["result"]["motive"].as_str()?;
        if !pending_land::is_waiting_reason(recorded, waiting, given) {
            return None;
        }
        let short = render::short(&term::line(recorded), 60);
        let text = tr!(es: "se usó el motivo guardado con el envío que estaba pendiente, no el de esta orden (@{tx}: «{short}»)", en: "the reason saved with the waiting request was used, not the one of this command (@{tx}: “{short}”)");
        match r["result"]["notices"].as_array_mut() {
            Some(list) => list.push(json!(text)),
            None => r["result"]["notices"] = json!([text]),
        }
        Some(recorded.to_string())
    }

    /// A `land` saved for longer than its server remembers is only sent again when a person says
    /// so: `jigd` refuses it otherwise. The yes is noted as the time of the saved file.
    fn confirm_old_pending(&self, kept: &std::path::Path) {
        // The one waiting and, when there is a queue, every entry of it.
        let mut files = vec![kept.to_path_buf()];
        if let Some(dir) = kept.parent() {
            files.extend(pending_land::queue_files(dir).into_iter().map(|(_, f)| f));
        }
        let waited = |file: &std::path::PathBuf| {
            let at = std::fs::metadata(file).and_then(|m| m.modified());
            at.ok().and_then(|at| at.elapsed().ok())
        };
        files.retain(|f| waited(f).is_some_and(jig_types::land_answer_forgotten));
        let Some(age) = files.iter().filter_map(waited).max() else {
            return;
        };
        if !self.can_ask() {
            return;
        }
        let days = age.as_secs() / (24 * 3600);
        let question = tr!(es: "Hay un envío pendiente guardado hace {days} días, más de lo que el servidor recuerda: si ya había entrado, enviarlo otra vez podría repetir líneas (míralo con jig log). ¿Enviarlo? [s/N] ", en: "A land has been waiting for {days} days, longer than the server remembers: if it had already landed, sending it again could repeat lines (check with jig log). Send it? [y/N] ");
        if trust_cmd::confirm(&question) {
            for file in &files {
                let noted = std::fs::File::options()
                    .write(true)
                    .open(file)
                    .and_then(|f| f.set_modified(std::time::SystemTime::now()));
                if let Err(e) = noted {
                    err(&format!("{}: {e}\n", file.display()));
                }
            }
        }
    }

    /// Where the request of the folder's last unanswered `land` waits: in that folder, whether the
    /// command runs there or in another of the project (`--folder`: they are siblings).
    fn pending_land_file(&self, folder: &str) -> PathBuf {
        let root = self.folder.as_ref().and_then(|here| {
            if here.folder == folder {
                return Some(here.root.clone());
            }
            let sibling = here.root.parent()?.join(folder);
            let found = find_folder(&sibling)?;
            (found.folder == folder && found.root == sibling).then_some(sibling)
        });
        match root {
            Some(root) => root.join(".jig").join("land-request.json"),
            None => self
                .client
                .home
                .join("pending-land")
                .join(format!("{folder}.json")),
        }
    }

    /// One request and its answer, as the command shows it.
    fn send(&self, id: &str, op: &str, args: Value) -> Result<Value, Fail> {
        let mut response = self
            .client
            .call(id, op, args)
            .map_err(|u| Fail::Down(u.0))?;
        // What a person reads is put on its lines here, once, for every command; `--json` stays whole.
        if !self.cli.json {
            term::flatten(&mut response);
        }
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            client_config::warn(&response["result"]);
            // What `cat` and `tree` print is the content itself: where it came from goes apart.
            // The same for history read from the copy: no rendering of it has to remember to say it.
            let from_the_copy = response["result"].get("history_upto").is_some();
            if (matches!(op, "cat" | "tree") || from_the_copy) && !self.cli.json {
                for notice in response["result"]["notices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    err(&format!("{}\n", notice.as_str().unwrap_or_default()));
                }
            }
            Ok(response)
        } else {
            client_config::warn(&response["error"]["details"]);
            Err(Fail::Server {
                error: response.get("error").cloned().unwrap_or(Value::Null),
                response,
            })
        }
    }

    /// A `land` sent to a server whose answer never came waits in the folder: say how to close it.
    fn pending_note(&self) {
        if !self.cli.json
            && let Some(folder) = &self.folder
            && folder.root.join(".jig").join("pending.json").is_file()
            // A queue is told by the answer itself, and is sent by itself.
            && pending_land::queued(&folder.root.join(".jig")).is_empty()
        {
            err(
                &style::plain(msg!(es: "aviso: hay un jig land sin respuesta; repite jig land \"por qué\" (no entra dos veces)", en: "warning: a jig land got no answer; run jig land \"why\" again (it does not land twice)").get()),
            );
        }
    }

    /// One `cd <path>  (task)` line per busy folder of `agent`, asked of the `jigd` of this home and
    /// of its clones that already answer: nothing is started for it.
    fn own_folders(&self, agent: &str) -> String {
        let mut homes = vec![self.client.home.clone()];
        if let Ok(clones) = std::fs::read_dir(self.client.home.join("remotes")) {
            homes.extend(clones.flatten().map(|d| d.path()));
        }
        let mut lines = Vec::new();
        for home in homes {
            let client = Client {
                socket: jig_fs::socket_path(&home),
                home,
                autostart: false,
                remote: None,
                upstream: None,
            };
            let ask = |op: &str, args: Value| {
                let mut reply = client.call_once(&new_request_id(), op, args).ok()?;
                term::flatten(&mut reply);
                Some(reply)
            };
            let Some(projects) = ask("projects", json!({})) else {
                continue;
            };
            let names = projects["result"]["projects"].as_array();
            for project in names.into_iter().flatten().filter_map(Value::as_str) {
                let Some(reply) = ask("folders", json!({"project": project})) else {
                    continue;
                };
                for f in reply["result"]["folders"].as_array().into_iter().flatten() {
                    if f["agent"] == agent
                        && f["state"] == "busy"
                        && let Some(path) = f["path"].as_str().filter(|p| !p.is_empty())
                    {
                        let task = f["task"].as_str().unwrap_or("-");
                        lines.push(style::plain(&tr!(
                            es: "tuya: cd {path}  ({task})",
                            en: "yours: cd {path}  ({task})"
                        )));
                    }
                }
            }
        }
        if lines.len() > 5 {
            let more = lines.len() - 5;
            lines.truncate(5);
            lines.push(style::detail(
                &tr!(es: "… y {more} más: jig folders", en: "… and {more} more: jig folders"),
            ));
        }
        lines.concat()
    }

    /// Prints a failure and returns its exit code.
    fn report(&self, fail: Fail) -> u8 {
        match fail {
            Fail::Down(message) => {
                if self.cli.json {
                    out(&format!(
                        "{}\n",
                        json!({"ok": false, "error": {"code": "Unavailable", "message": message}})
                    ));
                } else if self.client.remote.is_some() {
                    let word = msg!(es: "Sin conexión", en: "No connection").get();
                    err(&style::head(style::bad(word), &term::line(&message)));
                } else {
                    let word =
                        msg!(es: "No se pudo hablar con jigd", en: "Could not talk to jigd").get();
                    err(&(style::head(style::bad(word), &term::line(&message))
                        + &style::plain(msg!(es: "tus cambios siguen en la carpeta; repite la orden (un land repetido no entra dos veces)", en: "your changes are still in the folder; run the command again (a repeated land does not land twice)").get())
                        + &style::next("jig status")));
                }
                EXIT_RETRY
            }
            Fail::Server {
                mut error,
                response,
            } => {
                if !self.cli.json {
                    // What the error quotes of what is written down: a revert's report, an approval.
                    stored::read_answer(&mut error["details"]);
                }
                let (mut text, code) = render::error(&error);
                if !self.cli.json
                    && error["details"]["reason"] == "not_owner"
                    && let Some(me) = error["details"]["you"].as_str()
                {
                    text.push_str(&self.own_folders(me));
                }
                if self.cli.json {
                    out(&format!("{response}\n"));
                } else {
                    err(&text);
                }
                code
            }
        }
    }

    /// `jig revert @N`: shows what it undoes, asks why if nobody said, and reverts.
    fn revert(&self, project: &str, tx: &str, reason: Option<&str>, allow_mass_delete: bool) -> u8 {
        let ask = |motive: Option<&str>, dry_run: bool| {
            json!({"project": project, "tx": tx, "motive": motive, "dry_run": dry_run,
                "agent": self.agent_id(), "model": self.declared_model(),
                "human": self.declared_human(), "responsible": self.declared_responsible(),
                "responsible_kind": self.declared_responsible_kind(), "task": self.cli.task,
                "allow_mass_delete": allow_mass_delete})
        };
        let preview = match self.request("revert", ask(reason, true)) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        let clashes = conflict_exit(&Ok(preview.clone()));
        let nothing = preview["result"]["nothing_to_land"] == true;
        if self.cli.dry_run || clashes != 0 || nothing {
            let shown = self.finish(Ok(preview), render_verify::revert_preview);
            return match (shown, clashes) {
                (0, 0) if nothing && !self.cli.dry_run => EXIT_NOTHING,
                (0, code) => code,
                (shown, _) => shown,
            };
        }
        if !self.cli.json {
            let mut read = preview["result"].clone();
            stored::read_answer(&mut read);
            out(&render_verify::revert_preview(&read));
        }
        let typed;
        let reason = match reason {
            Some(r) => r,
            None => {
                use std::io::IsTerminal;
                let stdin = std::io::stdin();
                if self.cli.json || !stdin.is_terminal() {
                    err(
                        msg!(es: "uso: jig revert @N --reason \"motivo\" (el motivo es obligatorio; no se revirtió nada)\n", en: "usage: jig revert @N --reason \"reason\" (the reason is required; nothing was reverted)\n").get(),
                    );
                    return EXIT_USAGE;
                }
                err(msg!(es: "Motivo (vacío cancela): ", en: "Reason (empty cancels): ").get());
                let mut line = String::new();
                if stdin.read_line(&mut line).is_err() || line.trim().is_empty() {
                    err(msg!(es: "Sin motivo: no se revirtió nada\n", en: "No reason: nothing was reverted\n").get());
                    return EXIT_USAGE;
                }
                typed = line;
                typed.trim()
            }
        };
        let r = self.request("revert", ask(Some(reason), false));
        let pending = approval_cmd::is_pending(&r);
        match self.finish(r, render_verify::reverted) {
            0 if pending => approval_cmd::EXIT_PENDING,
            code => code,
        }
    }

    /// `jig undo <photo> <path>...`. A `jigd` that does not bring single paths back is told
    /// nothing: the whole folder is never gone back instead.
    fn restore_paths(&self, args: Value) -> u8 {
        let unable = || {
            let message = msg!(es: "el jigd que atiende esta carpeta no sabe traer rutas sueltas de una foto (es anterior a esa función): no se cambió nada. Actualízalo (jig update) y repite", en: "the jigd that serves this folder cannot bring single paths back from a snapshot (it is older than that): nothing was changed. Update it (jig update) and repeat").get();
            let error = json!({"code": "InvalidArgument", "message": message, "details": {"reason": "unknown_op"}});
            Fail::Server {
                response: json!({"ok": false, "error": error.clone()}),
                error,
            }
        };
        let ping = match self.request("ping", json!({})) {
            Ok(ping) => ping,
            Err(fail) => return self.report(fail),
        };
        let able = (ping["result"]["capabilities"].as_array())
            .is_some_and(|c| c.iter().any(|c| c == "restore_paths"));
        if !able {
            return self.report(unable());
        }
        match self.request("restore_paths", args) {
            Err(Fail::Server { error, .. }) if error["details"]["reason"] == "unknown_op" => {
                self.report(unable())
            }
            outcome => self.finish(outcome, render::restored),
        }
    }

    /// Prints a successful response (text or JSON) or the failure; returns the exit code.
    fn finish(&self, outcome: Result<Value, Fail>, text: impl FnOnce(&Value) -> String) -> u8 {
        match outcome {
            Ok(response) => {
                if self.cli.json {
                    out(&format!("{response}\n"));
                } else {
                    let mut result = response["result"].clone();
                    stored::read_answer(&mut result);
                    let mut answer = text(&result);
                    // What a marker named in the command stood for (P2).
                    // A landing the resolver merged uses the same key for its own report.
                    if let Some(names) = result["resolved"]
                        .as_object()
                        .filter(|names| names.values().all(Value::is_u64))
                    {
                        let list: Vec<String> = names
                            .iter()
                            .map(|(name, tx)| format!("{name} = @{}", tx.as_u64().unwrap_or(0)))
                            .collect();
                        if !list.is_empty() {
                            let said = tr!(es: "marcadores resueltos: {}", en: "markers resolved: {}", list.join(", "));
                            answer = style::before_next(answer, &style::detail(&said));
                        }
                    }
                    out(&answer);
                }
                0
            }
            Err(fail) => self.report(fail),
        }
    }

    /// `jig diff`: one answer, or with `--all` the pages of it printed as they arrive (a page is about
    /// 1 MiB of diff text; `next` says where the following one starts, `snapshot` keeps the draft's
    /// pages consistent). With `--json --all` the pages come back merged into one answer.
    fn run_diff(&self, op: &str, mut args: Value, all: bool, stat: bool) -> u8 {
        // Where the diff sits in the answer: `show` brings it under `diff`.
        let at = if op == "show" {
            "/result/diff"
        } else {
            "/result"
        };
        args["stat"] = json!(stat);
        args["all"] = json!(all);
        // `jig diff A3`: the held change is read through `approval`.
        let op = if op == "diff" && args["diff"] == true {
            "approval"
        } else {
            op
        };
        if !all {
            let r = self.request(op, args);
            return self.finish(r, render::diff);
        }
        let (mut from, mut first) = (0u64, true);
        let mut merged: Option<Value> = None;
        loop {
            args["from"] = json!(from);
            let response = match self.request(op, args.clone()) {
                Ok(r) => r,
                Err(fail) => return self.report(fail),
            };
            let result = response.pointer(at).cloned().unwrap_or_default();
            if let Some(snapshot) = result["snapshot"].as_str() {
                args["snapshot"] = json!(snapshot);
            }
            if self.cli.json {
                match merged.as_mut() {
                    None => merged = Some(response.clone()),
                    Some(m) => {
                        let more = result["files"].as_array().cloned().unwrap_or_default();
                        if let Some(files) =
                            m.pointer_mut(at).and_then(|d| d["files"].as_array_mut())
                        {
                            files.extend(more);
                        }
                    }
                }
            } else {
                let mut result = result.clone();
                stored::read_answer(&mut result);
                out(&render::diff_page(&result, first));
            }
            first = false;
            match result["next"].as_u64() {
                Some(next) if next > from => from = next,
                _ => break,
            }
        }
        if let Some(mut m) = merged {
            if let Some(diff) = m.pointer_mut(at) {
                let total = diff["files"].as_array().map_or(0, Vec::len);
                diff["shown"] = json!(total);
                diff["next"] = Value::Null;
            }
            out(&format!("{m}\n"));
        }
        0
    }

    /// `jig verify --now [--full] --wait`: polls the panel until the round that was asked for (and the
    /// full round a reversion chains after it) ended; at most 90 minutes.
    fn wait_verify(&self, project: &str, asked: &Value, full: bool) -> u8 {
        // With --json each way out is one JSON line, as for any other command.
        let stop = |said: String, next: &str, reason: &str, code: u8| -> u8 {
            if self.cli.json {
                let error = json!({"code": "Unavailable", "message": said.trim_end(), "details": {"reason": reason}});
                out(&format!("{}\n", json!({"ok": false, "error": error})));
            } else if code == 5 {
                out(&format!("{said}{}", style::next(next)));
            } else {
                err(&format!("{said}{}", style::next(next)));
            }
            code
        };
        let start_rounds = asked["rounds"].as_u64().unwrap_or(0);
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(90 * 60);
        let mut quiet: Option<std::time::Instant> = None;
        let queue_timeout = self.cli.queue_timeout.unwrap_or(600);
        let mut unclaimed_since: Option<std::time::Instant> = None;
        loop {
            match self.request("verify_status", json!({"project": project})) {
                Ok(resp) => {
                    let mut read = resp["result"].clone();
                    stored::read_answer(&mut read);
                    let panel = &read;
                    let idle = panel["running"].is_null()
                        && panel["full_queued"] != true
                        && panel["rounds"].as_u64().unwrap_or(0) > start_rounds;
                    let answered = panel["rounds"].as_u64().unwrap_or(0) > start_rounds
                        && (render_verify::verify_reached_tip(panel, full)
                            || panel["incident"].is_object());
                    if panel["running"].is_null() && panel["can_run"] == false && !answered {
                        let said = msg!(es: "no hay runner: la verificación queda en cola\n", en: "there is no runner: the verification stays queued\n").get();
                        return stop(said.to_string(), "jig runner list", "no_runner", EXIT_RETRY);
                    }
                    if panel["queued"].as_u64().unwrap_or(0) == 0 || panel["claimed"] != 0 {
                        unclaimed_since = None;
                    } else if unclaimed_since
                        .get_or_insert_with(std::time::Instant::now)
                        .elapsed()
                        .as_secs()
                        >= queue_timeout
                    {
                        let said = msg!(es: "ningún runner tomó la verificación a tiempo: queda en cola (--queue-timeout <segundos> cambia la espera)\n", en: "no runner took the verification in time: it stays queued (--queue-timeout <seconds> changes the wait)\n").get();
                        return stop(
                            said.to_string(),
                            "jig runner list",
                            "queue_timeout",
                            EXIT_RETRY,
                        );
                    }
                    // Without a green or an incident it has to stay idle for a while: a chained round is
                    // queued a moment before the next one shows as running.
                    quiet = idle.then(|| quiet.unwrap_or_else(std::time::Instant::now));
                    let green = render_verify::verify_reached_tip(panel, full);
                    if quiet.is_some_and(|since| green || since.elapsed().as_secs() >= 2) {
                        let code = u8::from(!render_verify::verify_reached_tip(panel, full));
                        if self.cli.json {
                            out(&format!("{resp}\n"));
                            return code;
                        }
                        let log = self.failure_log(project, panel);
                        let answer = render_verify::verify_done(panel, full);
                        out(&(answer + &log + &render_verify::verify_next(panel)));
                        return u8::from(!render_verify::verify_reached_tip(panel, full));
                    }
                }
                Err(fail) => return self.report(fail),
            }
            if std::time::Instant::now() >= limit {
                let said = msg!(es: "la verificación sigue en marcha tras 90 minutos de espera\n", en: "the verification is still running after 90 minutes of waiting\n").get();
                return stop(said.to_string(), "jig verify", "still_running", 5);
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    /// The log of the run behind a red trunk, for the text of `jig verify`. Empty when the trunk is not
    /// red, when this connection does not offer `runs` or when no output was kept: the status stands as
    /// it is.
    fn failure_log(&self, project: &str, panel: &Value) -> String {
        // `--json` is the server's answer as it came.
        let Some(tip) = render_verify::red_tip(panel).filter(|_| !self.cli.json) else {
            return String::new();
        };
        let runs = |args: Value| self.request("runs", args).ok();
        // Which run it is, without any output: only that one's is asked for.
        let Some(id) = runs(json!({"project": project, "limit": 200})).and_then(|r| {
            r["result"]["runs"]
                .as_array()?
                .iter()
                .find(|run| run["ok"] == false && run["tip"] == tip)?["run_id"]
                .as_u64()
        }) else {
            return String::new();
        };
        runs(json!({"project": project, "before": id + 1, "limit": 1, "output": true}))
            .map(|mut r| {
                stored::read_answer(&mut r);
                render_verify::failure_log(&r["result"]["runs"][0])
            })
            .unwrap_or_default()
    }

    /// `jig repair @N --wait`: polls the panel until the repair of `of` ends (at most two hours).
    fn wait_repair(&self, project: &str, of: u64) -> u8 {
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(2 * 3600);
        loop {
            match self.request("verify_status", json!({"project": project})) {
                Ok(resp) => {
                    let job = resp["result"]["repairs"]
                        .as_array()
                        .and_then(|jobs| jobs.iter().find(|j| j["of"] == of));
                    if let Some(job) = job
                        && !matches!(job["status"].as_str(), Some("queued" | "running"))
                    {
                        out(&render_verify::repaired(job));
                        return if matches!(job["status"].as_str(), Some("entered" | "held")) {
                            0
                        } else {
                            1
                        };
                    }
                }
                Err(fail) => return self.report(fail),
            }
            if std::time::Instant::now() >= limit {
                let said = tr!(es: "la reparación de @{of} sigue en marcha tras dos horas de espera\n", en: "the repair of @{of} is still running after two hours of waiting\n");
                out(&format!("{said}{}", style::next("jig verify")));
                return 5;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }

    /// `jig cat`. A local `jigd` answers where the content is stored; a path named by another
    /// machine's server is never read here: its content is asked for inline.
    fn cat(&self, outcome: Result<Value, Fail>, args: Value) -> u8 {
        let mut response = match outcome {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        if self.client.remote.is_some()
            && let Some(map) = response["result"].as_object_mut()
        {
            map.remove("blob");
        }
        if self.cli.json {
            out(&format!("{response}\n"));
            return 0;
        }
        let result = &response["result"];
        let bytes = if result["kind"] == "symlink" {
            result["target"].as_str().unwrap_or("").as_bytes().to_vec()
        } else if let Some(blob) = result["blob"].as_str() {
            match std::fs::read(blob) {
                Ok(bytes) => bytes,
                // Packed since the answer named it: the server still has the content.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return self.cat_parts(args, &result["tx"]);
                }
                Err(e) => {
                    err(
                        &tr!(es: "No se pudo leer el contenido guardado: {e}\n", en: "Could not read the saved content: {e}\n"),
                    );
                    return EXIT_OTHER;
                }
            }
        } else {
            return self.cat_parts(args, &result["tx"]);
        };
        term::content(&bytes);
        0
    }

    /// The content of a file, part by part, from the same change `tx` throughout.
    fn cat_parts(&self, mut args: Value, tx: &Value) -> u8 {
        args["tx"] = tx.clone();
        args["inline"] = json!(true);
        let mut offset = 0u64;
        loop {
            args["offset"] = json!(offset);
            let response = match self.request("cat", args.clone()) {
                Ok(r) => r,
                Err(fail) => return self.report(fail),
            };
            let result = &response["result"];
            let part = match (
                result["content"].as_str(),
                result["content_base64"].as_str(),
            ) {
                (Some(text), _) => Some(text.as_bytes().to_vec()),
                (None, Some(coded)) => STANDARD.decode(coded).ok(),
                (None, None) => None,
            };
            let eof = result["eof"] == true;
            let Some(part) = part.filter(|p| eof || !p.is_empty()) else {
                err(msg!(es: "El servidor no envió el contenido del archivo\n", en: "The server did not send the content of the file\n").get());
                return EXIT_OTHER;
            };
            term::content(&part);
            if eof {
                return 0;
            }
            offset += part.len() as u64;
        }
    }

    /// `jig agent-kit install|uninstall|show`.
    fn agent_kit(
        &self,
        action: &str,
        global: bool,
        cursor: bool,
        folder: Option<&FolderInfo>,
        agent: &Option<String>,
    ) -> u8 {
        if global {
            let uninstall = action == "uninstall";
            // Taking the guards away is the person's, like turning one off.
            if uninstall && !main_cmd::at_a_terminal() {
                err(&format!("{}\n", main_cmd::PERSON_ONLY.get()));
                return EXIT_USAGE;
            }
            let done = match uninstall {
                true => crate::hook_install::uninstall_global(),
                false => crate::hook_install::install_global(),
            };
            return match done {
                Ok(text) => {
                    out(&text);
                    0
                }
                Err(message) => {
                    err(&format!("{message}\n"));
                    EXIT_OTHER
                }
            };
        }
        let Some(f) = folder else {
            err(
                msg!(es: "Esta carpeta no es de jig: el kit se instala por carpeta de trabajo (jig start \"tarea\" te da una) o con --global\n", en: "This folder is not a jig folder: the kit is installed per work folder (jig start \"task\" gives you one) or with --global\n").get(),
            );
            return EXIT_USAGE;
        };
        if action == "show" {
            let lang = std::fs::read_to_string(f.root.join(".jig").join("agent-kit.json"))
                .map(|t| t.contains("\"en\""))
                .unwrap_or(false);
            let status = match self.request("status", json!({"folder": f.folder, "agent": agent})) {
                Ok(r) => r,
                Err(fail) => return self.report(fail),
            };
            let commands = &status["result"]["commands"];
            out(&jig_agentkit::texts::block(
                if lang {
                    jig_agentkit::Lang::En
                } else {
                    jig_agentkit::Lang::Es
                },
                &[],
                jig_agentkit::texts::Agents {
                    may_test: commands["agents_test"] != false,
                    check: commands["check"].as_str(),
                },
            ));
            return 0;
        }
        let uninstall = action == "uninstall";
        let r = self.request(
            "kit",
            json!({"folder": f.folder, "agent": agent, "cursor": cursor, "uninstall": uninstall}),
        );
        self.finish(r, |v| {
            let list = |key: &str| -> Vec<&str> {
                v[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect()
            };
            if uninstall {
                let mut text = match list("removed") {
                    removed if removed.is_empty() => msg!(es: "Nada de jig que quitar\n", en: "Nothing of jig to remove\n").get().to_string(),
                    removed => tr!(es: "Quitado de esta carpeta: {}\n", en: "Removed from this folder: {}\n", removed.join(", ")),
                };
                let kept = list("kept");
                if !kept.is_empty() {
                    text.push_str(&tr!(es: "  se quedan (sin la marca de jig o cambiados): {}\n", en: "  kept (no jig mark, or you changed them): {}\n",
                        kept.join(", ")
                    ));
                }
                text.push_str(msg!(es: "  jig start lo vuelve a instalar; para apagarlo: [agent_kit] enabled = false en jig.toml\n", en: "  jig start installs it again; to turn it off: [agent_kit] enabled = false in jig.toml\n").get());
                return text;
            }
            let files = list("generated");
            let mut text = if files.is_empty() {
                msg!(es: "Kit apagado en este proyecto ([agent_kit] en jig.toml): no se instaló nada\n", en: "Kit off in this project ([agent_kit] in jig.toml): nothing was installed\n").get().to_string()
            } else {
                tr!(es: "Kit instalado en esta carpeta (fuera del tronco): {}\n", en: "Kit installed in this folder (outside the trunk): {}\n",
                    files.join(", ")
                )
            };
            for message in list("refused") {
                text.push_str(&tr!(es: "  aviso: {message}\n", en: "  warning: {message}\n"));
            }
            text
        })
    }

    fn run_test(&self, folder: &FolderInfo, command: &[String], full: bool) -> u8 {
        let agent = self.agent_id();
        let status = match self.request("status", json!({"folder": folder.folder, "agent": agent}))
        {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        if status["result"]["commands"]["agents_test"] == false {
            if self.cli.json {
                out(&format!(
                    "{}\n",
                    json!({"ok": false, "error": {"code": "Unsupported", "message": NO_AGENT_TESTS.get(), "details": {"reason": "agents_test_off"}}})
                ));
            } else {
                err(&format!("{}\n", NO_AGENT_TESTS.get()));
            }
            return EXIT_NO_AGENT_TESTS;
        }
        let mut offline = false;
        let synced = match self.request("sync", json!({"folder": folder.folder, "agent": agent})) {
            Ok(r) => r,
            // Without a connection the tests run on what the folder holds: nothing is brought or
            // joined, and what `sync` would have said comes from `status` and this machine.
            Err(Fail::Server { ref error, .. }) if error["details"]["reason"] == "offline" => {
                offline = true;
                let mut here = status.clone();
                if let Some(state) = self.local_trust() {
                    here["result"]["commands"]["trust"] = state;
                }
                here["result"]["conflicts"] = json!([]);
                here
            }
            Err(fail) => return self.report(fail),
        };
        let tested_on = synced["result"]["base_tx"].clone();
        let mut read = synced["result"].clone();
        if !self.cli.json {
            stored::read_answer(&mut read);
        }
        let sync_result = &read;
        // Testing is only promised when the server says it will happen.
        let will_verify = sync_result["will_verify"].as_bool();
        let afterwards = match will_verify {
            Some(true) => style::detail(msg!(es: "el servidor prueba después de entrar", en: "the server tests after landing").get()),
            Some(false) => style::plain(msg!(es: "sin pruebas automáticas", en: "no automatic tests").get()),
            None => String::new(),
        };
        if sync_result["conflicts"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
        {
            if self.cli.json {
                out(&format!("{synced}\n"));
            } else {
                err(msg!(es: "No se corrieron las pruebas: hay conflictos con el tronco\n", en: "The tests did not run: there are conflicts with the trunk\n").get());
                out(&(render::sync(sync_result) + &render::sync_next(sync_result)));
            }
            return 3;
        }
        // What the sync has to tell goes under the first line of the answer. A reversion is told only
        // once, so when a command runs it is said before: cutting the run short does not lose it.
        let (mut reverted, mut around) = (String::new(), String::new());
        if !self.cli.json {
            reverted = render_verify::head(sync_result);
            around = render_verify::tail(sync_result);
            let entered = sync_result["entered"]["total"].as_u64().unwrap_or(0);
            if entered > 0 {
                around.push_str(&style::detail(&tr!(
                    es: "antes de probar: {} del tronco (@{})", en: "before testing: {} from the trunk (@{})",
                    render::files(entered),
                    sync_result["tip"]
                )));
            }
            around.push_str(&render_board::overlaps(sync_result));
            if offline {
                around.push_str(&style::detail(&tr!(
                    es: "sin conexión: se probó lo que hay en la carpeta, que parte de @{}; no dice nada de la punta del servidor", en: "no connection: what the folder holds was tested, which starts from @{}; it says nothing about the server’s tip",
                    tested_on
                )));
            }
        }
        // Light by default (contract F6 §3): bring the folder up to date and compile. The battery is the
        // server's to run; `--full` (or an explicit command) is for when a person asks for it.
        let commands = &sync_result["commands"];
        let (configured, source) = if full {
            (commands["test"].as_str().map(str::to_string), "test")
        } else if let Some(c) = commands["agent_test"].as_str() {
            (Some(c.to_string()), "agent_test")
        } else {
            (commands["check"].as_str().map(str::to_string), "check")
        };
        if !full && command.is_empty() && configured.is_none() {
            if self.cli.json {
                out(&format!(
                    "{}\n",
                    json!({"ok": true, "result": {"ran": false, "reason": "no_check"}})
                ));
            } else {
                let word =
                    msg!(es: "No hay nada ligero que correr", en: "Nothing light to run").get();
                let said = msg!(es: "sin [commands] check ni agent_test", en: "no [commands] check or agent_test").get();
                out(&(style::head(style::good(word), said)
                    + &reverted
                    + &around
                    + &afterwards
                    + &style::next(&render::land_step(sync_result))));
            }
            return 0;
        }
        let (label, source, mut process, cwd) = if let Some(first) = command.first() {
            let mut p = Process::new(first);
            p.args(&command[1..]);
            (
                command.join(" "),
                "custom",
                p,
                std::env::current_dir().unwrap_or_else(|_| folder.root.clone()),
            )
        } else if let Some(cmd) = configured {
            if cfg!(windows) {
                return not_on_windows(msg!(es: "jig test con los comandos de jig.toml (usa jig test -- <comando>)", en: "jig test with the commands of jig.toml (use jig test -- <command>)").get());
            }
            let mut p = Process::new("sh");
            p.arg("-c").arg(&cmd);
            (cmd, source, p, folder.root.clone())
        } else {
            let word = msg!(es: "No hay comando de pruebas", en: "There is no test command").get();
            let said = msg!(es: "define [commands] test en jig.toml o usa jig test -- <comando>", en: "set [commands] test in jig.toml or use jig test -- <command>").get();
            err(&(style::head(style::bad(word), said) + &reverted + &around + &afterwards));
            return EXIT_USAGE;
        };
        // Commands named by `jig.toml` run only through this machine's gate; `jig test -- cmd` is the caller's own.
        if command.is_empty() {
            if self.client.remote.is_some() {
                let said = msg!(es: "No se ejecutó nada: ese servidor no está clonado aquí; clónalo (jig clone) o usa jig test -- <comando>\n", en: "Nothing was run: that server is not cloned here; clone it (jig clone) or use jig test -- <command>\n").get();
                err(&style::under_head(said, &format!("{reverted}{around}")));
                return EXIT_OTHER;
            }
            let trust = &commands["trust"];
            if trust["trusted"] != true {
                let local = self.local_trust();
                // Approved now: start over, so that what runs is what was just shown.
                if let Some(state) = local.as_ref().filter(|s| s["trusted"] == false)
                    && self.ask_trust(state, false)
                {
                    out(&format!("{reverted}{around}"));
                    return self.run_test(folder, command, full);
                }
                let code = self.refused_test(local.as_ref());
                out(&format!("{reverted}{around}"));
                return code;
            }
        }
        let before = match self.request(
            "photo",
            json!({"folder": folder.folder, "agent": agent, "reason": "test"}),
        ) {
            Ok(r) => r,
            Err(fail) => {
                let code = self.report(fail);
                out(&format!("{reverted}{around}"));
                return code;
            }
        };
        out(&reverted);
        process.current_dir(&cwd).envs(read_env(&folder.root));
        let limit_s = sync_result["commands"]["test_timeout_s"]
            .as_u64()
            .unwrap_or(DEFAULT_TEST_TIMEOUT_S);
        let started = Instant::now();
        // A clone's own commands come from its server: what they print is not this person's.
        let foreign = command.is_empty() && self.client.home.join(client::SERVER_FILE).is_file();
        let status = run_with_timeout(&mut process, Duration::from_secs(limit_s), foreign);
        let duration = started.elapsed();
        let (exit_code, timed_out) = match status {
            Ok(Some(s)) => (i64::from(s.code().unwrap_or(-1)), false),
            Ok(None) => (-1, true),
            Err(e) => {
                err(
                    &tr!(es: "No se pudo ejecutar '{label}': {e}\n", en: "Could not run '{label}': {e}\n"),
                );
                out(&around);
                return EXIT_OTHER;
            }
        };
        let after = match self.request(
            "photo",
            json!({"folder": folder.folder, "agent": agent, "reason": "test"}),
        ) {
            Ok(r) => r,
            Err(fail) => {
                let code = self.report(fail);
                out(&around);
                return code;
            }
        };
        let receipt = self.request(
            "test_result",
            json!({
                "folder": folder.folder,
                "agent": agent,
                "command": label,
                "exit_code": exit_code,
                "duration_ms": duration.as_millis() as u64,
                "manifest_before": before["result"]["manifest"],
                "manifest_after": after["result"]["manifest"],
            }),
        );
        let stored = receipt
            .as_ref()
            .ok()
            .and_then(|r| r["result"]["stored"].as_bool())
            .unwrap_or(false);
        if self.cli.json {
            let mut answer = json!({"ok": exit_code == 0, "result": {
                "command": label, "command_source": source, "exit_code": exit_code,
                "duration_ms": duration.as_millis() as u64, "receipt_stored": stored,
                "timed_out": timed_out, "timeout_s": limit_s}});
            if offline {
                answer["result"]["offline"] = json!(true);
                answer["result"]["tested_on"] = tested_on;
            }
            out(&format!("{answer}\n"));
        } else {
            let answer = render::test_result(&render::TestRun {
                label: &term::line(&label),
                source,
                heavy: full || !command.is_empty(),
                exit_code,
                timed_out,
                limit_s,
                duration_ms: duration.as_millis() as u64,
                receipt_stored: stored,
                will_verify,
                land_step: &render::land_step(sync_result),
            });
            out(&style::under_head(&answer, &around));
        }
        if exit_code == 0 { 0 } else { EXIT_OTHER }
    }
}

/// Tells the renderer to print every notice; `--json` output is the server's answer as it came.
fn with_detail(mut response: Value, detail: bool) -> Value {
    if detail {
        response["result"]["detail"] = json!(true);
    }
    response
}

/// The arguments of this run, without the program.
fn typed_args() -> Vec<String> {
    std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// `cat file@N` or `cat @N:file` with no file of that literal name: the refusal is the command
/// written as jig takes it.
fn with_version_apart(
    r: Result<Value, Fail>,
    unversioned: bool,
    path: &str,
) -> Result<Value, Fail> {
    let missing = matches!(&r, Err(Fail::Server { error, .. })
        if matches!(error["code"].as_str(), Some("NotFound" | "InvalidArgument")));
    let Some((tx, file)) = (missing && unversioned)
        .then(|| cli::glued_version(path))
        .flatten()
    else {
        return r;
    };
    let fixed: Vec<String> = typed_args()
        .into_iter()
        .flat_map(|a| match a == path {
            true => vec![tx.clone(), file.clone()],
            false => vec![a],
        })
        .collect();
    let line = cli::command_line(&fixed);
    let error = json!({"code": "InvalidArgument", "message": tr!(
        es: "no hay ningún archivo llamado «{path}»; la versión va delante de la ruta. Escribe:\n{line}",
        en: "there is no file called “{path}”; the version goes before the path. Type:\n{line}"
    ), "details": {"reason": "glued_version", "next": line}});
    Err(Fail::Server {
        response: json!({"ok": false, "error": error}),
        error,
    })
}

/// A refused `land --paths a,b` also says the command with the paths apart, ready to copy.
fn with_spaced_paths(mut fail: Fail) -> Fail {
    if let Fail::Server { error, response } = &mut fail
        && error["details"]["reason"] == "comma_paths"
    {
        let mut listing = false;
        let mut fixed: Vec<String> = Vec::new();
        for arg in typed_args() {
            if arg.starts_with("--") {
                listing = arg == "--paths";
            } else if listing && arg.contains(',') && error["details"]["path"] == arg.as_str() {
                fixed.extend(arg.split(',').filter(|p| !p.is_empty()).map(str::to_string));
                continue;
            }
            fixed.push(arg);
        }
        let line = cli::command_line(&fixed);
        let said = error["message"].as_str().unwrap_or_default().to_string();
        error["message"] = json!(tr!(es: "{said}. Escribe:\n{line}", en: "{said}. Type:\n{line}"));
        error["details"]["next"] = json!(line);
        response["error"] = error.clone();
    }
    fail
}

/// Says that part of a long reason is in the notes: among the notices of a `land` that entered,
/// apart when it waits for approval.
fn say_reason_moved(response: &mut Value) {
    let max = jig_types::limits::REASON_MAX;
    let result = &mut response["result"];
    if result["landed"] == true {
        let tx = result["tx"].as_u64().unwrap_or(0);
        let text = tr!(es: "el motivo pasaba de {max} caracteres; el resto está entero al principio de las notas (jig show @{tx} --full).", en: "the reason was over {max} characters; the rest is whole at the start of the notes (jig show @{tx} --full).");
        match result["notices"].as_array_mut() {
            Some(list) => list.push(json!(text)),
            None => result["notices"] = json!([text]),
        }
    } else if result["pending"] == true {
        let word = msg!(es: "Aviso", en: "Notice").get();
        err(&style::head(
            word.to_string(),
            &tr!(es: "el motivo pasaba de {max} caracteres; el resto va entero al principio de las notas", en: "the reason was over {max} characters; the rest goes whole at the start of the notes"),
        ));
    }
}

/// Exit code 3 when a successful `sync` left conflicts.
fn conflict_exit(outcome: &Result<Value, Fail>) -> u8 {
    match outcome {
        Ok(r)
            if r["result"]["conflicts"]
                .as_array()
                .is_some_and(|c| !c.is_empty()) =>
        {
            3
        }
        _ => 0,
    }
}

fn absolute(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
    }
}

// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_and_bidi_overrides_are_shown_not_obeyed() {
        let shown = term::strict("a\u{1b}[2Jb\rc\u{8}d\u{202e}e\u{85}f\tg\nh");
        assert_eq!(shown, "a\\u{1b}[2Jb\\u{d}c\\u{8}d\\u{202e}e\\u{85}f\tg\nh");
        assert_eq!(term::strict("ñandú ✓ 日本"), "ñandú ✓ 日本");
    }

    #[test]
    fn one_line_values_lose_their_line_breaks_and_texts_keep_them() {
        let mut v = json!({
            "motive": "uno\ndos\r\ntres",
            "output_tail": "a\nb",
            "list": [{"task": "x\ny", "detail": "p\nq"}],
        });
        term::flatten(&mut v);
        assert_eq!(v["motive"], "uno ⏎ dos ⏎ tres");
        // What a command said is marked, line by line.
        assert_eq!(v["output_tail"], "│ a\n│ b");
        assert_eq!(v["list"][0]["task"], "x ⏎ y");
        assert_eq!(v["list"][0]["detail"], "│ p\n│ q");
        let mut one = json!({"output": "¿Continuar? [s/n]", "detail": ""});
        term::flatten(&mut one);
        assert_eq!(one["output"], "│ ¿Continuar? [s/n]");
        assert_eq!(one["detail"], "");
    }
}
