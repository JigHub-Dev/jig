//! Operations of contract F5 on the protocol: approvals, reclaim and the board (`dash`).

// lang:file

use jig_types::{msg, tr};
use std::path::Path;
use std::sync::Arc;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::JigError;
use serde_json::{Value, json};

use super::Server;
use crate::util::{Args, Result, lock, now_ms};

/// The board's view of the server (see `jig_dash::Backend`).
struct DashBackend(Arc<Server>);

impl jig_dash::Backend for DashBackend {
    fn call(&self, op: &str, args: Value) -> std::result::Result<Value, JigError> {
        self.0.dispatch("", op, &Args(&args))
    }

    fn home(&self) -> &Path {
        &self.0.home
    }

    fn server_info(&self) -> (u32, u64) {
        (std::process::id(), self.0.started_ms)
    }
}

impl Server {
    /// The approval operations (`approvals`, `approval`, `approve`, `reject`, `reclaim`, `dash`).
    pub(super) fn approval_op(&self, op: &str, args: &Args<'_>) -> Result<Value> {
        match op {
            "approvals" if args.flag("all_trunks") => self.approvals_of_all_trunks(args),
            "approvals" => self.project(args.str("project")?)?.approvals_list(
                args.opt_str("state")?,
                args.opt_str("agent")?,
                args.flag("ack"),
                args.opt_u64("limit")?.unwrap_or(20) as usize,
            ),
            "approval" if args.flag("diff") => self.project(args.str("project")?)?.approval_diff(
                args.str("id")?,
                args.opt_str("path")?,
                crate::diffs::DiffOpts::from_args(args)?,
            ),
            "approval" => self
                .project(args.str("project")?)?
                .approval_show(args.str("id")?),
            "approval_policy" => self.project(args.str("project")?)?.approval_policy_op(),
            "zone_for" => self
                .project(args.str("project")?)?
                .zone_for_op(args.str("path")?),
            "approve" => {
                let project = self.project(args.str("project")?)?;
                let by = args.str("by")?;
                // Verified by the token, or else what the caller declares (`JIG_RESPONSIBLE`).
                let responsible = crate::caller::responsible_of(args)?;
                let result = project.approve(
                    args.str("id")?,
                    by,
                    args.opt_str("human")?,
                    args.opt_str("agent")?,
                    responsible.as_ref().map(|r| r.id.as_str()),
                );
                self.log_decision("approve", &project.name, args, by, &result);
                result
            }
            "reject" => {
                let project = self.project(args.str("project")?)?;
                let by = args.str("by")?;
                let result = project.reject(
                    args.str("id")?,
                    by,
                    args.opt_str("human")?,
                    args.str("reason")?,
                );
                self.log_decision("reject", &project.name, args, by, &result);
                result
            }
            "reclaim" => {
                let folder = args.str("folder")?;
                let (id, agent) = (args.str("id")?, args.opt_str("agent")?);
                self.folder_project(folder)?
                    .with_folder(folder, |ctx| ctx.reclaim(agent, id))
            }
            "dash" => {
                let port = args.opt_u64("port")?.unwrap_or(0);
                let port = u16::try_from(port)
                    .map_err(|_| JigError::invalid(msg!(es: "el puerto debe estar entre 0 y 65535", en: "the port must be between 0 and 65535").get()))?;
                let me = self
                    .me
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                    .ok_or_else(|| JigError::internal(msg!(es: "el servidor aún no atiende peticiones", en: "the server is not serving requests yet").get()))?;
                let (port, token) = me.start_dash(port)?;
                Ok(json!({
                    "url": format!("http://127.0.0.1:{port}/"),
                    "port": port,
                    "token": token,
                }))
            }
            other => Err(JigError::unknown_op(other)),
        }
    }

