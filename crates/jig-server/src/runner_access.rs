//! Which projects a runner may work for: those of its own organization, and those an administrator allowed
//! it by hand. The organization of an identity is the `responsible` its token verified, within its issuer.
//! What an administrator allowed, and every change to it, is in `projects/.runners/`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jig_fs::{WriteOptions, write_atomic};
use jig_runner::queue::runner_key;
use jig_types::{JigError, Responsible, ResponsibleKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// `<iss> <kind>:<id>` of a verified `responsible`; `None` when the token names nobody. The issuer is its
/// URL (`iss`), never the label of the configuration.
pub(crate) fn organization(issuer: &str, responsible: &Value) -> Option<String> {
    let kind = responsible["kind"].as_str()?;
    let id = responsible["id"].as_str()?;
    Some(format!("{issuer} {kind}:{id}"))
}

/// The organization an administrator names: `org` (`org:<id>` or `person:<id>`) of the issuer whose `iss`
/// is `issuer`.
/// `None` when no `org` is given. Over the network only `all:admin` gets this far with one.
pub(crate) fn named_organization(args: &Args<'_>) -> Result<Option<String>> {
    let Some(org) = args.opt_str("org")? else {
        return Ok(None);
    };
    let issuer = args.opt_str("issuer")?.unwrap_or_default();
    let valid = org.split_once(':').is_some_and(|(kind, id)| {
        ResponsibleKind::parse(kind).is_some() && Responsible::valid_id(id)
    });
    let plain = |c: char| !c.is_whitespace() && !c.is_control();
    if !valid || issuer.is_empty() || !issuer.chars().all(plain) {
        return Err(JigError::invalid(
            "la organización es 'org': org:<id> o person:<id>, con 'issuer': la URL del emisor (su iss)",
        ));
    }
    Ok(Some(format!("{issuer} {org}")))
}

/// `organization` as an answer shows it: `(issuer, kind:id)`.
pub(crate) fn shown(organization: Option<&str>) -> (Option<&str>, Option<&str>) {
    match organization.and_then(|o| o.split_once(' ')) {
        Some((issuer, org)) => (Some(issuer), Some(org)),
        None => (None, None),
    }
}

/// What to say of a project of no organization, wherever that keeps runners from it.
pub(crate) fn no_org_hint(project: &str) -> String {
    format!(
        "{project} no tiene organización: solo le llegan trabajos a un runner admitido a mano. Quien \
         administra el servidor: `jig project org {project} <iss-url> <org-id>`, o \
         `jig --project {project} runner allow <iss-url> <id del runner>`"
    )
}

/// Who did something, for the records: the issuer and `sub` of whoever asked.
fn by(args: &Args<'_>) -> Value {
    // `by_issuer` is the network transport's: it drops the client's and writes the token's.
    json!({"issuer": args.0["by_issuer"], "sub": args.0["caller"]["id"]})
}

/// The organization of whoever creates a project: only what a transport verified.
pub(crate) fn creator_organization(caller: &Value) -> Option<String> {
    if caller["responsible"]["verified"] != true {
        return None;
    }
    organization(
        caller["issuer"].as_str().unwrap_or_default(),
        &caller["responsible"],
    )
}

/// One runner an administrator let work for one project of another organization. It is for that project
/// (its id, not its name) and stops counting when the project changes organization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Allowed {
    issuer: String,
    runner: String,
    project: String,
    project_id: String,
    org_generation: u64,
    organization: Option<String>,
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
    pub(crate) fn project_organization(&self, project: &str) -> Result<Option<String>> {
        crate::project::organization_of(self.project(project)?.store.root_dir())
    }

    /// `project_org {project, org?, issuer?, clear?}`: reads, or sets, whose runners work for a project.
    /// A change takes back the jobs of the project that runners hold.
    pub(crate) fn project_org(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        let given = named_organization(args)?;
        let _one = lock(&ALLOW);
        let before = self.project_organization(name)?;
        let mut now = before.clone();
        let mut withdrawn = 0;
        if given.is_some() || args.flag("clear") {
            now = given;
        }
        if now != before {
            // The record of who did it goes first: there is no change without it.
            let line = json!({
                "time_ms": now_ms(), "by": by(args), "project": name,
                "before": before, "organization": now,
            });
            append(&folder(self), "org.log", &line)?;
            crate::project::set_organization(project.store.root_dir(), now.clone())?;
            withdrawn = self.runners.withdraw(name);
            project.emit("organization_changed", line.clone());
            self.log_event(json!({"event": "organization_changed", "change": line}));
        }
        let (issuer, organization) = shown(now.as_deref());
        Ok(json!({
            "project": name, "issuer": issuer, "organization": organization,
            "withdrawn": withdrawn,
        }))
    }

    /// The organization the request names for the project it is making, written down as any other.
    pub(crate) fn named_for_new(&self, args: &Args<'_>, project: &str) -> Result<Option<String>> {
        let named = named_organization(args)?;
        if let Some(org) = &named {
            let line = json!({
                "time_ms": now_ms(), "by": by(args), "project": project,
                "before": null, "organization": org,
            });
            let _one = lock(&ALLOW);
            append(&folder(self), "org.log", &line)?;
        }
        Ok(named)
    }

    /// The id of `project` and how many times it changed organization.
    pub(crate) fn project_instance(&self, project: &str) -> Result<(String, u64)> {
        let project = self.project(project)?;
        let id = project.store.info().project_id.clone();
        let id = id.ok_or_else(|| JigError::corrupt("project.json: falta project_id"))?;
        Ok((
            id,
            crate::project::org_generation(project.store.root_dir())?,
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

    /// Whether the runner `id` of `issuer`, of organization `own`, may work for `project`. Anything that
    /// cannot be read says no.
    pub(crate) fn runner_may_serve(
        &self,
        issuer: &str,
        id: &str,
        own: Option<&str>,
        project: &str,
    ) -> bool {
        let Ok(theirs) = self.project_organization(project) else {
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
                    && a.org_generation == generation
            })
        })
    }

    /// `runner_allow {issuer, id, project, remove?}`: an administrator's exception, written down.
    pub(crate) fn runner_allow(&self, args: &Args<'_>) -> Result<Value> {
        let issuer = args.opt_str("issuer")?.unwrap_or_default();
        let id = args.str("id")?;
        let project = args.str("project")?;
        if id.is_empty() || id.chars().chain(issuer.chars()).any(char::is_control) {
            return Err(JigError::invalid("id de runner inválido"));
        }
        let (project_id, org_generation) = self.project_instance(project)?;
        let entry = Allowed {
            project_id: project_id.clone(),
            org_generation,
            issuer: issuer.to_string(),
            runner: id.to_string(),
            project: project.to_string(),
            organization: self.project_organization(project)?,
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
            "organization": entry.organization,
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
            "organization": entry.organization, "allowed": allowed,
        }))
    }
}
