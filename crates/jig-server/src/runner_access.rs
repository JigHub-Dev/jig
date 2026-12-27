//! Which projects a runner may work for: those of its own group, and those an administrator allowed it by
//! hand. A group is an opaque string: the `group` claim of the runner's token, and what a project was given.
//! What an administrator allowed, and every change to it, is in `projects/.runners/`.

// lang:file

use jig_types::msg;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jig_fs::{WriteOptions, write_atomic};
use jig_runner::queue::runner_key;
use jig_types::JigError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// The group an administrator gives a project, as it comes: jig only compares it.
fn named_group(args: &Args<'_>) -> Result<Option<String>> {
    let Some(group) = args.opt_str("group")? else {
        return Ok(None);
    };
    if !jig_net::valid_group(group) {
        return Err(JigError::invalid(
            msg!(
                es: "'group' es un texto de 1 a 512 bytes sin caracteres de control",
                en: "'group' is a string of 1 to 512 bytes without control characters"
            )
            .get(),
        ));
    }
    Ok(Some(group.to_string()))
}

/// Who did something, for the records: the issuer and `sub` of whoever asked.
fn by(args: &Args<'_>) -> Value {
    // `by_issuer` is the network transport's: it drops the client's and writes the token's.
    json!({"issuer": args.0["by_issuer"], "sub": args.0["caller"]["id"]})
}

/// One runner an administrator let work for one project of another group. It is for that project
/// (its id, not its name) and stops counting when the project changes group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Allowed {
    issuer: String,
    runner: String,
    project: String,
    project_id: String,
    group_generation: u64,
    group: Option<String>,
}

/// Serializes the rewrites of the list.
static ALLOW: Mutex<()> = Mutex::new(());

fn folder(server: &Server) -> PathBuf {
    server.home().join("projects/.runners")
}

