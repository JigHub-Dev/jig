//! `health`: the answer of `jig health` and of the board's `/healthz` (phase 1, operation).
//!
//! The server describes itself (version, build, uptime), every project (tip, queue of `land`s, last
//! `@verde` and `@verde-completo` with their age, verification pending, open incident), the disk
//! under the home and the size of the stores, and judges: `status` is `ok`, `warn` or `crit`, with the
//! list of `problems` that made it so. A project that failed to open is critical: the server is up but
//! cannot serve it.

// lang:file

use jig_types::{msg, tr};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use jig_types::{Hash, JigError};
use serde_json::{Value, json};

use super::Server;
use crate::util::{Args, Result, lock, now_ms};
use crate::verify::Mode;

/// Share of a cap on what one identity owns that is already worth a warning, in percent.
const CAP_WARN_PCT: u64 = 80;
/// Disk usage at which the status is `warn`, in percent.
const DISK_WARN_PCT: u64 = 90;
/// Disk usage at which the status is `crit`.
const DISK_CRIT_PCT: u64 = 97;
/// Free bytes under which the status is `crit` whatever the percentage says.
const FREE_CRIT_BYTES: u64 = 256 << 20;
/// A `land` that has waited this long in the queue is a problem (seconds).
const QUEUE_WARN_S: u64 = 300;
/// With the verifier in `idle` or `continuous`, a tip this old with nothing verified is a problem.
const VERIFY_LAG_S: u64 = 1800;
/// How long the disk and size measurements are reused.
const MEASURE_TTL: Duration = Duration::from_secs(30);

static MEASURED: Mutex<Option<(Instant, std::path::PathBuf, Value)>> = Mutex::new(None);

/// The BLAKE3 of the running binary, shortened; computed once.
pub(super) fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::env::current_exe()
            .and_then(std::fs::read)
            .map(|bytes| Hash::of(&bytes).to_hex()[..16].to_string())
            .unwrap_or_else(|_| "desconocido".into())
    })
}

/// Free and total bytes of the volume holding `path` (`df -Pk`, the same on macOS and Linux).
pub(super) fn disk(path: &Path) -> Value {
    let out = Command::new("df")
        .args(["-Pk"])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success());
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let line = text.as_deref().and_then(|t| t.lines().nth(1));
    let cols: Vec<&str> = line
        .map(|l| l.split_whitespace().collect())
        .unwrap_or_default();
    let get = |i: usize| cols.get(i).and_then(|c| c.parse::<u64>().ok());
    match (get(1), get(2), get(3)) {
        (Some(total), Some(used), Some(avail)) => {
            let denom = (used + avail).max(1);
            json!({
                "total_bytes": total * 1024,
                "free_bytes": avail * 1024,
                "used_pct": (used * 100).div_ceil(denom).min(100),
            })
        }
        _ => Value::Null,
    }
}

/// Bytes of every file under `dir` (symbolic links are not followed).
fn tree_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

fn age_s(then_ms: u64, now: u64) -> u64 {
    now.saturating_sub(then_ms) / 1000
}

