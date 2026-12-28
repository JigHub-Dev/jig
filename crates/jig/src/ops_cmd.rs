// lang:file
//! Operation commands (phase 1): `jig backup`, `jig restore`, `jig health` and `jig service`.
//!
//! `backup`, `restore` and `service` work on the files of the home and do not need the server (that is
//! the point of a restore); `health` asks the server and never starts it.

use jig_types::lang::{self, Lang};
use jig_types::{msg, tr};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::client::{Client, new_request_id};
use crate::service::ServiceOpts;
use crate::{App, EXIT_OTHER, EXIT_RETRY, EXIT_USAGE, err, out, style};

/// `jig health` exit codes, as monitors expect them: 0 healthy, 1 degraded, 2 down or critical.
pub const HEALTH_WARN: u8 = 1;
/// See [`HEALTH_WARN`].
pub const HEALTH_CRIT: u8 = 2;

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum OpsCmd {
    /// `jig backup [<destino>] [--project P] [--keep N] [--quick] [--full]`, or `--list`.
    Backup {
        dest: Option<String>,
        keep: Option<usize>,
        quick: bool,
        full: bool,
        list: bool,
    },
    /// `jig restore <respaldo> <hogar-nuevo> [--project P] [--no-folders] [--server-exec on] [--revoked-from H]`,
    /// or `--check <respaldo>`.
    Restore {
        backup: String,
        home: Option<String>,
        folders: bool,
        server_exec: bool,
        revoked_from: Option<String>,
        check: bool,
    },
    /// `jig health [--json] [--backups DIR] [--max-backup-age 36h]`.
    Health {
        backups: Option<String>,
        max_age_s: Option<u64>,
    },
    /// `jig service install|uninstall|status|print`.
    Service { action: String, opts: ServiceOpts },
}

/// The flags only these commands use.
#[derive(Debug, Default)]
pub struct Flags {
    keep: Option<usize>,
    quick: bool,
    full: bool,
    list: bool,
    no_folders: bool,
    server_exec: bool,
    revoked_from: Option<String>,
    check: bool,
    backups: Option<String>,
    max_age_s: Option<u64>,
    service: ServiceOpts,
}

impl Flags {
    /// `--check`, which `jig update` takes too.
    pub(crate) fn wants_check(&self) -> bool {
        self.check
    }

    /// `--work`, which `jig disco crear` takes too.
    pub(crate) fn work(&self) -> Option<String> {
        self.service.work.clone()
    }
}

/// `36h`, `90m`, `2d`, `45s` or a plain number of seconds.
pub fn parse_span(text: &str) -> Result<u64, String> {
    let t = text.trim();
    let (digits, unit) = match t.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => t.split_at(i),
        None => (t, "s"),
    };
    let n: u64 = digits.parse().map_err(|_| {
        tr!(
            es: "«{text}» no es una duración (usa 90m, 36h, 2d o segundos)",
            en: "“{text}” is not a duration (use 90m, 36h, 2d or seconds)"
        )
    })?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => {
            return Err(tr!(
                es: "«{text}» no es una duración (usa 90m, 36h, 2d o segundos)",
                en: "“{text}” is not a duration (use 90m, 36h, 2d or seconds)"
            ));
        }
    };
    Ok(n * mult)
}

