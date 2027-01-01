//! What someone coming from Git reaches for: hints for Git's verbs, `jig init`, `jig open`,
//! `jig --version`, the person's default agent name and the project of an imported directory.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::client::{Client, new_request_id};
use crate::discover::find_folder;
use crate::{App, EXIT_OTHER, EXIT_USAGE, absolute, err, out, style, term};
use jig_types::{msg, tr};

// lang:begin

/// The trunk change this binary was built from, when whoever built it said so.
const BUILT_FROM: Option<&str> = option_env!("JIG_BUILD_TX");

/// The `@N` of [`BUILT_FROM`]; `jig update` compares it.
pub fn built_from() -> Option<u64> {
    BUILT_FROM.and_then(|tx| tx.trim().trim_start_matches('@').parse().ok())
}

/// In the jig home: which directory each project was imported from.
const SOURCES_FILE: &str = "client-sources.json";

/// The jig way of a Git verb that is not a jig command, in one or two lines.
pub fn git_hint(verb: &str) -> Option<&'static str> {
    Some(match verb {
        "add" => {
            msg!(es: "en jig no hay `git add`: todo lo que cambias en tu carpeta entra con jig land \"por qué\" (solo una parte: jig land --paths <rutas>).", en: "jig has no `git add`: everything you change in your folder goes in with jig land \"why\" (only a part: jig land --paths <paths>).").get()
        }
        "commit" => {
            msg!(es: "`git commit` en jig es jig land \"por qué\": guarda y entra en el tronco de una vez.", en: "`git commit` in jig is jig land \"why\": it saves and lands in the trunk at once.").get()
        }
        "checkout" | "switch" => {
            msg!(es: "no se cambia de rama: cada tarea tiene su carpeta, jig start \"tarea\" (jig folders las lista; jig open <carpeta> da su ruta).\nPara descartar cambios: jig discard, o jig undo <foto>.", en: "there is no branch switching: each task has its own folder, jig start \"task\" (jig folders lists them; jig open <folder> gives its path).\nTo discard changes: jig discard, or jig undo <photo>.").get()
        }
        "pull" | "fetch" => msg!(es: "`git pull` en jig es jig sync: trae el tronco a tu carpeta.", en: "`git pull` in jig is jig sync: it brings the trunk into your folder.").get(),
        "push" => {
            msg!(es: "jig land \"por qué\" ya deja tu cambio en el tronco del servidor; para subir el proyecto a otro servidor jig: jig push (jig help push). Si además quieres un repositorio Git: jig git export.", en: "jig land \"why\" already leaves your change in the server’s trunk; to upload the project to another jig server: jig push (jig help push). If you also want a Git repository: jig git export.").get()
        }
        "stash" => {
            msg!(es: "no hace falta stash: deja el borrador en su carpeta y abre otra con jig start \"tarea\"; para volver atrás en esta, jig photos y jig undo <foto>.", en: "no need for stash: leave the draft in its folder and open another with jig start \"task\"; to go back in this one, jig photos and jig undo <photo>.").get()
        }
        "reset" => {
            msg!(es: "`git reset` en jig: jig discard descarta los cambios de tu carpeta; jig undo <foto> vuelve a un estado anterior (jig photos); jig revert @N deshace un cambio que ya entró.", en: "`git reset` in jig: jig discard drops the changes of your folder; jig undo <photo> goes back to an earlier state (jig photos); jig revert @N undoes a change that already landed.").get()
        }
        "branch" => {
            msg!(es: "en lugar de ramas hay una carpeta por tarea (jig start, jig folders) y, para líneas largas, troncos: jig trunk list (jig help troncos).", en: "instead of branches there is one folder per task (jig start, jig folders) and, for long lines, trunks: jig trunk list (jig help troncos).").get()
        }
        "merge" | "rebase" => {
            msg!(es: "no hay merge ni rebase a mano: jig sync trae el tronco a tu carpeta y jig land \"por qué\" une al entrar (jig help choques).", en: "there is no merge or rebase by hand: jig sync brings the trunk into your folder and jig land \"why\" merges as it lands (jig help choques).").get()
        }
        "tag" => msg!(es: "`git tag` en jig es jig mark: jig mark create <nombre> @N (jig mark list).", en: "`git tag` in jig is jig mark: jig mark create <name> @N (jig mark list).").get(),
        // `clone` reaches the parser only with an option before it.
        "clone" => {
            msg!(es: "`git clone` en jig es jig clone <https://servidor/proyecto> (antes: jig login).", en: "`git clone` in jig is jig clone <https://server/project> (first: jig login).").get()
        }
        _ => return None,
    })
}

