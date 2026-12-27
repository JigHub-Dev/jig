//! What the verifier remembers (`<project>/verify/state.json`) and what it publishes (`panel.json`).

use std::path::{Path, PathBuf};

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Hash, JigError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::green::NotRun;
use super::settings::{Raised, Rules};
use crate::util::Result;

/// How many flaky notes and closed incidents are kept.
pub const HISTORY_KEEP: usize = 50;

/// `@verde`: the last trunk state whose exact tree passed the battery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Green {
    /// The trunk transaction.
    pub tx: u64,
    /// Its manifest.
    pub manifest: Hash,
    /// When it became green, milliseconds since the epoch.
    pub time_ms: u64,
    /// `full`, `affected`, `receipt` or `unchanged`.
    pub scope: String,
    /// The run that proved it (a receipt file name), when one ran.
    #[serde(default)]
    pub run: Option<String>,
    /// What this green proves, in words (D114): "verde por lo tocado: 3 paquetes".
    #[serde(default)]
    pub kind: String,
    /// What the verification did not run, and why.
    #[serde(default)]
    pub not_run: Vec<NotRun>,
    /// Whether it was verified under the rules from before the tip's change to `jig.toml`.
    #[serde(default)]
    pub previous_rules: bool,
    /// Who ran what proves it.
    #[serde(default)]
    pub runner: serde_json::Value,
}

/// The author a broken trunk is attributed to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Responsible {
    /// Agent name.
    pub agent: String,
    /// The folder the change came from.
    #[serde(default)]
    pub folder: Option<String>,
    /// The transaction.
    pub tx: u64,
    /// Its motive.
    pub motive: String,
    /// Its task.
    pub task: String,
}

/// An open incident: the trunk fails and nobody could be shown to be the only cause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incident {
    /// Sequence number.
    pub id: u64,
    /// When it opened.
    pub opened_ms: u64,
    /// Why no reliable signal (see contract §4).
    pub reason: String,
    /// The tip that failed.
    pub tip: u64,
    /// The green it was compared with.
    #[serde(default)]
    pub green: Option<u64>,
    /// Changes that may be to blame.
    pub suspects: Vec<u64>,
    /// The single responsible.
    pub responsible: Responsible,
    /// Failing tests, when the output names them.
    pub tests: Vec<String>,
    /// One line.
    pub summary: String,
    /// The tail of the failing output.
    pub output_tail: String,
    /// Runs the investigation spent.
    pub runs: u64,
    /// Time of the first suspect change (how long the trunk has been broken is measured from it).
    #[serde(default)]
    pub broken_since_ms: u64,
    /// Whether a full run found it: only a full green closes it (F13).
    #[serde(default)]
    pub full: bool,
    /// The reversion made while it was open, if any.
    #[serde(default)]
    pub revert_tx: Option<u64>,
}

/// A closed incident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedIncident {
    /// Sequence number.
    pub id: u64,
    /// Why it had opened.
    pub reason: String,
    /// When it opened.
    pub opened_ms: u64,
    /// When it closed.
    pub closed_ms: u64,
    /// The green transaction that closed it (0 when it was dismissed by hand).
    pub closed_by: u64,
    /// Who dismissed it by hand and why (`jig verify --dismiss`), when that is how it closed.
    #[serde(default)]
    pub dismissed: Option<Dismissal>,
    /// The tip that failed.
    #[serde(default)]
    pub tip: u64,
    /// The green it was compared with.
    #[serde(default)]
    pub green: Option<u64>,
    /// The changes that may have been to blame, as they stood when it closed.
    #[serde(default)]
    pub suspects: Vec<u64>,
    /// The single responsible (`None` only for incidents closed by an older version).
    #[serde(default)]
    pub responsible: Option<Responsible>,
    /// The failing tests.
    #[serde(default)]
    pub tests: Vec<String>,
    /// One line.
    #[serde(default)]
    pub summary: String,
    /// The reversion that goes with it: the one that closed it, or one made while it was open.
    #[serde(default)]
    pub revert_tx: Option<u64>,
}