fn read(server: &Server) -> Result<Vec<Allowed>> {
    match std::fs::read(folder(server).join("allow.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| JigError::corrupt(format!("projects/.runners/allow.json: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_list(server: &Server, list: &[Allowed]) -> Result<()> {
    write_atomic(
        &folder(server).join("allow.json"),
        &serde_json::to_vec(list)?,
        WriteOptions::default(),
    )?;
    Ok(())
}

/// One durable line of an audit log in `dir`.
fn append(dir: &Path, log: &str, line: &Value) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(log))?;
    writeln!(file, "{line}")?;
    file.sync_data()?;
    Ok(())
}

impl Server {
    pub(crate) fn group_of_project(&self, project: &str) -> Result<Option<String>> {
        crate::project::group_of(self.project(project)?.store.root_dir())
    }

    /// `project_group {project, group?, clear?}`: reads, or sets, whose runners work for a project.
    /// A change takes back the jobs of the project that runners hold.
    pub(crate) fn project_group(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        let given = named_group(args)?;
        let _one = lock(&ALLOW);
        let before = self.group_of_project(name)?;
        let mut now = before.clone();
        let mut withdrawn = 0;
        if given.is_some() || args.flag("clear") {
            now = given;
        }
        if now != before {
            // The record of who did it goes first: there is no change without it.
            let line = json!({
                "time_ms": now_ms(), "by": by(args), "project": name,
                "before": before, "group": now,
            });
            append(&folder(self), "org.log", &line)?;
            crate::project::set_group(project.store.root_dir(), now.clone())?;
            withdrawn = self.runners.withdraw(name);
            project.emit("group_changed", line.clone());
            self.log_event(json!({"event": "group_changed", "change": line}));
        }
        let generation = crate::project::group_generation(project.store.root_dir())?;
        Ok(json!({
            "project": name, "group": now, "generation": generation, "withdrawn": withdrawn,
        }))
    }

    /// The group the request names for the project it is making, written down as any other.
    pub(crate) fn named_for_new(&self, args: &Args<'_>, project: &str) -> Result<Option<String>> {
        let named = named_group(args)?;
        if let Some(group) = &named {
            let line = json!({
                "time_ms": now_ms(), "by": by(args), "project": project,
                "before": null, "group": group,
            });
            let _one = lock(&ALLOW);
            append(&folder(self), "org.log", &line)?;
        }
        Ok(named)
    }

    /// The id of `project` and how many times it changed group.
    pub(crate) fn project_instance(&self, project: &str) -> Result<(String, u64)> {
        let project = self.project(project)?;
        let id = project.store.info().project_id.clone();
        let id = id.ok_or_else(|| JigError::corrupt(msg!(es: "project.json: falta project_id", en: "project.json: project_id is missing").get()))?;
        Ok((
            id,
            crate::project::group_generation(project.store.root_dir())?,
        ))
    }

    /// Forgets the exceptions of a project that is being deleted.
    pub(crate) fn forget_runner_exceptions(&self, project_id: &str) -> Result<()> {
        let _one = lock(&ALLOW);
        let mut list = read(self)?;
        let before = list.len();
        list.retain(|a| a.project_id != project_id);
        if list.len() != before {
            let line = json!({"time_ms": now_ms(), "project_id": project_id, "purged": before - list.len()});
            append(&folder(self), "allow.log", &line)?;
            write_list(self, &list)?;
        }
        Ok(())
    }

    /// Whether the runner `id` of `issuer`, of group `own`, may work for `project`. Anything that
    /// cannot be read says no.
    pub(crate) fn runner_may_serve(
        &self,
        issuer: &str,
        id: &str,
        own: Option<&str>,
        project: &str,
    ) -> bool {
        let Ok(theirs) = self.group_of_project(project) else {
            return false;
        };
        if theirs.is_some() && theirs.as_deref() == own {
            return true;
        }
        let Ok((project_id, generation)) = self.project_instance(project) else {
            return false;
        };
        read(self).is_ok_and(|list| {
            list.iter().any(|a| {
                a.issuer == issuer
                    && a.runner == id
                    && a.project_id == project_id
                    && a.group_generation == generation
            })
        })
    }

    /// `runner_allow {issuer, id, project, remove?}`: an administrator's exception, written down.
    pub(crate) fn runner_allow(&self, args: &Args<'_>) -> Result<Value> {
        let issuer = args.opt_str("issuer")?.unwrap_or_default();
        let id = args.str("id")?;
        let project = args.str("project")?;
        if id.is_empty() || id.chars().chain(issuer.chars()).any(char::is_control) {
            return Err(JigError::invalid(
                msg!(es: "id de runner inválido", en: "invalid runner id").get(),
            ));
        }
        let (project_id, group_generation) = self.project_instance(project)?;
        let entry = Allowed {
            project_id: project_id.clone(),
            group_generation,
            issuer: issuer.to_string(),
            runner: id.to_string(),
            project: project.to_string(),
            group: self.group_of_project(project)?,
        };
        let allowed = !args.flag("remove");
        let _one = lock(&ALLOW);
        let mut list = read(self)?;
        list.retain(|a| (a.issuer != issuer) || (a.runner != id) || (a.project_id != project_id));
        if allowed {
            list.push(entry.clone());
        }
        // The record of who did it goes first: there is no change without it.
        let line = json!({
            "time_ms": now_ms(), "by": by(args), "allowed": allowed,
            "issuer": issuer, "runner": id, "project": project, "project_id": project_id,
            "group": entry.group,
        });
        append(&folder(self), "allow.log", &line)?;
        write_list(self, &list)?;
        // Without the exception, what it holds of the project goes to somebody else.
        if !allowed {
            let key = runner_key(issuer, id);
            self.runners.release_runner(&key, |p| p == project);
        }
        Ok(json!({
            "issuer": issuer, "runner": id, "project": project,
            "group": entry.group, "allowed": allowed,
        }))
    }
}
