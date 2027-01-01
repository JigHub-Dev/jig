// lang:file
//! A `jigd` of an older release keeps running after an update and silently ignores what the newer CLI
//! sends it (a request field it does not know). The CLI asks such a `jigd` to stop, as `SIGTERM`
//! does (what is running is waited for), and the next connection starts the new one.
//!
//! Only a `jigd` that a `jig` of this person started on demand is stopped. One run by a service, by
//! hand with options of its own, or serving the network is only warned about.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::client::{Client, IDLE_EXIT_S, SERVER_FILE, jigd_path};
use crate::{err, style};

/// The longest wait for the old `jigd` to end.
const STOP_WAIT: Duration = Duration::from_secs(600);
/// The homes this process has already looked at.
static SEEN: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// The release this CLI is of. `JIG_ASSUME_BUILT_FROM` says it for builds without one (tests).
pub(crate) fn own_release() -> Option<u64> {
    std::env::var("JIG_ASSUME_BUILT_FROM")
        .ok()
        .and_then(|v| v.parse().ok())
        .or_else(crate::newcomer::built_from)
}

/// The `ping` of whoever listens, and its process id. Never starts anything.
fn ping(client: &Client) -> Option<(Value, u32)> {
    jig_fs::trusted_socket(&client.socket).ok()?;
    let stream = jig_fs::connect_socket(&client.socket).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let pid = jig_fs::peer_pid(&stream)?;
    let line = format!(
        "{}\n",
        json!({"id": "stale-ping", "op": "ping", "args": {}})
    );
    (&stream).write_all(line.as_bytes()).ok()?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply).ok()?;
    let reply: Value = serde_json::from_str(&reply).ok()?;
    (reply["ok"] == true).then(|| (reply["result"].clone(), pid))
}

/// The release of a `ping`; a `jigd` that says none is older than any that does.
pub(crate) fn release_of(ping: &Value) -> u64 {
    ping["built_from"]
        .as_str()
        .and_then(|v| v.trim().trim_start_matches('@').parse().ok())
        .unwrap_or(0)
}

/// Whether `command` (as `ps` shows it) is a `jigd` that `jig` starts on demand for `home`.
fn started_on_demand(command: &str, home: &Path, clones: bool) -> bool {
    let at = home.display();
    let Some(mut rest) = command.trim_end().strip_suffix(&format!(" --home {at}")) else {
        return false;
    };
    if clones {
        let own = format!(" --work {at}/work --idle-exit {IDLE_EXIT_S}");
        let Some(program) = rest.strip_suffix(&own) else {
            return false;
        };
        rest = program;
    }
    rest.ends_with("jigd") && !rest.contains(" --")
}

/// Why this `jigd` is not ours to stop.
fn why_not(home: &Path, pid: u32) -> Option<&'static str> {
    let served = std::fs::read_to_string(home.join("jigd.toml"))
        .is_ok_and(|t| t.lines().any(|l| l.trim_start().starts_with("[net")));
    if served {
        return Some(msg!(es: "sirve por red", en: "it serves over the network").get());
    }
    if jig_fs::has_ancestor(std::process::id(), |p| p == pid) {
        return Some(
            msg!(es: "este comando lo ejecuta él mismo", en: "this command is run by it").get(),
        );
    }
    // Windows has no `ps` and no `jig service`: what listens on this home was started by `jig`.
    if cfg!(windows) {
        return None;
    }
    let command = Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let clones = home.join(SERVER_FILE).is_file();
    (!started_on_demand(&command, home, clones))
        .then_some(msg!(es: "no lo arrancó jig: lo lleva un servicio o alguien a mano", en: "jig did not start it: a service or someone runs it by hand").get())
}

/// Stops the `jigd` of `client`'s home if it is of an older release and it is ours. Looks once per
/// process.
pub fn replace_older(client: &Client) {
    let Some(own) = own_release() else { return };
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.get_or_insert_default().insert(client.home.clone()) {
            return;
        }
    }
    if !ping(client).is_some_and(|(p, _)| release_of(&p) < own) {
        return;
    }
    // One at a time: a second `SIGTERM` would end the old one without waiting for its work.
    let Ok(lock) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(client.home.join("jigd.replace.lock"))
    else {
        return;
    };
    if !jig_fs::lock_exclusive_within(&lock, STOP_WAIT).unwrap_or(false) {
        return;
    }
    let Some((found, pid)) = ping(client) else {
        return;
    };
    let old = release_of(&found);
    if old >= own {
        return;
    }
    let named = match old {
        0 => msg!(es: "de una versión anterior", en: "from an older version")
            .get()
            .to_string(),
        n => format!("@{n}"),
    };
    let warn = |why: &str| {
        let how = crate::service::restart_hint(&client.home, pid);
        let word = msg!(es: "Aviso", en: "Warning").get();
        let said = style::head(
            style::bold(word),
            &tr!(es: "el jigd en marcha es {named} y este jig es @{own}; {why}. No se toca", en: "the running jigd is {named} and this jig is @{own}; {why}. It is left alone"),
        ) + &style::plain(
            &tr!(es: "para usar la versión nueva, reinícialo así: {how}", en: "to use the new version, restart it with: {how}"),
        );
        err(&said);
    };
    if let Some(why) = why_not(&client.home, pid) {
        return warn(why);
    }
    // A `jigd` next to this `jig` that is as old as the running one would be stopped on every command.
    let binary = std::fs::metadata(jigd_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let tried = format!("{own} {old} {binary}");
    let marker = client.home.join("jigd.replaced");
    if std::fs::read_to_string(&marker).is_ok_and(|t| t == tried) {
        return warn(msg!(es: "el jigd que hay para arrancar es igual de viejo", en: "the jigd there is to start is just as old").get());
    }
    let word = msg!(es: "Actualizando", en: "Updating").get();
    err(&style::head(
        style::good(word),
        &tr!(es: "sustituyo el jigd {named} por el de @{own} (espero a lo que esté haciendo)", en: "replacing jigd {named} with the one of @{own} (waiting for what it is doing)"),
    ));
    if !jig_fs::terminate(pid) {
        return warn(
            msg!(es: "no se le pudo pedir que pare", en: "could not ask it to stop").get(),
        );
    }
    let started = Instant::now();
    while jig_fs::process_alive(pid) && jig_fs::connect_socket(&client.socket).is_ok() {
        if started.elapsed() > STOP_WAIT {
            return warn(msg!(es: "no ha parado todavía", en: "it has not stopped yet").get());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::write(marker, tried);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_jigd_started_on_demand_is_ours_to_stop() {
        let home = Path::new("/h/My Home/.jig");
        let own = |c: &str, clones| started_on_demand(c, home, clones);
        assert!(own("/x/bin/jigd --home /h/My Home/.jig", false));
        assert!(own(
            &format!(
                "/x/jigd --work /h/My Home/.jig/work --idle-exit {IDLE_EXIT_S} --home /h/My Home/.jig"
            ),
            true
        ));
        // A service, a person with options, another home.
        assert!(!own("/x/jigd --home /h/My Home/.jig --work /h/w", false));
        assert!(!own("/x/jigd --work /h/w --home /h/My Home/.jig", false));
        assert!(!own("/x/jigd --dash 80 --home /h/My Home/.jig", false));
        assert!(!own("/x/jigd --home /h/My Home/.jig-otro", false));
    }
}
