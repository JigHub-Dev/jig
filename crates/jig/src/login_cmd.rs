// lang:file
//! `jig login`: this machine asks to work on a server, and a person approves it (RFC 8628).

use std::path::PathBuf;

use jig_runner::client::Key;
use jig_runner::login::{AGENT_CLIENT_ID, Https, LoginRequest, login};
use jig_runner::remote::{Remote, key_file, server_url, session_dir};
use jig_types::lang::Text;
use jig_types::{JigError, Result, msg, tr};
use serde_json::{Value, json};

use crate::client::{Client, new_request_id};
use crate::discover::default_home;
use crate::style;

/// What each server this machine logged in to answers to `projects`: `{url, projects, public}`, or
/// `{url, error}`.
pub fn projects(home: &std::path::Path) -> Vec<Value> {
    let mut servers: Vec<(String, PathBuf)> = std::fs::read_dir(home.join("remotes"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let saved = std::fs::read(entry.path().join("session.json")).ok()?;
            let saved: Value = serde_json::from_slice(&saved).ok()?;
            let url = server_url(saved["server"].as_str()?).ok()?;
            // Only the directory of that server: a session copied elsewhere is not asked.
            (session_dir(home, &url) == entry.path()).then(|| (url, entry.path()))
        })
        .collect();
    servers.sort();
    servers
        .into_iter()
        .map(|(url, dir)| {
            let queued = queued_here(&dir);
            let asked = Remote::open(&dir, &url)
                .map_err(|e| e.message)
                .and_then(|remote| {
                    let client = Client {
                        socket: dir.join("jigd.sock"),
                        home: dir.clone(),
                        autostart: false,
                        remote: Some(remote),
                        upstream: None,
                    };
                    client
                        .call(&new_request_id(), "projects", json!({}))
                        .map_err(|u| u.0)
                });
            let mut entry = match asked {
                Ok(r) if r["ok"] == true => json!({"url": url,
                    "projects": r["result"]["projects"], "public": r["result"]["public"]}),
                Ok(r) => json!({"url": url, "error": r["error"]["message"]}),
                Err(e) => json!({"url": url, "error": e}),
            };
            if !queued.is_empty() {
                entry["queued"] = Value::Object(queued);
            }
            entry
        })
        .collect()
}

/// How many folders of each project of a server's copy have a queue, waiting or stopped, as the
/// index on disk lists them: nothing is started to count them.
fn queued_here(dir: &std::path::Path) -> serde_json::Map<String, Value> {
    let listed = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let queued = |store: PathBuf| listed(store.join("land-queues")).count();
    listed(dir.join("projects"))
        .filter_map(|project| {
            let name = project.file_name().into_string().ok()?;
            let trunks = listed(project.path().join("trunks")).map(|t| queued(t.path()));
            let n = queued(project.path()) + trunks.sum::<usize>();
            (n > 0).then(|| (name, json!(n)))
        })
        .collect()
}

const USAGE: Text = msg!(
    es: "uso: jig login <https://servidor> [--ca <pem>] [--issuer URL] [--name X]
Guarda la sesión (0600) en ~/.jig/remotes/<servidor>. Después: jig --server <https://servidor> log,
o JIG_REMOTE=<https://servidor> fuera de una carpeta de jig.",
    en: "usage: jig login <https://server> [--ca <pem>] [--issuer URL] [--name X]
Saves the session (0600) in ~/.jig/remotes/<server>. Then: jig --server <https://server> log,
or JIG_REMOTE=<https://server> outside a jig folder."
);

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
            let word = msg!(es: "Sin sesión", en: "Not signed in").get();
            let head = style::head(style::bad(word), &crate::term::line(&e.message));
            crate::err(&format!("{head}{usage}"));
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
                .ok_or_else(|| usage(tr!(es: "{arg} necesita un valor", en: "{arg} needs a value")))
        };
        match arg.as_str() {
            "--ca" => ca_file = Some(PathBuf::from(value()?)),
            "--issuer" => issuer = Some(value()?),
            "--name" => name = Some(value()?),
            "--home" => home = Some(value()?),
            "--help" | "-h" => {
                println!("{}", USAGE.get());
                return Ok(());
            }
            other if url.is_none() && !other.starts_with('-') => url = Some(other.to_string()),
            other => {
                return Err(usage(
                    tr!(es: "no se entiende {other}", en: "cannot understand {other}"),
                ));
            }
        }
    }
    let server = server_url(
        &url.ok_or_else(|| usage(msg!(es: "faltan argumentos", en: "missing arguments").get()))?,
    )?;
    crate::discover::check_home_flag(home.as_deref()).map_err(JigError::invalid)?;
    let home = default_home(home.as_deref())
        .ok_or_else(|| JigError::invalid(msg!(es: "falta HOME", en: "HOME is not set").get()))?;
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
            crate::out(&tr!(
                es: "Para aprobar esta máquina entra en {} y escribe el código {}\nHuella de su clave: {}\nEsperando…\n", en: "To approve this machine go to {} and enter the code {}\nThumbprint of its key: {}\nWaiting…\n",
                crate::term::line(&p.verification_uri),
                crate::term::line(&p.user_code),
                p.fingerprint
            ));
        },
        &mut std::thread::sleep,
    )?;
    let word = style::good(msg!(es: "Dentro de", en: "Signed in to").get());
    let clone =
        tr!(es: "jig clone {server}/<tu-proyecto>", en: "jig clone {server}/<your-project>");
    crate::out(&(style::head(format!("{word} {server}"), "") + &style::next(&clone)));
    Ok(())
}