/// [`git_hint`] as it is shown to whoever reads text; `--json` keeps the other.
pub fn git_short(verb: &str) -> Option<&'static str> {
    Some(match verb {
        "add" => msg!(es: "comando desconocido  add\n  todo lo que cambias en tu carpeta entra con land\n  siguiente: jig land \"por qué\" (solo una parte: --paths <rutas>)", en: "unknown command  add\n  everything you change in your folder goes in with land\n  next: jig land \"why\" (only a part: --paths <paths>)").get(),
        "commit" => msg!(es: "comando desconocido  commit\n  guardar y entrar en el tronco es un solo paso\n  siguiente: jig land \"por qué\"", en: "unknown command  commit\n  saving and landing in the trunk is one step\n  next: jig land \"why\"").get(),
        "checkout" => msg!(es: "comando desconocido  checkout\n  no hay ramas: cada tarea tiene su carpeta (jig folders, jig open <carpeta>)\n  descartar cambios: jig discard, o jig undo <foto>\n  siguiente: jig start \"tarea\"", en: "unknown command  checkout\n  no branches: each task has its folder (jig folders, jig open <folder>)\n  discard changes: jig discard, or jig undo <photo>\n  next: jig start \"task\"").get(),
        "switch" => msg!(es: "comando desconocido  switch\n  no hay ramas: cada tarea tiene su carpeta (jig folders, jig open <carpeta>)\n  descartar cambios: jig discard, o jig undo <foto>\n  siguiente: jig start \"tarea\"", en: "unknown command  switch\n  no branches: each task has its folder (jig folders, jig open <folder>)\n  discard changes: jig discard, or jig undo <photo>\n  next: jig start \"task\"").get(),
        "pull" => msg!(es: "comando desconocido  pull\n  siguiente: jig sync (trae el tronco a tu carpeta)", en: "unknown command  pull\n  next: jig sync (brings the trunk into your folder)").get(),
        "fetch" => msg!(es: "comando desconocido  fetch\n  siguiente: jig sync (trae el tronco a tu carpeta)", en: "unknown command  fetch\n  next: jig sync (brings the trunk into your folder)").get(),
        "push" => msg!(es: "comando desconocido  push\n  jig land \"por qué\" ya deja tu cambio en el tronco del servidor\n  si además quieres un repositorio Git: jig git export\n  siguiente: jig push, para subir el proyecto a otro servidor jig (jig help push)", en: "unknown command  push\n  jig land \"why\" already leaves your change in the server’s trunk\n  if you also want a Git repository: jig git export\n  next: jig push, to upload the project to another jig server (jig help push)").get(),
        "stash" => msg!(es: "comando desconocido  stash\n  el borrador se queda en su carpeta; volver atrás en esta: jig photos y jig undo <foto>\n  siguiente: jig start \"tarea\"", en: "unknown command  stash\n  the draft stays in its folder; to go back in this one: jig photos and jig undo <photo>\n  next: jig start \"task\"").get(),
        "reset" => msg!(es: "comando desconocido  reset\n  jig discard descarta los cambios de tu carpeta; jig undo <foto> vuelve atrás (jig photos)\n  siguiente: jig revert @N, si el cambio ya entró", en: "unknown command  reset\n  jig discard drops the changes of your folder; jig undo <photo> goes back (jig photos)\n  next: jig revert @N, if the change already landed").get(),
        "branch" => msg!(es: "comando desconocido  branch\n  una carpeta por tarea (jig start, jig folders); líneas largas: troncos (jig help troncos)\n  siguiente: jig trunk list", en: "unknown command  branch\n  one folder per task (jig start, jig folders); long lines: trunks (jig help troncos)\n  next: jig trunk list").get(),
        "merge" => msg!(es: "comando desconocido  merge\n  jig land \"por qué\" une al entrar (jig help choques)\n  siguiente: jig sync", en: "unknown command  merge\n  jig land \"why\" merges as it lands (jig help choques)\n  next: jig sync").get(),
        "rebase" => msg!(es: "comando desconocido  rebase\n  jig land \"por qué\" une al entrar (jig help choques)\n  siguiente: jig sync", en: "unknown command  rebase\n  jig land \"why\" merges as it lands (jig help choques)\n  next: jig sync").get(),
        "tag" => msg!(es: "comando desconocido  tag\n  siguiente: jig mark create <nombre> @N (jig mark list)", en: "unknown command  tag\n  next: jig mark create <name> @N (jig mark list)").get(),
        // `clone` reaches the parser only with an option before it.
        "clone" => msg!(es: "comando desconocido  clone\n  siguiente: jig clone <https://servidor/proyecto> (antes: jig login)", en: "unknown command  clone\n  next: jig clone <https://server/project> (first: jig login)").get(),
        // Not Git's, but typed as often: the command that answers each.
        "ls" => msg!(es: "comando desconocido  ls\n  siguiente: jig tree [@N] <dir>", en: "unknown command  ls\n  next: jig tree [@N] <dir>").get(),
        "grep" => msg!(es: "comando desconocido  grep\n  en otro cambio: jig export @N <dir> y luego rg\n  siguiente: rg en tu carpeta", en: "unknown command  grep\n  at another change: jig export @N <dir>, then rg\n  next: rg in your folder").get(),
        "trunks" => msg!(es: "comando desconocido  trunks\n  siguiente: jig trunk list", en: "unknown command  trunks\n  next: jig trunk list").get(),
        "where" => msg!(es: "comando desconocido  where\n  todas las carpetas: jig folders\n  siguiente: jig open [<carpeta o tarea>] (la ruta de tu carpeta)", en: "unknown command  where\n  every folder: jig folders\n  next: jig open [<folder or task>] (the path of your folder)").get(),
        "who" => msg!(es: "comando desconocido  who\n  lo pendiente del proyecto: jig board\n  siguiente: jig blame <ruta> (qué cambio escribió cada línea)", en: "unknown command  who\n  what is pending in the project: jig board\n  next: jig blame <path> (which change wrote each line)").get(),
        "history" => msg!(es: "comando desconocido  history\n  siguiente: jig log [--path <ruta>]", en: "unknown command  history\n  next: jig log [--path <path>]").get(),
        _ => return None,
    })
}

