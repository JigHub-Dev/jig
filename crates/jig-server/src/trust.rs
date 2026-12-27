//! What a project cloned from a server may run on this machine.
//!
//! Its `jig.toml` is the server's, so the commands in it run here only after the person at this machine
//! approves that exact set. The approval is kept beside the replica's store, never in a working folder,
//! and lasts while the set of the trunk's tip stays the same. Projects of this machine are not asked.

// lang:file

use jig_types::tr;
use std::path::PathBuf;

use jig_types::{ErrorCode, Hash, JigError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::ProjectConfig;
use crate::project::Project;
use crate::util::Result;

const TRUST_FILE: &str = "trust.json";
/// Written by `jig clone` in the home of a server: every project served there came from it, or from a
/// copy of one that did.
pub(crate) const SERVER_FILE: &str = "server.url";

/// One approved command, or a setting that changes what an approved command can reach.
pub(crate) type Item = (String, String);

#[derive(Serialize, Deserialize)]
struct Approval {
    server: String,
    hash: String,
    commands: Vec<Item>,
    /// `jig trust --always`: whatever this server's project declares from now on.
    #[serde(default)]
    always: bool,
}

/// Every command `cfg` declares, in a fixed order, with what widens what a command can see or write.
pub(crate) fn command_set(cfg: &ProjectConfig) -> Vec<Item> {
    let mut set = Vec::new();
    let mut add = |key: String, value: Option<String>| {
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            set.push((key, value));
        }
    };
    let list = |l: &[String]| (!l.is_empty()).then(|| l.join(", "));
    let c = &cfg.commands;
    add("[commands] test".into(), c.test.clone());
    add("[commands] check".into(), c.check.clone());
    add("[commands] agent_test".into(), c.agent_test.clone());
    add("[commands] setup".into(), c.setup.clone());
    add("[commands] relocate".into(), c.relocate.clone());
    for rule in &cfg.merge.rules {
        add(
            format!("[[merge.rules]] {}", rule.paths.join(", ")),
            rule.command.clone(),
        );
    }
    for zone in &cfg.zones {
        add(format!("[[zones]] {}", zone.name), zone.command.clone());
    }
    let v = &cfg.verify;
    add("[verify] command".into(), v.command.clone());
    for group in &v.group {
        add(
            format!("[[verify.group]] {}", group.name),
            Some(group.command.clone()),
        );
    }
    add("[verify] busy_when".into(), v.busy_when.clone());
    add("[verify] affected".into(), v.affected.clone());
    add("[verify] run_affected".into(), v.run_affected.clone());
    add("[verify] run_touched".into(), v.run_touched.clone());
    add("[verify] rerun".into(), v.rerun.clone());
    add("[verify] deps".into(), v.deps.clone());
    let r = &cfg.resolver;
    add("[resolver] command".into(), r.command.clone());
    add("[resolver] side_test".into(), r.side_test.clone());
    let p = &cfg.repair;
    add("[repair] command".into(), p.command.clone());
    if r.command.is_some() || p.command.is_some() {
        add(
            "[resolver] enabled".into(),
            r.enabled.map(|b| b.to_string()),
        );
        add("[resolver] on".into(), r.on.as_deref().and_then(list));
        add(
            "[resolver] sandbox".into(),
            r.sandbox.map(|b| b.to_string()),
        );
        add(
            "[resolver] network".into(),
            r.network.map(|b| b.to_string()),
        );
        add("[resolver] sandbox_write".into(), list(&r.sandbox_write));
        add(
            "[resolver] env_passthrough".into(),
            list(&r.env_passthrough),
        );
        add(
            "[resolver] auth_token_file".into(),
            r.auth_token_file.clone(),
        );
        add("[repair] enabled".into(), p.enabled.map(|b| b.to_string()));
        add("[repair] sandbox".into(), p.sandbox.map(|b| b.to_string()));
        add("[repair] network".into(), p.network.map(|b| b.to_string()));
        add(
            "[repair] sandbox_write".into(),
            p.sandbox_write.as_deref().and_then(list),
        );
        add(
            "[repair] env_passthrough".into(),
            p.env_passthrough.as_deref().and_then(list),
        );
        add("[repair] auth_token_file".into(), p.auth_token_file.clone());
    }
    if !set.is_empty() {
        let passed = list(&c.env_passthrough);
        if let Some(names) = passed {
            set.push(("[commands] env_passthrough".into(), names));
        }
    }
    set
}

fn set_hash(set: &[Item]) -> String {
    let bytes = serde_json::to_vec(set).unwrap_or_default();
    Hash::of(&bytes).to_hex()
}

impl Project {
    /// The server this project's configuration comes from; `None` for a project of this machine.
    fn config_origin(&self) -> Option<String> {
        if let Some(replica) = self.replica() {
            return Some(replica.url);
        }
        let url = std::fs::read_to_string(self.home.join(SERVER_FILE)).ok()?;
        Some(url.trim().to_string())
    }

    fn trust_file(&self) -> PathBuf {
        self.store.root_dir().join(TRUST_FILE)
    }

    fn approved(&self, server: &str) -> Option<Approval> {
        let bytes = std::fs::read(self.trust_file()).ok()?;
        let approval: Approval = serde_json::from_slice(&bytes).ok()?;
        (approval.server == server).then_some(approval)
    }