impl Flags {
    /// Consumes `flag` (and its value) when it is one of ours.
    pub fn accept(
        &mut self,
        flag: &str,
        rest: &mut std::slice::Iter<'_, String>,
    ) -> Result<bool, String> {
        let mut value = |what: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| tr!(es: "{flag} necesita {what}", en: "{flag} needs {what}"))
        };
        match flag {
            "--keep" => {
                self.keep = Some(
                    value(msg!(es: "un número", en: "a number").get())?
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n >= 1)
                        .ok_or(msg!(es: "--keep necesita un número de respaldos (1 o más)", en: "--keep needs a number of backups (1 or more)").get())?,
                );
            }
            "--quick" => self.quick = true,
            "--list" => self.list = true,
            "--no-folders" => self.no_folders = true,
            "--server-exec" => {
                if value("on")? != "on" {
                    return Err(msg!(es: "--server-exec solo admite on", en: "--server-exec only accepts on").get().into());
                }
                self.server_exec = true;
            }
            "--revoked-from" => {
                self.revoked_from = Some(value(
                    msg!(es: "el hogar original", en: "the original home").get(),
                )?)
            }
            "--check" => self.check = true,
            "--backups" => {
                self.backups = Some(value(msg!(es: "una carpeta", en: "a folder").get())?)
            }
            "--max-backup-age" => {
                self.max_age_s = Some(parse_span(&value(
                    msg!(es: "una duración", en: "a duration").get(),
                )?)?)
            }
            "--label" => {
                self.service.label = Some(value(msg!(es: "un nombre", en: "a name").get())?)
            }
            "--system" => self.service.system = true,
            "--work" => {
                self.service.work = Some(value(msg!(es: "una carpeta", en: "a folder").get())?)
            }
            "--bin" => {
                self.service.bin = Some(value(
                    msg!(es: "la ruta de jigd", en: "the path to jigd").get(),
                )?)
            }
            "--dash" => {
                self.service.dash = Some(
                    value(msg!(es: "un puerto", en: "a port").get())?
                        .parse::<u16>()
                        .map_err(|_| msg!(es: "--dash necesita un puerto (0 a 65535)", en: "--dash needs a port (0 to 65535)").get().to_string())?,
                );
            }
            "--no-start" => self.service.no_start = true,
            "--takeover" => self.service.takeover = true,
            "--unit-dir" => {
                self.service.unit_dir = Some(value(msg!(es: "una carpeta", en: "a folder").get())?)
            }
            "--linger" => self.service.linger = true,
            "--run-as" => {
                self.service.run_as = Some(value(msg!(es: "un usuario", en: "a user").get())?)
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Whether `name` is one of our commands.
pub fn is_ours(name: &str) -> bool {
    matches!(name, "backup" | "restore" | "health" | "service")
}

/// Parses one of our commands; `full` is the global `--full`.
pub fn parse(name: &str, rest: &[String], mut flags: Flags, full: bool) -> Result<OpsCmd, String> {
    flags.full = full;
    match (name, rest) {
        ("backup", []) => Ok(OpsCmd::Backup {
            dest: None,
            keep: flags.keep,
            quick: flags.quick,
            full: flags.full,
            list: flags.list,
        }),
        ("backup", [dest]) => Ok(OpsCmd::Backup {
            dest: Some(dest.clone()),
            keep: flags.keep,
            quick: flags.quick,
            full: flags.full,
            list: flags.list,
        }),
        ("restore", [backup]) if flags.check => Ok(OpsCmd::Restore {
            backup: backup.clone(),
            home: None,
            folders: true,
            server_exec: false,
            revoked_from: None,
            check: true,
        }),
        ("restore", [backup, new_home]) if !flags.check => Ok(OpsCmd::Restore {
            backup: backup.clone(),
            home: Some(new_home.clone()),
            folders: !flags.no_folders,
            server_exec: flags.server_exec,
            revoked_from: flags.revoked_from,
            check: false,
        }),
        ("health", []) => Ok(OpsCmd::Health {
            backups: flags.backups.or_else(|| {
                std::env::var("JIG_BACKUPS").ok().filter(|d| !d.is_empty())
            }),
            max_age_s: flags.max_age_s,
        }),
        ("service", [action]) if ["install", "uninstall", "status", "print"].contains(&action.as_str()) => {
            Ok(OpsCmd::Service {
                action: action.clone(),
                opts: flags.service,
            })
        }
        ("backup", _) => Err(msg!(es: "uso: jig backup [<destino>] [--project P] [--keep N] [--quick] [--full] | jig backup [<destino>] --list", en: "usage: jig backup [<destination>] [--project P] [--keep N] [--quick] [--full] | jig backup [<destination>] --list").get().into()),
        ("restore", _) => Err(msg!(es: "uso: jig restore <respaldo> <hogar-nuevo> [--project P] [--no-folders] [--server-exec on] [--revoked-from <hogar-original>] | jig restore --check <respaldo>  (para descartar cambios de tu carpeta, como `git restore`: jig discard o jig undo <foto>)", en: "usage: jig restore <backup> <new-home> [--project P] [--no-folders] [--server-exec on] [--revoked-from <original-home>] | jig restore --check <backup>  (to discard changes in your folder, like `git restore`: jig discard or jig undo <snapshot>)").get().into()),
        ("health", _) => Err(msg!(es: "uso: jig health [--json] [--backups <carpeta>] [--max-backup-age 36h]", en: "usage: jig health [--json] [--backups <folder>] [--max-backup-age 36h]").get().into()),
        _ => Err(msg!(es: "uso: jig service <install|uninstall|status|print> [--label L] [--work D] [--dash P] [--system] [--no-start] [--takeover] [--linger] [--bin RUTA] [--unit-dir D] [--run-as USUARIO]", en: "usage: jig service <install|uninstall|status|print> [--label L] [--work D] [--dash P] [--system] [--no-start] [--takeover] [--linger] [--bin PATH] [--unit-dir D] [--run-as USER]").get().into()),
    }
}

// ------------------------------------------------------------------------------------------------
// Text helpers.
// ------------------------------------------------------------------------------------------------

/// A number written with a decimal point, as the language in force writes it.
pub(crate) fn decimal(number: String) -> String {
    match lang::current() {
        Lang::Es => number.replace('.', ","),
        Lang::En => number,
    }
}

/// `1,5 GiB`, `24 MiB`, `300 KiB`, `12 B`.
pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[i])
    } else {
        decimal(format!("{v:.1} {}", UNITS[i]))
    }
}