    /// `approvals(project, all_trunks: true, state?, agent?, limit?)`: those of `principal` and of
    /// every open trunk, newest first; `limit` caps the total.
    fn approvals_of_all_trunks(&self, args: &Args<'_>) -> Result<Value> {
        if args.flag("ack") {
            return Err(JigError::invalid(msg!(es: "approvals: 'ack' no va con 'all_trunks'", en: "approvals: 'ack' does not go with 'all_trunks'").get()));
        }
        let name = args.str("project")?;
        let (state, agent) = (args.opt_str("state")?, args.opt_str("agent")?);
        let limit = args.opt_u64("limit")?.unwrap_or(20) as usize;
        let root = self.project(name)?;
        let mut rows = root.approval_rows(state, agent);
        for meta in root.store.trunk_metas()?.iter().filter(|m| m.is_open()) {
            // As in `trunks`: a trunk that cannot be opened has nothing to say.
            if let Ok(trunk) = self.trunk_project(name, &meta.name) {
                rows.extend(trunk.approval_rows(state, agent));
            }
        }
        // Newest first; ids are per trunk, so the trunk settles ties of the same millisecond.
        rows.sort_by(|a, b| {
            (b.0, a.2["trunk"].as_str(), b.1).cmp(&(a.0, b.2["trunk"].as_str(), a.1))
        });
        let matching = rows.len();
        rows.truncate(limit);
        Ok(json!({
            "project": name,
            "all_trunks": true,
            "matching": matching,
            "truncated": rows.len() < matching,
            "approvals": rows.into_iter().map(|r| r.2).collect::<Vec<_>>(),
        }))
    }

    /// Who decided what and when, in the activity log (no contents).
    fn log_decision(
        &self,
        action: &str,
        project: &str,
        args: &Args<'_>,
        by: &str,
        result: &Result<Value>,
    ) {
        let (state, code) = match result {
            Ok(v) => (v.get("state").cloned().unwrap_or(Value::Null), Value::Null),
            Err(e) => (Value::Null, json!(e.code)),
        };
        self.log_event(json!({
            "event": "approval",
            "action": action,
            "project": project,
            "id": args.opt_str("id").ok().flatten(),
            "by": by,
            "via": args.opt_str("via").ok().flatten().unwrap_or("cli"),
            "state": state,
            "code": code,
            "decided_ms": now_ms(),
        }));
    }

    /// Turns the board on (once): a random token in `<home>/dash.token` (0600) and a listener on
    /// `127.0.0.1:port` (0 picks a free port). A second call returns what is already running.
    pub fn start_dash(self: &Arc<Self>, port: u16) -> Result<(u16, String)> {
        let _ = self.me.set(Arc::downgrade(self));
        let mut running = lock(&self.dash);
        if let Some((port, token)) = running.as_ref() {
            return Ok((*port, token.clone()));
        }
        let token = jig_dash::random_hex(32);
        if token.bytes().all(|b| b == b'0') {
            return Err(JigError::internal(
                msg!(es: "el sistema no dio números aleatorios para el token del tablero", en: "the system gave no random numbers for the dashboard token").get(),
            ));
        }
        write_atomic(
            &self.home.join("dash.token"),
            token.as_bytes(),
            WriteOptions {
                mode: 0o600,
                durable: false,
            },
        )?;
        let dash = jig_dash::start(Arc::new(DashBackend(Arc::clone(self))), port, token.clone())
            .map_err(|e| {
                JigError::invalid(tr!(es: "no se pudo abrir el tablero en 127.0.0.1:{port}: {e}", en: "the dashboard could not be opened on 127.0.0.1:{port}: {e}"
                ))
            })?;
        *running = Some((dash.port(), token.clone()));
        crate::project_exec::note_listening(dash.port());
        self.log_event(json!({"event": "dash_started", "port": dash.port()}));
        Ok((dash.port(), token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_dash::Backend;

    #[test]
    fn the_board_is_refused_an_over_long_reason() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let board = DashBackend(Arc::new(Server::open(home.path(), work.path()).unwrap()));
        let args = json!({"project": "demo", "id": "A1", "by": "ana", "reason": "r".repeat(501)});
        let error = board.call("reject", args).unwrap_err();
        assert_eq!(error.details["reason"], "field_too_long", "{error:?}");
    }
}
