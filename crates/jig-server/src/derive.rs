//! Copying a project with its history (P6): `project_copy`, `derivatives`, `project_info` and the
//! declaration that a project is public (`project_access`, P11).
//!
//! A copy is built whole in a staging directory next to the projects (records, contents, `origin.json`)
//! and published by one rename, like an import: it appears complete or not at all, and a crash leaves
//! only a staging directory that the next start removes. It leaves no operating state behind: no
//! folders, no approvals, no green (the copy is unverified until its own verifier runs), no template.
//! The source is not touched; while the contents are read the project's gate is held, so a `gc` of the
//! source waits instead of moving blobs under the copy.

// lang:file

use jig_types::lang::Text;
use jig_types::{msg, tr};
use std::time::Instant;

use jig_store::{
    CopyOptions, DEFAULT_TRUNK, ORIGIN_FORMAT, OriginInfo, ShareMode, Store, TxMap, ancestry,
    derivatives, read_origin, shares_store_with, write_origin,
};
use jig_types::JigError;
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result, now_ms};

/// `@N`, `N` or a number.
fn until_arg(args: &Args<'_>) -> Result<Option<u64>> {
    match args.0.get("until") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(Some).ok_or_else(|| {
            JigError::invalid(msg!(es: "'until' inválido", en: "invalid 'until'").get())
        }),
        Some(Value::String(s)) => {
            s.trim()
                .trim_start_matches('@')
                .parse()
                .map(Some)
                .map_err(|_| {
                    JigError::invalid(tr!(es: "'until' inválido: {s}", en: "invalid 'until': {s}"))
                })
        }
        Some(_) => Err(JigError::invalid(
            msg!(es: "'until' debe ser un número o @N", en: "'until' must be a number or @N").get(),
        )),
    }
}

/// Whom a copy counts against, and that one's own cap if it has one. Over the network the transport
/// says it from the token (`caller.copy`, the person behind it). On the socket every agent is the same
/// system user, so only the total cap holds there: a cap per identity would have them refuse each other.
fn counted_as(args: &Args<'_>) -> (String, Option<usize>) {
    let copy = args.0.get("caller").and_then(|c| c.get("copy"));
    match copy.and_then(|c| c["key"].as_str()) {
        Some(key) => {
            let cap = copy.and_then(|c| c["cap"].as_u64()).map(|n| n as usize);
            (key.to_string(), cap)
        }
        None => (
            crate::caller::of(args).map(|c| c.id).unwrap_or_default(),
            Some(usize::MAX),
        ),
    }
}

/// What whoever turns `server_exec` on is told.
const SERVER_EXEC_NOTE: Text = msg!(
    es: "el permiso es por proyecto, no por contenido: mientras esté en on, quien pueda hacer land en este proyecto ejecuta código en el servidor",
    en: "the permission is per project, not per content: while it is on, whoever can land in this project runs code on the server"
);

