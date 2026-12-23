//! `jig login`: this machine asks to work on a server, and a person approves it (RFC 8628).

use std::path::PathBuf;

use jig_runner::client::Key;
use jig_runner::login::{AGENT_CLIENT_ID, Https, LoginRequest, login};
use jig_runner::remote::{key_file, server_url, session_dir};
use jig_types::{JigError, Result};

use crate::discover::default_home;

const USAGE: &str = "uso: jig login <https://servidor> [--ca <pem>] [--issuer URL] [--name X]
Guarda la sesión (0600) en ~/.jig/remotes/<servidor>. Después: jig --server <https://servidor> log,
o JIG_REMOTE=<https://servidor> fuera de una carpeta de jig.";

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
                "jig login: {}{usage}\n",
                crate::term::line(&e.message)
            ));
            1
        }
    }
}

fn start(args: &[String]) -> Result<()> {
    let (mut url, mut ca_file, mut issuer, mut name, mut home) = (None, None, None, None, None);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .cloned()
                .ok_or_else(|| usage(format!("{arg} necesita un valor")))
        };
        match arg.as_str() {
            "--ca" => ca_file = Some(PathBuf::from(value()?)),
            "--issuer" => issuer = Some(value()?),
            "--name" => name = Some(value()?),
            "--home" => home = Some(value()?),
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if url.is_none() && !other.starts_with('-') => url = Some(other.to_string()),
            other => {
                return Err(usage(format!("no se entiende {other}")));
            }
        }
    }
    let server = server_url(&url.ok_or_else(|| usage("faltan argumentos"))?)?;
    crate::discover::check_home_flag(home.as_deref()).map_err(JigError::invalid)?;
    let home = default_home(home.as_deref()).ok_or_else(|| JigError::invalid("falta HOME"))?;
    let dir = session_dir(&home, &server);
    let key = Key::load_or_create(&key_file(&dir))?;
    // As the other commands, and saved in the session: absolute, to be read from any directory.
    let ca_file = ca_file
        .or_else(|| {
            std::env::var_os("JIG_CA_FILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .map(|p| std::path::absolute(&p).unwrap_or(p));
    let request = LoginRequest {
        server: server.clone(),
        issuer,
        ca_file: ca_file.clone(),
        machine_name: name.unwrap_or_else(crate::runner_cmd::machine_name),
        client_id: AGENT_CLIENT_ID.into(),
    };
    login(
        &Https { ca_file },
        &key,
        &dir,
        &request,
        &mut |p| {
            crate::out(&format!(
                "Para aprobar esta máquina entra en {} y escribe el código {}\nHuella de su clave: {}\nEsperando…\n",
                crate::term::line(&p.verification_uri),
                crate::term::line(&p.user_code),
                p.fingerprint
            ));
        },
        &mut std::thread::sleep,
    )?;
    println!(
        "Dentro de {server}. Ahora: jig clone {server}/<tu-proyecto> (cambia <tu-proyecto> por el nombre de tu proyecto, tal como sale en el servidor)"
    );
    Ok(())
}
