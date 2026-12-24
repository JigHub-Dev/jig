//! `jig clone https://server/project`: a replica of a server's project on this machine, to work on it
//! with `start`, `sync`, `land` and `release` like any other.
//!
//! A URL with one segment names the project. A longer path is the server's own business: it is asked
//! which project that is (`docs/PROTOCOLO.md`, «Descubrimiento de proyecto»).

use std::path::Path;

use jig_runner::remote::{Remote, server_url, session_dir};
use jig_store::validate_name;
use jig_types::{ErrorCode, JigError, Result};
use serde_json::{Value, json};

use crate::client::{Client, SERVER_FILE, new_request_id};
use crate::discover::default_home;

const USAGE: &str = "uso: jig clone <https://servidor/proyecto> [<carpeta>] [--no-link]   (uno privado pide antes: jig login https://servidor)
Con <carpeta>, la deja como enlace a una carpeta de trabajo lista; sin ella, ./<proyecto>, solo en una terminal y sin JIG_AGENT.";
/// Added to the path of a URL with several segments to ask which project it is.
const DISCOVERY: &str = "/.well-known/jig-project";

/// Why a `clone` did not happen, and what to do about it.
fn refusal(server: &str, project: &str, anonymous: bool, error: &Value) -> String {
    let message = error["message"]
        .as_str()
        .unwrap_or("el servicio local de jig no dijo por qué");
    match error["details"]["reason"].as_str() {
        Some("access") if anonymous => format!(
            "sin sesión, {server} no deja leer {project}: no existe, no es público o el servidor no admite lecturas sin cuenta. Si tienes acceso, entra con jig login {server} y repite"
        ),
        Some("access") if error["details"]["session"] == "refused" => format!(
            "la sesión de esta máquina en {server} caducó o se revocó: entra de nuevo con jig login {server} y repite jig clone"
        ),
        Some("access") => format!(
            "{server} no deja a esta máquina leer {project}: comprueba el nombre y que tengas acceso, entra con jig login {server} y repite"
        ),
        Some("offline") => {
            format!("{message}. No ha quedado nada a medias: repite jig clone")
        }
        _ if error["code"] == "NotFound" => {
            format!("{server} no tiene un proyecto {project}: comprueba el nombre")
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
                format!("\n{USAGE}")
            } else {
                String::new()
            };
            crate::err(&format!(
                "jig clone: {}{usage}\n",
                crate::term::line(&e.message)
            ));
            1
        }
    }
}

fn start(args: &[String]) -> Result<()> {
    let (mut target, mut home, mut named, mut no_link) = (None, None, None, false);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--home" => home = rest.next().cloned(),
            "--no-link" => no_link = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if target.is_none() && !other.starts_with('-') => {
                target = Some(other.trim_end_matches('/').to_string());
            }
            other if named.is_none() && !other.starts_with('-') => {
                named = Some(other.to_string());
            }
            other => {
                return Err(usage(format!("no se entiende {other}")));
            }
        }
    }
    let target = target.ok_or_else(|| usage("faltan argumentos"))?;
    let (server, path) = split_target(&target)?;
    crate::discover::check_home_flag(home.as_deref()).map_err(JigError::invalid)?;
    let home = default_home(home.as_deref()).ok_or_else(|| JigError::invalid("falta HOME"))?;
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
    let link = if no_link || (named.is_none() && !crate::link::for_people()) {
        None
    } else {
        let name = named.as_deref().unwrap_or(&project);
        let link = std::env::current_dir()?.join(name);
        if link.symlink_metadata().is_ok() {
            return Err(JigError::invalid(format!(
                "{name} ya existe: no se ha creado nada. Bórralo o renómbralo, o di otro nombre: jig clone {target} <carpeta>"
            )));
        }
        if !link.parent().is_some_and(Path::is_dir) {
            return Err(JigError::invalid(format!(
                "no existe la carpeta donde dejar {name}: no se ha creado nada"
            )));
        }
        Some((link, name.to_string()))
    };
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
    let by_hand = match link {
        None if !receive_only => {
            format!(" Para trabajar: jig --server {server} --project {project} start \"tarea\"")
        }
        _ => String::new(),
    };
    let project = reply["result"]["project"]
        .as_str()
        .filter(|s| s.eq_ignore_ascii_case(&project))
        .map_or(project.clone(), str::to_string);
    crate::out(&format!(
        "{project} de {server} en @{}.{by_hand}\n",
        reply["result"]["tx"]
    ));
    if receive_only {
        crate::out(&format!(
            "{project} solo recibe las subidas de otro servidor: aquí puedes leerlo (jig log, jig show, jig cat) y clonarlo, pero no entran cambios. Se cambia en el proyecto de origen.\n"
        ));
    } else if anonymous {
        crate::out(&format!(
            "Sin sesión: el clon es de solo lectura (start y sync funcionan). Para proponer cambios: jig login {server}\n"
        ));
    }
    crate::client_config::warn(&reply["result"]);
    let Some((mut link, mut name)) = link else {
        return Ok(());
    };
    // Named after the project as the server spells it.
    if named.is_none() && name != project {
        name.clone_from(&project);
        link.set_file_name(&name);
        if link.symlink_metadata().is_ok() {
            return Err(JigError::invalid(format!(
                "{name} ya existe: el proyecto quedó clonado, sin enlace"
            )));
        }
    }
    let folder = crate::start_linked(client, &project).ok_or_else(|| {
        JigError::invalid("el proyecto quedó clonado, pero sin carpeta ni enlace")
    })?;
    let again = format!(
        "jig clone {server}/{project} {}",
        crate::link::quoted(Path::new(&name))
    );
    crate::link::make(&dir, &link, &folder, &again)?;
    crate::out(&match receive_only {
        true => format!("Sus archivos están en {name}.\n"),
        false => format!(
            "Para trabajar:\n  cd {name}\n  (edita con lo de siempre)\n  jig land \"mensaje\"\n"
        ),
    });
    Ok(())
}

/// The server (`https://host[:port]`) and the path after it, without slashes at its ends.
fn split_target(target: &str) -> Result<(String, String)> {
    let (authority, path) = target
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .ok_or_else(|| usage("faltan argumentos"))?;
    let server = server_url(&format!("https://{authority}"))?;
    if path.contains(['?', '#']) || path.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(usage(format!(
            "{target}: la ruta del proyecto no es válida"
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
                format!("{server} no reconoce la sesión de esta máquina: jig login {server}"),
            ));
        }
        404 => {
            return Err(JigError::new(
                ErrorCode::NotFound,
                format!("no existe o no tienes acceso (entra de nuevo con jig login {server})"),
            ));
        }
        other => {
            return Err(JigError::new(
                ErrorCode::Io,
                format!("{server} respondió {other} al preguntar qué proyecto es"),
            ));
        }
    }
    let unreadable = || {
        JigError::invalid(format!(
            "{server} no respondió {{\"server\", \"project\"}} al preguntar qué proyecto es"
        ))
    };
    let answer: Value = serde_json::from_slice(body).map_err(|_| unreadable())?;
    let named = answer["server"].as_str().ok_or_else(unreadable)?;
    let project = answer["project"].as_str().ok_or_else(unreadable)?;
    if !server_url(named).is_ok_and(|url| origin(&url) == origin(server)) {
        return Err(JigError::invalid(format!(
            "{server} manda a otro servidor ({named:?}): no se sigue, para no enviar allí la sesión"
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
