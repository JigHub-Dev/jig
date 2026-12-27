#![forbid(unsafe_code)]
//! `jigd --home <dir> [--work <dir>]`: runs the jig server in the foreground.
//!
//! Tuning: `--read-timeout-ms <n>` (silent connections are closed), `--max-connections <n>` and
//! `--replan-limit <n>` (how many times a `land` is planned before it answers `Busy`) and
//! `--dash <port>` (turns the board on at `127.0.0.1:<port>`; 0 picks a free port).
//!
//! `JIG_DIE_WITH_PID=<pid>` (for test harnesses): `jigd` exits by itself when that process no longer
//! exists, so a test that is killed or times out never leaves a server behind. Unset in real use.
//!
//! Network (petition P5): off unless `<home>/jigd.toml` (or the file of `--net-config <file>`) has a `[net]`
//! table; see `docs/PROTOCOLO.md`, section "Red".

use jig_fs::os::MetadataExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

/// Ends the process when `pid` is gone (checked every second with `kill -0`).
fn die_with(pid: String) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(true);
            if !alive {
                std::process::exit(0);
            }
        }
    });
}

use jig_server::{DEFAULT_MAX_CONNECTIONS, DEFAULT_READ_TIMEOUT, Server, ServerPolicy};

struct Settings {
    home: PathBuf,
    work: PathBuf,
    read_timeout: Duration,
    max_connections: usize,
    replan_limit: Option<usize>,
    dash: Option<u16>,
    activity_max_bytes: Option<u64>,
    net_config: Option<PathBuf>,
    /// Stop after this long with nobody connected (the `jigd` `jig` starts for a server's clones).
    idle_exit: Option<Duration>,
}

