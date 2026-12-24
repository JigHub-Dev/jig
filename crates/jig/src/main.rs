#![forbid(unsafe_code)]
//! `jig`: the agent-facing client of the jig server.

mod approval_cmd;
mod cli;
mod client;
mod client_config;
mod clone_cmd;
mod cuts_local;
mod derive_cmd;
mod disco;
mod discover;
mod dossier_cmd;
mod git_cmd;
mod git_history;
mod git_remote_export;
mod help;
mod hook_cmd;
mod hook_install;
mod hook_probe;
mod link;
mod login_cmd;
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
mod render;
mod render_board;
mod render_verify;
mod run;
mod runner_cmd;
mod search_cmd;
mod service;
mod stale;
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

use serde_json::{Value, json};

use cli::{Cli, Command};
use client::{Client, new_request_id};
use discover::{FolderInfo, default_home, explicit_home, find_folder, member, read_env};
use run::run_with_timeout;

/// Exit code for invalid arguments.
const EXIT_USAGE: u8 = 2;
/// Exit code of `jig test` where `[verify] agents_test = false` (the same as `Unsupported`).
const EXIT_NO_AGENT_TESTS: u8 = 8;
/// What `jig test` and `jig start` say there.
pub(crate) const NO_AGENT_TESTS: &str =
    "no corras pruebas; las corre el servidor antes del release";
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

struct App {
    cli: Cli,
    client: Client,
    folder: Option<FolderInfo>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Git runs its remote helpers by name: `git-remote-jig` is this binary under another name.
    let called_as = std::env::args_os()
        .next()
        .and_then(|a| PathBuf::from(a).file_name().map(|n| n.to_os_string()));
    if called_as.is_some_and(|n| n == "git-remote-jig") {
        return ExitCode::from(remote_helper::run(&args));
    }
    // A runner is not a client of the local server: it has its own connection and arguments.
    // `runner allow|deny|revoke` are the exception: they ask this machine's server.
    let admits = args
        .get(1)
        .is_some_and(|a| matches!(a.as_str(), "allow" | "deny" | "revoke"));
    if args.first().is_some_and(|a| a == "runner") && !admits {
        return ExitCode::from(runner_cmd::run(&args[1..]));
    }
    if args.first().is_some_and(|a| a == "clone") {
        return ExitCode::from(clone_cmd::run(&args[1..]));
    }
    // What the hooks start apart so they never wait for the network.
    if args.first().is_some_and(|a| a == "tip-refresh") {
        return ExitCode::from(notice::refresh_apart(&args[1..]));
    }
    // Nor is logging in to another machine's server.
    if args.first().is_some_and(|a| a == "login") {
        return ExitCode::from(login_cmd::run(&args[1..]));
    }
    ExitCode::from(run(&args))
}

/// The `jig start` of a person's `clone`, with the same questions as one typed by hand; the folder.
/// `None` once the refusal has been said.
pub(crate) fn start_linked(client: Client, project: &str) -> Option<std::path::PathBuf> {
    let task = format!("trabajo en {project}");
    let args = ["--project", project, "start", &task].map(str::to_string);
    let cli = cli::parse(&args).ok()?;
    let app = App {
        client,
        cli,
        folder: None,
    };
    let agent = app.start_agent();
    match app.request(
        "start",
        json!({"project": project, "task": task, "agent": agent}),
    ) {
        Ok(r) => r["result"]["path"].as_str().map(Into::into),
        Err(fail) => {
            app.report(fail);
            None
        }
    }
}

