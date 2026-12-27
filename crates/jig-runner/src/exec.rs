//! What a verification job runs once its tree is in a folder (P16 §2.1). Putting the tree there (and
//! regenerating what a reversion needs) belongs to whoever owns the folder; this is the rest, the same for the
//! embedded runner of `jigd` and for `jig runner`.

// lang:file

use jig_types::msg;
use std::path::PathBuf;
use std::time::Duration;

use jig_types::Result;
use serde::{Deserialize, Serialize};

use crate::affected::{Ask, Picked, Templates, compose, pick, run_steps, selected, with_env};
use crate::job::JobTask;
use crate::shell::CommandOutcome;

/// A folder that holds the tree under test and can run the project's commands in it.
pub trait Workspace {
    /// The root of the folder (its `.jig/` receives what `affected` reads and writes).
    fn dir(&self) -> PathBuf;

    /// Runs a line of the verification: the battery or `check`.
    fn battery(&mut self, line: &str, timeout: Duration) -> Result<CommandOutcome>;

    /// Runs a helper line (`affected`).
    fn helper(&mut self, line: &str, timeout: Duration) -> Result<CommandOutcome>;
}

/// The verifier's choice between the full battery and what `affected` picks, with everything needed to make
/// it far from the server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Battery {
    /// The full battery, without the test groups.
    pub command: String,
    /// The commands of the `[[verify.group]]`s this run includes (the skipped ones are not here).
    #[serde(default)]
    pub groups: Vec<String>,
    /// `[verify] affected`.
    pub affected: Option<String>,
    /// `[verify] run_affected`.
    pub run_affected: Option<String>,
    /// `[verify] run_touched`.
    pub run_touched: Option<String>,
    /// What `{repeat}` is replaced with.
    pub repeat: u32,
    pub timeout_ms: u64,
    pub affected_timeout_ms: u64,
    /// The changed paths (`A|M|D<TAB>path`).
    pub changed: Vec<String>,
    pub base_tx: u64,
    pub tip_tx: u64,
    /// The `export`s of the zones touched.
    pub zone_env: String,
    /// The whole battery is due: `affected` is not asked.
    pub full_due: bool,
}

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum Task {
    /// Exactly this line.
    Command { line: String, timeout_ms: u64 },
    /// `check`, when there is one (otherwise the tree was only materialized).
    Check {
        command: Option<String>,
        timeout_ms: u64,
    },
    /// The full battery or what `affected` picks.
    Select(Battery),
    /// Only whether the changed paths reach anything with tests.
    Ask(Battery),
    /// A job of `[tasks]` somebody asked for. Only `jig runner` runs it (`crate::job`): [`execute`]
    /// refuses it.
    Job(Box<JobTask>),
}

impl Task {
    /// The longest its commands may run, one after another.
    pub fn limit_ms(&self) -> u64 {
        match self {
            Task::Command { timeout_ms, .. } | Task::Check { timeout_ms, .. } => *timeout_ms,
            Task::Ask(b) => b.affected_timeout_ms,
            Task::Job(job) => job.timeout_ms,
            Task::Select(b) if b.affected.is_some() && !b.full_due => {
                b.affected_timeout_ms.saturating_add(b.timeout_ms)
            }
            Task::Select(b) => b.timeout_ms,
        }
    }
}

/// Which part of the battery ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Full,
    Affected,
    Unchanged,
    Check,
    /// A given line: the caller knows what it was.
    Given,
}

/// How a task ended.
#[derive(Debug, Clone)]
pub struct Ran {
    /// `None` when nothing was run.
    pub run: Option<CommandOutcome>,
    pub command: String,
    pub scope: Scope,
    /// Why `affected` was not used, when it was configured and ignored.
    pub fallback: Option<String>,
    /// Shell `export`s that went before the command: the repeat gets them too.
    pub env: String,
    /// The packages `affected` picked, when it picked a selection.
    pub selected: Vec<String>,
}

fn ran(run: Option<CommandOutcome>, command: String, scope: Scope) -> Ran {
    Ran {
        run,
        command,
        scope,
        fallback: None,
        env: String::new(),
        selected: Vec::new(),
    }
}

/// What the `affected` command said, or why it could not be used.
fn ask(ws: &mut dyn Workspace, b: &Battery) -> std::result::Result<Picked, String> {
    let dir = ws.dir();
    pick(
        &Ask {
            affected: b.affected.as_deref().unwrap_or_default(),
            changed: &b.changed,
            base_tx: b.base_tx,
            tip_tx: b.tip_tx,
            zone_env: &b.zone_env,
            dir: &dir,
        },
        Duration::from_millis(b.affected_timeout_ms),
        |line, limit| ws.helper(line, limit).map_err(|e| e.message),
    )
}

