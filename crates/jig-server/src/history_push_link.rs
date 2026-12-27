//! The link of a project that receives pushes, `push_state` and `push_unlink`. A linked project only
//! receives until it is unlinked, which is for good.

// lang:file
use jig_types::tr;
use std::path::{Path, PathBuf};

use jig_types::JigError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::conflict;
use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// In the home of a project that receives pushes: whose they are. A project with it only receives.
pub(crate) const LINK_FILE: &str = "pushed_from.json";
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Linked {
    pub(crate) linked_origin: String,
    pub(crate) pushed_up_to: u64,
    pub(crate) rules: String,
    /// Set by `push_unlink`: the project takes its own changes and no more pushes. Nothing clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unlinked: Option<Unlinked>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Unlinked {
    pub(crate) by: Option<String>,
    pub(crate) ms: u64,
    pub(crate) last_origin_tx: u64,
    pub(crate) tip: u64,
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
        tr!(es: "el proyecto recibe las subidas de otro servidor y no admite otros cambios", en: "the project receives uploads from another server and takes no other changes"),
    )
}

/// The refusal of a push to a project that was unlinked.
pub(super) fn unlinked() -> JigError {
    conflict(
        "unlinked",
        tr!(es: "el proyecto se desenlazó de su origen y no admite más subidas", en: "the project was unlinked from its origin and takes no more uploads"),
    )
}

pub(super) fn is_unlinked(dir: &Path) -> Result<bool> {
    Ok(linked(dir)?.is_some_and(|l| l.unlinked.is_some()))
}

/// Whether `project` takes only pushes. A link that cannot be read counts as one.
pub(crate) fn only_receives(project: &Project) -> bool {
    linked(&dir_of(project)).map_or(true, |l| l.is_some_and(|l| l.unlinked.is_none()))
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
            .then(|| project.store.record_head(tip))
            .transpose()?
            .map(|r| r.manifest.to_hex());
        Ok(json!({
            "linked_origin": linked.as_ref().map(|l| &l.linked_origin),
            "pushed_up_to": linked.as_ref().map_or(0, |l| l.pushed_up_to),
            "rules": linked.as_ref().map(|l| &l.rules),
            "manifest": manifest,
            "empty": untouched(&project)?,
            "unlinked": linked.as_ref().is_some_and(|l| l.unlinked.is_some()),
        }))
    }

    /// `push_unlink(project, confirm)`: the linked project takes its own changes from here on. One
    /// direction only; asked again it answers the same.
    pub(crate) fn push_unlink(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        if args.opt_str("confirm")? != Some(name) {
            return Err(JigError::invalid(tr!(es: "desenlazar no se puede deshacer: repite el nombre en 'confirm' (confirm: \"{name}\")", en: "unlinking cannot be undone: repeat the name in 'confirm' (confirm: \"{name}\")"))
            .with_details(json!({"reason": "confirm_required", "project": name})));
        }
        let project = self.project(name)?;
        project.ensure_open()?;
        let dir = dir_of(&project);
        // A push that is writing finishes first; one that is not there yet finds the mark.
        let _turn = lock(&project.push_turn);
        let Some(mut link_of) = linked(&dir)? else {
            return Err(conflict(
                "not_linked",
                tr!(es: "el proyecto no está enlazado a ningún origen", en: "the project is not linked to any origin"),
            ));
        };
        let done = match &link_of.unlinked {
            Some(done) => done.clone(),
            None => {
                let done = Unlinked {
                    by: crate::caller::of(args).map(|c| c.id),
                    ms: now_ms(),
                    last_origin_tx: link_of.pushed_up_to,
                    tip: project.store.tip().0,
                };
                link_of.unlinked = Some(done.clone());
                link(&dir, &link_of)?;
                let event = json!({"by": done.by, "tip": done.tip,
                                   "last_origin_tx": done.last_origin_tx});
                project.emit("push_unlinked", event.clone());
                let mut logged = event;
                logged["event"] = json!("push_unlinked");
                logged["project"] = json!(project.name);
                self.log_event(logged);
                done
            }
        };
        Ok(json!({"project": name, "unlinked": true, "tip": done.tip,
                  "last_origin_tx": done.last_origin_tx}))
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
            unlinked: None,
        };
        link(&dir_of(&fx.server.project("p").unwrap()), &origin).unwrap();

        let state = fx.ok("push_state", json!({"project": "p"}));
        assert_eq!(state["pushed_up_to"], 7, "{state}");
        let other = fx.ok("push_state", json!({"project": "q"}));
        assert_eq!(other["linked_origin"], json!(null), "{other}");
        fx.ok(
            "trunk_create",
            json!({"project": "q", "name": "otro", "purpose": "probar"}),
        );

        for (op, args) in [
            (
                "trunk_create",
                json!({"project": "p", "name": "otro", "purpose": "probar"}),
            ),
            (
                "project_server_exec",
                json!({"project": "p", "allow": true}),
            ),
            (
                "revert",
                json!({"project": "p", "tx": 1, "agent": "a", "motive": "no"}),
            ),
        ] {
            let reply = fx.call(op, args);
            assert_eq!(
                reply["error"]["details"]["reason"], "linked_receive_only",
                "{op}: {reply}"
            );
        }
    }
}