/// `file` (relative to the current directory or absolute) as a path inside `root`, when it is one.
fn path_inside(root: &std::path::Path, file: &str) -> Option<String> {
    let abs = std::fs::canonicalize(file).ok()?;
    let root = std::fs::canonicalize(root).ok()?;
    let rel = abs.strip_prefix(&root).ok()?;
    rel.to_str().map(str::to_string).filter(|r| !r.is_empty())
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
    let cli = match cli::parse(args) {
        Ok(c) => c,
        Err(message) => {
            err(&format!("{message}\n"));
            if let Some(home) = default_home(None) {
                cuts_local::record_usage(&home, args.first().map(String::as_str), &message);
            }
            return EXIT_USAGE;
        }
    };
    if cli.json {
        term::speak_json();
    }
    if let Command::Help { topic } = &cli.command {
        out(&help::text(topic.as_deref()));
        return 0;
    }
    let here = std::env::current_dir().ok().and_then(|d| find_folder(&d));
    if cli.command == Command::Version {
        let home = explicit_home(cli.home.as_deref())
            .or_else(|| here.as_ref().map(|f| f.home.clone()))
            .or_else(|| default_home(None));
        let Some(home) = home else {
            err("No se pudo determinar JIG_HOME (define JIG_HOME).\n");
            return EXIT_USAGE;
        };
        return newcomer::version(&home, cli.json);
    }
    // Works on the files and the mounts of the home, with `jigd` stopped: no server.
    if let Command::Disco(cmd) = &cli.command {
        return disco::run_cmd(cmd, cli.home.as_deref(), cli.json);
    }
    // A link of `jig clone` whose folder is gone: from inside it, or `status` next to it.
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
                err(&format!("{message}\n"));
                return EXIT_USAGE;
            }
        },
        None => folder,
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
        err(&format!("{message}\n"));
        return EXIT_USAGE;
    }
    if let Some(message) = folder.as_ref().and_then(|f| not_yours(f, &cli)) {
        err(&format!("{message}\n"));
        return EXIT_USAGE;
    }
    // A folder of a server's clone lives in that server's home, inside whichever home was asked for.
    // Without one, the marker's home counts only when it is one of the user's (see `discover`).
    let home = match (explicit_home, &folder) {
        (Some(asked), Some(f)) => member(&f.marker_home, &asked).unwrap_or(asked),
        (Some(asked), None) => asked,
        (None, Some(f)) if f.refused => {
            err(&format!(
                "{} dice que su servidor está en {}, que no es ~/.jig ni uno de ~/.jig/remotes/: no se usa (¿viene de un archivo descargado?). Si es un hogar de jig tuyo, dilo con JIG_HOME=<ruta>.\n",
                term::line(&f.root.join(".jig/folder.json").to_string_lossy()),
                term::line(&f.marker_home.to_string_lossy())
            ));
            return EXIT_USAGE;
        }
        (None, Some(f)) => f.home.clone(),
        (None, None) => {
            let Some(home) = default_home(None) else {
                err("No se pudo determinar JIG_HOME (define JIG_HOME).\n");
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
                return EXIT_USAGE;
            }
        }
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
            | Command::Release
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

/// Why a command that writes cannot name what it names, as far as the marker tells; `jigd` checks
/// the rest.
fn not_yours(folder: &FolderInfo, cli: &Cli) -> Option<String> {
    if !is_scoped(&cli.command) || is_read(&cli.command) {
        return None;
    }
    let only = |what: String| {
        Some(format!(
            "{what} no es de tu carpeta {}: desde una carpeta solo se escribe en ella y en las de sus subagentes.",
            folder.folder
        ))
    };
    let another = |p: &&String| !p.eq_ignore_ascii_case(&folder.project);
    if let Some(project) = cli.project.as_ref().filter(another) {
        return only(format!("el proyecto {}", term::line(project)));
    }
    if let Some(other) = cli
        .folder
        .as_ref()
        .filter(|f| f.rsplit_once('-').is_none_or(|(p, _)| p != folder.project))
    {
        return only(format!("la carpeta {}", term::line(other)));
    }
    let owner = folder.agent.as_deref()?;
    let other = cli
        .agent
        .as_deref()
        .filter(|a| *a != owner && !a.starts_with(&format!("{owner}/")))?;
    (!matches!(cli.command, Command::Start { .. })).then(|| {
        format!(
            "la carpeta {} es de {}: desde ella no se actúa como {}.",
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
                return Some(format!(
                    "{root} es una carpeta de jig y su hogar es {}: no se admite otro con --home o JIG_HOME ({}). Quítalo, o ejecuta la orden fuera de la carpeta.",
                    term::line(&folder.marker_home.to_string_lossy()),
                    term::line(&asked.to_string_lossy())
                ));
            }
        },
        None => folder.home.clone(),
    };
    let asked = server?;
    let saved = saved_server(&own);
    (server_url(asked).ok().is_none() || server_url(asked).ok() != saved).then(|| {
        format!(
            "{root} es una carpeta de jig y su servidor es el suyo: no se admite --server {}. Quítalo, o ejecuta la orden fuera de la carpeta.",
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
    let real = |p: &std::path::Path| std::fs::canonicalize(p).ok();
    let named = find_folder(std::path::Path::new(path))
        .filter(|f| real(&f.root) == real(std::path::Path::new(path)));
    match (named, here) {
        (Some(f), Some(here))
            if f.marker_home == here.marker_home
                && (f.folder == here.folder || f.parent.as_ref() == Some(&here.folder)) =>
        {
            Ok(f)
        }
        _ => Err(format!(
            "--folder-path solo admite la carpeta de jig en la que se ejecuta la orden o la de un subagente suyo: {} no lo es.",
            term::line(path)
        )),
    }
}

/// The notes file a `land` in a folder may read: `-`, or a file that really is inside the folder.
fn notes_source(file: &str, folder: Option<&FolderInfo>) -> Result<String, String> {
    match folder {
        Some(f) if file != "-" => path_inside(&f.root, file)
            .map(|rel| f.root.join(rel).to_string_lossy().into_owned())
            .ok_or_else(|| {
                format!(
                    "--notes-file solo lee archivos de la carpeta de trabajo, y {} no está en ella (o no existe): pásalo por la entrada estándar con --notes -.",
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
        if let Some(text) = watched.compose() {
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
                | Command::Release
        );
        let folder = self.folder.as_ref();
        if needs_folder && folder.is_none() {
            let message = "Esta carpeta no tiene .jig/folder.json: no es una carpeta de trabajo de jig (jig start \"tarea\" te da una; si borraste la tuya a mano, repite jig start con la misma tarea).";
            err(&format!("{message}\n"));
            // The variant's name (`Land`, `Test`…) is all that is kept of the command line.
            let shown = format!("{:?}", self.cli.command);
            let word = shown
                .split(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or("");
            cuts_local::record_usage(&self.client.home, Some(&word.to_lowercase()), message);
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
            | Command::Disco(_) => 0,
            Command::Update { check } => self.update(*check),
            Command::Init { dir, template } => self.init(dir.as_deref(), *template),
            Command::Open { target, editor } => self.open(target.as_deref(), *editor),
            Command::Watch => self.with_project(|p| self.run_watch(p)),
            Command::Approval(cmd) => self.approval(cmd),
            Command::Derive(cmd) => self.derive(cmd),
            Command::Ops(cmd) => self.ops(cmd),
            Command::Metrics(cmd) => self.metrics(cmd),
            Command::Mark(cmd) => self.mark(cmd),
            Command::Trunk(cmd) => self.trunk(cmd),
            Command::Import { dir, template } => {
                let Some(project) = self.cli.project.clone() else {
                    err("uso: jig import <carpeta> --project <nombre> [--template]\n");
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
                    format!(
                        "{}{}",
                        render::import(v, &abs.to_string_lossy()),
                        newcomer::left_out_text(v)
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
                let code = self.finish(r, render_verify::start);
                if !self.cli.json
                    && let Some(home) = discover::default_home(self.cli.home.as_deref())
                    && let Some(note) =
                        disco::hint(&home, mode.as_deref(), cfg!(target_os = "linux"))
                {
                    out(note);
                }
                if let (Some((path, name)), Some(folder)) = (link, folder) {
                    let again = format!(
                        "jig --project {} start {} --link {}",
                        link::quoted(std::path::Path::new(&project)),
                        link::quoted(std::path::Path::new(task)),
                        link::quoted(std::path::Path::new(&name)),
                    );
                    if let Err(e) = link::make(&self.client.home, &path, &folder, &again) {
                        err(&format!("La carpeta quedó lista, sin enlace: {e}\n"));
                        return EXIT_USAGE;
                    }
                    if !self.cli.json {
                        out(&format!("Para trabajar:\n  cd {name}\n"));
                    }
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
            } => {
                let read = |f: &str| notes_source(f, folder).and_then(|f| dossier_cmd::read_notes(&f));
                let notes = match notes_file.as_deref().map(read) {
                    Some(Ok(text)) => Some(text),
                    Some(Err(message)) => {
                        err(&format!("{message}\n"));
                        return EXIT_USAGE;
                    }
                    None => None,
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
                let r = self.request(
                    "land",
                    json!({"folder": fid(), "agent": agent, "responsible": responsible, "responsible_kind": responsible_kind, "motive": motive, "allow_mass_delete": allow_mass_delete, "retry_resolver": retry_resolver, "notes": notes, "notes_file": inside, "links": links, "model": model, "human": human, "author": self.cli.author, "paths": self.cli.paths, "replace": self.cli.replace, "clobber_guard": true, "task": self.cli.task, "dry_run": self.cli.dry_run, "mine": self.cli.mine, "as": self.cli.as_agent, "with_shared": self.cli.with_shared, "review": self.cli.review, "review_reason": self.cli.review_reason}),
                );
                let pending = approval_cmd::is_pending(&r);
                let nothing = matches!(&r, Ok(v) if v["result"]["nothing_to_land"] == true);
                let shown = self.finish(r, render_verify::land);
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
            Command::Resolve { path, take } => {
                let r = self.request(
                    "resolve",
                    json!({"folder": fid(), "agent": agent, "path": path, "take": take}),
                );
                self.finish(r, render::resolve)
            }
            Command::Undo { photo } => {
                let r = self.request(
                    "undo",
                    json!({"folder": fid(), "agent": agent, "photo": photo}),
                );
                self.finish(r, render::undo)
            }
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
            Command::Release => {
                let r = self.request(
                    "release",
                    json!({"folder": fid(), "agent": agent, "discard": self.cli.discard}),
                );
                let gone = match &r {
                    Ok(v) if v["result"]["already"] != true => v["result"]["folder"]
                        .as_str()
                        .map(|id| link::drop_to(&self.client.home, id))
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                let code = self.finish(r, render::release);
                if link::for_people() && !self.cli.json {
                    for one in gone {
                        out(&format!(
                            "Enlace {} quitado.\n",
                            term::line(&one.to_string_lossy())
                        ));
                    }
                }
                code
            }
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
                let r = self.request("log", args);
                self.finish(r, render_verify::log)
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
                path,
                stat,
                all,
            } => match folder {
                Some(f) => self.run_diff(
                    "diff",
                    json!({"folder": f.folder, "agent": agent, "path": path}),
                    *all,
                    *stat,
                ),
                None => {
                    err("jig diff sin @N compara el borrador de tu carpeta: ejecútalo dentro de una carpeta de jig, o usa jig diff @N [ruta].\n");
                    EXIT_USAGE
                }
            },
            Command::Diff {
                tx, path, stat, all,
            } => self.with_project(|p| {
                let args = match tx {
                    Some(id) if cli::approval_token(id) => {
                        json!({"project": p, "id": id, "diff": true, "path": path})
                    }
                    _ => json!({"project": p, "tx": tx, "path": path}),
                };
                self.run_diff("diff", args, *all, *stat)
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
                path,
                stat,
                all,
            } => self.with_project(|p| {
                let args = json!({"project": p, "tx": tx, "path": path, "diff": true});
                self.run_diff("show", args, *all, *stat)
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
                self.cat(r, args)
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
                                    err(&format!(
                                        "\nSigue en el byte {}: repite con --offset {}.\n",
                                        result["offset"].as_u64().unwrap_or(0) + result["length"].as_u64().unwrap_or(0),
                                        result["offset"].as_u64().unwrap_or(0) + result["length"].as_u64().unwrap_or(0),
                                    ));
                                }
                            }
                            None => err("El contenido no es texto UTF-8: usa --json para recibirlo en base64.\n"),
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
                    err("uso: jig git import [--history] [--branch <rama>] <repositorio> --project <nombre>\n");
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
                        err("jig git export contra un servidor remoto no admite --green, --markers all, --include-private ni --skip-export-scan.\n");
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
                self.finish(r, render_verify::verify)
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
                    format!("{id} revocado; {} trabajos vuelven a la cola\n", v["requeued"])
                })
            }
            Command::RunnerAllow { issuer, id, remove } => self.with_project(|p| {
                let args = json!({"project": p, "issuer": issuer, "id": id, "remove": remove});
                let r = self.request("runner_allow", args);
                self.finish(r, |v| {
                    let what = if v["allowed"] == true { "admitido" } else { "ya no admitido" };
                    format!("{id} {what} en {p}\n")
                })
            }),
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
                    out(&render_verify::event_line(e));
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
                    "No hay proyectos todavía: haz jig init en la carpeta de tu proyecto (o jig import <carpeta> --project <nombre>) y después repite la orden; para subirlo, jig push.\n",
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
                err(&format!(
                    "Hay varios proyectos ({}); indica uno con --project.\n",
                    many.iter()
                        .map(|name| term::line(name))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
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
                self.untrusted(op, args, response)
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
        const WHOLE_PROJECT: [&str; 23] = [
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
                pending_land::land(&file, id, args, |id, args| self.send(id, "land", args))?
            }
            Some(folder) if op == "sync" => {
                let file = self.pending_land_file(&folder);
                let send = &mut |id: &str, args: Value| self.send(id, "land", args);
                if let Some(earlier) = pending_land::resume(&file, send)? {
                    pending_land::say_entered(&earlier);
                }
                self.send(id, op, args)?
            }
            Some(folder) if op == "release" => {
                let released = self.send(id, op, args)?;
                pending_land::forget(&self.pending_land_file(&folder));
                released
            }
            _ => self.send(id, op, args)?,
        };
        Ok(response)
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
        {
            err(
                "Aviso: hay un jig land sin respuesta del servidor. Repite jig land \"por qué\" para cerrarlo (no entra dos veces).\n",
            );
        }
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
                    err(&format!("{}.\n", term::line(&message)));
                } else {
                    err(&format!(
                        "No se pudo hablar con jigd: {}. Se puede reintentar: tus cambios siguen en la carpeta. Cuando jigd responda, jig status dice cómo quedó; si no está hecho, repite la orden (un land repetido no entra dos veces).\n",
                        term::line(&message)
                    ));
                }
                EXIT_RETRY
            }
            Fail::Server { error, response } => {
                let (text, code) = render::error(&error);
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
            out(&render_verify::revert_preview(&preview["result"]));
        }
        let typed;
        let reason = match reason {
            Some(r) => r,
            None => {
                use std::io::IsTerminal;
                let stdin = std::io::stdin();
                if self.cli.json || !stdin.is_terminal() {
                    err(
                        "uso: jig revert @N --reason \"motivo\" (el motivo es obligatorio; no se revirtió nada)\n",
                    );
                    return EXIT_USAGE;
                }
                err("Motivo (vacío cancela): ");
                let mut line = String::new();
                if stdin.read_line(&mut line).is_err() || line.trim().is_empty() {
                    err("Sin motivo: no se revirtió nada.\n");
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

    /// Prints a successful response (text or JSON) or the failure; returns the exit code.
    fn finish(&self, outcome: Result<Value, Fail>, text: impl FnOnce(&Value) -> String) -> u8 {
        match outcome {
            Ok(response) => {
                if self.cli.json {
                    out(&format!("{response}\n"));
                } else {
                    let result = response["result"].clone();
                    out(&text(&result));
                    // What a marker named in the command stood for (P2).
                    if let Some(names) = result["resolved"].as_object() {
                        let list: Vec<String> = names
                            .iter()
                            .map(|(name, tx)| format!("{name} = @{}", tx.as_u64().unwrap_or(0)))
                            .collect();
                        if !list.is_empty() {
                            out(&format!("Marcadores resueltos: {}.\n", list.join(", ")));
                        }
                    }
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
        let start_rounds = asked["rounds"].as_u64().unwrap_or(0);
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(90 * 60);
        let mut quiet: Option<std::time::Instant> = None;
        let queue_timeout = self.cli.queue_timeout.unwrap_or(600);
        let mut unclaimed_since: Option<std::time::Instant> = None;
        loop {
            match self.request("verify_status", json!({"project": project})) {
                Ok(resp) => {
                    let panel = &resp["result"];
                    let idle = panel["running"].is_null()
                        && panel["full_queued"] != true
                        && panel["rounds"].as_u64().unwrap_or(0) > start_rounds;
                    let answered = panel["rounds"].as_u64().unwrap_or(0) > start_rounds
                        && (render_verify::verify_reached_tip(panel, full)
                            || panel["incident"].is_object());
                    if panel["running"].is_null() && panel["can_run"] == false && !answered {
                        err("no hay runner: la verificación queda en cola; `jig runner list`\n");
                        return EXIT_RETRY;
                    }
                    if panel["queued"].as_u64().unwrap_or(0) == 0 || panel["claimed"] != 0 {
                        unclaimed_since = None;
                    } else if unclaimed_since
                        .get_or_insert_with(std::time::Instant::now)
                        .elapsed()
                        .as_secs()
                        >= queue_timeout
                    {
                        err(
                            "ningún runner tomó la verificación a tiempo: queda en cola; `jig runner list` (--queue-timeout <segundos> cambia la espera)\n",
                        );
                        return EXIT_RETRY;
                    }
                    // Without a green or an incident it has to stay idle for a while: a chained round is
                    // queued a moment before the next one shows as running.
                    quiet = idle.then(|| quiet.unwrap_or_else(std::time::Instant::now));
                    let green = render_verify::verify_reached_tip(panel, full);
                    if quiet.is_some_and(|since| green || since.elapsed().as_secs() >= 2) {
                        out(&render_verify::verify_done(panel, full));
                        return u8::from(!render_verify::verify_reached_tip(panel, full));
                    }
                }
                Err(fail) => return self.report(fail),
            }
            if std::time::Instant::now() >= limit {
                out(
                    "La verificación sigue en marcha tras 90 minutos de espera; jig verify dice cómo va.\n",
                );
                return 5;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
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
                out(&format!(
                    "La reparación de @{of} sigue en marcha tras dos horas de espera; jig verify dice cómo va.\n"
                ));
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
                Err(e) => {
                    err(&format!("No se pudo leer el contenido guardado: {e}\n"));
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
                err("El servidor no envió el contenido del archivo.\n");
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
            return match crate::hook_install::install_global() {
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
                "Esta carpeta no es de jig: el kit se instala por carpeta de trabajo (jig start \"tarea\" te da una) o con --global.\n",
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
                    removed if removed.is_empty() => "No había nada de jig que quitar.\n".to_string(),
                    removed => format!("Quitado de esta carpeta: {}.\n", removed.join(", ")),
                };
                let kept = list("kept");
                if !kept.is_empty() {
                    text.push_str(&format!(
                        "Se quedan, porque no llevan la marca de jig o los cambiaste: {}.\n",
                        kept.join(", ")
                    ));
                }
                text.push_str("jig start vuelve a instalar el kit: para apagarlo, [agent_kit] enabled = false en jig.toml.\n");
                return text;
            }
            let files = list("generated");
            let mut text = if files.is_empty() {
                "El kit está apagado en este proyecto ([agent_kit] en jig.toml): no se instaló nada.\n".to_string()
            } else {
                format!(
                    "Kit instalado en esta carpeta (fuera del tronco): {}. Siguiente paso posible: jig help kit.\n",
                    files.join(", ")
                )
            };
            for message in list("refused") {
                text.push_str(&format!("Aviso: {message}\n"));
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
                    json!({"ok": false, "error": {"code": "Unsupported", "message": NO_AGENT_TESTS, "details": {"reason": "agents_test_off"}}})
                ));
            } else {
                err(&format!("{NO_AGENT_TESTS}\n"));
            }
            return EXIT_NO_AGENT_TESTS;
        }
        let synced = match self.request("sync", json!({"folder": folder.folder, "agent": agent})) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        let sync_result = &synced["result"];
        // Testing is only promised when the server says it will happen.
        let will_verify = sync_result["will_verify"].as_bool();
        let afterwards = match will_verify {
            Some(true) => " El servidor prueba después de entrar, según el modo del proyecto.",
            Some(false) => " Este proyecto no tiene pruebas automáticas.",
            None => "",
        };
        if sync_result["conflicts"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
        {
            if self.cli.json {
                out(&format!("{synced}\n"));
            } else {
                err("No se corrieron las pruebas: hay conflictos con el tronco.\n");
                out(&render::sync(sync_result));
            }
            return 3;
        }
        if !self.cli.json {
            out(&render_verify::head(sync_result));
            out(&render_verify::tail(sync_result));
        }
        let entered = sync_result["entered"]["total"].as_u64().unwrap_or(0);
        if entered > 0 && !self.cli.json {
            out(&format!(
                "Antes de probar se trajeron {entered} archivos del tronco (@{}).\n",
                sync_result["tip"]
            ));
        }
        if !self.cli.json {
            out(&render_board::overlaps(sync_result));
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
                out(&format!(
                    "No hay nada ligero que correr: el proyecto no declara [commands] check ni agent_test.{afterwards}\nSiguiente paso: jig land \"por qué\".\n"
                ));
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
            let mut p = Process::new("sh");
            p.arg("-c").arg(&cmd);
            (cmd, source, p, folder.root.clone())
        } else {
            err(&format!(
                "No hay comando de pruebas: define [commands] test en jig.toml o usa jig test -- <comando>.{afterwards}\n"
            ));
            return EXIT_USAGE;
        };
        // Commands named by `jig.toml` run only through this machine's gate; `jig test -- cmd` is the caller's own.
        if command.is_empty() {
            if self.client.remote.is_some() {
                err(
                    "No se ejecutó nada: con --server contra un servidor que no está clonado aquí, jig test no corre sus órdenes. Clónalo (jig clone) o usa jig test -- <comando>.\n",
                );
                return EXIT_OTHER;
            }
            let trust = &commands["trust"];
            if trust["trusted"] != true {
                let local = self.local_trust();
                // Approved now: start over, so that what runs is what was just shown.
                if let Some(state) = local.as_ref().filter(|s| s["trusted"] == false)
                    && self.ask_trust(state, false)
                {
                    return self.run_test(folder, command, full);
                }
                return self.refused_test(local.as_ref());
            }
        }
        let before = match self.request(
            "photo",
            json!({"folder": folder.folder, "agent": agent, "reason": "test"}),
        ) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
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
                err(&format!("No se pudo ejecutar '{label}': {e}\n"));
                return EXIT_OTHER;
            }
        };
        let after = match self.request(
            "photo",
            json!({"folder": folder.folder, "agent": agent, "reason": "test"}),
        ) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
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
            out(&format!(
                "{}\n",
                json!({"ok": exit_code == 0, "result": {
                    "command": label, "command_source": source, "exit_code": exit_code,
                    "duration_ms": duration.as_millis() as u64, "receipt_stored": stored,
                    "timed_out": timed_out, "timeout_s": limit_s}})
            ));
        } else {
            out(&render::test_result(&render::TestRun {
                label: &term::line(&label),
                source,
                heavy: full || !command.is_empty(),
                exit_code,
                timed_out,
                limit_s,
                duration_ms: duration.as_millis() as u64,
                receipt_stored: stored,
                will_verify,
            }));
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