impl ClosedIncident {
    /// What is left of `inc` once it closes. `closed_by_revert` says that `closed_by` is a reversion.
    pub fn of(
        inc: Incident,
        closed_ms: u64,
        closed_by: u64,
        closed_by_revert: bool,
        dismissed: Option<Dismissal>,
    ) -> ClosedIncident {
        ClosedIncident {
            id: inc.id,
            reason: inc.reason,
            opened_ms: inc.opened_ms,
            closed_ms,
            closed_by,
            dismissed,
            tip: inc.tip,
            green: inc.green,
            suspects: inc.suspects,
            responsible: Some(inc.responsible),
            tests: inc.tests,
            summary: inc.summary,
            revert_tx: if closed_by_revert {
                Some(closed_by)
            } else {
                inc.revert_tx
            },
        }
    }
}

/// The incident a reversion goes with: the open one that noted it, or the closed one that names it.
pub fn incident_of_revert(
    revert_tx: u64,
    open: Option<&Incident>,
    history: &[ClosedIncident],
) -> Option<u64> {
    open.filter(|i| i.revert_tx == Some(revert_tx))
        .map(|i| i.id)
        .or_else(|| {
            history
                .iter()
                .rev()
                .find(|h| h.revert_tx == Some(revert_tx))
                .map(|h| h.id)
        })
}

/// An incident closed by hand (contract F9 §2.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dismissal {
    /// The agent that closed it.
    pub agent: String,
    /// The person the token authenticates; `None` over the local socket.
    #[serde(default)]
    pub person: Option<String>,
    /// Whether a person is known to have done it: over the local socket an agent looks the same.
    #[serde(default)]
    pub human_verified: bool,
    /// The reason it gave.
    pub reason: String,
}

/// A run that ended with no result about the code (it hit its time limit, the command was not found
/// or a signal killed it): not a broken trunk, nobody is blamed (contract F9 §2.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inconclusive {
    /// The tip that was being verified.
    pub tip: u64,
    /// When the run ended.
    pub time_ms: u64,
    /// Runs spent.
    pub runs: u64,
}

/// A failure that passed on the repeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flaky {
    /// The tip it happened on.
    pub tip: u64,
    /// The tests that failed once, when known.
    pub tests: Vec<String>,
    /// When.
    pub time_ms: u64,
}

/// The last verification run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    /// The tip it covered.
    pub tip: u64,
    /// `full`, `affected`, `receipt`, `unchanged`.
    pub scope: String,
    /// Whether it passed.
    pub ok: bool,
    /// Wall time.
    pub duration_ms: u64,
    /// When it ended.
    pub time_ms: u64,
    /// Who ran it.
    #[serde(default)]
    pub runner: serde_json::Value,
}

/// What the verifier knows about one test across rounds (contract F7 §9).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TestRecord {
    /// Rounds in which it failed twice.
    pub fails: u32,
    /// Times it failed and then passed on the repeat.
    pub flaky_passes: u32,
    /// Rounds in a row in which it failed twice.
    pub consecutive: u32,
    /// When it was last seen failing.
    pub last_ms: u64,
}

/// A failing test that was left alone because its history says it is unstable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suppressed {
    /// The tip of the round.
    pub tip: u64,
    /// The tests.
    pub tests: Vec<String>,
    /// When.
    pub time_ms: u64,
}

/// The most entries `test_history` keeps.
pub const TEST_HISTORY_KEEP: usize = 200;

/// Counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    /// Battery runs executed (searches included).
    pub runs: u64,
    /// Verifications that ended green.
    pub green_runs: u64,
    /// Verifications answered by a stored receipt.
    pub receipts_reused: u64,
    /// Failures that passed on the repeat.
    pub flaky: u64,
    /// Automatic reversions.
    pub reverts: u64,
    /// Incidents opened.
    pub incidents: u64,
    /// Runs that ended without a result about the code.
    pub inconclusive: u64,
    /// Runs spent searching for culprits.
    pub search_runs: u64,
    /// Total time the trunk was broken before a revert or an incident closed.
    pub ms_broken_total: u64,
    /// Of `runs`, those that ran only what failed (`rerun`).
    pub narrow_runs: u64,
    /// Rounds that left a failure alone because the test is known to be unstable.
    pub suppressed: u64,
    /// Failures held as interactions of two changes.
    pub interactions: u64,
}

