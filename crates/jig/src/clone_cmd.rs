// lang:file
//! `jig clone https://server/project`: a replica of a server's project on this machine, to work on it
//! with `start`, `sync`, `land` and `release` like any other.
//!
//! A URL with one segment names the project. A longer path is the server's own business: it is asked
//! which project that is (`docs/PROTOCOLO.md`, «Descubrimiento de proyecto»).

use std::path::Path;

use jig_runner::remote::{Remote, server_url, session_dir};
use jig_store::validate_name;
use jig_types::lang::Text;
use jig_types::{ErrorCode, JigError, Result, msg, tr};
use serde_json::{Value, json};

use crate::client::{Client, SERVER_FILE, new_request_id};
use crate::discover::{default_home, find_folder};
use crate::link::quoted;
use crate::main_cmd::real_path;
use crate::style;

const USAGE: Text = msg!(
    es: "uso: jig clone <https://servidor/proyecto> [<carpeta>]   (uno privado pide antes: jig login https://servidor)
<carpeta>, nueva o vacía, queda como la carpeta principal del proyecto; sin ella es ./<proyecto>, solo en una terminal y sin JIG_AGENT.",
    en: "usage: jig clone <https://server/project> [<folder>]   (a private one needs this first: jig login https://server)
<folder>, new or empty, becomes the main folder of the project; without it, ./<project>, only in a terminal and without JIG_AGENT."
);
/// Added to the path of a URL with several segments to ask which project it is.
const DISCOVERY: &str = "/.well-known/jig-project";

/// Why a `clone` did not happen, and what to do about it.
fn refusal(server: &str, project: &str, anonymous: bool, error: &Value) -> String {
    let message = error["message"]
        .as_str()
        .unwrap_or(msg!(es: "el servicio local de jig no dijo por qué", en: "the local jig service did not say why").get());
    match error["details"]["reason"].as_str() {
        Some("access") if anonymous => tr!(
            es: "sin sesión, {server} no deja leer {project}: no existe, no es público o el servidor no admite lecturas sin cuenta. Si tienes acceso, entra con jig login {server} y repite", en: "without a session, {server} does not let you read {project}: it does not exist, is not public, or the server does not allow reads without an account. If you have access, sign in with jig login {server} and repeat"
        ),
        Some("access") if error["details"]["session"] == "refused" => tr!(
            es: "la sesión de esta máquina en {server} caducó o se revocó: entra de nuevo con jig login {server} y repite jig clone", en: "this machine's session on {server} expired or was revoked: sign in again with jig login {server} and repeat jig clone"
        ),
        Some("access") => tr!(
            es: "{server} no deja a esta máquina leer {project}: comprueba el nombre y que tengas acceso, entra con jig login {server} y repite", en: "{server} does not let this machine read {project}: check the name and that you have access, sign in with jig login {server} and repeat"
        ),
        Some("offline") => {
            tr!(es: "{message}. No ha quedado nada a medias: repite jig clone", en: "{message}. Nothing was left half-done: repeat jig clone")
        }
        _ if error["code"] == "NotFound" => {
            tr!(es: "{server} no tiene un proyecto {project}: comprueba el nombre", en: "{server} has no project {project}: check the name")
        }
        _ => message.to_string(),
    }
}

/// Whether the home of a server holds the clone of `project` (any clone, without a name).
pub fn cloned(dir: &Path, project: Option<&str>) -> bool {
    match project {
        // In any ASCII casing, also on a disk that tells them apart.
        Some(name) => std::fs::read_dir(dir.join("projects")).is_ok_and(|mut all| {
            all.any(|one| {
                one.is_ok_and(|p| {
                    p.file_name().eq_ignore_ascii_case(name)
                        && p.path().join("remote.json").is_file()
                })
            })
        }),
        // Not `server.url`: a `clone` that failed leaves it behind.
        None => std::fs::read_dir(dir.join("projects")).is_ok_and(|mut all| {
            all.any(|one| one.is_ok_and(|p| p.path().join("remote.json").is_file()))
        }),
    }
}

/// A mistake in the arguments: the usage is printed with it.
fn usage(message: impl Into<String>) -> JigError {
    JigError::invalid(message).with_details(serde_json::json!({"usage": true}))
}