/// `45 s`, `12 min`, `3 h`, `2 d`.
pub fn human_age(secs: u64) -> String {
    match secs {
        0..=89 => format!("{secs} s"),
        90..=3599 => format!("{} min", secs.div_ceil(60)),
        3600..=129_599 => format!("{} h", (secs + 1800) / 3600),
        _ => format!("{} d", (secs + 43_200) / 86_400),
    }
}

fn ms_text(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        decimal(format!("{:.1} s", ms as f64 / 1000.0))
    }
}

fn failed() -> String {
    style::bad(msg!(es: "Falló", en: "Failed").get())
}

fn default_backups_dir() -> Option<PathBuf> {
    std::env::var_os("JIG_BACKUPS")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".jig-backups")))
}

/// A backup directory: `path` itself when it holds `MANIFEST.json`, else the newest backup inside it.
fn resolve_backup(path: &Path) -> Result<PathBuf, String> {
    if path.join(jig_store::MANIFEST_NAME).is_file() {
        return Ok(path.to_path_buf());
    }
    match jig_store::list_backups(path) {
        Ok(list) => list.last().map(|(name, _)| path.join(name)).ok_or_else(|| {
            tr!(
                es: "{} no es un respaldo ni tiene respaldos completos adentro",
                en: "{} is not a backup and holds no complete backups",
                path.display()
            )
        }),
        Err(e) => Err(e.message),
    }
}

impl App {
    /// Runs one of the operation commands.
    pub(crate) fn ops(&self, cmd: &OpsCmd) -> u8 {
        match cmd {
            OpsCmd::Backup {
                dest,
                keep,
                quick,
                full,
                list,
            } => self.backup_cmd(dest.as_deref(), *keep, *quick, *full, *list),
            OpsCmd::Restore {
                backup,
                home,
                folders,
                server_exec,
                revoked_from,
                check,
            } => {
                let options = jig_store::RestoreOptions {
                    projects: self.cli.project.clone().into_iter().collect(),
                    folders: *folders,
                    server_exec: *server_exec,
                    revoked_from: revoked_from.as_deref().map(absolute),
                };
                self.restore_cmd(backup, home.as_deref(), options, *check)
            }
            OpsCmd::Health { backups, max_age_s } => {
                self.health_cmd(backups.as_deref(), *max_age_s)
            }
            OpsCmd::Service { action, opts } => self.service_cmd(action, opts),
        }
    }