fn number(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<u64, String> {
    args.next()
        .ok_or(format!("{flag} necesita un valor"))?
        .parse()
        .map_err(|_| format!("{flag} necesita un número"))
}

fn parse_args() -> Result<Settings, String> {
    let mut home: Option<PathBuf> = None;
    let mut work: Option<PathBuf> = None;
    let mut read_timeout = DEFAULT_READ_TIMEOUT;
    let mut max_connections = DEFAULT_MAX_CONNECTIONS;
    let mut replan_limit = None;
    let mut dash = None;
    let mut activity_max_bytes = None;
    let mut net_config = None;
    let mut idle_exit = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => home = Some(args.next().ok_or("--home necesita un valor")?.into()),
            "--work" => work = Some(args.next().ok_or("--work necesita un valor")?.into()),
            "--read-timeout-ms" => {
                read_timeout = Duration::from_millis(number(&mut args, "--read-timeout-ms")?);
            }
            "--max-connections" => {
                max_connections = number(&mut args, "--max-connections")? as usize;
            }
            "--replan-limit" => {
                replan_limit = Some(number(&mut args, "--replan-limit")? as usize);
            }
            "--activity-max-bytes" => {
                activity_max_bytes = Some(number(&mut args, "--activity-max-bytes")?);
            }
            "--idle-exit" => {
                idle_exit = Some(Duration::from_secs(
                    number(&mut args, "--idle-exit")?.max(1),
                ));
            }
            "--net-config" => {
                net_config = Some(args.next().ok_or("--net-config necesita un valor")?.into());
            }
            "--dash" => {
                dash = Some(
                    u16::try_from(number(&mut args, "--dash")?)
                        .map_err(|_| "--dash necesita un puerto entre 0 y 65535".to_string())?,
                );
            }
            other => return Err(format!("argumento desconocido: {other}")),
        }
    }
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home
        .or_else(|| {
            std::env::var_os("JIG_HOME")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| user_home.clone().map(|h| h.join(".jig")))
        .ok_or("no se pudo determinar JIG_HOME")?;
    let work = work
        .or_else(|| {
            std::env::var_os("JIG_WORK")
                .filter(|w| !w.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| user_home.map(|h| h.join("jig-work")))
        .ok_or("no se pudo determinar la carpeta de trabajo")?;
    Ok(Settings {
        home,
        work,
        read_timeout,
        max_connections,
        replan_limit,
        dash,
        activity_max_bytes,
        net_config,
        idle_exit,
    })
}

/// `jigd --version --json`. The version and the trunk are of letters, digits and dots.
fn version_json(version: &str, built_from: Option<&str>) -> String {
    let tx = built_from
        .and_then(|tx| tx.trim().trim_start_matches('@').parse::<u64>().ok())
        .map_or("null".to_string(), |tx| tx.to_string());
    format!("{{\"name\":\"jigd\",\"version\":\"{version}\",\"trunk_tx\":{tx}}}")
}

fn main() -> ExitCode {
    // Before any thread: the environment is only changed now.
    jig_fs::ensure_home();
    // Before any thread: what the allocator keeps of freed memory is set now or never.
    jig_fs::return_freed_memory();
    jig_fs::limit_heap_arenas();
    if std::env::args().nth(1).is_some_and(|a| a == "--version") {
        let built = option_env!("JIG_BUILD_TX")
            .map(|tx| format!(" (tronco @{})", tx.trim_start_matches('@')))
            .unwrap_or_default();
        if std::env::args().any(|a| a == "--json") {
            println!(
                "{}",
                version_json(env!("CARGO_PKG_VERSION"), option_env!("JIG_BUILD_TX"))
            );
        } else {
            println!("jigd {}{built}", env!("CARGO_PKG_VERSION"));
        }
        return ExitCode::SUCCESS;
    }
    let settings = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(2);
        }
    };
    match jig_server::load_memory(&settings.home, settings.net_config.as_deref()) {
        Ok((manifests, indexes)) => jig_server::set_memory_limits(manifests, indexes),
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    }
    let delegates = match jig_server::load_delegates(&settings.home, settings.net_config.as_deref())
    {
        Ok(d) => d,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let auto_gc = match jig_server::load_auto_gc(&settings.home, settings.net_config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let intake = match jig_server::load_intake(&settings.home, settings.net_config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let delete_backups =
        match jig_server::load_delete_backups(&settings.home, settings.net_config.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("jigd: {e}");
                return ExitCode::from(1);
            }
        };
    let host_only = match jig_server::load_host_only(&settings.home, settings.net_config.as_deref())
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    match jig_server::load_allow_landlock_only(&settings.home, settings.net_config.as_deref()) {
        Ok(allow) => {
            jig_resolver::allow_landlock_only(allow);
            // With a working bubblewrap the option changes nothing, so there is nothing to warn about.
            if allow && jig_resolver::sandbox_backend_name() == Some("landlock") {
                eprintln!("jigd: AVISO: {}", jig_resolver::LANDLOCK_ONLY_WARNING);
            }
        }
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    }
    let unconfined =
        match jig_server::load_unconfined(&settings.home, settings.net_config.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("jigd: {e}");
                return ExitCode::from(1);
            }
        };
    let widen_filter = match jig_server::load_projects_widen_filter(
        &settings.home,
        settings.net_config.as_deref(),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let trust_own_org = match jig_server::load_trust_own_org_runners(
        &settings.home,
        settings.net_config.as_deref(),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let shutdown_grace =
        match jig_server::load_shutdown_grace(&settings.home, settings.net_config.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("jigd: {e}");
                return ExitCode::from(1);
            }
        };
    if let Some(pid) = std::env::var("JIG_DIE_WITH_PID")
        .ok()
        .filter(|p| !p.is_empty())
    {
        die_with(pid);
    }
    // launchd starts a service with 256 descriptors; a server for many agents needs more. Raise the soft limit
    // as far as the system lets before anything is opened.
    if let Some(limit) = jig_fs::raise_nofile_limit() {
        eprintln!(
            "jigd: descriptores de archivo: límite {} (antes {}, tope del sistema {})",
            limit.soft,
            limit.before,
            if limit.hard == u64::MAX {
                "sin tope".to_string()
            } else {
                limit.hard.to_string()
            }
        );
    }
    if let Some(listeners) = host_only.exposed_and_off() {
        eprintln!(
            "jigd: AVISO: host_only = false y jigd es accesible desde fuera de esta máquina ({}): quien pueda entrar cambios en un proyecto con server_exec ejecuta comandos en este servidor sin aislamiento",
            listeners.join(", ")
        );
    }
    let policy = ServerPolicy {
        host_only: host_only.on(),
        projects_widen_filter: widen_filter,
        intake,
        delegates,
        trust_own_org_runners: trust_own_org,
        unconfined,
    };
    let server = match Server::open_with(&settings.home, &settings.work, policy) {
        Ok(s) => {
            let s = s
                .with_limits(settings.read_timeout, settings.max_connections)
                .with_auto_gc(auto_gc)
                .with_net_config(settings.net_config.clone())
                .with_host_only_origin(&host_only)
                .with_delete_backups(delete_backups);
            let s = match settings.activity_max_bytes {
                Some(bytes) => s.with_activity_max_bytes(bytes),
                None => s,
            };
            Arc::new(match settings.replan_limit {
                Some(limit) => s.with_replan_limit(limit),
                None => s,
            })
        }
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let listener = match server.bind() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    };
    let socket = server.socket_path();
    // `SIGTERM` lets what is being served finish; the socket is removed on the way out.
    if let Err(e) = server.drain_on_termination(shutdown_grace) {
        eprintln!("jigd: no habrá parada ordenada: {e}");
    }
    eprintln!("jigd: escuchando en {}", socket.display());
    watch_socket(&server, shutdown_grace);
    if let Some(port) = settings.dash {
        // The token is never printed: `jig dash` asks for it through the socket.
        match server.start_dash(port) {
            Ok((port, _)) => eprintln!(
                "jigd: tablero en http://127.0.0.1:{port}/ (solo esta máquina; `jig dash` lo abre con su token)"
            ),
            Err(e) => {
                eprintln!("jigd: {e}");
                return ExitCode::from(1);
            }
        }
    }
    // A bad network configuration stops the server at start: better than serving without the network
    // someone believes is on, or with a different one than they wrote.
    match jig_server::load_net_config(&settings.home, settings.net_config.as_deref()) {
        Ok(None) => {}
        Ok(Some(config)) => match server.start_net(config) {
            Ok(net) => {
                for (what, addr) in [("HTTPS", net.listen), ("HTTP (proxy)", net.listen_http)] {
                    if let Some(addr) = addr {
                        eprintln!("jigd: red {what} en {addr}");
                    }
                }
            }
            Err(e) => {
                eprintln!("jigd: {e}");
                return ExitCode::from(1);
            }
        },
        Err(e) => {
            eprintln!("jigd: {e}");
            return ExitCode::from(1);
        }
    }
    if let Some(limit) = settings.idle_exit {
        let watched = Arc::clone(&server);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(
                    (limit / 4).clamp(Duration::from_millis(250), Duration::from_secs(5)),
                );
                if watched.idle_for() >= limit {
                    // Whoever comes next finds no socket and starts another.
                    let _ = std::fs::remove_file(watched.socket_path());
                    watched.flush_activity();
                    std::process::exit(0);
                }
            }
        });
    }
    server.serve(listener);
    ExitCode::SUCCESS
}