impl Server {
    /// `project_copy(project, as, until?, no_notes?, share_store?, trunk?, agent?)`.
    pub(crate) fn project_copy(&self, args: &Args<'_>) -> Result<Value> {
        let from = args.str("project")?;
        let name = args.str("as")?;
        let trunk = args.opt_str("trunk")?.unwrap_or(DEFAULT_TRUNK);
        if trunk != DEFAULT_TRUNK {
            return Err(JigError::new(
                jig_types::ErrorCode::Unsupported,
                tr!(es: "el proyecto {from} no tiene el tronco {trunk}: solo existe {DEFAULT_TRUNK}", en: "project {from} has no trunk {trunk}: only {DEFAULT_TRUNK} exists"
                ),
            ));
        }
        let share = args
            .opt_str("share_store")?
            .map(ShareMode::parse)
            .transpose()?
            .unwrap_or(ShareMode::Clone);
        let notes = !args.flag("no_notes");
        let until = until_arg(args)?;
        let by = args.opt_str("agent")?.unwrap_or("desconocido");
        let find = || {
            let source = self.project(from)?;
            if self.project(name).is_ok() {
                return Err(JigError::new(
                    jig_types::ErrorCode::Conflict,
                    tr!(es: "el proyecto {name} ya existe", en: "project {name} already exists"),
                ));
            }
            Ok(source)
        };
        // A request that cannot be done is refused without waiting for a place.
        find()?;
        let (who, own_cap) = counted_as(args);
        // One wait for everything: a `gc` of the source that wants in, then a place.
        let wait = self.copies.wait();
        let deadline = Instant::now() + wait;
        let collecting = || {
            JigError::new(
                jig_types::ErrorCode::Busy,
                tr!(es: "{from} está esperando su limpieza; reintenta en un momento", en: "{from} is waiting for its cleanup; retry in a moment"),
            )
            .with_details(json!({"reason": "copies", "waited_s": wait.as_secs()}))
        };
        // Before taking a place: a copy that waits for `gc` must not keep others from theirs.
        if !find()?.ext.gate.wait_for_collector(deadline) {
            return Err(collecting());
        }
        let _slot = self.copies.take_by(&who, own_cap, deadline)?;
        // Looked up again: waiting takes time.
        let source = find()?;
        // In the gate before anything is staged: a refusal here leaves nothing behind.
        let inside = source
            .ext
            .gate
            .enter_after_collector(deadline)
            .ok_or_else(collecting)?;
        // A copy starts with the quota any new project of this caller would, or with the source's
        // when that one is larger. Its place is taken before anything is copied, and held until it
        // is served.
        let theirs = source.quota_bytes()?.unwrap_or(0);
        let quota = self.default_quota(args).map(|most| most.max(theirs));
        let _owned = self.reserve_owner_caps(args, name, quota)?;
        let staged = Store::stage(&self.home, name)?;
        let staging = staged.dir().to_path_buf();
        self.intake.apply_entry_rules(staged.blobs());
        staged.blobs().set_ceiling(quota);
        let built = {
            source
                .store
                .copy_history_into(
                    &staged,
                    &CopyOptions {
                        until,
                        notes,
                        share,
                    },
                )
                .and_then(|report| {
                    let mut ancestors = vec![from.to_string()];
                    ancestors.extend(ancestry(&self.home, from)?);
                    let mut origin = OriginInfo {
                        format: ORIGIN_FORMAT,
                        project: from.to_string(),
                        trunk: trunk.to_string(),
                        cut_tx: report.tip,
                        cut_manifest: report.tip_manifest.clone(),
                        copied_ms: now_ms(),
                        copied_by: by.to_string(),
                        share_store: share,
                        notes_copied: notes,
                        map: TxMap {
                            identity_through: report.tip,
                        },
                        ancestors,
                    };
                    write_origin(staged.dir(), &origin)?;
                    // Kept on disk only: an answer names no project beyond the source.
                    origin.ancestors.clear();
                    let owner = crate::project::Owner::of(args);
                    crate::project::init_settings(staged.dir(), owner, None, quota)?;
                    // The green is not copied; what it takes to get one is.
                    if let Some(found) = source.in_force() {
                        let rules = crate::verify::state::State {
                            rules: Some(found.base),
                            raised: found.raised,
                            rules_tx: Some(report.tip),
                            ..Default::default()
                        };
                        crate::verify::state::save(staged.dir(), &rules)?;
                    }
                    // The copy carries the source's content, so it carries its permission; one asked
                    // over the network, or on a server opened to host, never has it.
                    let allow =
                        !self.hosting && !args.flag("over_network") && source.runs_allowed();
                    // What still waits for a look in the source waits in the copy too.
                    let review =
                        allow && jig_store::server_exec_needs_review(source.store.root_dir());
                    jig_store::write_server_exec(staged.dir(), allow, review)?;
                    // Never the source's, nor the caller's: a copy of a public project must not run on
                    // anyone's runners until an administrator says whose it is.
                    if let Some(group) = self.named_for_new(args, name)? {
                        crate::project::set_group(staged.dir(), Some(group))?;
                    }
                    Ok((report, origin))
                })
        };
        drop(inside);
        let (report, origin) = match built {
            Ok(done) => done,
            Err(e) => {
                drop(staged);
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
        };
        let store = staged.publish()?;
        self.serve_new_project(name, store);
        // Written only for who may write on the source (the network says when not).
        if args.0.get("source_writer") != Some(&Value::Bool(false)) {
            source.emit(
                "derivative_created",
                json!({"derived": name, "cut_tx": report.tip, "by": by}),
            );
        }
        Ok(json!({
            "project": name,
            "derived_from": {
                "project": from,
                "trunk": trunk,
                "tx": report.tip,
                "manifest": report.tip_manifest,
            },
            "tip": report.tip,
            "notes_copied": notes,
            "share_store": share.name(),
            "report": report,
            "origin": origin,
            "next": tr!(es: "jig --project {name} start \"tarea\" trabaja en el derivado; jig project show {name} muestra de dónde viene", en: "jig --project {name} start \"task\" works in the fork; jig project show {name} shows where it comes from"),
        }))
    }

    /// The `project_id` of the project now under `name`.
    pub(crate) fn project_id_of(&self, name: &str) -> Option<String> {
        self.project(name).ok()?.store.info().project_id.clone()
    }

    /// `derivatives(project)`: the projects copied directly from it.
    pub(crate) fn derivatives_op(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        let list: Vec<Value> = derivatives(&self.home, &project.name)?
            .into_iter()
            .map(|(derived, mut origin)| {
                origin.ancestors.clear();
                json!({"project": derived, "origin": origin})
            })
            .collect();
        Ok(json!({"project": name, "derivatives": list}))
    }

    /// `project_info(project)`: what the server knows about one project besides its trunk.
    pub(crate) fn project_info(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        let mut origin = read_origin(project.store.dir())?;
        if let Some(origin) = &mut origin {
            origin.ancestors.clear();
        }
        let derived: Vec<String> = derivatives(&self.home, name)?
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let mut info = json!({
            "project": name,
            "project_id": project.store.info().project_id,
            "tip": project.store.tip().0,
            "created_unix_ms": project.store.info().created_unix_ms,
            "format_version": project.store.info().format_version,
            "public": project.is_public(),
            "public_project": project.is_public_project()?,
            "server_exec": project.runs_allowed(),
            "scan": project.effective_scan(),
            "owner": crate::project::owner_of(project.store.root_dir())?.map(|o| o.sub),
            "origin": origin,
            "derived_from": origin.as_ref().map(|o| json!({"project": o.project, "trunk": o.trunk, "tx": o.cut_tx})),
            "derivatives": derived,
            "shares_store_with": shares_store_with(&self.home, name)?,
        });
        // Only for whoever administers it.
        if !args.flag("hide_group")
            && let Some(group) = self.group_of_project(name)?
        {
            info["group"] = json!(group);
        }
        Ok(info)
    }

    /// `project_access(project, public?)`: reads, or sets, whether anyone may read the project without a token.
    pub(crate) fn project_access(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        if let Some(public) = args.0.get("public").filter(|v| !v.is_null()) {
            let public = public
                .as_bool()
                .ok_or_else(|| JigError::invalid(msg!(es: "'public' debe ser true o false", en: "'public' must be true or false").get()))?;
            let before = project.is_public();
            project.set_public(public)?;
            if before != public {
                project.emit("access_changed", json!({"public": public}));
            }
        }
        if let Some(said) = args.0.get("public_project").filter(|v| !v.is_null()) {
            let said = said
                .as_bool()
                .ok_or_else(|| JigError::invalid(msg!(es: "'public_project' debe ser true o false", en: "'public_project' must be true or false").get()))?;
            project.set_public_project(said)?;
        }
        Ok(json!({
            "project": name,
            "public": project.is_public(),
            "public_project": project.is_public_project()?,
        }))
    }

    /// `project_server_exec(project, allow)`: whether this server may run the project's commands
    /// (D79). Over the network it asks for `all:admin`.
    pub(crate) fn project_server_exec(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        let allow = args
            .0
            .get("allow")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                JigError::invalid(
                    msg!(es: "'allow' debe ser true o false", en: "'allow' must be true or false")
                        .get(),
                )
            })?;
        project.set_server_exec(allow)?;
        let by = crate::caller::of(args).map(|c| c.id);
        project.emit("server_exec_changed", json!({"allow": allow, "by": by}));
        self.log_event(json!({
            "event": "server_exec_changed",
            "project": project.name,
            "allow": allow,
            "by": by,
        }));
        let mut answer = json!({"project": name, "server_exec": allow});
        if allow {
            answer["note"] = json!(SERVER_EXEC_NOTE.get());
        }
        Ok(answer)
    }

    /// The names of the public projects, sorted.
    pub(crate) fn public_projects(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .all_projects()
            .iter()
            .filter(|p| p.is_public())
            .map(|p| p.name.clone())
            .collect();
        names.sort();
        names
    }

    /// `projects`, with what P6 and P11 add: which are public, and where the copies come from.
    /// With `diaries`, also how far the diary of each trunk of each project reaches.
    pub(crate) fn projects_view(&self, diaries: bool) -> Value {
        let origins: serde_json::Map<String, Value> = self
            .all_projects()
            .iter()
            .filter_map(|p| {
                let origin = read_origin(p.store.dir()).ok().flatten()?;
                Some((p.name.clone(), json!(origin)))
            })
            .collect();
        let names = self.project_names();
        let ids: serde_json::Map<String, Value> = names
            .iter()
            .filter_map(|name| Some((name.clone(), json!(self.project_id_of(name)?))))
            .collect();
        let mut view = json!({
            "ids": ids,
            "projects": names,
            "public": self.public_projects(),
            "origins": origins,
        });
        let stopped: serde_json::Map<String, Value> = self
            .all_projects()
            .iter()
            .filter_map(|p| {
                let n = p.family_stopped_queues();
                (n > 0).then(|| (p.name.clone(), json!(n)))
            })
            .collect();
        if !stopped.is_empty() {
            view["queue_stopped"] = Value::Object(stopped);
        }
        if diaries {
            let marks = self.all_projects().into_iter().map(|p| {
                let trunks = p.family.names().into_iter().filter_map(|trunk| {
                    let open = p.family.get(&trunk)?;
                    Some((trunk, crate::events::mark_of(open.store.dir())))
                });
                let trunks: serde_json::Map<String, Value> = trunks.collect();
                (p.name.clone(), Value::Object(trunks))
            });
            view["diaries"] = Value::Object(marks.collect());
        }
        view
    }
}