/// The agent name of a person: their user name, spelled with what an agent name may hold.
fn person_name(user: &str) -> Option<String> {
    let name: String = user
        .nfkd()
        .filter(|&c| !is_combining_mark(c))
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    name.chars()
        .any(|c| c.is_ascii_alphanumeric())
        .then_some(name)
}

/// The default agent: only for a person at a terminal. An agent has no terminal, or says it is one.
fn person_default(terminal: bool, agentic: bool, user: Option<&str>) -> Option<String> {
    user.filter(|_| terminal && !agentic).and_then(person_name)
}

/// The OS user name of the person running `jig`, when it is a person.
pub fn default_person() -> Option<String> {
    // Not stdout: `cd "$(jig start …)"` captures it.
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let agentic = ["CLAUDECODE", "JIG_SESSION"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok();
    person_default(terminal, agentic, user.as_deref())
}

/// The project name a directory gives: its own name, with what a project name may not hold replaced.
fn project_name_for(dir: &Path) -> Option<String> {
    let name: String = dir
        .file_name()?
        .to_str()?
        .nfkd()
        .filter(|&c| !is_combining_mark(c))
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name: String = name
        .trim_start_matches(['.', '-'])
        .chars()
        .take(128)
        .collect();
    name.chars()
        .any(|c| c.is_ascii_alphanumeric())
        .then_some(name)
}

fn read_sources(home: &Path) -> Map<String, Value> {
    std::fs::read(home.join(SOURCES_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

/// Notes that `dir` is where `project` was imported from. A convenience: failing to is not an error.
pub fn remember_source(home: &Path, dir: &Path, project: &str) {
    let dir = jig_fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let Some(dir) = dir.to_str() else {
        return;
    };
    let mut sources = read_sources(home);
    sources.insert(dir.to_string(), json!(project));
    let staged = home.join(format!("{SOURCES_FILE}.{}", std::process::id()));
    if std::fs::write(&staged, Value::Object(sources).to_string()).is_ok()
        && std::fs::rename(&staged, home.join(SOURCES_FILE)).is_err()
    {
        let _ = std::fs::remove_file(&staged);
    }
}

/// The project, among those the server has, imported from `cwd` or the nearest directory above it.
pub fn source_project(home: &Path, cwd: &Path, projects: &[&str]) -> Option<String> {
    let cwd = jig_fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let sources = read_sources(home);
    cwd.ancestors()
        .filter_map(|d| sources.get(d.to_str()?)?.as_str())
        .find(|p| projects.contains(p))
        .map(str::to_string)
}

fn not_created() -> String {
    style::bad(msg!(es: "No creado", en: "Not created").get())
}

fn no_folder() -> String {
    style::bad(msg!(es: "Sin carpeta", en: "No folder").get())
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or("")
}

/// The folders `target` names: a folder id (`demo-07`, or `07` or `7`), else a task (whole, or a part
/// of it), among the busy ones.
fn pick_folders<'a>(rows: &'a [Value], target: &str) -> Vec<&'a Value> {
    let number = target.parse::<u64>().ok();
    let by_id: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            let id = text(r, "folder");
            id == target
                || number.is_some_and(|n| {
                    id.rsplit_once('-')
                        .and_then(|(_, tail)| tail.parse::<u64>().ok())
                        == Some(n)
                })
        })
        .collect();
    if !by_id.is_empty() {
        return by_id;
    }
    let busy: Vec<&Value> = rows.iter().filter(|r| text(r, "state") != "free").collect();
    let exact: Vec<&Value> = busy
        .iter()
        .copied()
        .filter(|r| text(r, "task") == target)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let part = target.to_lowercase();
    busy.into_iter()
        .filter(|r| text(r, "task").to_lowercase().contains(&part))
        .collect()
}

