//! `server_exec` (D79): whether the server may run a project's commands. It lives in a file of its
//! own, `server_exec.json` in the project's directory, so no other setting is ever written over it. A
//! project without it, or with one that cannot be read, does not allow it.
//!
//! Only these write it: the creation of a project, the administration's operation, the one-time
//! migration of a home, and a restore that asks for it.

use std::path::Path;

use serde_json::{Value, json};

use crate::Result;

/// The file of a project that holds the value.
pub const SERVER_EXEC_FILE: &str = "server_exec.json";
/// Marker in the home: the migration ran, or is half done.
const MARKER: &str = "server-exec-migration.json";

/// What the file of the project says; `None` when it is missing or cannot be read.
pub fn read_server_exec(project_dir: &Path) -> Option<bool> {
    flag(project_dir)?.get("allow")?.as_bool()
}

/// Whether the project got its `true` from the migration (or is a copy of one that did), nothing
/// showed it was made on this machine and nobody has confirmed it since.
pub fn server_exec_needs_review(project_dir: &Path) -> bool {
    flag(project_dir).is_some_and(|v| v["review"] == true && v["allow"] == true)
}

/// Writes the value, atomically and durably. `review` asks the administration to look at it.
pub fn write_server_exec(project_dir: &Path, allow: bool, review: bool) -> Result<()> {
    let mut value = json!({"allow": allow});
    if review {
        value["review"] = Value::Bool(true);
    }
    write_private(&project_dir.join(SERVER_EXEC_FILE), &value)
}

/// Writes `true` in a project that has no file; one already there stays, readable or not.
pub fn allow_server_exec_where_unset(project_dir: &Path) -> Result<bool> {
    if std::fs::symlink_metadata(project_dir.join(SERVER_EXEC_FILE)).is_ok() {
        return Ok(false);
    }
    write_server_exec(project_dir, true, false)?;
    Ok(true)
}

/// Records that `home` needs no migration.
pub fn mark_server_exec_migrated(home: &Path) -> Result<()> {
    write_private(&home.join(MARKER), &json!({"pending": []}))
}

/// What the migration of a home did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ServerExecMigration {
    /// Projects that got `true`.
    pub allowed: Vec<String>,
    /// Those among them that nothing shows were made on this machine: worth a look.
    pub review: Vec<String>,
    /// Projects left off because their settings cannot be read or written.
    pub failed: Vec<String>,
}

/// Once per home: the projects that exist get `server_exec: true`. The list of them is fixed in the
/// marker before the first write, so a run cut short finishes that list and never takes in more. A
/// home where some project already has the file was migrated, even without the marker. `None` when
/// there was nothing left to do.
pub fn migrate_server_exec(home: &Path) -> Result<Option<ServerExecMigration>> {
    let marker = home.join(MARKER);
    let projects = home.join("projects");
    let pending: Vec<String> = match std::fs::read(&marker) {
        // A marker that cannot be parsed still says the migration started: nothing more is turned on.
        Ok(raw) => serde_json::from_slice::<Value>(&raw)
            .ok()
            .and_then(|v| serde_json::from_value(v["pending"].clone()).ok())
            .unwrap_or_default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let names = crate::list_projects(home)?;
            let migrated = names.iter().any(|n| {
                std::fs::symlink_metadata(projects.join(n).join(SERVER_EXEC_FILE)).is_ok()
            });
            if migrated {
                mark_server_exec_migrated(home)?;
                return Ok(None);
            }
            write_private(&marker, &json!({"pending": names}))?;
            names
        }
        Err(e) => return Err(e.into()),
    };
    if pending.is_empty() {
        mark_server_exec_migrated(home)?;
        return Ok(None);
    }
    let mut done = ServerExecMigration::default();
    for name in pending {
        let dir = projects.join(&name);
        if !dir.is_dir() || std::fs::symlink_metadata(dir.join(SERVER_EXEC_FILE)).is_ok() {
            continue;
        }
        let Some(review) = from_elsewhere(&dir) else {
            done.failed.push(name);
            continue;
        };
        if write_server_exec(&dir, true, review).is_err() {
            done.failed.push(name);
            continue;
        }
        if review {
            done.review.push(name.clone());
        }
        done.allowed.push(name);
    }
    mark_server_exec_migrated(home)?;
    Ok(Some(done))
}

/// Whether nothing on disk shows that the project was made on this machine. Only a `local:` owner
/// shows it, in a project that is neither a copy (`project_copy` never recorded who asked, so one
/// asked over the network looks like any other) nor a replica. `None` when `server.json` cannot be
/// read: a damaged project is not turned on.
fn from_elsewhere(dir: &Path) -> Option<bool> {
    let settings: Value = match std::fs::read(dir.join("server.json")) {
        Ok(raw) => serde_json::from_slice(&raw).ok()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return None,
    };
    let owner = settings.as_object()?.get("owner").and_then(Value::as_str);
    let local = owner.is_some_and(|o| o.starts_with("local:"));
    let brought = [crate::ORIGIN_FILE, "remote.json"]
        .iter()
        .any(|f| dir.join(f).exists());
    Some(brought || !local)
}

fn flag(project_dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(project_dir.join(SERVER_EXEC_FILE)).ok()?).ok()
}

fn write_private(path: &Path, value: &Value) -> Result<()> {
    jig_fs::write_atomic(
        path,
        &serde_json::to_vec_pretty(value)?,
        jig_fs::WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )?;
    Ok(())
}