    /// Where `cfg` stands, `None` when nothing has to be asked: a project of this machine, or no command.
    /// Without `always`, `trusted` wants the trunk's set to be the approved one and nothing in `cfg`
    /// outside it.
    pub(crate) fn trust_state(&self, cfg: &ProjectConfig) -> Result<Option<Value>> {
        let Some(server) = self.config_origin() else {
            return Ok(None);
        };
        let wanted = command_set(cfg);
        if wanted.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.describe_trust(server, &wanted)?))
    }

    fn describe_trust(&self, server: String, wanted: &[Item]) -> Result<Value> {
        let tip = command_set(&self.tip_config()?);
        let hash = set_hash(&tip);
        let approval = self.approved(&server);
        let always = approval.as_ref().is_some_and(|a| a.always);
        let trusted = always
            || approval.is_some_and(|a| {
                a.hash == hash && wanted.iter().all(|item| a.commands.contains(item))
            });
        // The whole refusal, in one line: an agent that reads it asks its person and stops.
        let run = format!("jig --server {server} --project {} trust", self.name);
        let ask = tr!(
                es: "esperando aprobación humana: pide a tu persona que corra en su terminal «{run} --hash {hash}»; no reintentes",
                en: "waiting for human approval: ask your person to run “{run} --hash {hash}” in their terminal; do not retry"
        );
        Ok(json!({
            "server": server,
            "project": self.name,
            "hash": hash,
            "commands": tip,
            "trusted": trusted,
            "always": always,
            "ask": ask,
        }))
    }

    /// The one gate in front of the commands of a configuration that came from a server.
    pub(crate) fn require_trust(&self, cfg: &ProjectConfig) -> Result<()> {
        let Some(mut state) = self.trust_state(cfg)? else {
            return Ok(());
        };
        if state["trusted"] == true {
            return Ok(());
        }
        state["reason"] = json!("untrusted_commands");
        let ask = state["ask"].as_str().unwrap_or_default().to_string();
        Err(JigError::new(ErrorCode::Forbidden, ask).with_details(state))
    }

    /// `trust`: what the trunk declares and whether it is approved; with `approve`, records that set
    /// (with `always`, every later one too), only if it is still the trunk's; with `revoke`, forgets
    /// both kinds of approval.
    pub(crate) fn trust_op(
        &self,
        approve: Option<&str>,
        always: bool,
        revoke: bool,
    ) -> Result<Value> {
        let cfg = self.tip_config()?;
        if revoke {
            match std::fs::remove_file(self.trust_file()) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            jig_fs::sync_dir(self.store.root_dir())?;
        } else if let Some(wanted) = approve {
            self.record_approval(&cfg, wanted, always)?;
        }
        match self.config_origin() {
            Some(server) => self.describe_trust(server, &command_set(&cfg)),
            None => Ok(json!({"project": self.name, "commands": [], "trusted": true})),
        }
    }

    fn record_approval(&self, cfg: &ProjectConfig, wanted: &str, always: bool) -> Result<()> {
        let Some(server) = self.config_origin() else {
            return Err(JigError::invalid(tr!(
                    es: "{} es un proyecto de esta máquina: no hay nada que aprobar",
                    en: "{} is a project of this machine: there is nothing to approve",
                self.name
            )));
        };
        let commands = command_set(cfg);
        let hash = set_hash(&commands);
        if wanted != hash {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(
                        es: "la huella {wanted} no es la de las órdenes actuales ({hash}): revísalas de nuevo con jig trust",
                        en: "fingerprint {wanted} is not that of the current commands ({hash}): review them again with jig trust"
                ),
            ).with_next("jig trust"));
        }
        let always = always || self.approved(&server).is_some_and(|a| a.always);
        let bytes = serde_json::to_vec_pretty(&Approval {
            server,
            hash,
            commands,
            always,
        })?;
        jig_fs::write_atomic(
            &self.trust_file(),
            &bytes,
            jig_fs::WriteOptions {
                mode: 0o600,
                durable: true,
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> ProjectConfig {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn the_set_holds_every_command_and_what_widens_it() {
        let set = command_set(&cfg(
            "[commands]\ncheck = \"a\"\nsetup = \"b\"\nenv_passthrough = [\"X\"]\n\
             [[merge.rules]]\npaths = [\"l\"]\nrule = \"regenerate\"\ncommand = \"c\"\n\
             [resolver]\ncommand = \"d\"\nsandbox = false\n",
        ));
        let shown: Vec<&str> = set.iter().map(|(_, v)| v.as_str()).collect();
        assert_eq!(shown, ["a", "b", "c", "d", "false", "X"]);
    }

    #[test]
    fn turning_the_isolation_off_changes_the_set_to_approve() {
        for table in ["resolver", "repair"] {
            let toml = format!("[{table}]\ncommand = \"d\"\n");
            let confined = set_hash(&command_set(&cfg(&toml)));
            let open = set_hash(&command_set(&cfg(&format!("{toml}sandbox = false\n"))));
            assert_ne!(confined, open, "{table}");
        }
    }

    #[test]
    fn without_commands_there_is_nothing_to_approve() {
        assert!(command_set(&cfg("[commands]\nenv_passthrough = [\"X\"]\n")).is_empty());
    }
}
