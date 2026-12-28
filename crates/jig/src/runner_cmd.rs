// lang:file
//! `jig runner`: this machine runs the verification of the projects its token allows (P16 §2).

use jig_fs::os::OpenOptionsExt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use jig_runner::client::{Client, Endpoint, Key};
use jig_runner::login::{Https, LoginRequest, RUNNER_CLIENT_ID, Session, login};
use jig_runner::worker::{Limits, Worker, backoff, revoked};
use jig_types::lang::Text;
use jig_types::{JigError, Result, msg, tr};

use crate::style;

const USAGE: Text = msg!(
    es: "uso:
  jig runner key                      muestra la huella (jkt) de la clave de este runner
  jig runner login <https://servidor> [--issuer URL] [--ca <pem>] [--name X]
             aprueba esta máquina en el emisor y guarda la sesión (0600)
  jig runner [<https://servidor>] [--token-file <archivo>] [--ca <pem>] [--connect host:puerto]
             [--label X]... [--project P]... [--allow-env NOMBRE]... [--cpus N] [--once]
             [--tasks] [--tasks-unconfined] [--secrets] [--allow-local-outbox]
--tasks admite los trabajos de [tasks] que alguien pida (despliegues, publicaciones); --secrets, además,
los que piden secretos. Sin ellas esta máquina solo verifica. Las órdenes de una tarea aún no se aíslan:
--tasks no arranca sin --tasks-unconfined. El buzón de un trabajo solo puede ser https a una dirección
pública, salvo con --allow-local-outbox.
Sin --token-file usa la sesión de jig runner login. La clave, la sesión y las carpetas de trabajo viven en
~/.jig/runner (o --dir). Sale con 10 si el runner o su sesión están revocados.",
    en: "usage:
  jig runner key                      shows the thumbprint (jkt) of this runner's key
  jig runner login <https://server> [--issuer URL] [--ca <pem>] [--name X]
             approves this machine at the issuer and saves the session (0600)
  jig runner [<https://server>] [--token-file <file>] [--ca <pem>] [--connect host:port]
             [--label X]... [--project P]... [--allow-env NAME]... [--cpus N] [--once]
             [--tasks] [--tasks-unconfined] [--secrets] [--allow-local-outbox]
--tasks accepts the [tasks] jobs someone asks for (deploys, publications); --secrets, also the ones
that ask for secrets. Without them this machine only verifies. The commands of a task are not isolated yet:
--tasks does not start without --tasks-unconfined. The outbox of a job can only be https to a public
address, except with --allow-local-outbox.
Without --token-file it uses the session of jig runner login. The key, the session and the work folders live in
~/.jig/runner (or --dir). Exits with 10 if the runner or its session are revoked."
);

/// The longest a claim waits for work.
const WAIT_MS: u64 = 25_000;
/// Exit code of a runner that was revoked (the one of `Forbidden`).
const REVOKED: u8 = 10;

const UNCONFINED: Text = msg!(
    es: "jig runner: AVISO: --tasks-unconfined: las órdenes de las tareas corren sin aislamiento, con los permisos y los archivos de este usuario",
    en: "jig runner: WARNING: --tasks-unconfined: task commands run without isolation, with the permissions and files of this user"
);

/// Says on stderr, and leaves in `<dir>/runner.log`, that this runner does not confine tasks.
fn warn_unconfined(dir: &Path) {
    crate::err(&format!("{}\n", UNCONFINED.get()));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let logged = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(dir.join("runner.log"))
        .and_then(|mut log| writeln!(log, "{now} {}", UNCONFINED.es));
    if let Err(e) = logged {
        crate::err(&tr!(
            es: "jig runner: no pude anotar el aviso en runner.log: {e}\n", en: "jig runner: could not note the warning in runner.log: {e}\n"
        ));
    }
}

/// A mistake in the arguments: the usage is printed with it.
fn usage(message: impl Into<String>) -> JigError {
    JigError::invalid(message).with_details(serde_json::json!({"usage": true}))
}

pub fn run(args: &[String]) -> u8 {
    match start(args) {
        Ok(()) => 0,
        Err(e) if revoked(&e) => {
            let word = msg!(es: "Runner detenido", en: "Runner stopped").get();
            crate::err(&style::head(
                style::bad(word),
                &tr!(es: "este runner ya no está autorizado: {}", en: "this runner is no longer authorized: {}",
                    crate::term::line(&e.message)
                ),
            ));
            REVOKED
        }
        Err(e) => {
            let usage = if e.details["usage"] == true {
                format!("{}\n", USAGE.get())
            } else {
                String::new()
            };
            let word = msg!(es: "Runner detenido", en: "Runner stopped").get();
            let head = style::head(style::bad(word), &crate::term::line(&e.message));
            crate::err(&format!("{head}{usage}"));
            1
        }
    }
}

fn start(args: &[String]) -> Result<()> {
    let logging_in = args.first().is_some_and(|a| a == "login");
    let mut url = None;
    let mut token_file = None;
    let mut ca_file = None;
    let mut connect = None;
    let mut dir = None;
    let mut issuer = None;
    let mut name = None;
    let mut limits = Limits::default();
    let mut once = false;
    let mut rest = args.iter().skip(usize::from(logging_in));
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .cloned()
                .ok_or_else(|| usage(tr!(es: "{arg} necesita un valor", en: "{arg} needs a value")))
        };
        match arg.as_str() {
            "--token-file" => token_file = Some(PathBuf::from(value()?)),
            "--ca" => ca_file = Some(PathBuf::from(value()?)),
            "--connect" => connect = Some(value()?),
            "--dir" => dir = Some(PathBuf::from(value()?)),
            "--issuer" => issuer = Some(value()?),
            "--name" => name = Some(value()?),
            "--label" => limits.labels.push(value()?),
            "--project" => limits.projects.push(value()?),
            "--allow-env" => limits.allow_env.push(value()?),
            "--cpus" => {
                limits.cpus = Some(value()?.parse().map_err(|_| {
                    JigError::invalid(
                        msg!(es: "--cpus es un número", en: "--cpus is a number").get(),
                    )
                })?);
            }
            "--once" => once = true,
            "--tasks" => limits.tasks = true,
            "--secrets" => limits.secrets = true,
            "--tasks-unconfined" => limits.tasks_unconfined = true,
            "--allow-local-outbox" => limits.local_outbox = true,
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
    limits.check()?;
    let dir = match dir {
        Some(dir) => dir,
        None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| {
            JigError::invalid(msg!(es: "falta HOME", en: "HOME is not set").get())
        })?)
        .join(".jig")
        .join("runner"),
    };
    let key = Key::load_or_create(&dir.join("key"))?;
    if url.as_deref() == Some("key") {
        println!("{}", key.thumbprint());
        return Ok(());
    }
    if logging_in {
        let server =
            url.ok_or_else(|| usage(msg!(es: "faltan argumentos", en: "missing arguments").get()))?;
        let request = LoginRequest {
            server,
            issuer,
            ca_file: ca_file.clone(),
            machine_name: name.unwrap_or_else(machine_name),
            client_id: RUNNER_CLIENT_ID.into(),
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
        let word = msg!(es: "Máquina aprobada", en: "Machine approved").get();
        crate::out(&(style::head(style::good(word), "") + &style::next("jig runner")));
        return Ok(());
    }
    if limits.tasks_unconfined {
        warn_unconfined(&dir);
    }
    let session = match token_file {
        Some(_) => None,
        None => Session::open(&dir)?,
    };
    let url = url
        .or_else(|| session.as_ref().map(|s| s.login().server.clone()))
        .ok_or_else(|| usage(msg!(es: "faltan argumentos", en: "missing arguments").get()))?;
    // A session's token is only for the server it was approved for.
    if let Some(s) = &session {
        if s.login().server != url.trim_end_matches('/') {
            return Err(JigError::invalid(tr!(
                es: "la sesión guardada es de {}: repite jig runner login para {url}", en: "the saved session belongs to {}: repeat jig runner login for {url}",
                s.login().server
            )));
        }
        ca_file = ca_file.or_else(|| s.login().ca_file.clone());
    }
    let token_file = match (token_file, &session) {
        (Some(file), _) => file,
        (None, Some(_)) => Session::token_file(&dir),
        (None, None) => {
            return Err(usage(
                msg!(es: "falta --token-file, o entra antes con jig runner login", en: "--token-file is missing, or sign in first with jig runner login").get(),
            ));
        }
    };
    let mut client = Client::new(
        Endpoint {
            url,
            connect,
            ca_file,
            token_file,
        },
        key,
    )?;
    if let Some(session) = session {
        client = client.with_session(session);
    }
    let worker = Worker {
        client,
        dir,
        limits,
    };
    worker.remove_old_layout();
    let mut failures = 0u32;
    loop {
        match worker.run_once(WAIT_MS) {
            Ok(done) => {
                failures = 0;
                if let Some(done) = done {
                    let word = tr!(es: "Trabajo @{}", en: "Job @{}", done.job.tx);
                    let word = match done.exit_code {
                        0 => style::good(&word),
                        _ => style::bad(&word),
                    };
                    crate::out(&style::head(
                        word,
                        &tr!(es: "{} {} · código {}{}", en: "{} {} · code {}{}",
                            crate::term::line(&done.job.job_id),
                            crate::term::line(&done.job.project),
                            done.exit_code,
                            if done.accepted {
                                ""
                            } else {
                                msg!(es: " (ya no se quería)", en: " (no longer wanted)").get()
                            }
                        ),
                    ));
                }
            }
            Err(e) if once || revoked(&e) => return Err(e),
            Err(e) => {
                let pause = backoff(failures, jitter());
                failures = failures.saturating_add(1);
                crate::err(&tr!(
                    es: "jig runner: {} (reintento en {} s)\n", en: "jig runner: {} (retry in {} s)\n",
                    crate::term::line(&e.message),
                    pause.as_secs().max(1)
                ));
                std::thread::sleep(pause);
            }
        }
        if once {
            return Ok(());
        }
    }
}

/// Spreads the retries of runners apart; the clock is random enough for that.
fn jitter() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| {
        u64::from(d.subsec_nanos()) ^ u64::from(std::process::id()) << 20
    })
}

pub fn machine_name() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "runner".into())
}