/// Opens `path` in VS Code, or in `$VISUAL` / `$EDITOR` where there is no `code`.
fn open_editor(path: &Path) -> Result<(), String> {
    match Process::new("code").arg(path).status() {
        Ok(s) if s.success() => return Ok(()),
        Ok(s) => return Err(tr!(es: "code terminó con {s}", en: "code exited with {s}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(tr!(es: "no se pudo ejecutar code: {e}", en: "could not run code: {e}"));
        }
    }
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .ok_or(msg!(es: "no hay `code` en el PATH ni EDITOR definido", en: "there is no `code` in the PATH and EDITOR is not set").get())?;
    let mut words = editor.split_whitespace();
    let program = words.next().unwrap_or_default();
    match Process::new(program).args(words).arg(path).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(tr!(es: "{program} terminó con {s}", en: "{program} exited with {s}")),
        Err(e) => {
            Err(tr!(es: "no se pudo ejecutar {program}: {e}", en: "could not run {program}: {e}"))
        }
    }
}

/// Scripts read this line: it is the same in every language.
fn version_line(name: &str, version: &str, built_from: Option<&str>) -> String {
    match built_from {
        Some(tx) => {
            let tx = tx.trim_start_matches('@');
            format!("{name} {version} (trunk @{tx})")
        }
        None => format!("{name} {version}"),
    }
}

/// What to say when the running `jigd` (of release `server`) and this `jig` (`own`, at `this`) are
/// not of the same one.
fn release_note(
    server: u64,
    own: u64,
    this: &str,
    restart: impl FnOnce() -> String,
) -> Option<String> {
    if server < own {
        let how = restart();
        return Some(
            tr!(es: "El jigd en marcha es anterior a este jig. Para usar la versión nueva, reinícialo así: {how}\n", en: "The running jigd is older than this jig. To use the new version, restart it with: {how}\n"),
        );
    }
    // An older copy of `jig` (another one in `PATH`, or only `jigd` was updated).
    (server > own).then(|| {
        tr!(es: "El jigd en marcha es más nuevo que este jig ({this}): actualízalo con jig update, o quita esa copia vieja del PATH.\n", en: "The running jigd is newer than this jig ({this}): update it with jig update, or remove that old copy from PATH.\n")
    })
}