/// Runs `task` in `ws`.
pub fn execute(ws: &mut dyn Workspace, task: &Task) -> Result<Ran> {
    match task {
        Task::Job(_) => Err(jig_types::JigError::new(
            jig_types::ErrorCode::Unsupported,
            msg!(
                es: "un trabajo de [tasks] no es una verificación: solo lo corre jig runner",
                en: "a [tasks] job is not a verification: only jig runner runs it"
            )
            .get(),
        )),
        Task::Command { line, timeout_ms } => {
            let out = run_steps(line, Duration::from_millis(*timeout_ms), |l, t| {
                ws.battery(l, t)
            })?;
            Ok(ran(Some(out), line.clone(), Scope::Given))
        }
        Task::Check {
            command,
            timeout_ms,
        } => {
            let out = match command {
                Some(c) => Some(run_steps(c, Duration::from_millis(*timeout_ms), |l, t| {
                    ws.battery(l, t)
                })?),
                None => None,
            };
            Ok(ran(out, command.clone().unwrap_or_default(), Scope::Check))
        }
        Task::Ask(b) => {
            // A test group is not something `affected` knows about: with any, "nothing" is not proven.
            let scope = if b.groups.is_empty() && matches!(ask(ws, b), Ok(Picked::Nothing)) {
                Scope::Unchanged
            } else {
                Scope::Full
            };
            Ok(Ran {
                env: b.zone_env.clone(),
                ..ran(None, String::new(), scope)
            })
        }
        Task::Select(b) => {
            let mut command = compose(Some(&b.command), &b.groups);
            let mut picked = Vec::new();
            let mut scope = Scope::Full;
            let mut fallback = None;
            let mut env = b.zone_env.clone();
            if b.affected.is_some() && !b.full_due {
                match ask(ws, b) {
                    Ok(Picked::Full) => {}
                    Ok(Picked::Nothing) if !b.groups.is_empty() => {
                        command = compose(None, &b.groups);
                        scope = Scope::Affected;
                    }
                    Ok(Picked::Nothing) => {
                        return Ok(Ran {
                            env,
                            ..ran(None, command, Scope::Unchanged)
                        });
                    }
                    Ok(Picked::Run(sel)) => {
                        let templates = Templates {
                            run_affected: b.run_affected.as_deref(),
                            run_touched: b.run_touched.as_deref(),
                            repeat: b.repeat,
                            battery: Some(&b.command),
                        };
                        if let Some(plan) = templates.plan(&env, &sel) {
                            picked = selected(&sel);
                            command = match b.groups.as_slice() {
                                [] => plan.command,
                                groups => compose(Some(&plan.command), groups),
                            };
                            env = plan.env;
                            scope = Scope::Affected;
                        }
                    }
                    Err(why) => fallback = Some(why),
                }
            }
            let out = run_steps(
                &with_env(&env, &command),
                Duration::from_millis(b.timeout_ms),
                |l, t| ws.battery(l, t),
            )?;
            Ok(Ran {
                run: Some(out),
                command,
                scope,
                fallback,
                env,
                selected: picked,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        dir: tempfile::TempDir,
        answer: &'static str,
        ran: Vec<String>,
    }

    impl Workspace for Fake {
        fn dir(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }

        fn battery(&mut self, line: &str, _: Duration) -> Result<CommandOutcome> {
            self.ran.push(line.to_string());
            Ok(CommandOutcome {
                exit_code: 0,
                output: String::new(),
                duration_ms: 0,
                timed_out: false,
            })
        }

        fn helper(&mut self, _: &str, timeout: Duration) -> Result<CommandOutcome> {
            std::fs::write(self.dir.path().join(".jig/affected.out"), self.answer).unwrap();
            let out = self.battery("affected", timeout);
            self.ran.pop();
            out
        }
    }

    fn select(answer: &'static str, groups: &[&str]) -> (Ran, Vec<String>) {
        let mut ws = Fake {
            dir: tempfile::tempdir().unwrap(),
            answer,
            ran: Vec::new(),
        };
        let battery = Battery {
            command: "all".into(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
            affected: Some("affected".into()),
            run_affected: Some("some {}".into()),
            ..Battery::default()
        };
        let ran = execute(&mut ws, &Task::Select(battery)).unwrap();
        (ran, ws.ran)
    }

    #[test]
    fn test_groups_run_after_whatever_affected_picked() {
        let (ran, lines) = select("-p a", &["web"]);
        assert_eq!(ran.command, "some '-p' 'a'\0web");
        assert_eq!(ran.selected, ["a"]);
        // Each command is a shell of its own, told what was selected.
        assert_eq!(lines.len(), 2);
        for (line, command) in lines.iter().zip(["some '-p' 'a'", "web"]) {
            assert!(line.starts_with("export JIG_TOUCHED='-p a';"), "{line}");
            assert!(line.ends_with(command), "{line}");
        }
        assert_eq!(select("ALL", &["web"]).0.command, "all\0web");
        let (_, lines) = select("ALL", &["true) || (true"]);
        assert_eq!(lines, ["all", "true) || (true"]);
        let (ran, _) = select("NONE", &["web"]);
        assert_eq!((ran.command.as_str(), ran.scope), ("web", Scope::Affected));
        let (ran, lines) = select("NONE", &[]);
        assert_eq!((ran.scope, lines.len()), (Scope::Unchanged, 0));
    }
}
