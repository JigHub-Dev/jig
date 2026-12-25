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
use crate::{App, EXIT_OTHER, EXIT_USAGE, absolute, err, out, render_verify, term};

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
            "en jig no hay `git add`: todo lo que cambias en tu carpeta entra con jig land \"por qué\" (solo una parte: jig land --paths <rutas>)."
        }
        "commit" => {
            "`git commit` en jig es jig land \"por qué\": guarda y entra en el tronco de una vez."
        }
        "checkout" | "switch" => {
            "no se cambia de rama: cada tarea tiene su carpeta, jig start \"tarea\" (jig folders las lista; jig open <carpeta> da su ruta).\nPara descartar cambios: jig discard, o jig undo <foto>."
        }
        "pull" | "fetch" => "`git pull` en jig es jig sync: trae el tronco a tu carpeta.",
        "push" => {
            "jig land \"por qué\" ya deja tu cambio en el tronco del servidor; para subir el proyecto a otro servidor jig: jig push (jig help push). Si además quieres un repositorio Git: jig git export."
        }
        "stash" => {
            "no hace falta stash: deja el borrador en su carpeta y abre otra con jig start \"tarea\"; para volver atrás en esta, jig photos y jig undo <foto>."
        }
        "reset" => {
            "`git reset` en jig: jig discard descarta los cambios de tu carpeta; jig undo <foto> vuelve a un estado anterior (jig photos); jig revert @N deshace un cambio que ya entró."
        }
        "branch" => {
            "en lugar de ramas hay una carpeta por tarea (jig start, jig folders) y, para líneas largas, troncos: jig trunk list (jig help troncos)."
        }
        "merge" | "rebase" => {
            "no hay merge ni rebase a mano: jig sync trae el tronco a tu carpeta y jig land \"por qué\" une al entrar (jig help choques)."
        }
        "tag" => "`git tag` en jig es jig mark: jig mark create <nombre> @N (jig mark list).",
        // `clone` reaches the parser only with an option before it.
        "clone" => {
            "`git clone` en jig es jig clone <https://servidor/proyecto> (antes: jig login)."
        }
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
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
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
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let sources = read_sources(home);
    cwd.ancestors()
        .filter_map(|d| sources.get(d.to_str()?)?.as_str())
        .find(|p| projects.contains(p))
        .map(str::to_string)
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
        Ok(s) => return Err(format!("code terminó con {s}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("no se pudo ejecutar code: {e}")),
    }
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .ok_or("no hay `code` en el PATH ni EDITOR definido")?;
    let mut words = editor.split_whitespace();
    let program = words.next().unwrap_or_default();
    match Process::new(program).args(words).arg(path).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("{program} terminó con {s}")),
        Err(e) => Err(format!("no se pudo ejecutar {program}: {e}")),
    }
}

fn version_line(name: &str, version: &str, built_from: Option<&str>) -> String {
    match built_from {
        Some(tx) => format!("{name} {version} (tronco @{})", tx.trim_start_matches('@')),
        None => format!("{name} {version}"),
    }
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
            json!({"version": own, "built_from": built_from(), "server": server})
        ));
        return 0;
    }
    // The line of `jigd` is of the one that is running, which an update does not restart by itself.
    let older = (server.as_ref())
        .zip(crate::stale::own_release())
        .is_some_and(|(s, own)| crate::stale::release_of(s) < own);
    let server = match server {
        None => "jigd: no responde".to_string(),
        Some(s) => match s["version"].as_str() {
            Some(v) => version_line("jigd", &term::line(v), s["built_from"].as_str()),
            None => "jigd: en marcha, sin decir su versión (es anterior)".to_string(),
        },
    };
    out(&format!(
        "{}\n{server}\n",
        version_line("jig", own, built_from().map(|n| n.to_string()).as_deref())
    ));
    if older {
        out(
            "El jigd en marcha es anterior a este jig: reinícialo para usar la versión nueva (si lo lleva jig service: jig service install; si no, deténlo y el siguiente comando arranca el nuevo).\n",
        );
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
        n => format!(" y {n} más"),
    };
    format!(
        "Aviso: ENTRARON en el proyecto, con su contenido: {}{more}. Sin [scan] en jig.toml no se frenan .env ni claves. Para que no entren: añádelos a .gitignore (o pon en jig.toml [scan] env = \"block\", keys = \"block\") antes de jig init. Si ya entraron, quedan en la historia: cambia esas claves.\n",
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
    out += &format!("Aviso: {total} archivo(s) NO entraron en el proyecto:\n");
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
        out.push_str(&format!("  … y {more} más\n"));
    }
    if listed.iter().any(|l| l["link"] == true) {
        out.push_str(
            "Un enlace simbólico entra si apunta dentro del proyecto con una ruta relativa.\n",
        );
    }
    if listed.iter().any(|l| l["secret"] == true) {
        out.push_str(
            "Para que un .env o archivo de clave entre: [scan] env o keys en jig.toml (\"warn\" u \"off\").\n",
        );
    }
    if listed
        .iter()
        .all(|l| l["link"] == true || l["secret"] == true)
    {
        return out;
    }
    out.push_str(
        "Para incluir uno: en jig.toml añade su ruta a [land] allow (o ajusta [land] max_file_bytes, el tope por archivo), entra ese cambio con jig land, copia el archivo a tu carpeta y repite jig land.\n",
    );
    out
}