pub fn run(args: &[String]) -> u8 {
    match start(args) {
        Ok(()) => 0,
        Err(e) => {
            // Ours is the usage, with lines of its own; the message may carry what another wrote.
            let usage = if e.details["usage"] == true {
                format!("{}\n", USAGE.get())
            } else {
                String::new()
            };
            let word = msg!(es: "No clonado", en: "Not cloned").get();
            let head = style::head(style::bad(word), &crate::term::line(&e.message));
            crate::err(&format!("{head}{usage}"));
            1
        }
    }
}

fn start(args: &[String]) -> Result<()> {
    let (mut target, mut home, mut named) = (None, None, None);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--home" => home = rest.next().cloned(),
            "--help" | "-h" => {
                println!("{}", USAGE.get());
                return Ok(());
            }
            other if target.is_none() && !other.starts_with('-') => {
                target = Some(other.trim_end_matches('/').to_string());
            }
            other if named.is_none() && !other.starts_with('-') => {
                named = Some(other.to_string());
            }
            other => {
                return Err(usage(
                    tr!(es: "no se entiende {other}", en: "cannot understand {other}"),
                ));
            }
        }
    }
    let target = target
        .ok_or_else(|| usage(msg!(es: "faltan argumentos", en: "missing arguments").get()))?;
    let (server, path) = split_target(&target)?;
    crate::discover::check_home_flag(home.as_deref()).map_err(JigError::invalid)?;
    let home = default_home(home.as_deref())
        .ok_or_else(|| JigError::invalid(msg!(es: "falta HOME", en: "HOME is not set").get()))?;
    let dir = session_dir(&home, &server);
    // Without a session the server is asked as anybody would: a public project needs no login.
    let remote = Remote::open_reader(&dir, &server)?;
    let anonymous = remote.is_anonymous();
    let project = if path.contains('/') {
        let (status, body) = remote.get(&format!("/{path}{DISCOVERY}"))?;
        discovered(&server, status, &body)?
    } else {
        validate_name(&path)?;
        path
    };
    // Before anything is made: what is already there is never touched.
    let name = named
        .clone()
        .or_else(|| crate::link::for_people().then(|| project.clone()));
    let place = match name {
        None => None,
        Some(name) => {
            let path = real_path(&name);
            if !vacant(&path) {
                return Err(JigError::invalid(tr!(
                    es: "{name} ya existe y no está vacía: no se ha creado nada. Di otra carpeta: jig clone {target} <carpeta>", en: "{name} already exists and is not empty: nothing was created. Name another folder: jig clone {target} <folder>"
                )));
            }
            if !path.parent().is_some_and(Path::is_dir) {
                return Err(JigError::invalid(tr!(
                    es: "no existe la carpeta donde dejar {name}: no se ha creado nada", en: "the folder to put {name} in does not exist: nothing was created"
                )));
            }
            if find_folder(&path).is_some() {
                return Err(JigError::invalid(tr!(
                    es: "{name} está dentro de una carpeta de jig: no se ha creado nada", en: "{name} is inside a jig folder: nothing was created"
                )));
            }
            Some((path, name))
        }
    };
    if let Some(mount) = jig_fs::windows_mount(&dir) {
        return Err(JigError::invalid(jig_fs::windows_mount_refusal(
            &dir, &mount,
        )));
    }
    std::fs::create_dir_all(&dir)?;
    // Without it the clone's commands would not wait for approval: it must survive a power cut.
    jig_fs::write_atomic(
        &dir.join(SERVER_FILE),
        server.as_bytes(),
        jig_fs::WriteOptions {
            durable: true,
            ..Default::default()
        },
    )?;
    let client = Client {
        socket: jig_fs::socket_path(&dir),
        home: dir.clone(),
        autostart: true,
        remote: None,
        upstream: None,
    };
    let reply = client
        .call(
            &new_request_id(),
            "remote_clone",
            json!({"url": server, "project": project}),
        )
        .map_err(|u| JigError::invalid(u.0))?;
    if reply["ok"] != true {
        return Err(JigError::invalid(refusal(
            &server,
            &project,
            anonymous,
            &reply["error"],
        )));
    }
    let receive_only = reply["result"]["receive_only"] == true;
    let by_hand = match place {
        None if !receive_only => Some(
            tr!(es: "jig --server {server} --project {project} start \"tarea\"", en: "jig --server {server} --project {project} start \"task\""),
        ),
        _ => None,
    };
    let project = reply["result"]["project"]
        .as_str()
        .filter(|s| s.eq_ignore_ascii_case(&project))
        .map_or(project.clone(), str::to_string);
    // The name of the project stays the first word: scripts read it there.
    let mut text = style::head(
        style::good(&project),
        &tr!(es: "clonado de {server} en @{}", en: "cloned from {server} at @{}", reply["result"]["tx"]),
    );
    if receive_only {
        text.push_str(&style::plain(
            msg!(es: "solo recibe las subidas de otro servidor: se lee y se clona, no entran cambios", en: "only receives pushes from another server: read and clone it, no changes land").get(),
        ));
    } else if anonymous {
        // With a folder here the last line says how to sign in.
        text.push_str(&style::plain(&if place.is_some() {
            msg!(es: "sin sesión: solo lectura", en: "no session: read-only").get().to_string()
        } else {
            tr!(es: "sin sesión: solo lectura; para entrar cambios (con permiso de escritura): jig login {server}", en: "no session: read-only; to land changes (with write permission): jig login {server}")
        }));
    }
    crate::out(&text);
    crate::client_config::warn(&reply["result"]);
    let Some((mut path, mut name)) = place else {
        if let Some(command) = by_hand {
            crate::out(&style::next(&command));
        }
        return Ok(());
    };
    // Named after the project as the server spells it.
    if named.is_none() && name != project {
        name.clone_from(&project);
        path.set_file_name(&name);
        if !vacant(&path) {
            return Err(JigError::invalid(tr!(
                es: "{name} ya existe y no está vacía: el proyecto quedó clonado, sin carpeta", en: "{name} already exists and is not empty: the project was cloned, without a folder"
            )));
        }
    }
    let shown = quoted(Path::new(&name));
    let failed = |why: &str| {
        JigError::invalid(tr!(
            es: "el proyecto quedó clonado, pero {shown} no quedó como su carpeta principal: {why}. Repite: jig --server {server} --project {project} main {shown}", en: "the project was cloned, but {shown} did not become its main folder: {why}. Run again: jig --server {server} --project {project} main {shown}"
        ))
    };
    let made = client
        .call(
            &new_request_id(),
            "main_folder",
            json!({"project": project, "dir": path}),
        )
        .map_err(|u| failed(&u.0))?;
    if made["ok"] != true {
        return Err(failed(made["error"]["message"].as_str().unwrap_or("?")));
    }
    crate::newcomer::remember_source(&dir, &path, &project);
    let go = if std::env::current_dir().is_ok_and(|here| here == path) {
        String::new()
    } else {
        format!("cd {shown}, ")
    };
    let kept = style::detail(
        &tr!(es: "{shown} es la carpeta principal del proyecto: se pone al día sola", en: "{shown} is the main folder of the project: it updates itself"),
    );
    let after = match receive_only {
        true => String::new(),
        false if anonymous => {
            let step = crate::render::land_step(&json!({"no_land": {"server": server}}));
            style::next(&tr!(es: "{go}edita y {step}", en: "{go}edit, then {step}"))
        }
        false => style::next(
            &tr!(es: "{go}edita y: jig land \"mensaje\"", en: "{go}edit, then: jig land \"message\""),
        ),
    };
    let unprotected = crate::main_cmd::unprotected_line();
    crate::out(&format!("{kept}{unprotected}{after}"));
    Ok(())
}