/// A change blamed on the word of one executor that no other confirmed: not reverted, a person decides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Held {
    /// The change.
    pub tx: u64,
    /// The tip it was blamed at.
    pub tip: u64,
    pub agent: String,
    pub tests: Vec<String>,
    /// Who said what.
    pub said: Vec<String>,
    /// Runners whose full pass does not clear it: who vetoed, or who accused when nobody could answer.
    pub barred: Vec<jig_runner::queue::Named>,
    pub time_ms: u64,
}

/// Why the verifier cannot give a green to `tip` until something changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    pub tip: u64,
    /// One line, with the command that gets out of it when there is one.
    pub why: String,
}

/// A person's decision that the rules before `tx` no longer apply (`jig verify --accept-rules`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    pub tx: u64,
    pub reason: String,
    /// The person the token proved; `None` at this machine's terminal.
    pub person: Option<String>,
    pub human_verified: bool,
    pub time_ms: u64,
    /// The rules that stopped applying.
    pub waived: Vec<String>,
}

/// Everything durable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// `@verde`: the last green of any level.
    pub green: Option<Green>,
    /// `@verde-completo`: the last green of the full battery (F13). A full green moves both markers.
    pub green_full: Option<Green>,
    /// The last green that ran tests (not only `check`).
    pub green_tested: Option<Green>,
    /// The green rules in force (D114): the last satisfied, or else the first ones seen.
    pub rules: Option<Rules>,
    /// Stricter rules asked since, not satisfied yet.
    pub raised: Raised,
    /// The last change whose `jig.toml` `raised` has read.
    pub rules_tx: Option<u64>,
    /// The last change that touched `jig.toml` since `rules` were recorded.
    pub rules_change: Option<u64>,
    /// Why the tip can have no green.
    pub blocked: Option<Blocked>,
    /// What people accepted, newest last.
    pub accepted: Vec<Acceptance>,
    /// The open incident.
    pub incident: Option<Incident>,
    /// The last run that ended without a result (cleared when `@verde` advances).
    pub inconclusive: Option<Inconclusive>,
    /// The id the next incident gets.
    pub next_incident: u64,
    /// Affected-only verifications since the last full one.
    pub since_full: u32,
    /// The last tip the full battery was run on, whatever came of it: `full_when_idle` does not run it
    /// there again.
    pub full_tried: Option<u64>,
    /// Recent flaky failures.
    pub flaky: Vec<Flaky>,
    /// Recent closed incidents.
    pub history: Vec<ClosedIncident>,
    /// The last run.
    pub last_run: Option<LastRun>,
    /// The runs of the last verification that had a failure: what each was for and how long it took.
    pub breakdown: Option<serde_json::Value>,
    /// Counters.
    pub stats: Stats,
    /// Per test: how often it failed and passed again (F7 §9).
    pub test_history: std::collections::BTreeMap<String, TestRecord>,
    /// The last rounds that left unstable tests alone.
    pub suppressed: Vec<Suppressed>,
    /// Changes under suspicion, not reverted.
    pub held: Vec<Held>,
}

impl State {
    /// The last green that ran tests: a state from before D114 only has `green`, which says no kind.
    pub fn tested(&self) -> Option<&Green> {
        self.green_tested.as_ref().or_else(|| {
            self.green
                .as_ref()
                .filter(|g| g.kind.is_empty() && g.scope != "check")
        })
    }
}

/// Directory of the verifier's files.
pub fn dir(store_dir: &Path) -> PathBuf {
    store_dir.join("verify")
}