/// A server whose socket file is gone or replaced (its directory cleaned) is alive and unreachable,
/// and holds the lock that stops another from starting: it ends what it is serving and exits with a
/// failure, so that the service or the next client starts one that listens.
fn watch_socket(server: &Arc<Server>, grace: Duration) {
    let identity = |server: &Server| {
        std::fs::symlink_metadata(server.socket_path())
            .ok()
            .map(|m| (m.dev(), m.ino()))
    };
    let bound = identity(server);
    let watched = Arc::clone(server);
    std::thread::spawn(move || {
        while bound.is_some() {
            std::thread::sleep(Duration::from_secs(2));
            // A server that is stopping removes its socket itself.
            if identity(&watched) != bound && !watched.draining() {
                eprintln!(
                    "jigd: se perdió el socket {}: termina para que arranque otro que escuche",
                    watched.socket_path().display()
                );
                watched.drain(grace);
                std::process::exit(1);
            }
        }
    });
}

#[cfg(test)]
mod version_tests {
    use super::version_json;

    #[test]
    fn the_version_as_data() {
        assert_eq!(
            version_json("1.2.3", Some("@45")),
            r#"{"name":"jigd","version":"1.2.3","trunk_tx":45}"#
        );
        assert!(version_json("1.2.3", None).ends_with(r#""trunk_tx":null}"#));
    }
}