/// Whether nothing of anybody's is at `path`: it is not there, or it is an empty directory.
fn vacant(path: &Path) -> bool {
    match path.symlink_metadata() {
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        Ok(m) => m.is_dir() && std::fs::read_dir(path).is_ok_and(|mut all| all.next().is_none()),
    }
}

/// The server (`https://host[:port]`) and the path after it, without slashes at its ends.
fn split_target(target: &str) -> Result<(String, String)> {
    let (authority, path) = target
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .ok_or_else(|| usage(msg!(es: "faltan argumentos", en: "missing arguments").get()))?;
    let server = server_url(&format!("https://{authority}"))?;
    if path.contains(['?', '#']) || path.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(usage(tr!(
            es: "{target}: la ruta del proyecto no es válida", en: "{target}: the project path is not valid"
        )));
    }
    Ok((server, path.to_string()))
}

/// Scheme, host and port in one spelling.
fn origin(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    lower.strip_suffix(":443").unwrap_or(&lower).to_string()
}

/// The project the answer of `server` to the discovery names. The token was sent to `server` and goes
/// on being sent only there: an answer that names another origin is refused.
fn discovered(server: &str, status: u16, body: &[u8]) -> Result<String> {
    match status {
        200 => {}
        401 | 403 => {
            return Err(JigError::new(
                ErrorCode::Forbidden,
                tr!(es: "{server} no reconoce la sesión de esta máquina: jig login {server}", en: "{server} does not recognize this machine's session: jig login {server}"),
            ));
        }
        404 => {
            return Err(JigError::new(
                ErrorCode::NotFound,
                tr!(es: "no existe o no tienes acceso (entra de nuevo con jig login {server})", en: "it does not exist or you have no access (sign in again with jig login {server})"),
            ));
        }
        other => {
            return Err(JigError::new(
                ErrorCode::Io,
                tr!(es: "{server} respondió {other} al preguntar qué proyecto es", en: "{server} answered {other} when asked which project it is"),
            ));
        }
    }
    let unreadable = || {
        JigError::invalid(tr!(
            es: "{server} no respondió {{\"server\", \"project\"}} al preguntar qué proyecto es", en: "{server} did not answer {{\"server\", \"project\"}} when asked which project it is"
        ))
    };
    let answer: Value = serde_json::from_slice(body).map_err(|_| unreadable())?;
    let named = answer["server"].as_str().ok_or_else(unreadable)?;
    let project = answer["project"].as_str().ok_or_else(unreadable)?;
    if !server_url(named).is_ok_and(|url| origin(&url) == origin(server)) {
        return Err(JigError::invalid(tr!(
            es: "{server} manda a otro servidor ({named:?}): no se sigue, para no enviar allí la sesión", en: "{server} points to another server ({named:?}): not following it, so the session is not sent there"
        )));
    }
    validate_name(project)?;
    Ok(project.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(server: &str, project: &str) -> Vec<u8> {
        json!({"server": server, "project": project})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn only_an_empty_or_new_directory_is_vacant() {
        let dir = tempfile::tempdir().unwrap();
        assert!(vacant(dir.path()) && vacant(&dir.path().join("nueva")));
        let file = dir.path().join("a");
        std::fs::write(&file, "x").unwrap();
        assert!(!vacant(&file) && !vacant(dir.path()));
    }

    #[test]
    fn a_target_is_a_server_and_a_path() {
        for (target, path) in [
            ("https://a.dev/demo", "demo"),
            ("https://a.dev/ana.app", "ana.app"),
            ("https://a.dev/ana/app", "ana/app"),
        ] {
            assert_eq!(
                split_target(target).unwrap(),
                ("https://a.dev".to_string(), path.to_string())
            );
        }
        for bad in [
            "https://a.dev",
            "http://a.dev/demo",
            "https://u@a.dev/demo",
            "https://a.dev//demo",
            "https://a.dev/ana/../app",
            "https://a.dev/ana/app?x=1",
        ] {
            assert!(split_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn discovery_never_leaves_the_origin() {
        let server = "https://a.dev";
        for same in ["https://a.dev", "https://A.dev:443/"] {
            let body = answer(same, "ana.app");
            assert_eq!(discovered(server, 200, &body).unwrap(), "ana.app", "{same}");
        }
        for other in [
            "http://a.dev",
            "https://b.dev",
            "https://a.dev:7443",
            "https://a.dev.b.dev",
            "https://a.dev@b.dev",
            "https://a.dev/p",
        ] {
            let e = discovered(server, 200, &answer(other, "ana.app")).unwrap_err();
            assert!(
                e.message.contains("otro servidor"),
                "{other}: {}",
                e.message
            );
        }
        for bad in ["", ".app", "ana/app", "..", "a b", "a:b"] {
            assert!(
                discovered(server, 200, &answer(server, bad)).is_err(),
                "{bad:?}"
            );
        }
        assert!(discovered(server, 200, b"<html>").is_err());
    }

    #[test]
    fn a_refusal_says_to_log_in_without_saying_whether_it_exists() {
        let server = "https://a.dev";
        let missing = discovered(server, 404, b"").unwrap_err().message;
        assert!(missing.starts_with("no existe o no tienes acceso"));
        for message in [missing, discovered(server, 401, b"").unwrap_err().message] {
            assert!(message.contains("jig login https://a.dev"), "{message}");
        }
    }
}