impl App {
    /// Who a new folder is for: the declared agent, else the person at the terminal.
    pub(crate) fn start_agent(&self) -> Option<String> {
        self.agent_id().or_else(default_person)
    }

    /// `jig init [<dir>]`: the directory becomes a project and the caller gets a folder of it.
    pub(crate) fn init(&self, dir: Option<&str>, template: bool) -> u8 {
        if self.client.remote.is_some() {
            err("jig init crea el proyecto en esta máquina: quita --server o JIG_REMOTE.\n");
            return EXIT_USAGE;
        }
        let asked = absolute(dir.unwrap_or("."));
        let abs = match std::fs::create_dir_all(&asked).and_then(|()| std::fs::canonicalize(&asked))
        {
            Ok(abs) => abs,
            Err(e) => {
                err(&format!(
                    "No se puede usar {}: {e}\n",
                    term::line(&asked.to_string_lossy())
                ));
                return EXIT_OTHER;
            }
        };
        let shown = term::line(&abs.to_string_lossy());
        if find_folder(&abs).is_some() {
            err(&format!(
                "{shown} ya es una carpeta de jig: trabaja en ella (jig status).\n"
            ));
            return EXIT_USAGE;
        }
        let user_dir = std::env::var_os("HOME").and_then(|h| std::fs::canonicalize(h).ok());
        if abs.parent().is_none() || user_dir.as_ref() == Some(&abs) {
            err(&format!(
                "jig init no convierte {shown} entera en un proyecto: entra en la carpeta del proyecto o dila: jig init <carpeta>.\n"
            ));
            return EXIT_USAGE;
        }
        let Some(project) = self.cli.project.clone().or_else(|| project_name_for(&abs)) else {
            err(
                "El nombre de la carpeta no sirve para un proyecto: jig init <carpeta> --project <nombre>.\n",
            );
            return EXIT_USAGE;
        };
        let mut imported = match self.request(
            "import",
            json!({"project": project, "dir": abs, "template": template}),
        ) {
            Ok(r) => r,
            Err(fail) => {
                let code = self.report(fail);
                err(&format!(
                    "Si el proyecto ya existe: jig start \"tarea\" --project {project}; para crear otro, jig init --project <nombre>.\n"
                ));
                return code;
            }
        };
        remember_source(&self.client.home, &abs, &project);
        size_left_out(&mut imported["result"], &abs);
        let left_out = left_out_text(&imported["result"]);
        let files = imported["result"]["files"].as_u64().unwrap_or(0);
        let summary = format!(
            "Proyecto {project} creado desde {shown} (@1, {files} archivo(s)). Esa carpeta queda como está: edita en la de jig.\n"
        );
        let (model, human) = (self.declared_model(), self.declared_human());
        let (responsible, responsible_kind) = (
            self.declared_responsible(),
            self.declared_responsible_kind(),
        );
        let started = self.request(
            "start",
            json!({"project": project, "task": "primer cambio", "agent": self.start_agent(), "model": model, "human": human, "responsible": responsible, "responsible_kind": responsible_kind}),
        );
        if started.is_err() {
            err(&format!(
                "{summary}{left_out}Falta tu carpeta: jig start \"tarea\" --project {project}\n"
            ));
        }
        let started = started.map(|mut started| {
            for key in ["excluded", "excluded_count", "secrets_entered"] {
                started["result"][key] = imported["result"][key].take();
            }
            started
        });
        self.finish(started, |v| {
            format!("{}{summary}{left_out}", render_verify::start(v))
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
                        if mine.is_empty() { busy } else { mine }
                    }
                };
                match found.as_slice() {
                    [one] => (PathBuf::from(text(one, "path")), text(one, "folder").into()),
                    [] => {
                        err(
                            "No hay ninguna carpeta así: jig folders las lista y jig start \"tarea\" crea una.\n",
                        );
                        return EXIT_USAGE;
                    }
                    many => {
                        let mut list =
                            String::from("Hay varias carpetas; di cuál con jig open <carpeta>:\n");
                        for r in many {
                            list.push_str(&format!(
                                "  {}  {}\n",
                                term::line(text(r, "folder")),
                                term::line(text(r, "task"))
                            ));
                        }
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
            err(&format!("No se abrió: {}\n", term::line(&message)));
            return EXIT_OTHER;
        }
        0
    }
}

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
    fn the_version_names_the_trunk_it_was_built_from_when_known() {
        assert_eq!(version_line("jig", "1.2.3", None), "jig 1.2.3");
        assert_eq!(
            version_line("jig", "1.2.3", Some("@9")),
            "jig 1.2.3 (tronco @9)"
        );
    }
}
