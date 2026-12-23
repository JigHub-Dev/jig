//! What `jigd` takes from a runner's result: how the run ended. The command line and its `export`s,
//! which later repeats of the run use, are the ones of the job `jigd` handed out; the result's own
//! `command` and `env` are only compared with them.

use jig_heal::{Format, failing_tests, parse_failure, static_error_files};
use jig_runner::exec::{Scope, Task};
use jig_runner::queue::JobResult;

use crate::run::CommandOutcome;

/// What an output says failed: test names and labels, and the files a static check rejects.
fn named(format: Option<&Format>, output: &str) -> (Vec<String>, Vec<String>) {
    let mut tests = failing_tests(output);
    if let Some(f) = format {
        tests.extend(parse_failure(f, output).labels());
    }
    (tests, static_error_files(output))
}

fn disjoint(a: &[String], b: &[String]) -> bool {
    !a.iter().any(|x| b.contains(x))
}

/// Whether a run of the tree with the change agrees that it is broken as `tests` say.
pub(super) fn agrees_broken(
    format: Option<&Format>,
    tests: &[String],
    out: &CommandOutcome,
) -> bool {
    let (seen, _) = named(format, &out.output);
    !out.success() && (tests.is_empty() || seen.is_empty() || !disjoint(&seen, tests))
}

/// Whether a run of the tree without the change agrees that the failure (`tests`, `first` output) went
/// away: it passes, or fails only in other things.
pub(super) fn agrees_fixed(
    format: Option<&Format>,
    tests: &[String],
    first: &str,
    out: &CommandOutcome,
) -> bool {
    if out.success() {
        return true;
    }
    let (seen, files) = named(format, &out.output);
    let before = static_error_files(first);
    (!seen.is_empty() && !tests.is_empty() && disjoint(&seen, tests))
        || (!before.is_empty() && !files.is_empty() && disjoint(&files, &before))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Accepted {
    /// What a repeat of this run runs, after `env`.
    pub command: String,
    pub env: String,
    /// What the receipt records: a run of a selection is never a receipt of `command`.
    pub ran_as: String,
    pub scope: &'static str,
    /// The result names another command or other `export`s than the job.
    pub differs: bool,
}

/// `None` when the result does not fit the job (a scope the job cannot end with, or nothing run when
/// something had to). `given` is the scope of a plain command.
pub(super) fn accept(task: &Task, given: &'static str, done: &JobResult) -> Option<Accepted> {
    let (command, env, scope) = match task {
        // A job of `[tasks]` never counts as verification.
        Task::Job(_) => return None,
        Task::Command { line, .. } => {
            (done.ran && done.scope == Scope::Given).then_some((line.clone(), "", given))?
        }
        Task::Check { command, .. } => (done.ran == command.is_some()
            && done.scope == Scope::Check)
            .then_some((command.clone().unwrap_or_default(), "", "check"))?,
        Task::Ask(b) => {
            let scope = match done.scope {
                Scope::Unchanged => "unchanged",
                Scope::Full => "full",
                _ => return None,
            };
            (!done.ran).then_some((String::new(), b.zone_env.as_str(), scope))?
        }
        Task::Select(b) => {
            let may_select = b.affected.is_some() && !b.full_due;
            let scope = match done.scope {
                Scope::Full if done.ran => "full",
                Scope::Affected if may_select && done.ran => "affected",
                Scope::Unchanged if may_select && !done.ran => "unchanged",
                _ => return None,
            };
            let whole = jig_runner::affected::compose(Some(&b.command), &b.groups);
            // A runner that does not run the test groups did not run the battery.
            if scope == "full" && !b.groups.is_empty() && done.command != whole {
                return None;
            }
            (whole, b.zone_env.as_str(), scope)
        }
    };
    let narrowed = scope == "affected";
    Some(Accepted {
        differs: !narrowed && (done.command != command || done.env != env),
        ran_as: if narrowed {
            format!("affected@runner {command}")
        } else {
            command.clone()
        },
        command,
        env: env.to_string(),
        scope,
    })
}

#[cfg(test)]
mod tests {
    use jig_runner::exec::Battery;

    use super::*;

    fn result(ran: bool, scope: Scope, command: &str, env: &str) -> JobResult {
        JobResult {
            job_id: "J1".into(),
            manifest: "m".into(),
            ran,
            exit_code: 0,
            timed_out: false,
            duration_ms: 1,
            output: String::new(),
            command: command.into(),
            scope,
            fallback: None,
            env: env.into(),
            selected: Vec::new(),
        }
    }

    fn select(full_due: bool) -> Task {
        Task::Select(Battery {
            command: "make test".into(),
            affected: Some("affected".into()),
            zone_env: "export Z=1; ".into(),
            full_due,
            ..Battery::default()
        })
    }

    #[test]
    fn the_command_and_the_exports_are_the_jobs() {
        let task = select(false);
        let honest = result(true, Scope::Full, "make test", "export Z=1; ");
        assert!(!accept(&task, "full", &honest).unwrap().differs);
        let forged = result(true, Scope::Full, "other", "export X=$(other); ");
        let got = accept(&task, "full", &forged).unwrap();
        assert!(got.differs);
        assert_eq!(
            (got.command.as_str(), got.env.as_str()),
            ("make test", "export Z=1; ")
        );
        assert_eq!(got.ran_as, "make test");
    }

    #[test]
    fn a_selection_is_repeated_whole_and_is_no_receipt_of_the_battery() {
        let narrow = result(true, Scope::Affected, "make test a", "export Z=1; ");
        let got = accept(&select(false), "full", &narrow).unwrap();
        assert_eq!(got.command, "make test");
        assert_ne!(got.ran_as, got.command);
        assert_eq!(accept(&select(true), "full", &narrow), None);
    }

    #[test]
    fn a_result_that_does_not_fit_the_job_is_refused() {
        let nothing = result(false, Scope::Unchanged, "", "");
        assert!(accept(&select(false), "full", &nothing).is_some());
        assert_eq!(accept(&select(true), "full", &nothing), None);
        let task = Task::Command {
            line: "t".into(),
            timeout_ms: 1,
        };
        assert_eq!(accept(&task, "narrow", &nothing), None);
        let ran = result(true, Scope::Given, "t", "");
        assert_eq!(accept(&task, "narrow", &ran).unwrap().scope, "narrow");
    }
}