    fn fail(&self, e: &jig_types::JigError) -> u8 {
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": false, "error": {"code": e.code, "message": e.message, "details": e.details}})
            ));
        } else {
            err(&style::head(failed(), &crate::term::line(&e.message)));
        }
        match e.code {
            jig_types::ErrorCode::Busy | jig_types::ErrorCode::Unavailable => EXIT_RETRY,
            jig_types::ErrorCode::InvalidArgument => EXIT_USAGE,
            _ => EXIT_OTHER,
        }
    }

    fn backup_cmd(
        &self,
        dest: Option<&str>,
        keep: Option<usize>,
        quick: bool,
        full: bool,
        list: bool,
    ) -> u8 {
        let dest = match dest.map(PathBuf::from).or_else(default_backups_dir) {
            Some(d) => d,
            None => {
                let word = msg!(es: "Sin destino", en: "No destination").get();
                let why = msg!(es: "no sé dónde guardar: pasa <destino> o define JIG_BACKUPS", en: "I do not know where to save: pass <destination> or set JIG_BACKUPS").get();
                err(&style::head(style::bad(word), why));
                return EXIT_USAGE;
            }
        };
        if list {
            return self.backup_list(&dest);
        }
        let options = jig_store::BackupOptions {
            projects: self.cli.project.clone().into_iter().collect(),
            quick,
            keep,
            full,
        };
        let report = match jig_store::backup(&self.client.home, &dest, &options) {
            Ok(r) => r,
            Err(e) => return self.fail(&e),
        };
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({
                    "ok": true,
                    "dir": report.dir,
                    "projects": report.manifest.projects,
                    "cloned": report.cloned,
                    "copied": report.copied,
                    "bytes": report.bytes,
                    "copy_ms": report.copy_ms,
                    "verify_ms": report.verify_ms,
                    "hashed": report.hashed,
                    "reused": report.reused,
                    "deep": !quick,
                    "removed": report.removed,
                })
            ));
            return 0;
        }
        let word = msg!(es: "Respaldo listo", en: "Backup ready").get();
        let mut text = style::head(style::good(word), &report.dir.display().to_string());
        for p in &report.manifest.projects {
            text.push_str(&style::plain(&format!(
                "{} @{}: {} blobs, {}",
                p.name,
                p.tip,
                p.blobs,
                human_bytes(p.blob_bytes)
            )));
        }
        text.push_str(&style::detail(&tr!(
            es: "copia {} ({} archivos clonados, {} copiados) · verificación {} ({})",
            en: "copy {} ({} files cloned, {} copied) · verification {} ({})",
            ms_text(report.copy_ms),
            report.cloned,
            report.copied,
            ms_text(report.verify_ms),
            if quick {
                msg!(es: "solo registro y cierre del tronco; sin hash de cada blob (--quick)", en: "only the log and the trunk closure; blobs not hashed one by one (--quick)").get().to_string()
            } else if report.reused > 0 {
                tr!(
                    es: "registro, cierre del tronco y {} blobs por hash; {} ya comprobados y sin cambios, --full los relee",
                    en: "log, trunk closure and {} blobs by hash; {} already checked and unchanged, --full reads them again",
                    report.hashed, report.reused
                )
            } else {
                tr!(
                    es: "registro, cierre del tronco y {} blobs por hash",
                    en: "log, trunk closure and {} blobs by hash",
                    report.hashed
                )
            }
        )));
        for name in &report.removed {
            text.push_str(&style::plain(
                &tr!(es: "retención: borrado {name}", en: "retention: deleted {name}"),
            ));
        }
        out(&text);
        0
    }

    fn backup_list(&self, dest: &Path) -> u8 {
        let list = match jig_store::list_backups(dest) {
            Ok(l) => l,
            Err(e) => return self.fail(&e),
        };
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": true, "dir": dest, "backups": list.iter().map(|(n, m)| json!({
                    "name": n, "created_unix_ms": m.created_unix_ms,
                    "projects": m.projects.iter().map(|p| json!({"name": p.name, "tip": p.tip})).collect::<Vec<_>>(),
                })).collect::<Vec<_>>()})
            ));
            return 0;
        }
        if list.is_empty() {
            let word = msg!(es: "Sin respaldos", en: "No backups").get();
            out(&style::head(
                style::good(word),
                &tr!(es: "completos en {}", en: "complete ones in {}", dest.display()),
            ));
            return 0;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let word = msg!(es: "Respaldos", en: "Backups").get();
        let mut text = style::head(
            style::good(word),
            &tr!(es: "en {}", en: "in {}", dest.display()),
        );
        for (name, m) in &list {
            let tips: Vec<String> = m
                .projects
                .iter()
                .map(|p| format!("{} @{}", p.name, p.tip))
                .collect();
            text.push_str(&style::plain(&tr!(
                es: "{name}  hace {}  {}",
                en: "{name}  {} ago  {}",
                human_age(now.saturating_sub(m.created_unix_ms) / 1000),
                tips.join(", ")
            )));
        }
        out(&text);
        0
    }

    fn restore_cmd(
        &self,
        backup: &str,
        new_home: Option<&str>,
        options: jig_store::RestoreOptions,
        check: bool,
    ) -> u8 {
        let dir = match resolve_backup(Path::new(backup)) {
            Ok(d) => d,
            Err(m) => {
                err(&style::head(failed(), &m));
                return EXIT_OTHER;
            }
        };
        let only = options.projects.clone();
        if check {
            let started = std::time::Instant::now();
            let report = match jig_store::verify_backup(&dir, false, &only) {
                Ok(r) => r,
                Err(e) => return self.fail(&e),
            };
            let ms = started.elapsed().as_millis() as u64;
            if self.cli.json {
                out(&format!(
                    "{}\n",
                    json!({"ok": report.ok(), "dir": dir, "problems": report.problems,
                        "problem_count": report.problem_count, "hashed": report.hashed, "ms": ms})
                ));
            } else if report.ok() {
                let word = msg!(es: "Respaldo íntegro", en: "Backup intact").get();
                out(&style::head(
                    style::good(word),
                    &tr!(
                        es: "{} ({} blobs, {} comprobados por hash en {})",
                        en: "{} ({} blobs, {} checked by hash in {})",
                        dir.display(),
                        report.hashed,
                        human_bytes(report.hashed_bytes),
                        ms_text(ms)
                    ),
                ));
            } else {
                let word = msg!(es: "Respaldo DAÑADO", en: "Backup DAMAGED").get();
                err(&style::head(
                    style::bad(word),
                    &tr!(
                        es: "{} ({} problema(s))",
                        en: "{} ({} problem(s))",
                        dir.display(),
                        report.problem_count
                    ),
                ));
                for p in &report.problems {
                    err(&style::plain(&format!("- {p}")));
                }
            }
            return if report.ok() { 0 } else { EXIT_OTHER };
        }
        let Some(new_home) = new_home else {
            return EXIT_USAGE;
        };
        let report = match jig_store::restore(&dir, &absolute(new_home), &options) {
            Ok(r) => r,
            Err(e) => return self.fail(&e),
        };
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": true, "home": report.home, "from": dir, "projects": report.projects,
                    "verify_ms": report.verify_ms, "copy_ms": report.copy_ms, "hashed": report.hashed,
                    "cloned": report.cloned, "copied": report.copied,
                    "resumed": report.resumed,
                    "revocations": {"source": report.revocations.source,
                        "found": report.revocations.found,
                        "from_source": report.revocations.from_source,
                        "merged": report.revocations.merged,
                        "unread": report.revocations.unread}})
            ));
            return 0;
        }
        let word = msg!(es: "Restaurado", en: "Restored").get();
        let mut text = style::head(
            style::good(word),
            &tr!(es: "en {} desde {}", en: "to {} from {}", report.home.display(), dir.display()),
        );
        for p in &report.projects {
            text.push_str(&style::plain(&format!(
                "{} @{} ({} blobs, {})",
                p.name,
                p.tip,
                p.blobs,
                human_bytes(p.blob_bytes)
            )));
        }
        text.push_str(&style::detail(&tr!(
            es: "verificado antes de escribir: {} ({} blobs por hash) · copia {} ({} clonados, {} copiados)",
            en: "verified before writing: {} ({} blobs by hash) · copy {} ({} cloned, {} copied)",
            ms_text(report.verify_ms),
            report.hashed,
            ms_text(report.copy_ms),
            report.cloned,
            report.copied
        )));
        if !report.resumed.is_empty() {
            let left: Vec<String> = report
                .resumed
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            text.push_str(&style::plain(&tr!(
                es: "había una restauración sin terminar: se aplicaron sus revocaciones y se quitó lo apartado ({})",
                en: "there was an unfinished restore: its revocations were applied and what it had set aside was removed ({})",
                left.join(", ")
            )));
        }
        let revoked = &report.revocations;
        text.push_str(&style::plain(&tr!(
            es: "runners revocados: {} en total. Lista de {}: {}",
            en: "revoked runners: {} in total. List from {}: {}",
            revoked.merged,
            revoked.source.display(),
            if revoked.found {
                tr!(es: "encontrada ({} entradas)", en: "found ({} entries)", revoked.from_source)
            } else {
                msg!(es: "NO encontrada; si ese hogar está en otra ruta, repite con --revoked-from", en: "NOT found; if that home is at another path, run again with --revoked-from").get().into()
            }
        )));
        if let Some(unread) = &revoked.unread {
            text.push_str(&style::plain(&tr!(
                es: "aviso: no se pudo leer la lista de {}",
                en: "note: could not read the list from {}",
                unread.display()
            )));
        }
        text.push_str(&style::plain(msg!(
            es: "revisa los grupos de los proyectos (jig project group) y repite las revocaciones que falten",
            en: "check the project groups (jig project group) and repeat any missing revocations"
        )
        .get()));
        text.push_str(&style::next(&tr!(
            es: "jigd --home {} --work <carpeta de trabajo>",
            en: "jigd --home {} --work <work folder>",
            report.home.display()
        )));
        out(&text);
        0
    }

    // ---- health ----

    fn health_cmd(&self, backups: Option<&str>, max_age_s: Option<u64>) -> u8 {
        // Never start the server from here: a monitor that revives what it watches hides the failure.
        let local = Client {
            socket: self.client.socket.clone(),
            home: self.client.home.clone(),
            autostart: false,
            remote: None,
            upstream: None,
        };
        // With `--server` it is that server that answers for itself.
        let asked = self.client.remote.as_ref().map(|r| r.url().to_string());
        let client = match asked {
            Some(_) => &self.client,
            None => &local,
        };
        let mut args = json!({});
        if let Some(dir) = backups {
            args["backup_dir"] = json!(absolute(dir));
            if let Some(s) = max_age_s {
                args["max_backup_age_s"] = json!(s);
            }
        }
        let health = match client.call(&new_request_id(), "health", args) {
            Ok(r) if r.get("ok").and_then(Value::as_bool) == Some(true) => {
                let mut health = r["result"].clone();
                if !self.cli.json {
                    crate::term::flatten(&mut health);
                }
                health
            }
            Ok(r) => {
                let message = r["error"]["message"]
                    .as_str()
                    .unwrap_or(msg!(es: "error del servidor", en: "server error").get());
                json!({"status": "crit", "server": null,
                    "problems": [{"level": "crit", "text": tr!(es: "jigd respondió con un error: {message}", en: "jigd answered with an error: {message}")}]})
            }
            Err(u) => {
                let who = asked.as_deref().unwrap_or("jigd");
                json!({"status": "crit", "server": null,
                    "problems": [{"level": "crit", "text": tr!(es: "{who} no responde: {}", en: "{who} does not answer: {}", u.0)}]})
            }
        };
        // Standing permissions of cloned projects are files of this user: shown even with `jigd` down.
        let mut homes = vec![self.client.home.clone()];
        homes.extend(crate::discover::default_home(self.cli.home.as_deref()));
        let grants = crate::trust_cmd::always_grants(&homes);
        let code = match health["status"].as_str() {
            Some("ok") => 0,
            Some("warn") => HEALTH_WARN,
            _ => HEALTH_CRIT,
        };
        if self.cli.json {
            let mut v = health;
            v["exit_code"] = json!(code);
            if let Some(url) = &asked {
                v["remote"] = json!(url);
            }
            v["trust_always"] = grants
                .iter()
                .map(|(server, project)| json!({"server": server, "project": project}))
                .collect();
            out(&format!("{v}\n"));
        } else {
            let mut text = health_text(&health);
            if let Some(url) = &asked {
                // Under the first line, which stays the verdict.
                let at = text.find('\n').map_or(text.len(), |i| i + 1);
                text.insert_str(
                    at,
                    &style::plain(
                        &tr!(es: "servidor consultado: {url}", en: "server asked: {url}"),
                    ),
                );
            }
            out(&text);
            for (server, project) in &grants {
                let (server, project) = (crate::term::line(server), crate::term::line(project));
                out(&style::plain(&tr!(
                    es: "Permiso permanente: las órdenes de {project} de {server} corren sin preguntar (se quita con jig --server {server} --project {project} trust --revoke)",
                    en: "Standing permission: the commands of {project} from {server} run without asking (remove it with jig --server {server} --project {project} trust --revoke)"
                )));
            }
            if asked.is_none()
                && let Some(hint) = crate::permit::hint()
            {
                out(&hint);
            }
        }
        code
    }
}

