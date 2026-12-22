//! The data of the board: one JSON object built from the server's operations, its activity log and
//! the machine (contract F5 §2.4). Every panel is computed on its own and degrades to "no data".

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::Backend;

/// Records the trunk panel reads (counts per hour and the recent changes).
const LOG_RECORDS: u64 = 500;
/// Recent changes shown.
const CHANGES_SHOWN: usize = 25;
/// How much of the end of the activity log is read.
const ACTIVITY_TAIL: u64 = 4 * 1024 * 1024;
/// Conflicts shown.
const CONFLICTS_SHOWN: usize = 15;
/// Batches shown.
const BATCHES_SHOWN: usize = 10;
/// Two changes entered this close together came in one batch.
const BATCH_GAP_MS: u64 = 2000;
/// A busy folder with no jig command for this long is flagged.
const IDLE_FOLDER_MS: u64 = 3 * 3600 * 1000;
/// A server command running this long is flagged.
const STUCK_COMMAND_MS: u64 = 20 * 60 * 1000;
/// A pending approval this old is flagged.
const STALE_APPROVAL_MS: u64 = 24 * 3600 * 1000;
/// A backup this old is flagged.
const OLD_BACKUP_MS: u64 = 48 * 3600 * 1000;
/// Paths listed per folder.
const PATHS_SHOWN: usize = 12;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `bytes` random bytes from the operating system, as hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_err()
    {
        // Without a system source nothing safe can be made: a value that is never equal to a real one.
        return "0".repeat(bytes * 2);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether a path looks like it holds a secret (the board shows such paths but flags them).
pub fn secret_like(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || (lower.starts_with(".env.") && lower != ".env.example") {
        return true;
    }
    if [".pem", ".key", ".p12", ".pfx", ".keystore"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    if [
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        ".npmrc",
        ".netrc",
        ".pgpass",
    ]
    .contains(&lower.as_str())
    {
        return true;
    }
    lower == "credentials" && path.split('/').any(|c| c == ".aws")
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn num(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Whether a record of the log is a land (its `kind` is `{"type": "land"}`).
fn is_land(record: &Value) -> bool {
    let kind = record.get("kind");
    kind.and_then(|k| k.get("type").or(Some(k)))
        .and_then(Value::as_str)
        == Some("land")
}

fn array<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// Builds the whole state for `project` (the first one when `None`).
pub fn build_state(backend: &dyn Backend, project: Option<&str>) -> Value {
    let now = now_ms();
    let (pid, started) = backend.server_info();
    let projects: Vec<String> = backend
        .call("projects", json!({}))
        .ok()
        .map(|r| {
            array(&r, "projects")
                .iter()
                .filter_map(|p| p.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let server = json!({
        "pid": pid,
        "started_ms": started,
        "uptime_s": now.saturating_sub(started) / 1000,
    });
    let chosen = match project.filter(|p| !p.is_empty()) {
        Some(p) if projects.iter().any(|n| n == p) => p.to_string(),
        Some(p) => {
            return json!({
                "ok": false,
                "error": {"code": "NotFound", "message": format!("el proyecto {p} no existe")},
                "now_ms": now, "server": server, "projects": projects,
            });
        }
        None => match projects.first() {
            Some(p) => p.clone(),
            None => {
                return json!({
                    "ok": true, "now_ms": now, "server": server, "projects": projects,
                    "project": null, "health": health(backend, &[], now),
                    "warnings": [],
                });
            }
        },
    };
    let log = backend
        .call("log", json!({"project": chosen, "limit": LOG_RECORDS}))
        .unwrap_or(Value::Null);
    let records: Vec<Value> = array(&log, "records").to_vec();
    let folders_reply = backend
        .call("folders", json!({"project": chosen}))
        .unwrap_or(Value::Null);
    let folders: Vec<Value> = array(&folders_reply, "folders").to_vec();
    let approvals = backend
        .call("approvals", json!({"project": chosen, "limit": 60}))
        .unwrap_or(Value::Null);
    let approval_list: Vec<Value> = array(&approvals, "approvals").to_vec();
    let activity = read_activity(backend.home(), &chosen);
    // The real sources of F3 and F4 (not inferences from the log): the verifier's panel and what the
    // resolver has spent.
    let verify = backend
        .call("verify_status", json!({"project": chosen}))
        .ok();
    let resolver_status = backend
        .call("resolver_status", json!({"project": chosen}))
        .ok();

    let busy: Vec<Value> = folders
        .iter()
        .filter(|f| text(f, "state") == "busy")
        .map(|f| folder_row(f, now))
        .collect();
    let mut warnings = Vec::new();
    for f in &busy {
        if num(f, "idle_s") * 1000 >= IDLE_FOLDER_MS {
            warnings.push(json!({
                "kind": "idle_folder",
                "text": format!(
                    "La carpeta {} ({}) lleva {} sin ninguna orden de jig.",
                    text(f, "folder"), text(f, "task"), human_span(num(f, "idle_s"))
                ),
            }));
        }
    }
    warnings.extend(stuck_commands(&folders, now));
    let pending: Vec<Value> = approval_list
        .iter()
        .filter(|a| text(a, "state") == "pending")
        .cloned()
        .collect();
    for a in &pending {
        if now.saturating_sub(num(a, "created_unix_ms")) >= STALE_APPROVAL_MS {
            warnings.push(json!({
                "kind": "stale_approval",
                "text": format!(
                    "El cambio {} espera una decisión desde hace {}.",
                    text(a, "id"), human_span(now.saturating_sub(num(a, "created_unix_ms")) / 1000)
                ),
            }));
        }
    }
    // Review concerns nobody closed yet (contract F6 §2.4): text an agent wrote, shown as plain text.
    if let Ok(open) = backend.call("concerns", json!({"project": chosen})) {
        for c in array(&open, "concerns") {
            let person = &c["person"];
            let person = person["name"].as_str().map(|name| {
                let by = text(c, "by");
                let by_an_agent =
                    !person["act"].is_null() || (person["id"].as_str() != Some(by) && name != by);
                format!(
                    "{} [emisor: {}]: {name}",
                    if by_an_agent {
                        "en nombre de"
                    } else {
                        "persona"
                    },
                    person["issuer"].as_str().unwrap_or("local")
                )
            });
            warnings.push(json!({
                "kind": "review_concern",
                "person": person,
                "tx": num(c, "tx"),
                "text": format!(
                    "Nota de revisión abierta {} sobre @{} (de {}): {}",
                    text(c, "id"), num(c, "tx"), text(c, "by"), text(c, "text")
                ),
            }));
        }
    }
    let health = health(backend, &folders, now);
    warnings.extend(health_warnings(&health, now));
    let recent: Vec<Value> = approval_list
        .iter()
        .filter(|a| text(a, "state") != "pending")
        .take(10)
        .cloned()
        .collect();
    json!({
        "ok": true,
        "now_ms": now,
        "server": server,
        "projects": projects,
        "project": chosen,
        "trunk": trunk(&log, &records, now),
        "folders": busy,
        "folders_free": folders.iter().filter(|f| text(f, "state") == "free").count(),
        "folders_total": folders.len(),
        "changes": changes(&records, &activity),
        "conflicts": conflicts(&activity, &records, &folders),
        "hot": hot_zones(&folders),
        "approvals": {"pending": pending, "recent": recent},
        "health": health,
        "warnings": warnings,
        "batches": batches(&records, &activity),
        "resolver": resolver(&activity, resolver_status.as_ref()),
        "verify": verify_panel(verify.as_ref()),
    })
}

fn human_span(seconds: u64) -> String {
    match seconds {
        0..=89 => format!("{seconds} s"),
        90..=5399 => format!("{} min", (seconds + 30) / 60),
        5400..=172_799 => format!("{} h", (seconds + 1800) / 3600),
        _ => format!("{} días", (seconds + 43_200) / 86_400),
    }
}

fn folder_row(f: &Value, now: u64) -> Value {
    let since = num(f, "busy_since_ms");
    let last = num(f, "last_photo_ms").max(since);
    let paths: Vec<&str> = array(f, "paths")
        .iter()
        .filter_map(Value::as_str)
        .take(PATHS_SHOWN)
        .collect();
    json!({
        "folder": text(f, "folder"),
        "task": text(f, "task"),
        "agent": f.get("agent").cloned().unwrap_or(Value::Null),
        "model": f.get("model").cloned().unwrap_or(Value::Null),
        "since_ms": since,
        "idle_s": now.saturating_sub(last) / 1000,
        "draft_total": num(f, "draft_total"),
        "paths": paths.iter().map(|p| json!({"path": p, "secret_like": secret_like(p)})).collect::<Vec<_>>(),
    })
}

fn local_offset_s() -> i64 {
    let out = Command::new("date")
        .arg("+%z")
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    let z = out.trim();
    if z.len() != 5 {
        return 0;
    }
    let sign = if z.starts_with('-') { -1 } else { 1 };
    let hours: i64 = z[1..3].parse().unwrap_or(0);
    let minutes: i64 = z[3..5].parse().unwrap_or(0);
    sign * (hours * 3600 + minutes * 60)
}

fn trunk(log: &Value, records: &[Value], now: u64) -> Value {
    let tip = num(log, "tip");
    let offset = local_offset_s();
    let now_s = (now / 1000) as i64;
    let midnight_ms = ((now_s + offset).div_euclid(86_400) * 86_400 - offset).max(0) as u64 * 1000;
    let lands: Vec<&Value> = records.iter().filter(|r| is_land(r)).collect();
    let mut per_hour = vec![0u64; 24];
    let mut today = 0u64;
    let mut last_hour = 0u64;
    for r in &lands {
        let t = num(r, "time_unix_ms");
        let age = now.saturating_sub(t);
        if age < 24 * 3600 * 1000 {
            let bucket = (age / 3_600_000) as usize;
            per_hour[23 - bucket.min(23)] += 1;
        }
        if age < 3_600_000 {
            last_hour += 1;
        }
        if t >= midnight_ms {
            today += 1;
        }
    }
    let oldest_read = records.last().map(|r| num(r, "time_unix_ms")).unwrap_or(0);
    let last = records.first().map(|r| {
        json!({
            "tx": num(r, "tx"), "time": num(r, "time_unix_ms"),
            "motive": text(r, "motive"), "agent": text(r, "agent"),
        })
    });
    json!({
        "tip": tip,
        "last": last,
        "today": today,
        "today_capped": records.len() as u64 >= LOG_RECORDS && oldest_read >= midnight_ms,
        "last_hour": last_hour,
        "per_hour": per_hour,
    })
}

fn changes(records: &[Value], activity: &[Value]) -> Value {
    let lands: Vec<&Value> = activity
        .iter()
        .filter(|l| text(l, "op") == "land" && l.get("ok") == Some(&Value::Bool(true)))
        .collect();
    let rows: Vec<Value> = records
        .iter()
        .take(CHANGES_SHOWN)
        .map(|r| {
            let t = num(r, "time_unix_ms");
            let folder = r.get("folder").and_then(Value::as_str).unwrap_or("");
            let entry = lands
                .iter()
                .filter(|l| text(l, "folder") == folder && num(l, "time").abs_diff(t) <= 5000)
                .min_by_key(|l| num(l, "time").abs_diff(t))
                .map(|l| num(l, "ms"));
            json!({
                "tx": num(r, "tx"),
                "time": t,
                "motive": text(r, "motive"),
                "task": text(r, "task"),
                "agent": text(r, "agent"),
                "files": num(r, "files"),
                "entry_ms": entry,
                "human": r.get("human").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Value::Array(rows)
}

fn conflicts(activity: &[Value], records: &[Value], folders: &[Value]) -> Value {
    let mut rows = Vec::new();
    for line in activity.iter().rev() {
        if text(line, "op") != "land" || text(line, "code") != "Conflict" {
            continue;
        }
        let folder = text(line, "folder");
        let time = num(line, "time");
        let entered = records
            .iter()
            .filter(|r| {
                r.get("folder").and_then(Value::as_str) == Some(folder)
                    && num(r, "time_unix_ms") >= time
            })
            .map(|r| num(r, "tx"))
            .min();
        let still_busy = folders
            .iter()
            .any(|f| text(f, "folder") == folder && text(f, "state") == "busy");
        let outcome = match (entered, still_busy) {
            (Some(tx), _) => format!("entró @{tx}"),
            (None, true) => "por resolver".to_string(),
            (None, false) => "sin resolver".to_string(),
        };
        rows.push(json!({
            "time": time,
            "folder": folder,
            "agent": line.get("agent").cloned().unwrap_or(Value::Null),
            "outcome": outcome,
            "tx": entered,
        }));
        if rows.len() >= CONFLICTS_SHOWN {
            break;
        }
    }
    Value::Array(rows)
}

/// The zone a path belongs to for the "hot zones" panel: its first two directories.
fn zone_of(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.len() {
        0 | 1 => "(raíz)".into(),
        2 => parts[0].to_string(),
        _ => format!("{}/{}", parts[0], parts[1]),
    }
}

fn hot_zones(folders: &[Value]) -> Value {
    let mut by_zone: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for f in folders.iter().filter(|f| text(f, "state") == "busy") {
        for p in array(f, "paths").iter().filter_map(Value::as_str) {
            *by_zone
                .entry(zone_of(p))
                .or_default()
                .entry(text(f, "folder").to_string())
                .or_insert(0) += 1;
        }
    }
    let mut hot: Vec<Value> = by_zone
        .into_iter()
        .filter(|(_, who)| who.len() >= 2)
        .map(|(zone, who)| {
            json!({
                "zone": zone,
                "folders": who.keys().collect::<Vec<_>>(),
                "files": who.values().sum::<u64>(),
            })
        })
        .collect();
    hot.sort_by_key(|h| std::cmp::Reverse(num(h, "files")));
    hot.truncate(10);
    Value::Array(hot)
}

/// Changes that entered within [`BATCH_GAP_MS`] of each other, as batches of two or more.
fn batches(records: &[Value], activity: &[Value]) -> Value {
    let mut times: Vec<(u64, u64)> = records
        .iter()
        .filter(|r| is_land(r))
        .map(|r| (num(r, "tx"), num(r, "time_unix_ms")))
        .collect();
    times.sort();
    let mut groups: Vec<Vec<(u64, u64)>> = Vec::new();
    for item in times {
        match groups.last_mut() {
            Some(g) if item.1.saturating_sub(g[g.len() - 1].1) <= BATCH_GAP_MS => g.push(item),
            _ => groups.push(vec![item]),
        }
    }
    let multi: Vec<&Vec<(u64, u64)>> = groups.iter().filter(|g| g.len() >= 2).collect();
    let events: Vec<&Value> = activity
        .iter()
        .filter(|l| text(l, "event") == "batch")
        .collect();
    if groups.is_empty() && events.is_empty() {
        return Value::Null;
    }
    // The server records every batch it confirms: when it has, that registry is the source.
    if !events.is_empty() {
        let recent: Vec<Value> = events
            .iter()
            .rev()
            .take(BATCHES_SHOWN)
            .map(|e| {
                json!({
                    "time": num(e, "time"),
                    "size": num(e, "size"),
                    "first_tx": num(e, "first_tx"),
                    "last_tx": num(e, "last_tx"),
                    "checks": num(e, "checks"),
                    "runs": num(e, "runs"),
                    "culprit_search": e["culprit_search"],
                })
            })
            .collect();
        let joined: u64 = events
            .iter()
            .map(|e| num(e, "size"))
            .filter(|n| *n >= 2)
            .sum();
        let single = events.iter().filter(|e| num(e, "size") == 1).count();
        return json!({
            "inferred": false,
            "changes_in_groups": joined,
            "single_changes": single,
            "recent": recent,
            "events": events.len(),
        });
    }
    let recent: Vec<Value> = multi
        .iter()
        .rev()
        .take(BATCHES_SHOWN)
        .map(|g| {
            json!({
                "time": g[g.len() - 1].1,
                "size": g.len(),
                "first_tx": g[0].0,
                "last_tx": g[g.len() - 1].0,
            })
        })
        .collect();
    json!({
        "inferred": true,
        "changes_in_groups": multi.iter().map(|g| g.len()).sum::<usize>(),
        "single_changes": groups.iter().filter(|g| g.len() == 1).count(),
        "recent": recent,
        "events": events.len(),
    })
}

/// The resolver panel: its settings and spend from the server, and its rounds from the activity log.
fn resolver(activity: &[Value], status: Option<&Value>) -> Value {
    let events: Vec<&Value> = activity
        .iter()
        .filter(|l| text(l, "event") == "resolver")
        .collect();
    let enabled = status.is_some_and(|s| s["enabled"] == true);
    if events.is_empty() && !enabled {
        return Value::Null;
    }
    let recent: Vec<Value> = events.iter().rev().take(10).map(|e| (*e).clone()).collect();
    json!({
        "total": events.len(),
        "recent": recent,
        "enabled": enabled,
        "sandbox": status.map(|s| s["sandbox"].clone()),
        "network": status.map(|s| s["network"].clone()),
        "budget": status.map(|s| s["budget"].clone()),
    })
}

/// What F4 shows on the board: `@verde`, the open incident, the latest reversions (the verifier's panel).
fn verify_panel(panel: Option<&Value>) -> Value {
    let Some(p) = panel.filter(|p| p["enabled"] == true || !p["green"].is_null()) else {
        return Value::Null;
    };
    json!({
        "tip": p["tip"],
        "green": p["green"],
        "unverified": p["unverified"],
        "running": p["running"],
        "incident": p["incident"],
        "held": p["held"],
        "reverts": p["reverts"],
        "repairs": p["repairs"],
        "stats": p["stats"],
    })
}

/// The lines of the activity log that belong to `project` (or to no project), newest last.
fn read_activity(home: &Path, project: &str) -> Vec<Value> {
    let Ok(mut file) = std::fs::File::open(home.join("activity.log")) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(ACTIVITY_TAIL);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut raw = Vec::new();
    if file.take(ACTIVITY_TAIL).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let body = String::from_utf8_lossy(&raw);
    let mut lines = body.lines();
    if start > 0 {
        // The first line of a tail is usually cut in the middle.
        lines.next();
    }
    lines
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| {
            l.get("project")
                .and_then(Value::as_str)
                .is_none_or(|p| p == project)
        })
        .collect()
}

fn stuck_commands(folders: &[Value], now: u64) -> Vec<Value> {
    let mut dirs: Vec<PathBuf> = folders
        .iter()
        .filter_map(|f| f.get("path").and_then(Value::as_str))
        .map(PathBuf::from)
        .collect();
    if let Some(root) = dirs.first().and_then(|d| d.parent()) {
        // The batch folder is hidden from the listings but is where the checks run.
        dirs.push(root.join(".batch"));
    }
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir.join(".jig").join("pids")) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let started = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(now, |d| d.as_millis() as u64);
            let age = now.saturating_sub(started);
            if age >= STUCK_COMMAND_MS && process_alive(pid) {
                let folder = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                out.push(json!({
                    "kind": "stuck_command",
                    "text": format!(
                        "Un comando del servidor en {} lleva {} corriendo (proceso {pid}).",
                        if folder == ".batch" { "la carpeta de lotes" } else { &folder },
                        human_span(age / 1000)
                    ),
                }));
            }
        }
    }
    out
}

fn process_alive(pid: u32) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_capture(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn disk(home: &Path) -> Value {
    let Some(out) = run_capture("df", &["-k", &home.to_string_lossy()]) else {
        return Value::Null;
    };
    let Some(line) = out.lines().nth(1) else {
        return Value::Null;
    };
    let cols: Vec<&str> = line.split_whitespace().collect();
    let (Some(total), Some(free)) = (
        cols.get(1).and_then(|c| c.parse::<u64>().ok()),
        cols.get(3).and_then(|c| c.parse::<u64>().ok()),
    ) else {
        return Value::Null;
    };
    let (total, free) = (total * 1024, free * 1024);
    let used_pct = (free * 100)
        .checked_div(total)
        .map_or(0, |freed| 100 - freed.min(100));
    json!({"free_bytes": free, "total_bytes": total, "used_pct": used_pct})
}

/// The size of the stores, measured at most every two minutes (`du` can be slow on a big store).
fn store_bytes(home: &Path) -> Value {
    static CACHE: Mutex<Option<(Instant, PathBuf, Option<u64>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let target = home.join("projects");
    if let Some((at, path, value)) = cache.as_ref()
        && *path == target
        && at.elapsed() < Duration::from_secs(120)
    {
        return json!(value);
    }
    let measured = run_with_deadline(
        "du",
        &["-sk", &target.to_string_lossy()],
        Duration::from_secs(3),
    )
    .and_then(|o| {
        o.split_whitespace()
            .next()
            .and_then(|n| n.parse::<u64>().ok())
    })
    .map(|k| k * 1024);
    *cache = Some((Instant::now(), target, measured));
    json!(measured)
}

fn run_with_deadline(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

fn backup_dir() -> Option<PathBuf> {
    std::env::var_os("JIG_BACKUPS")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".jig-backups")))
        .filter(|d| d.is_dir())
}

fn last_backup() -> Value {
    let Some(dir) = backup_dir() else {
        return Value::Null;
    };
    let newest = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let t = e
                .metadata()
                .ok()?
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?;
            Some((
                t.as_millis() as u64,
                e.file_name().to_string_lossy().into_owned(),
            ))
        })
        .max();
    match newest {
        Some((time, name)) => json!({"name": name, "time_ms": time}),
        None => json!({"name": null, "time_ms": null}),
    }
}

fn health(backend: &dyn Backend, _folders: &[Value], _now: u64) -> Value {
    let home = backend.home();
    json!({
        "server": "en marcha",
        "disk": disk(home),
        "store_bytes": store_bytes(home),
        "backup": last_backup(),
        "activity_log_bytes": std::fs::metadata(home.join("activity.log")).map(|m| m.len()).ok(),
    })
}

fn health_warnings(health: &Value, now: u64) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(used) = health["disk"].get("used_pct").and_then(Value::as_u64)
        && used >= 90
    {
        out.push(json!({
            "kind": "low_disk",
            "text": format!("El disco del almacén está al {used} % de uso."),
        }));
    }
    let backup = &health["backup"];
    if !backup.is_null() {
        match backup.get("time_ms").and_then(Value::as_u64) {
            Some(t) if now.saturating_sub(t) >= OLD_BACKUP_MS => out.push(json!({
                "kind": "old_backup",
                "text": format!("El último respaldo tiene {}.", human_span(now.saturating_sub(t) / 1000)),
            })),
            None => out.push(json!({
                "kind": "old_backup",
                "text": "La carpeta de respaldos está vacía.",
            })),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_like_paths_are_recognised() {
        for p in [
            ".env",
            "a/.env.local",
            "k/server.pem",
            "x/id_rsa",
            ".aws/credentials",
            "a/b.key",
        ] {
            assert!(secret_like(p), "{p}");
        }
        for p in [
            ".env.example",
            "src/main.rs",
            "credentials",
            "keys.md",
            "env",
        ] {
            assert!(!secret_like(p), "{p}");
        }
    }

    #[test]
    fn zones_are_the_first_two_directories() {
        assert_eq!(zone_of("a.rs"), "(raíz)");
        assert_eq!(zone_of("src/a.rs"), "src");
        assert_eq!(zone_of("backend/internal/x/y.go"), "backend/internal");
    }

    #[test]
    fn spans_are_in_plain_words() {
        assert_eq!(human_span(30), "30 s");
        assert_eq!(human_span(600), "10 min");
        assert_eq!(human_span(7200), "2 h");
        assert_eq!(human_span(3 * 86_400), "3 días");
    }

    #[test]
    fn hot_zones_need_two_busy_folders() {
        let folders = vec![
            json!({"folder": "p-01", "state": "busy", "paths": ["src/a/x.rs", "docs/y.md"]}),
            json!({"folder": "p-02", "state": "busy", "paths": ["src/a/z.rs"]}),
            json!({"folder": "p-03", "state": "free", "paths": ["src/a/w.rs"]}),
        ];
        let hot = hot_zones(&folders);
        let hot = hot.as_array().unwrap();
        assert_eq!(hot.len(), 1);
        assert_eq!(hot[0]["zone"], "src/a");
        assert_eq!(hot[0]["files"], 2);
    }

    #[test]
    fn batches_group_changes_that_entered_together() {
        let r = |tx: u64, t: u64| json!({"tx": tx, "kind": {"type": "land"}, "time_unix_ms": t});
        let records = vec![r(5, 100_000), r(4, 100_500), r(3, 100_200), r(2, 10_000)];
        let b = batches(&records, &[]);
        assert_eq!(b["changes_in_groups"], 3);
        assert_eq!(b["single_changes"], 1);
        assert_eq!(b["recent"][0]["size"], 3);
        assert!(batches(&[], &[]).is_null());
    }
}
