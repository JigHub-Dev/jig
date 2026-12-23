//! The link of a project that receives pushes, and `push_state`. A linked project only receives.

use std::path::{Path, PathBuf};

use jig_types::JigError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::conflict;
use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result};

/// In the home of a project that receives pushes: whose they are. A project with it only receives.
pub(crate) const LINK_FILE: &str = "pushed_from.json";
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Linked {
    pub(crate) linked_origin: String,
    pub(crate) pushed_up_to: u64,
    pub(crate) rules: String,
}

/// The directory of `project`, where its link is: `Project::home` is the jig home, and every trunk
/// of a project shares its link.
pub(crate) fn dir_of(project: &Project) -> PathBuf {
    jig_store::project_dir(&project.home, project.base_name())
}

/// The link of the project in `dir`; an unreadable file is an error, not the lack of one.
pub(crate) fn linked(dir: &Path) -> Result<Option<Linked>> {
    match std::fs::read(dir.join(LINK_FILE)) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn link(dir: &Path, linked: &Linked) -> Result<()> {
    jig_fs::write_atomic(
        &dir.join(LINK_FILE),
        &serde_json::to_vec(linked)?,
        jig_fs::WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )?;
    Ok(())
}

/// The refusal of any other write on a linked project.
pub(crate) fn receive_only() -> JigError {
    conflict(
        "linked_receive_only",
        "el proyecto recibe las subidas de otro servidor y no admite otros cambios",
    )
}

/// Whether `project` is as one just created: `@1` with nothing in it and nothing around it.
pub(super) fn untouched(project: &Project) -> Result<bool> {
    let tip = project.store.tip();
    Ok(tip.0 <= 1
        && project.store.manifest(tip)?.is_empty()
        && project.markers().state().live.is_empty()
        && project.family.names().len() <= 1
        && project.list_cards()?.is_empty())
}

impl Server {
    /// `push_state(project)`: what a push to it would follow.
    pub(crate) fn push_state(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let linked = linked(&dir_of(&project))?;
        let tip = project.store.tip();
        let manifest = (tip.0 > 0)
            .then(|| project.store.record(tip))
            .transpose()?
            .map(|r| r.manifest.to_hex());
        Ok(json!({
            "linked_origin": linked.as_ref().map(|l| &l.linked_origin),
            "pushed_up_to": linked.as_ref().map_or(0, |l| l.pushed_up_to),
            "rules": linked.as_ref().map(|l| &l.rules),
            "manifest": manifest,
            "empty": untouched(&project)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Linked, dir_of, link};
    use crate::gitupload::fixture;

    #[test]
    fn the_link_is_of_its_project_alone_and_that_one_takes_no_change_of_its_own() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        fx.ok("project_create", json!({"project": "q"}));
        let origin = Linked {
            linked_origin: "origen".into(),
            pushed_up_to: 7,
            rules: "huella".into(),
        };
        link(&dir_of(&fx.server.project("p").unwrap()), &origin).unwrap();

        let state = fx.ok("push_state", json!({"project": "p"}));
        assert_eq!(state["pushed_up_to"], 7, "{state}");
        let other = fx.ok("push_state", json!({"project": "q"}));
        assert_eq!(other["linked_origin"], json!(null), "{other}");
        fx.ok("trunk_create", json!({"project": "q", "name": "otro", "purpose": "probar"}));

        for (op, args) in [
            ("trunk_create", json!({"project": "p", "name": "otro", "purpose": "probar"})),
            ("project_server_exec", json!({"project": "p", "allow": true})),
            ("revert", json!({"project": "p", "tx": 1, "agent": "a", "motive": "no"})),
        ] {
            let reply = fx.call(op, args);
            assert_eq!(
                reply["error"]["details"]["reason"], "linked_receive_only",
                "{op}: {reply}"
            );
        }
    }
}