/// `jig --version`: this binary, and the server when it is up (it is never started for this).
pub fn version(home: &Path, json_output: bool) -> u8 {
    let client = Client {
        socket: home.join("jigd.sock"),
        home: home.to_path_buf(),
        autostart: false,
        remote: None,
        upstream: None,
    };
    // The installer asks this way for the `jigd`s of an older release to stop.
    if std::env::var_os("JIG_STOP_STALE").is_some() {
        crate::stale::replace_older(&client);
        for entry in std::fs::read_dir(home.join("remotes"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let dir = entry.path();
            crate::stale::replace_older(&Client {
                socket: jig_fs::socket_path(&dir),
                home: dir,
                autostart: false,
                remote: None,
                upstream: None,
            });
        }
    }
    let server = client
        .call_once(&new_request_id(), "ping", json!({}))
        .ok()
        .filter(|r| r["ok"] == true)
        .map(|r| r["result"].clone());
    let own = env!("CARGO_PKG_VERSION");
    if json_output {
        let server =
            server.map(|s| json!({"version": s["version"], "built_from": s["built_from"]}));
        out(&format!(
            "{}\n",
            json!({"name": "jig", "version": own, "trunk_tx": built_from(),
                "built_from": built_from(), "server": server})
        ));
        return 0;
    }
    // The line of `jigd` is of the one that is running, which an update does not restart by itself.
    let note = (server.as_ref())
        .zip(crate::stale::own_release())
        .and_then(|(s, own)| {
            let pid = s["pid"].as_u64().unwrap_or(0) as u32;
            let this = std::env::current_exe()
                .map(|p| term::line(&p.to_string_lossy()))
                .unwrap_or_else(|_| "jig".into());
            release_note(crate::stale::release_of(s), own, &this, || {
                crate::service::restart_hint(home, pid)
            })
        });
    let server = match server {
        None => "jigd: does not answer".to_string(),
        Some(s) => match s["version"].as_str() {
            Some(v) => version_line("jigd", &term::line(v), s["built_from"].as_str()),
            None => "jigd: unknown version".to_string(),
        },
    };
    out(&format!(
        "{}\n{server}\n",
        version_line("jig", own, built_from().map(|n| n.to_string()).as_deref())
    ));
    // Advice for a person, in their language: not on stdout, which keeps its two lines.
    if let Some(note) = note {
        err(note.trim_end());
    }
    0
}

/// Adds its `size` to each file an `import` of `dir` left out, when `dir` is on this machine.
pub(crate) fn size_left_out(result: &mut Value, dir: &std::path::Path) {
    for left in result["excluded"].as_array_mut().into_iter().flatten() {
        let found = left["path"]
            .as_str()
            .and_then(|p| std::fs::symlink_metadata(dir.join(p)).ok());
        if let Some(found) = found {
            if found.is_symlink() {
                left["link"] = json!(true);
                continue;
            }
            left["size"] = json!(found.len());
        }
    }
}

/// The `.env` and key files that are now in the project, by name and never by content.
fn secrets_text(result: &Value) -> String {
    let names: Vec<String> = (result["secrets_entered"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(term::line)
        .collect();
    if names.is_empty() {
        return String::new();
    }
    let more = match names.len().saturating_sub(20) {
        0 => String::new(),
        n => tr!(es: " y {n} más", en: " and {n} more"),
    };
    tr!(es: "Aviso: ENTRARON en el proyecto, con su contenido: {}{more}. Sin [scan] en jig.toml no se frenan .env ni claves. Para que no entren: añádelos a .gitignore (o pon en jig.toml [scan] env = \"block\", keys = \"block\") antes de jig init. Si ya entraron, quedan en la historia: cambia esas claves.\n", en: "Warning: these ENTERED the project, with their content: {}{more}. Without [scan] in jig.toml, .env files and keys are not stopped. To keep them out: add them to .gitignore (or put [scan] env = \"block\", keys = \"block\" in jig.toml) before jig init. If they already got in, they stay in the history: change those keys.\n",
        names[..names.len().min(20)].join(", ")
    )
}

/// What an `import` did not take, so that nobody believes the whole directory entered.
pub(crate) fn left_out_text(result: &Value) -> String {
    let listed = result["excluded"].as_array().map_or(&[][..], Vec::as_slice);
    let total = result["excluded_count"].as_u64().unwrap_or(0);
    let entered = secrets_text(result);
    if listed.is_empty() {
        return entered;
    }
    let mut out = entered;
    out += &tr!(es: "Aviso: {total} archivo(s) NO entraron en el proyecto:\n", en: "Warning: {total} file(s) did NOT get into the project:\n");
    for left in listed {
        let size = left["size"].as_u64().map_or_else(String::new, |n| {
            format!(" ({})", crate::metrics_cmd::size_text(n))
        });
        out.push_str(&format!(
            "  {}{size}: {}\n",
            term::line(text(left, "path")),
            term::line(text(left, "why"))
        ));
    }
    let more = total.saturating_sub(listed.len() as u64);
    if more > 0 {
        out.push_str(&tr!(es: "  … y {more} más\n", en: "  … and {more} more\n"));
    }
    if listed.iter().any(|l| l["link"] == true) {
        out.push_str(
            msg!(es: "Un enlace simbólico entra si apunta dentro del proyecto con una ruta relativa.\n", en: "A symlink gets in if it points inside the project with a relative path.\n").get(),
        );
    }
    if listed.iter().any(|l| l["secret"] == true) {
        out.push_str(
            msg!(es: "Para que un .env o archivo de clave entre: [scan] env o keys en jig.toml (\"warn\" u \"off\").\n", en: "For a .env or key file to get in: [scan] env or keys in jig.toml (\"warn\" or \"off\").\n").get(),
        );
    }
    if listed
        .iter()
        .all(|l| l["link"] == true || l["secret"] == true)
    {
        return out;
    }
    out.push_str(
        msg!(es: "Para incluir uno: en jig.toml añade su ruta a [land] allow (o ajusta [land] max_file_bytes, el tope por archivo), entra ese cambio con jig land, copia el archivo a tu carpeta y repite jig land.\n", en: "To include one: in jig.toml add its path to [land] allow (or adjust [land] max_file_bytes, the limit per file), land that change with jig land, copy the file into your folder and run jig land again.\n").get(),
    );
    out
}

impl App {
    /// Who a new folder is for: the declared agent, else the person at the terminal.
    pub(crate) fn start_agent(&self) -> Option<String> {
        self.agent_id().or_else(default_person)
    }

    /// `jig init [<dir>]`: the directory becomes a project, and its main folder.
    pub(crate) fn init(&self, dir: Option<&str>, template: bool) -> u8 {
        if self.client.remote.is_some() {
            let why = msg!(es: "jig init crea el proyecto en esta máquina: quita --server o JIG_REMOTE", en: "jig init creates the project on this machine: remove --server or JIG_REMOTE").get();
            err(&style::head(not_created(), why));
            return EXIT_USAGE;
        }
        let asked = absolute(dir.unwrap_or("."));
        let abs = match std::fs::create_dir_all(&asked).and_then(|()| jig_fs::canonicalize(&asked))
        {
            Ok(abs) => abs,
            Err(e) => {
                err(&style::head(
                    not_created(),
                    &tr!(es: "no se puede usar {}: {e}", en: "cannot use {}: {e}",
                        term::line(&asked.to_string_lossy())
                    ),
                ));
                return EXIT_OTHER;
            }
        };
        let shown = term::line(&abs.to_string_lossy());
        if find_folder(&abs).is_some() {
            let why = tr!(es: "{shown} ya es una carpeta de jig: trabaja en ella", en: "{shown} is already a jig folder: work in it");
            err(&(style::head(not_created(), &why) + &style::next("jig status")));
            return EXIT_USAGE;
        }
        let user_dir = std::env::var_os("HOME").and_then(|h| jig_fs::canonicalize(h).ok());
        if abs.parent().is_none() || user_dir.as_ref() == Some(&abs) {
            let why = tr!(es: "jig init no convierte {shown} entera en un proyecto", en: "jig init does not turn the whole of {shown} into a project");
            let how = msg!(es: "entra en la carpeta del proyecto o dila: jig init <carpeta>", en: "go into the project folder or name it: jig init <folder>").get();
            err(&(style::head(not_created(), &why) + &style::next(how)));
            return EXIT_USAGE;
        }
        let Some(project) = self.cli.project.clone().or_else(|| project_name_for(&abs)) else {
            let why = msg!(es: "el nombre de la carpeta no sirve para un proyecto", en: "the folder name does not work for a project").get();
            let how = msg!(es: "jig init <carpeta> --project <nombre>", en: "jig init <folder> --project <name>").get();
            err(&(style::head(not_created(), why) + &style::next(how)));
            return EXIT_USAGE;
        };
        let mut imported = match self.request(
            "import",
            json!({"project": project, "dir": abs, "template": template}),
        ) {
            Ok(r) => r,
            Err(fail) => {
                let code = self.report(fail);
                let there = match dir {
                    Some(_) => crate::link::quoted(&abs),
                    None => ".".to_string(),
                };
                err(&style::next(
                    &tr!(es: "si el proyecto ya existe: jig main {there} --project {project}; para crear otro: jig init --project <nombre>", en: "if the project already exists: jig main {there} --project {project}; to create another: jig init --project <name>"),
                ));
                return code;
            }
        };
        remember_source(&self.client.home, &abs, &project);
        size_left_out(&mut imported["result"], &abs);
        let left_out = left_out_text(&imported["result"]);
        let files = imported["result"]["files"].as_u64().unwrap_or(0);
        let summary = tr!(es: "proyecto {project} creado (@1, {files} archivo(s))", en: "project {project} created (@1, {files} file(s))");
        let mut made = match self.request("main_folder", json!({"project": project, "dir": abs})) {
            Ok(r) => r,
            Err(fail) => {
                let code = self.report(fail);
                let word = style::bad(
                    msg!(es: "Falta la carpeta principal", en: "The main folder is missing").get(),
                );
                let path = abs.to_string_lossy();
                let again = crate::cli::command_line(&["main", &path, "--project", &project]);
                err(&format!(
                    "{}{left_out}{}",
                    style::head(word, &summary),
                    style::next(&again)
                ));
                return code;
            }
        };
        for key in ["excluded", "excluded_count", "secrets_entered"] {
            made["result"][key] = imported["result"][key].take();
        }
        made["result"]["project"] = json!(project);
        made["result"]["files"] = json!(files);
        self.finish(Ok(made), |v| {
            let path = v["main"]["path"].as_str().map(term::line).unwrap_or(shown);
            // The path stays the first line, and whatever to do next the last one.
            format!(
                "{}\n{}{}{left_out}{}",
                style::good(&path),
                style::plain(&summary),
                style::plain(msg!(es: "esta es su carpeta principal, se pone al día sola; cada agente trabaja aparte con jig start \"tarea\"", en: "this is its main folder, it updates itself; each agent works apart with jig start \"task\"").get())
                    + &crate::main_cmd::unprotected_line(),
                style::next(msg!(es: "edita ahí y luego jig land \"por qué\"", en: "edit there, then jig land \"why\"").get()),
            )
        })
    }

    /// The folders with a path of the project in context, or of every project without one.
    fn folder_rows(&self) -> Result<Vec<Value>, u8> {
        let context = self
            .cli
            .project
            .clone()
            .or_else(|| self.folder.as_ref().map(|f| f.project.clone()));
        let projects: Vec<String> = match context {
            Some(p) => vec![p],
            None => {
                let r = self
                    .request("projects", json!({}))
                    .map_err(|f| self.report(f))?;
                r["result"]["projects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            }
        };
        let mut rows = Vec::new();
        for project in projects {
            let r = self
                .request("folders", json!({"project": project}))
                .map_err(|f| self.report(f))?;
            rows.extend(
                r["result"]["folders"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|f| !text(f, "path").is_empty())
                    .cloned(),
            );
        }
        Ok(rows)
    }

    /// `jig open [<task or folder>] [--code]`.
    pub(crate) fn open(&self, target: Option<&str>, editor: bool) -> u8 {
        let (path, id): (PathBuf, String) = match (target, &self.folder) {
            (None, Some(f)) => (f.root.clone(), f.folder.clone()),
            _ => {
                let rows = match self.folder_rows() {
                    Ok(rows) => rows,
                    Err(code) => return code,
                };
                let found: Vec<&Value> = match target {
                    Some(t) => pick_folders(&rows, t),
                    None => {
                        let busy: Vec<&Value> =
                            rows.iter().filter(|r| text(r, "state") != "free").collect();
                        let me = self.start_agent();
                        let mine: Vec<&Value> = busy
                            .iter()
                            .copied()
                            .filter(|r| me.is_some() && r["agent"].as_str() == me.as_deref())
                            .collect();
                        // Without a folder of their own: a person gets the main one, an agent never.
                        let (main, rest): (Vec<&Value>, Vec<&Value>) =
                            busy.into_iter().partition(|r| r["main"] == true);
                        match () {
                            _ if !mine.is_empty() => mine,
                            _ if self.agent_id().is_none() && !main.is_empty() => main,
                            _ => rest,
                        }
                    }
                };
                match found.as_slice() {
                    [one] => (PathBuf::from(text(one, "path")), text(one, "folder").into()),
                    [] => {
                        let why = msg!(es: "no hay ninguna así (jig folders las lista)", en: "there is none like that (jig folders lists them)").get();
                        let how = msg!(es: "jig start \"tarea\"", en: "jig start \"task\"").get();
                        err(&(style::head(no_folder(), why) + &style::next(how)));
                        return EXIT_USAGE;
                    }
                    many => {
                        let word =
                            style::bad(msg!(es: "Varias carpetas", en: "Several folders").get());
                        let mut list = style::head(word, "");
                        for r in many {
                            list.push_str(&format!(
                                "  {}  {}\n",
                                term::line(text(r, "folder")),
                                term::line(&jig_types::stored::shown_name(text(r, "task")))
                            ));
                        }
                        list.push_str(&style::next(
                            msg!(es: "jig open <carpeta>", en: "jig open <folder>").get(),
                        ));
                        err(&list);
                        return EXIT_USAGE;
                    }
                }
            }
        };
        if self.cli.json {
            out(&format!("{}\n", json!({"folder": id, "path": path})));
        } else {
            out(&format!("{}\n", term::line(&path.to_string_lossy())));
        }
        if editor && let Err(message) = open_editor(&path) {
            let word = style::bad(msg!(es: "No abierto", en: "Not opened").get());
            err(&style::head(word, &term::line(&message)));
            return EXIT_OTHER;
        }
        0
    }
}

// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_person_at_a_terminal_gets_a_default_agent() {
        assert_eq!(person_default(true, false, Some("ana")), Some("ana".into()));
        assert_eq!(
            person_default(true, false, Some("José Pérez")),
            Some("Jose-Perez".into())
        );
        assert_eq!(person_default(false, false, Some("ana")), None);
        assert_eq!(person_default(true, true, Some("ana")), None);
        assert_eq!(person_default(true, false, Some("")), None);
        assert_eq!(person_default(true, false, None), None);
    }

    #[test]
    fn a_project_is_named_after_its_directory() {
        let name = |p: &str| project_name_for(Path::new(p));
        assert_eq!(name("/x/demo"), Some("demo".into()));
        assert_eq!(name("/x/Mi Canción v2"), Some("Mi-Cancion-v2".into()));
        assert_eq!(name("/x/.dotfiles"), Some("dotfiles".into()));
        assert_eq!(name("/x/---"), None);
        assert_eq!(name("/"), None);
    }

    #[test]
    fn a_folder_is_named_by_id_number_or_task() {
        let rows = vec![
            json!({"folder": "demo-01", "state": "busy", "task": "arreglar el login"}),
            json!({"folder": "demo-02", "state": "busy", "task": "login nuevo"}),
            json!({"folder": "demo-03", "state": "free", "task": "login viejo"}),
        ];
        let ids = |t: &str| -> Vec<&str> {
            pick_folders(&rows, t)
                .into_iter()
                .map(|r| text(r, "folder"))
                .collect()
        };
        assert_eq!(ids("demo-02"), ["demo-02"]);
        assert_eq!(ids("2"), ["demo-02"]);
        assert_eq!(ids("03"), ["demo-03"]);
        assert_eq!(ids("Arreglar"), ["demo-01"]);
        assert_eq!(ids("login"), ["demo-01", "demo-02"]);
        assert_eq!(ids("login nuevo"), ["demo-02"]);
        assert!(ids("pagos").is_empty());
    }

    #[test]
    fn an_imported_directory_gives_its_project_to_what_is_inside() {
        let home = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let inner = src.path().join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        remember_source(home.path(), src.path(), "demo");
        let all = ["otro", "demo"];
        assert_eq!(
            source_project(home.path(), &inner, &all),
            Some("demo".into())
        );
        assert_eq!(source_project(home.path(), &inner, &["otro"]), None);
        assert_eq!(source_project(home.path(), home.path(), &all), None);
    }

    #[test]
    fn a_jig_and_a_jigd_of_different_releases_are_told_what_to_do() {
        let note = |server| release_note(server, 314, "/x/jig", || "kill 7".into());
        assert_eq!(note(314), None);
        assert!(note(313).unwrap().contains("reinícialo así: kill 7"));
        let newer = note(315).unwrap();
        assert!(
            newer.contains("/x/jig") && newer.contains("jig update"),
            "{newer}"
        );
    }

    #[test]
    fn the_version_names_the_trunk_it_was_built_from_when_known() {
        use jig_types::lang::{self, Lang};
        for lang in [Lang::Es, Lang::En] {
            let _speaking = lang::enter(Some(lang));
            assert_eq!(version_line("jig", "1.2.3", None), "jig 1.2.3");
            let said = version_line("jig", "1.2.3", Some("@9"));
            assert_eq!(said, "jig 1.2.3 (trunk @9)");
        }
    }
}
