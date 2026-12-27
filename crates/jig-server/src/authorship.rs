//! P14, shared mode (`[subagents] mode = "shared"`): several agents work in one folder, so the protection is
//! attribution, not isolation. The hooks tell the server which agent edited which file; the register lives in the
//! folder's own `.jig` (append-only while the draft lasts) and is dropped when the draft enters or the folder is
//! released. `land --mine` enters only the files one agent alone touched; a file two agents touched stays as draft
//! unless the caller says `--with-shared`, and a file nobody recorded (written by a `Bash` command) is never
//! guessed: it is reported as unattributed and stays in the folder.

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jig_types::{Change, JigError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::project::{FolderCtx, Project};
use crate::util::{Result, now_ms};

/// How often and when one agent touched a file.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Touch {
    first_ms: u64,
    last_ms: u64,
    edits: u64,
}

/// Who touched one file. The first agent to edit it holds the claim.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct FileClaim {
    owner: Option<String>,
    task: Option<String>,
    agents: BTreeMap<String, Touch>,
}

/// The register of one folder: path (relative to the folder) to claim.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Register {
    files: BTreeMap<String, FileClaim>,
}

fn load(file: &Path) -> Register {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store(file: &Path, register: &Register) -> Result<()> {
    if register.files.is_empty() {
        let _ = std::fs::remove_file(file);
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_vec(register).map_err(|e| JigError::invalid(e.to_string()))?;
    jig_fs::write_atomic(file, &text, jig_fs::WriteOptions::default())?;
    Ok(())
}

/// `raw` (absolute under `root`, or already relative) as a path relative to the folder; `None` outside it or
/// inside `.jig`.
fn rel_path(root: &Path, raw: &str) -> Option<String> {
    let given = Path::new(raw);
    let rel = if given.is_absolute() {
        given.strip_prefix(root).ok()?.to_path_buf()
    } else {
        given.to_path_buf()
    };
    let text = rel.to_string_lossy().to_string();
    let text = text.trim_start_matches("./").to_string();
    (!text.is_empty() && !text.starts_with("..") && text != ".jig" && !text.starts_with(".jig/"))
        .then_some(text)
}

/// What `land --mine` would do with a draft.
pub(crate) struct Selection {
    /// Draft paths that enter.
    pub chosen: BTreeSet<String>,
    /// Paths this agent touched together with others (they stay unless `--with-shared`).
    pub shared: Vec<Value>,
    /// Paths nobody recorded (a `Bash` command wrote them): never guessed.
    pub unattributed: Vec<String>,
    /// Paths only other agents touched.
    pub others: Vec<String>,
}

impl FolderCtx<'_> {
    fn authorship_file(&self) -> PathBuf {
        self.path().join(".jig").join("authorship.json")
    }

    /// Notes that `agent` edited `paths`. Returns the paths another agent had already claimed.
    pub(crate) fn authorship_record(
        &self,
        agent: &str,
        paths: &[String],
        task: Option<&str>,
    ) -> Result<Vec<Value>> {
        let file = self.authorship_file();
        let root = self.path();
        let mut register = load(&file);
        let now = now_ms();
        let mut foreign = Vec::new();
        for raw in paths {
            let Some(rel) = rel_path(&root, raw) else {
                continue;
            };
            let claim = register.files.entry(rel.clone()).or_default();
            if let Some(owner) = claim.owner.clone()
                && owner != agent
            {
                let since = claim.agents.get(&owner).map(|t| t.first_ms);
                foreign.push(json!({"path": rel, "owner": owner, "since_ms": since}));
            }
            if claim.owner.is_none() {
                claim.owner = Some(agent.to_string());
            }
            if claim.task.is_none() {
                claim.task = task.map(str::to_string).or_else(|| self.card.task.clone());
            }
            let touch = claim.agents.entry(agent.to_string()).or_default();
            if touch.first_ms == 0 {
                touch.first_ms = now;
            }
            touch.last_ms = now;
            touch.edits += 1;
        }
        store(&file, &register)?;
        Ok(foreign)
    }

    /// Who, other than `agent`, already touched each of `paths` (before an edit: for the `warn` / `block` policy).
    pub(crate) fn authorship_check(&self, agent: &str, paths: &[String]) -> Vec<Value> {
        let register = load(&self.authorship_file());
        let root = self.path();
        let mut out = Vec::new();
        for raw in paths {
            let Some(rel) = rel_path(&root, raw) else {
                continue;
            };
            let Some(claim) = register.files.get(&rel) else {
                continue;
            };
            let others: Vec<&String> = claim
                .agents
                .keys()
                .filter(|a| a.as_str() != agent)
                .collect();
            if others.is_empty() {
                continue;
            }
            let owner = claim
                .owner
                .clone()
                .filter(|o| o != agent)
                .or_else(|| others.first().map(|a| (*a).clone()));
            let since = owner
                .as_ref()
                .and_then(|o| claim.agents.get(o))
                .map(|t| t.first_ms);
            out.push(json!({"path": rel, "owner": owner, "since_ms": since, "agents": others}));
        }
        out
    }

    /// The whole register, for `jig` to show and for tests.
    pub(crate) fn authorship_list(&self) -> Value {
        let register = load(&self.authorship_file());
        let files: Vec<Value> = register
            .files
            .iter()
            .map(|(path, claim)| {
                json!({
                    "path": path,
                    "owner": claim.owner,
                    "task": claim.task,
                    "agents": claim.agents.keys().collect::<Vec<_>>(),
                    "shared": claim.agents.len() > 1,
                })
            })
            .collect();
        json!({"files": files})
    }

    /// Splits the draft `draft` into what `who` alone wrote (enters), what several wrote (stays unless
    /// `with_shared`), what nobody recorded (stays, said aloud) and what only others wrote.
    pub(crate) fn authorship_selection(
        &self,
        who: &str,
        with_shared: bool,
        draft: &[Change],
    ) -> Result<Selection> {
        if who.trim().is_empty() {
            return Err(JigError::invalid(
                msg!(
                    es: "--mine necesita saber quién eres: JIG_AGENT, --agent o --as <ruta del agente>",
                    en: "--mine needs to know who you are: JIG_AGENT, --agent or --as <agent path>"
                ).get(),
            ));
        }
        let register = load(&self.authorship_file());
        let mut selection = Selection {
            chosen: BTreeSet::new(),
            shared: Vec::new(),
            unattributed: Vec::new(),
            others: Vec::new(),
        };
        for change in draft {
            let path = change.path.as_str();
            match register.files.get(path) {
                None => selection.unattributed.push(path.to_string()),
                Some(claim) if !claim.agents.contains_key(who) => {
                    selection.others.push(path.to_string());
                }
                Some(claim) if claim.agents.len() > 1 => {
                    if with_shared {
                        selection.chosen.insert(path.to_string());
                    } else {
                        selection.shared.push(json!({
                            "path": path,
                            "agents": claim.agents.keys().collect::<Vec<_>>(),
                        }));
                    }
                }
                Some(_) => {
                    selection.chosen.insert(path.to_string());
                }
            }
        }
        Ok(selection)
    }

    /// Drops the entries of `landed` (or the whole register with `None`): what entered no longer needs a claim.
    pub(crate) fn authorship_forget(&self, landed: Option<&[String]>) {
        let file = self.authorship_file();
        let Some(paths) = landed else {
            let _ = std::fs::remove_file(&file);
            return;
        };
        let mut register = load(&file);
        for path in paths {
            register.files.remove(path);
        }
        let _ = store(&file, &register);
    }
}

impl Project {
    /// The `authorship` operation: `record` (a `PostToolUse` hook saw `agent_path` edit `paths`), `check` (who
    /// else touched them) and `list`.
    pub fn authorship_op(
        &self,
        folder: &str,
        action: &str,
        agent_path: &str,
        paths: &[String],
        task: Option<&str>,
    ) -> Result<Value> {
        self.with_folder(folder, |ctx| match action {
            "record" => {
                if agent_path.trim().is_empty() {
                    return Err(JigError::invalid(
                        msg!(
                            es: "authorship record necesita agent_path",
                            en: "authorship record needs agent_path"
                        )
                        .get(),
                    ));
                }
                ctx.require_busy()?;
                let foreign = ctx.authorship_record(agent_path, paths, task)?;
                Ok(json!({"recorded": paths.len(), "foreign": foreign}))
            }
            "check" => Ok(json!({"foreign": ctx.authorship_check(agent_path, paths)})),
            "list" => Ok(ctx.authorship_list()),
            other => Err(JigError::invalid(tr!(
                    es: "authorship: acción desconocida «{other}» (record, check o list)",
                    en: "authorship: unknown action “{other}” (record, check or list)"
            ))),
        })
    }
}