/// Loads `state.json`; absent or unreadable gives the empty state.
pub fn load(store_dir: &Path) -> State {
    let mut state: State = std::fs::read(dir(store_dir).join("state.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    // A state written before F13 has no `green_full`: a green whose scope was the full battery is one.
    if state.green_full.is_none()
        && let Some(g) = &state.green
        && is_full_scope(&g.scope)
    {
        state.green_full = Some(g.clone());
    }
    state
}

/// Whether a green of this scope proves the full battery: a full run, or a receipt (receipts are only
/// reused for the full command).
pub fn is_full_scope(scope: &str) -> bool {
    matches!(scope, "full" | "receipt")
}

/// Writes `state.json` durably.
pub fn save(store_dir: &Path, state: &State) -> Result<()> {
    let d = dir(store_dir);
    std::fs::create_dir_all(&d)?;
    write_atomic(
        &d.join("state.json"),
        &serde_json::to_vec_pretty(state)?,
        WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )
    .map_err(JigError::from)
}

/// Writes a durable JSON file under `verify/`.
pub fn write_json(store_dir: &Path, rel: &str, value: &Value, durable: bool) -> Result<()> {
    let path = dir(store_dir).join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_atomic(
        &path,
        &serde_json::to_vec_pretty(value)?,
        WriteOptions {
            mode: 0o600,
            durable,
        },
    )
    .map_err(JigError::from)
}

/// Reads a JSON file under `verify/`.
pub fn read_json(store_dir: &Path, rel: &str) -> Option<Value> {
    std::fs::read(dir(store_dir).join(rel))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
}

/// What an agent is told about its change that was reverted.
pub fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// The incident as the panel and the status line show it.
pub fn incident_json(i: &Incident) -> Value {
    json!({
        "id": i.id,
        "opened_ms": i.opened_ms,
        "reason": i.reason,
        "tip": i.tip,
        "green": i.green,
        "suspects": i.suspects,
        "responsible": {
            "agent": i.responsible.agent,
            "folder": i.responsible.folder,
            "tx": i.responsible.tx,
            "motive": i.responsible.motive,
            "task": i.responsible.task,
        },
        "tests": i.tests,
        "summary": i.summary,
        "runs": i.runs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_and_an_absent_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), State::default());
        let state = State {
            green: Some(Green {
                tx: 7,
                manifest: Hash([3; 32]),
                time_ms: 5,
                scope: "full".into(),
                run: None,
                kind: "verde completo (batería entera)".into(),
                not_run: Vec::new(),
                previous_rules: false,
                runner: serde_json::Value::Null,
            }),
            green_full: Some(Green {
                tx: 7,
                manifest: Hash([3; 32]),
                time_ms: 5,
                scope: "full".into(),
                run: None,
                kind: "verde completo (batería entera)".into(),
                not_run: Vec::new(),
                previous_rules: false,
                runner: serde_json::Value::Null,
            }),
            next_incident: 2,
            ..State::default()
        };
        save(dir.path(), &state).unwrap();
        assert_eq!(load(dir.path()), state);
    }

    #[test]
    fn clip_never_cuts_a_character() {
        assert_eq!(clip("áéíóú", 3), "á…");
        assert_eq!(clip("short", 10), "short");
    }
}

#[cfg(test)]
mod incident_link_tests {
    use super::*;

    fn open(id: u64, revert_tx: Option<u64>) -> Incident {
        Incident {
            id,
            opened_ms: 1,
            reason: "interaction".into(),
            tip: 5,
            green: Some(1),
            suspects: vec![3, 4],
            responsible: Responsible {
                agent: "a".into(),
                folder: None,
                tx: 4,
                motive: "m".into(),
                task: "t".into(),
            },
            tests: vec!["t::x".into()],
            summary: "falla".into(),
            output_tail: String::new(),
            runs: 2,
            broken_since_ms: 1,
            full: false,
            revert_tx,
        }
    }

    #[test]
    fn a_closed_incident_and_its_reversion_name_each_other() {
        let by_revert = ClosedIncident::of(open(1, None), 9, 6, true, None);
        assert_eq!(by_revert.revert_tx, Some(6));
        assert_eq!(by_revert.suspects, vec![3, 4]);
        assert_eq!(by_revert.responsible.as_ref().map(|r| r.tx), Some(4));
        let noted = ClosedIncident::of(open(2, Some(7)), 9, 8, false, None);
        assert_eq!(noted.revert_tx, Some(7));
        let history = [by_revert, noted];
        assert_eq!(incident_of_revert(6, None, &history), Some(1));
        assert_eq!(incident_of_revert(7, None, &history), Some(2));
        assert_eq!(
            incident_of_revert(10, Some(&open(3, Some(10))), &history),
            Some(3)
        );
        assert_eq!(incident_of_revert(11, Some(&open(3, None)), &history), None);
    }

    #[test]
    fn an_incident_closed_by_an_older_version_still_loads() {
        let old = r#"{"id":1,"reason":"r","opened_ms":1,"closed_ms":2,"closed_by":3}"#;
        let c: ClosedIncident = serde_json::from_str(old).unwrap();
        assert_eq!(
            (c.responsible, c.revert_tx, c.suspects.len()),
            (None, None, 0)
        );
    }
}
