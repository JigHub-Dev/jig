//! The only place of `jigd` that starts a process of a project (`check`, `relocate`, the tests, zone
//! and `regenerate` commands, `busy_when`, the resolver and the repairer). With `[server] host_only`,
//! or a project whose `server_exec` is off, it refuses, whatever the caller decided and whatever
//! permit it holds.

// lang:file

use jig_resolver::{ExecOutcome, ExecSpec, run_command};
use jig_types::tr;
use serde_json::json;

use std::sync::Mutex;
use std::sync::atomic::Ordering;

use crate::config::ProjectConfig;
use crate::project::Project;
use crate::run::{CommandOutcome, RunSpec};
use crate::util::Result;

/// The TCP ports this process serves (dashboard and network): no resolver or repairer connects to them.
static LISTENING: Mutex<Vec<u16>> = Mutex::new(Vec::new());

pub(crate) fn note_listening(port: u16) {
    LISTENING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(port);
}

pub(crate) fn listening_ports() -> Vec<u16> {
    LISTENING.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Project {
    /// Why this server runs no command of this project; `None` when it may.
    pub(crate) fn exec_off(&self) -> Option<&'static str> {
        if let Some(why) = self.ext.hooks.executor.refusal() {
            Some(why)
        // A deleted project still held somewhere allows nothing, whatever took its name since.
        } else if !self.runs_allowed() {
            Some("server_exec_off")
        } else {
            None
        }
    }

    /// The project's own permission (`server_exec`), whatever the server's settings say.
    pub(crate) fn runs_allowed(&self) -> bool {
        !self.is_retired() && jig_store::read_server_exec(self.store.root_dir()) == Some(true)
    }

    /// Whether a resolver or repairer whose `jig.toml` says `sandbox = asked` runs confined:
    /// turning the isolation off also needs the administrator of the server.
    pub(crate) fn agent_sandbox(&self, asked: bool) -> bool {
        asked || !self.ext.unconfined
    }

    /// What to say when `cfg` asks to run without isolation and the server does not allow it.
    pub(crate) fn ignored_unconfined(&self, cfg: &ProjectConfig) -> Option<String> {
        let asked = !cfg.resolver.sandbox() || !cfg.repair.sandbox(&cfg.resolver);
        (asked && !self.ext.unconfined).then(|| {
            tr!(es: "jig.toml: sandbox = false se ignora y el resolutor y el reparador corren aislados; \
                 solo vale si quien administra el servidor pone unconfined = true en \
                 [projects.{}.sandbox] de jigd.toml y reinicia jigd", en: "jig.toml: sandbox = false is ignored and the resolver and the repairer run isolated; \
                 it only counts if whoever runs the server sets unconfined = true in \
                 [projects.{}.sandbox] of jigd.toml and restarts jigd",
                self.base_name()
            )
        })
    }

    /// Whether this server runs the commands of this project.
    pub(crate) fn runs_commands(&self) -> bool {
        self.exec_off().is_none()
    }

    /// Runs a shell command of the project.
    pub(crate) fn run_project_shell(&self, spec: &RunSpec<'_>) -> Result<CommandOutcome> {
        self.refuse_when_closed()?;
        self.require_trust(&self.tip_config()?)?;
        self.ext.hooks.executor.shell(spec)
    }

    /// Runs the project's resolver or repairer. The outer error is the refusal; the inner one is the
    /// launch failing.
    pub(crate) fn run_project_agent(
        &self,
        spec: &ExecSpec<'_>,
    ) -> Result<std::io::Result<ExecOutcome>> {
        self.refuse_when_closed()?;
        let cfg = self.tip_config()?;
        self.require_trust(&cfg)?;
        if let Some(warning) = self.ignored_unconfined(&cfg)
            && !self.ext.unconfined_warned.swap(true, Ordering::Relaxed)
        {
            self.ext.event(json!({
                "event": "unconfined_ignored",
                "project": self.name,
                "warning": warning,
            }));
        }
        let sandboxed = spec.writable.is_some();
        if let Some(lost) = crate::settings::isolation_warning(
            sandboxed,
            spec.mark,
            spec.network,
            &listening_ports(),
        ) {
            self.ext.event(json!({
                "event": if sandboxed { "exposed_ports" } else { "unconfined_agent" },
                "project": self.name,
                "warning": lost,
            }));
        }
        if sandboxed && jig_resolver::sandbox_backend_name() == Some("landlock") {
            self.ext.event(json!({
                "event": "landlock_only",
                "project": self.name,
                "warning": jig_resolver::LANDLOCK_ONLY_WARNING,
            }));
        }
        Ok(run_command(spec))
    }

    /// The last check before a process exists. Reaching it closed means a caller forgot its own
    /// check, so it is recorded. The command line is not: it may carry secrets.
    fn refuse_when_closed(&self) -> Result<()> {
        let permit = self.exec_permit();
        if permit.is_err() {
            self.ext.event(json!({
                "event": "exec_refused",
                "reason": self.exec_off(),
                "project": self.name,
            }));
        }
        permit.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jig_resolver::ExecSpec;
    use jig_store::Store;

    use crate::project::Project;
    use crate::run::{ExecPermit, RunSpec};

    #[test]
    fn with_host_only_the_executor_refuses_even_with_a_permit() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(home.path(), "p").unwrap();
        let mut project = Project::from_store(home.path(), work.path(), store);
        project.ext.hooks = crate::hooks::Hooks::local_without_exec();
        let witness = dir.path().join("testigo");
        let command = format!("echo ran >> {}", witness.display());

        let refused = project
            .run_project_shell(&RunSpec {
                permit: ExecPermit::grant(),
                command: &command,
                dir: dir.path(),
                env: &[],
                passthrough: &[],
                timeout: Some(Duration::from_secs(10)),
                pid_dir: None,
                cancel: None,
            })
            .unwrap_err();
        assert_eq!(refused.details["reason"], "host_only");

        let refused = project
            .run_project_agent(&ExecSpec {
                command: &command,
                dir: dir.path(),
                env: &[],
                passthrough: &[],
                timeout: Duration::from_secs(10),
                writable: None,
                network: false,
                deny_read: &[],
                allow_read: &[],
                deny_connect: &[],
                deny_ports: &[],
                mark: true,
                pid_dir: None,
            })
            .expect_err("refused");
        assert_eq!(refused.details["reason"], "host_only");
        assert!(!witness.exists(), "no process was started");
    }
}