fn absolute(p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |d| d.join(path))
    }
}

/// The text of `jig health`.
pub fn health_text(h: &Value) -> String {
    let word = match h["status"].as_str().unwrap_or("crit") {
        "ok" => style::good(msg!(es: "Salud OK", en: "Health OK").get()),
        "warn" => style::bold(msg!(es: "Salud ATENCIÓN", en: "Health WARNING").get()),
        _ => style::bad(msg!(es: "Salud CRÍTICO", en: "Health CRITICAL").get()),
    };
    let mut text = style::head(word, "");
    let u = |v: &Value| v.as_u64();
    if h["server"].is_object() {
        let s = &h["server"];
        text.push_str(&style::plain(&tr!(
            es: "servidor en marcha desde hace {} (pid {}, versión {}, build {}), hogar {}",
            en: "server running for {} (pid {}, version {}, build {}), home {}",
            human_age(u(&s["uptime_s"]).unwrap_or(0)),
            u(&s["pid"]).unwrap_or(0),
            s["version"].as_str().unwrap_or("?"),
            s["build"].as_str().unwrap_or("?"),
            s["home"].as_str().unwrap_or("?"),
        )));
        if let (Some(open), Some(soft)) = (u(&s["open_files"]), u(&s["nofile_soft"])) {
            text.push_str(&style::detail(&tr!(
                es: "descriptores: {open} abiertos de {soft}; conexiones {} (tope {})",
                en: "descriptors: {open} open of {soft}; connections {} (limit {})",
                u(&s["connections"]).unwrap_or(0),
                u(&s["max_connections"]).unwrap_or(0)
            )));
        }
        if let Some(why) = s["host_only_why"].as_str() {
            text.push_str(&style::plain(&format!("host_only: {why}")));
        }
        if let Some(cuts) = u(&s["open_cuts"]).filter(|c| *c > 0) {
            text.push_str(&style::plain(&tr!(
                es: "tropiezos de agentes abiertos: {cuts} (jig cuts los lista)",
                en: "open agent stumbles: {cuts} (jig cuts lists them)"
            )));
        }
    } else {
        text.push_str(&style::plain(
            msg!(es: "Servidor: no responde", en: "Server: does not answer").get(),
        ));
    }
    if h["server"].is_object() {
        let d = &h["disk"];
        let disk = match (u(&d["used_pct"]), u(&d["free_bytes"])) {
            (Some(p), Some(f)) => {
                tr!(es: "{p} % usado, {} libres", en: "{p}% used, {} free", human_bytes(f))
            }
            _ => msg!(es: "sin dato", en: "no data").get().into(),
        };
        text.push_str(&style::plain(&tr!(
            es: "disco: {disk}. Almacén: {}",
            en: "disk: {disk}. Store: {}",
            u(&h["store_bytes"]).map_or(msg!(es: "sin dato", en: "no data").get().into(), human_bytes)
        )));
        text.push_str(&style::detail(msg!(es: "proyectos", en: "projects").get()));
        for p in h["projects"].as_array().into_iter().flatten() {
            let v = &p["verify"];
            let marker = |m: &Value, name: &str| match (u(&m["tx"]), u(&m["age_s"])) {
                (Some(tx), Some(age)) => {
                    let kind = m["kind"]
                        .as_str()
                        .filter(|k| !k.is_empty() && name == "@verde")
                        .map_or(String::new(), |k| format!(", {k}"));
                    tr!(es: "{name} @{tx} (hace {}{kind})", en: "{name} @{tx} ({} ago{kind})", human_age(age))
                }
                _ => tr!(es: "{name} ninguno", en: "{name} none"),
            };
            let q = &p["queue"];
            text.push_str(&style::plain(&tr!(
                es: "{:<14} @{}  último cambio hace {}  cola {}{}  {}  {}  sin verificar {} (completo {})  verificador {}{}",
                en: "{:<14} @{}  last change {} ago  queue {}{}  {}  {}  unverified {} (full {})  verifier {}{}",
                p["name"].as_str().unwrap_or("?"),
                u(&p["tip"]).unwrap_or(0),
                u(&p["tip_age_s"]).map_or("?".into(), human_age),
                u(&q["waiting"]).unwrap_or(0),
                if q["running"] == true { msg!(es: " (entrando un lote)", en: " (landing a batch)").get() } else { "" },
                marker(&v["green"], "@verde"),
                marker(&v["green_full"], "@verde-completo"),
                u(&v["unverified"]).unwrap_or(0),
                u(&v["unfull"]).unwrap_or(0),
                v["mode"].as_str().unwrap_or("?"),
                v["running"].as_str().map_or(String::new(), |ph| tr!(es: ", corriendo ({ph})", en: ", running ({ph})")),
            )));
            if v["incident"].is_object() {
                text.push_str(&style::plain(&tr!(
                    es: "  incidente abierto hace {}: {}",
                    en: "  incident open for {}: {}",
                    human_age(u(&v["incident"]["age_s"]).unwrap_or(0)),
                    crate::stored::shown_message(
                        v["incident"]["summary"].as_str().unwrap_or("")
                    )
                )));
            }
        }
        for b in h["broken"].as_array().into_iter().flatten() {
            text.push_str(&style::plain(&style::bad(&tr!(
                es: "{:<14} NO ABRIÓ ({})",
                en: "{:<14} DID NOT OPEN ({})",
                b["name"].as_str().unwrap_or("?"),
                b["code"].as_str().unwrap_or("?")
            ))));
        }
        if h["backups"].is_object() {
            let b = &h["backups"];
            let tips: Vec<String> = b["latest"]["projects"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    format!(
                        "{} @{}",
                        p["name"].as_str().unwrap_or("?"),
                        u(&p["tip"]).unwrap_or(0)
                    )
                })
                .collect();
            text.push_str(&style::plain(&match u(&b["latest"]["age_s"]) {
                Some(age) => tr!(
                    es: "respaldos en {}: {}, el último hace {} ({})",
                    en: "backups in {}: {}, latest {} ago ({})",
                    b["dir"].as_str().unwrap_or("?"),
                    u(&b["count"]).unwrap_or(0),
                    human_age(age),
                    tips.join(", ")
                ),
                None => tr!(
                    es: "respaldos en {}: ninguno",
                    en: "backups in {}: none",
                    b["dir"].as_str().unwrap_or("?")
                ),
            }));
        }
    }
    for p in h["problems"].as_array().into_iter().flatten() {
        text.push_str(&style::plain(&format!(
            "[{}] {}",
            if p["level"] == "crit" {
                msg!(es: "crítico", en: "critical").get()
            } else {
                msg!(es: "atención", en: "warning").get()
            },
            p["text"].as_str().unwrap_or("")
        )));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_and_sizes_read_like_a_person_writes_them() {
        assert_eq!(parse_span("36h").unwrap(), 129_600);
        assert_eq!(parse_span("90m").unwrap(), 5400);
        assert_eq!(parse_span("2d").unwrap(), 172_800);
        assert_eq!(parse_span("45").unwrap(), 45);
        assert!(parse_span("h").is_err());
        assert!(parse_span("3w").is_err());
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(25 * 1024 * 1024), "25,0 MiB");
        assert_eq!(human_age(40), "40 s");
        assert_eq!(human_age(3 * 3600), "3 h");
        assert_eq!(human_age(3 * 86_400), "3 d");
    }

    #[test]
    fn health_text_names_the_problems_and_the_projects() {
        let h = json!({
            "status": "warn",
            "problems": [{"level": "warn", "text": "el último respaldo (x) tiene 40 h"}],
            "server": {"pid": 7, "version": "0.1.0", "build": "abcd", "uptime_s": 7200, "home": "/h"},
            "projects": [{"name": "jig", "tip": 62, "tip_age_s": 300, "queue": {"waiting": 0, "running": false},
                "verify": {"mode": "manual", "green": {"tx": 60, "age_s": 3600, "scope": "full"}, "green_full": null,
                    "unverified": 2, "unfull": 62, "running": null, "incident": null}}],
            "broken": [], "disk": {"used_pct": 55, "free_bytes": 1u64 << 37}, "store_bytes": 1u64 << 30,
            "backups": null,
        });
        let t = health_text(&h);
        let plain = crate::style::paint(&t, false, str::to_string);
        assert!(plain.starts_with("Salud ATENCIÓN"), "{t}");
        assert!(
            t.contains("@verde @60 (hace 1 h)") && t.contains("@verde-completo ninguno"),
            "{t}"
        );
        assert!(t.contains("[atención] el último respaldo"), "{t}");
        assert!(t.contains("55 % usado, 128 GiB libres"), "{t}");
        let down = json!({"status": "crit", "server": null, "problems": [{"level": "crit", "text": "jigd no responde"}]});
        assert!(health_text(&down).contains("Servidor: no responde"));
    }
}