impl Server {
    /// Says, before `[net.limits]` refuses anything, which identity is near what it may own.
    fn cap_warnings(&self, problems: &mut Vec<(&'static str, String)>) -> Result<()> {
        let Some(limits) = self.net_limits.get() else {
            return Ok(());
        };
        if self.hosts_only() && limits.exempt.is_empty() {
            problems.push((
                "warn",
                tr!(es: "este servidor solo aloja y no tiene ningún [[net.limits.identity]]: la identidad de la web contará como una persona ({} proyectos, {} GiB, un solo presupuesto de lecturas); añade su entrada en jigd.toml", en: "this server only hosts and has no [[net.limits.identity]]: the web identity will count as one person ({} projects, {} GiB, a single read budget); add its entry in jigd.toml",
                    limits.projects_per_identity, limits.projects_quota_gb
                ),
            ));
        }
        self.entry_warnings(limits, problems);
        type Held = (u64, u64, std::collections::BTreeSet<String>);
        let mut owned = std::collections::BTreeMap::<(String, String), Held>::new();
        for project in self.all_projects() {
            let Some(owner) = crate::project::owner_of(project.store.root_dir())? else {
                continue;
            };
            // Made on this machine, or from before the issuer was recorded: no cap counts those.
            let Some(issuer) = owner.issuer else {
                continue;
            };
            let held = owned.entry((issuer, owner.sub)).or_default();
            held.0 += 1;
            held.1 = held.1.saturating_add(project.quota_bytes()?.unwrap_or(0));
            held.2.extend(owner.client);
        }
        for ((issuer, owner), (projects, bytes, clients)) in owned {
            let labels: Vec<&String> = (self.net_issuers.get().into_iter().flatten())
                .filter(|(_, iss)| *iss == issuer)
                .map(|(label, _)| label)
                .collect();
            let default = (limits.projects_per_identity, limits.projects_quota_gb);
            // What a request of each client it was seen with is held to, with the same match as the
            // exception itself; the one that refuses first counts.
            let caps = clients.iter().map(|client| {
                (labels.iter())
                    .find_map(|label| limits.exempt_of(label, Some(client), &owner))
                    .map_or(default, |e| (e.projects_per_identity, e.projects_quota_gb))
            });
            let (most, gb) = caps
                .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
                .unwrap_or(default);
            let unchecked = clients.is_empty()
                && (limits.exempt.iter())
                    .any(|e| e.sub == owner && e.issuers.iter().any(|i| labels.contains(&i)));
            let near = |used: u64, most: u64| {
                u128::from(used) * 100 > u128::from(most) * u128::from(CAP_WARN_PCT)
            };
            if near(projects, most) || near(bytes, gb.saturating_mul(1 << 30)) {
                let label = labels
                    .first()
                    .map_or_else(String::new, |l| format!(", {l}"));
                let unchecked = if unchecked {
                    msg!(es: "; hay una entrada para este sub: entrada sin comprobar (sus proyectos no guardan el client_id)", en: "; there is an entry for this sub: unchecked entry (its projects do not keep the client_id)").get()
                } else {
                    ""
                };
                problems.push((
                    "warn",
                    tr!(es: "la identidad {owner} (emisor {issuer}{label}) se acerca a su tope: {projects} proyectos de {} y {} GiB de cuota de {}; si no tiene all:admin, sube el tope en jigd.toml con [[net.limits.identity]] issuer = \"{issuer}\", client_id = \"<client_id>\", sub = \"{owner}\", projects_per_identity = <n>, projects_quota_gb = <n>{unchecked}", en: "identity {owner} (issuer {issuer}{label}) is close to its limit: {projects} projects of {} and {} GiB of quota of {}; if it lacks all:admin, raise the limit in jigd.toml with [[net.limits.identity]] issuer = \"{issuer}\", client_id = \"<client_id>\", sub = \"{owner}\", projects_per_identity = <n>, projects_quota_gb = <n>{unchecked}",
                        most,
                        bytes >> 30,
                        gb
                    ),
                ));
            }
        }
        Ok(())
    }

    /// An exception nobody has matched while requests resembling it arrive is probably mistyped.
    fn entry_warnings(
        &self,
        limits: &crate::net::Limits,
        problems: &mut Vec<(&'static str, String)>,
    ) {
        let seen = lock(&self.net_seen);
        for (e, seen) in limits.exempt.iter().zip(seen.iter()) {
            if seen.matched || seen.near.is_empty() {
                continue;
            }
            let issuer = (self.net_issuers.get().into_iter().flatten())
                .find(|(label, _)| e.issuers.contains(label))
                .map_or("", |(_, iss)| iss);
            let near: Vec<String> = (seen.near.iter())
                .map(|(field, value)| tr!(es: "{field} distinto (visto {value:?})", en: "different {field} (seen {value:?})"))
                .collect();
            problems.push((
                "warn",
                tr!(es: "[[net.limits.identity]] issuer = {issuer:?}, client_id = {:?}, sub = {:?} no ha coincidido con ninguna petición desde el arranque, y llegaron con {}", en: "[[net.limits.identity]] issuer = {issuer:?}, client_id = {:?}, sub = {:?} has matched no request since startup, and requests arrived with {}",
                    e.client_id,
                    e.sub,
                    near.join(", ")
                ),
            ));
        }
    }

    /// The build id of the running binary (a hash of it).
    pub(crate) fn build(&self) -> &'static str {
        build_id()
    }

    /// The `health` operation. Optional arguments: `backup_dir` (a destination of `jig backup`) and
    /// `max_backup_age_s` (default 36 hours) add the freshness of the last backup to the judgement.
    pub(super) fn health(&self, args: &Args<'_>) -> Result<Value> {
        let now = now_ms();
        let mut problems: Vec<(&'static str, String)> = Vec::new();
        // A project says whether it opens by being opened.
        self.open_all();

        if let Some(warning) = self
            .dpop_clock
            .get()
            .and_then(|notice| crate::net::dpop::clock_warning(notice, Instant::now()))
        {
            problems.push(("warn", warning));
        }

        // Descriptors: a server that runs out of them refuses every call, so say it before it does.
        let (open_files, nofile_soft) = (jig_fs::open_files(), jig_fs::nofile_soft());
        if let (Some(open), Some(soft)) = (open_files, nofile_soft)
            && open.saturating_mul(10) >= soft.saturating_mul(8)
        {
            problems.push((
                "warn",
                tr!(es: "jigd tiene {open} de {soft} descriptores de archivo abiertos", en: "jigd has {open} of {soft} file descriptors open"),
            ));
        }
        if jig_fs::is_root() {
            problems.push((
                "warn",
                msg!(es: "jigd corre como root: el aislamiento del resolutor y del reparador supone que no", en: "jigd runs as root: the isolation of the resolver and the repairer assumes it does not").get()
                    .to_string(),
            ));
        }
        for project in self.all_instances() {
            let Ok(cfg) = project.cfg_cached() else {
                continue;
            };
            let resolver = &cfg.resolver;
            let repair = &cfg.repair;
            let ports = crate::project_exec::listening_ports();
            for (name, enabled, sandbox, mark, network) in [
                (
                    "resolutor",
                    resolver.enabled(),
                    project.agent_sandbox(resolver.sandbox()),
                    resolver.process_mark(),
                    resolver.network(),
                ),
                (
                    "reparador",
                    repair.enabled(),
                    project.agent_sandbox(repair.sandbox(resolver)),
                    repair.process_mark(resolver),
                    repair.network(resolver),
                ),
            ] {
                if let Some(lost) =
                    crate::settings::isolation_warning(sandbox, mark, network, &ports)
                        .filter(|_| enabled)
                {
                    problems.push(("warn", tr!(es: "{name} de {}: {lost}", en: "{name} of {}: {lost}", project.base_name())));
                }
            }
            // `jig repair @N --once` runs the repairer of a project that has it turned off.
            for (name, reachable, sandbox, command, passthrough) in [
                (
                    "resolutor",
                    resolver.enabled(),
                    project.agent_sandbox(resolver.sandbox()),
                    resolver.command.clone(),
                    resolver.env_passthrough.clone(),
                ),
                (
                    "reparador",
                    true,
                    project.agent_sandbox(repair.sandbox(resolver)),
                    repair.command(resolver),
                    repair.env_passthrough(resolver),
                ),
            ] {
                if let Some(command) =
                    command.filter(|_| reachable && sandbox && project.runs_commands())
                    && let Some(warning) = crate::claude_tmpdir::warning(&command, &passthrough)
                {
                    problems.push((
                        "warn",
                        tr!(es: "{name} de {}: {warning}", en: "{name} of {}: {warning}", project.base_name()),
                    ));
                }
            }
        }
        for hint in self.runner_group_warnings() {
            problems.push(("warn", hint));
        }
        let open_cuts = self.cuts.open_count();

        let measured = {
            let mut cache = lock(&MEASURED);
            match cache.as_ref() {
                Some((at, home, value)) if *home == self.home && at.elapsed() < MEASURE_TTL => {
                    value.clone()
                }
                _ => {
                    let value = json!({
                        "disk": disk(&self.home),
                        "store_bytes": tree_bytes(&self.home.join("projects")),
                    });
                    *cache = Some((Instant::now(), self.home.clone(), value.clone()));
                    value
                }
            }
        };
        let disk = measured["disk"].clone();
        if let (Some(used), Some(free)) = (disk["used_pct"].as_u64(), disk["free_bytes"].as_u64()) {
            if used >= DISK_CRIT_PCT || free < FREE_CRIT_BYTES {
                problems.push((
                    "crit",
                    tr!(es: "el disco del hogar está al {used} % (quedan {} MiB)", en: "the home disk is {used} % full ({} MiB left)",
                        free >> 20
                    ),
                ));
            } else if used >= DISK_WARN_PCT {
                problems.push(("warn", tr!(es: "el disco del hogar está al {used} %", en: "the home disk is {used} % full")));
            }
        }

        let mut projects = Vec::new();
        for project in self.all_instances() {
            // One row per trunk: a project with several says each one, with the trunk as a column (P1).
            let label = if project.trunk() == jig_types::trunk::PRINCIPAL {
                project.base_name().to_string()
            } else {
                format!("{}/{}", project.base_name(), project.trunk())
            };
            for (folder, at) in project.set_aside_cards() {
                let what = project.lost_card_warning(&folder, at);
                problems.push(("warn", format!("{label}: {what}")));
            }
            let tip = project.store.tip().0;
            let tip_time = project
                .store
                .record_head(jig_types::TxId(tip))
                .map(|r| r.time_unix_ms)
                .ok();
            let (waiting, running, oldest_ms) = project.batcher.depth();
            if oldest_ms / 1000 >= QUEUE_WARN_S {
                problems.push((
                    "warn",
                    tr!(es: "{}: un land lleva {} s esperando en la cola", en: "{}: a land has been waiting in the queue for {} s",
                        label,
                        oldest_ms / 1000
                    ),
                ));
            }
            let mode = project
                .cfg_cached()
                .ok()
                .and_then(|c| c.verify.mode_resolved());
            let (green, green_full, incident, unverified, unfull) = project.vstate(|s| {
                (
                    s.green.clone(),
                    s.green_full.clone(),
                    s.incident.clone(),
                    s.green.as_ref().map_or(tip, |g| tip.saturating_sub(g.tx)),
                    s.green_full
                        .as_ref()
                        .map_or(tip, |g| tip.saturating_sub(g.tx)),
                )
            });
            let verifying = lock(&project.ext.verify.running).as_ref().map(|r| r.phase);
            let marker = |g: &Option<crate::verify::state::Green>| {
                g.as_ref()
                    .map(|g| json!({"tx": g.tx, "age_s": age_s(g.time_ms, now), "scope": g.scope, "kind": g.kind,
                        "not_run": g.not_run, "previous_rules": g.previous_rules}))
            };
            if let Some(b) = project.vstate(|s| s.blocked.clone()) {
                problems.push((
                    "warn",
                    tr!(es: "{label}: sin verde en @{}: {}", en: "{label}: no green at @{}: {}", b.tip, b.why),
                ));
            }
            for a in project.unverified_acceptances() {
                problems.push((
                    "warn",
                    tr!(es: "{label}: las reglas de @{} se aceptaron sin persona verificada: {}", en: "{label}: the rules of @{} were accepted without a verified person: {}",
                        a.tx, a.reason
                    ),
                ));
            }
            for (what, why) in project.green_gaps() {
                problems.push(("warn", format!("{label}: {what}: {why}")));
            }
            if let Err(e) = project.cfg_cached().and_then(|c| c.verify.removed_keys()) {
                problems.push(("warn", format!("{label}: {}", e.message)));
            }
            if let Ok(cfg) = project.cfg_cached() {
                let level = project.effective_rules(&cfg.rules()).green;
                if let Some(why) = cfg.verify.ignored_full_every(level) {
                    problems.push(("warn", format!("{label}: {why}")));
                }
            }
            for held in project.held_view(&project.vstate(Clone::clone)) {
                let of = &held["tx"];
                let what = if held["still_red"] == true {
                    tr!(es: "@{of} retenido: las pruebas siguen rojas por @{of}; una rotura nueva quedaría tapada", en: "@{of} held: the tests are still red because of @{of}; a new break would be hidden"
                    )
                } else {
                    tr!(es: "@{of} bajo sospecha sin confirmar: decide una persona", en: "@{of} under unconfirmed suspicion: a person decides")
                };
                problems.push((
                    "warn",
                    tr!(es: "{label}: {what} (jig revert @{of}, o entra un arreglo)", en: "{label}: {what} (jig revert @{of}, or land a fix)"),
                ));
            }
            if let Some(i) = &incident {
                problems.push((
                    "warn",
                    tr!(es: "{}: incidente abierto del verificador desde {} s ({})", en: "{}: verifier incident open for {} s ({})",
                        label,
                        age_s(i.opened_ms, now),
                        i.summary
                    ),
                ));
            }
            if matches!(mode, Some(Mode::Idle | Mode::Continuous))
                && unverified > 0
                && verifying.is_none()
                && tip_time.is_some_and(|t| age_s(t, now) >= VERIFY_LAG_S)
            {
                problems.push((
                    "warn",
                    tr!(es: "{}: {unverified} cambio(s) sin verificar y el verificador no corre", en: "{}: {unverified} unverified change(s) and the verifier is not running",
                        label
                    ),
                ));
            }
            projects.push(json!({
                "name": label,
                "tip": tip,
                "tip_age_s": tip_time.map(|t| age_s(t, now)),
                "queue": {"waiting": waiting, "running": running, "oldest_wait_ms": oldest_ms},
                "verify": {
                    "mode": mode.map_or("off", Mode::name),
                    "green": marker(&green),
                    "green_full": marker(&green_full),
                    "unverified": unverified,
                    "unfull": unfull,
                    "running": verifying,
                    "incident": incident.as_ref().map(|i| json!({
                        "id": i.id, "age_s": age_s(i.opened_ms, now), "summary": i.summary,
                    })),
                },
            }));
        }
        projects.sort_by(|a, b| {
            let key = |v: &Value| {
                (
                    v["name"].as_str().map(str::to_string),
                    v["trunk"].as_str() != Some(jig_types::trunk::PRINCIPAL),
                    v["trunk"].as_str().map(str::to_string),
                )
            };
            key(a).cmp(&key(b))
        });

        // A project without a readable `server_exec` runs nothing here (D79); one set to `false` was
        // decided by somebody and is no problem.
        if !self.hosts_only() {
            let mut review = Vec::new();
            for project in self.all_instances() {
                if project.trunk() != jig_types::trunk::PRINCIPAL {
                    continue;
                }
                let (name, dir) = (project.base_name(), project.store.root_dir());
                if jig_store::read_server_exec(dir).is_none() {
                    problems.push((
                        "warn",
                        tr!(es: "{name}: no se sabe si este servidor puede ejecutar sus comandos (server_exec falta o no se lee) y no los ejecuta; para permitirlo: jig project server-exec {name} on", en: "{name}: it is unknown whether this server may run its commands (server_exec is missing or unreadable), so it does not run them; to allow it: jig project server-exec {name} on"
                        ),
                    ));
                } else if jig_store::server_exec_needs_review(dir) {
                    review.push(name.to_string());
                }
            }
            if !review.is_empty() {
                review.sort();
                problems.push((
                    "warn",
                    tr!(es: "quedaron permitidos sin que conste que se crearan en esta máquina (por red, copias o anteriores al registro de quién crea): {}; revisa cada uno con jig project server-exec <p> on|off", en: "left allowed with no record that they were created on this machine (over the network, copies, or older than the record of who creates): {}; review each with jig project server-exec <p> on|off",
                        review.join(", ")
                    ),
                ));
            }
        }

        self.cap_warnings(&mut problems)?;

        let broken: Vec<Value> = lock(&self.broken)
            .iter()
            .map(|(name, e)| {
                problems.push((
                    "crit",
                    tr!(es: "el proyecto {name} no abrió ({}): {}", en: "project {name} did not open ({}): {}", e.code, e.message),
                ));
                let said = json!({"name": name, "code": e.code, "message": e.message});
                crate::server::kept_error(said, e)
            })
            .collect();

        let backups = match args.opt_str("backup_dir")? {
            Some(dir) => {
                let max_age = args.opt_u64("max_backup_age_s")?.unwrap_or(36 * 3600);
                let list = jig_store::list_backups(Path::new(dir))
                    .map_err(|e| JigError::invalid(format!("backup_dir: {}", e.message)))?;
                Some(match list.last() {
                    None => {
                        problems.push(("warn", tr!(es: "no hay respaldos en {dir}", en: "there are no backups in {dir}")));
                        json!({"dir": dir, "count": 0, "latest": null})
                    }
                    Some((name, m)) => {
                        let age = age_s(m.created_unix_ms, now);
                        if age > max_age {
                            problems.push((
                                "warn",
                                tr!(es: "el último respaldo ({name}) tiene {} h", en: "the latest backup ({name}) is {} h old", age / 3600),
                            ));
                        }
                        json!({
                            "dir": dir,
                            "count": list.len(),
                            "latest": {
                                "name": name,
                                "age_s": age,
                                "projects": m.projects.iter().map(|p| json!({"name": p.name, "tip": p.tip})).collect::<Vec<_>>(),
                            },
                            "max_age_s": max_age,
                        })
                    }
                })
            }
            None => None,
        };

        let status = if problems.iter().any(|(l, _)| *l == "crit") {
            "crit"
        } else if problems.is_empty() {
            "ok"
        } else {
            "warn"
        };
        Ok(json!({
            "status": status,
            "problems": problems.iter().map(|(l, t)| json!({"level": l, "text": t})).collect::<Vec<_>>(),
            "server": {
                "pid": std::process::id(),
                "version": env!("CARGO_PKG_VERSION"),
                "build": build_id(),
                "started_ms": self.started_ms,
                "uptime_s": age_s(self.started_ms, now),
                "home": self.home,
                "connections": self.connections.load(std::sync::atomic::Ordering::Relaxed),
                "max_connections": self.connection_cap(),
                "open_files": open_files,
                "nofile_soft": nofile_soft,
                "open_cuts": open_cuts,
                "host_only": self.hosts_only(),
                "host_only_why": self.host_only_why,
            },
            "projects": projects,
            "broken": broken,
            "disk": disk,
            "store_bytes": measured["store_bytes"],
            "backups": backups,
        }))
    }
}
