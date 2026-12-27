//! The `[verify]` table of `jig.toml` (contract F4 §1).

// lang:file
use jig_types::tr;
use std::time::Duration;

use jig_core::Glob;
use jig_types::JigError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::ProjectConfig;
use crate::util::Result;

const MAX_SECONDS: u64 = 7 * 24 * 3600;

/// Default of [`VerifySettings::poll_ms`].
pub const DEFAULT_POLL_MS: u64 = 1000;
/// Default of [`VerifySettings::max_search_runs`].
pub const DEFAULT_MAX_SEARCH_RUNS: usize = 12;
/// Default of [`VerifySettings::full_every`].
pub const DEFAULT_FULL_EVERY: u32 = 5;
/// Default of [`VerifySettings::incident_recheck_s`].
pub const DEFAULT_INCIDENT_RECHECK_S: u64 = 900;
/// Default of [`VerifySettings::affected_timeout_s`].
pub const DEFAULT_AFFECTED_TIMEOUT_S: u64 = 120;

/// The `[verify]` table as written.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifySettings {
    /// Turns the verifier on (default off).
    pub enabled: Option<bool>,
    /// Labels a runner must have to run this project (`["macos", "aarch64"]`, P16).
    pub runs_on: Option<Vec<String>>,
    /// The full battery (default `[commands] test`).
    pub command: Option<String>,
    /// Seconds one run may take (default: the test time limit).
    pub timeout_s: Option<u64>,
    /// Minimum seconds between the end of a run and the start of the next (default 0).
    pub min_pause_s: Option<u64>,
    /// Milliseconds between looks at the tip (default 1000).
    pub poll_ms: Option<u64>,
    /// Runs a culprit search may spend (default 12).
    pub max_search_runs: Option<usize>,
    /// Whether a reliable culprit is reverted by itself (default true).
    pub auto_revert: Option<bool>,
    /// Command that picks what to test from the changed paths.
    pub affected: Option<String>,
    /// Template of the command that tests what `affected` picked (`{}` is the selection).
    pub run_affected: Option<String>,
    /// Template that tests what the change touches directly (`{}` is that selection, `{repeat}` the number of
    /// repetitions); the dependents go through `run_affected`. Without it, everything goes through
    /// `run_affected` as before (contract F12 §3).
    pub run_touched: Option<String>,
    /// How many times `{repeat}` says to repeat what the change touches (default 1, at most 20).
    pub repeat_touched: Option<u32>,
    /// With `affected`, every Nth verification is the full battery (default 5).
    pub full_every: Option<u32>,
    /// Seconds the `affected` command may run (default 120).
    pub affected_timeout_s: Option<u64>,
    /// Runs the whole battery on a tip that is green without it, once per tip, when nothing is being
    /// landed and no other run is due (default false). A new change takes over from it. Not in
    /// `mode = "manual"`.
    pub full_when_idle: Option<bool>,
    /// With an incident open and the tip unchanged, seconds between new looks at the failure
    /// (default 900): an environment that recovers closes the incident by itself.
    pub incident_recheck_s: Option<u64>,
    /// When the battery runs by itself (contract F6 §3): `manual` (only when asked: `jig verify --now`,
    /// `jig export --green --verify`), `idle` (in the background, only when the machine is quiet) or
    /// `continuous` (after every change). Without it: `continuous` when `enabled = true` (as before F6),
    /// `manual` otherwise. `enabled = false` switches the verifier off whatever the mode says.
    pub mode: Option<String>,
    /// With `mode = "idle"`: the one-minute load average must be below this (default 2.0).
    pub idle_load_below: Option<f64>,
    /// With `mode = "idle"`: a command (`sh -c`) that says the machine is busy with something the load
    /// does not show (another project's tests, a lock). Exit code 0 = busy: the battery does not start.
    /// Any other code = free. If it cannot be run (not found, not executable, killed, over its 10 s
    /// limit) the machine counts as free and the failure is noted in the activity log.
    pub busy_when: Option<String>,
    /// How to read a failing run (contract F7 §3): `go`, `cargo`, `vitest`, `playwright`, `tap`, `junit`
    /// or a pattern with the named groups `test`, `package`, `file`, `line`.
    pub failure_format: Option<String>,
    /// Command template that runs only what failed (F7 §4): `{tests}`, `{packages}`, `{test}`, `{crate}`…
    pub rerun: Option<String>,
    /// Command that lists the directories a package depends on, given `$JIG_PACKAGE` (F7 §5).
    pub deps: Option<String>,
    /// A test that failed and then passed is not searched for until it fails this many rounds in a row
    /// (default 3, F7 §9).
    pub flaky_threshold: Option<u32>,
    /// What counts as green (D114), for `export --green` and everything that needs a verified state:
    /// `full` (the default) the whole battery; `affected` the tests of what changed since the last green;
    /// `check` only `[commands] check`.
    pub green: Option<String>,
    /// Whether agents may run tests (`jig test`); default true.
    pub agents_test: Option<bool>,
    /// Test groups that run after the battery, some only when their paths changed (`[[verify.group]]`).
    pub group: Vec<TestGroup>,
    /// Removed by D114. Kept only so that `verify` and `export` can say what replaces it; it never
    /// stops `start`, `land`, `sync` or `release`.
    pub export_requires: Option<toml::Value>,
}

/// One `[[verify.group]]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestGroup {
    pub name: String,
    pub command: String,
    /// The group is skipped unless a path matching one of these changed since the last tested green.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unless_changed: Option<Vec<String>>,
}

/// What counts as green, weakest first.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GreenLevel {
    Check,
    Affected,
    #[default]
    Full,
}

impl GreenLevel {
    pub fn name(self) -> &'static str {
        match self {
            GreenLevel::Check => "check",
            GreenLevel::Affected => "affected",
            GreenLevel::Full => "full",
        }
    }
}

/// The commands a verification runs.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Commands {
    /// The full battery: `[verify] command` or `[commands] test`.
    pub battery: Option<String>,
    /// `[commands] check`.
    pub check: Option<String>,
    pub affected: Option<String>,
    pub run_affected: Option<String>,
    pub run_touched: Option<String>,
}

impl Commands {
    /// `old`, filled with what only `new` has where having it cannot narrow what runs.
    fn kept(old: &Commands, new: &Commands) -> Commands {
        Commands {
            battery: old.battery.clone().or_else(|| new.battery.clone()),
            check: old.check.clone().or_else(|| new.check.clone()),
            affected: old.affected.clone(),
            run_affected: old.run_affected.clone(),
            run_touched: old.run_touched.clone(),
        }
    }
}

/// The part of `jig.toml` a change must not be able to weaken for its own verification.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    pub green: GreenLevel,
    pub groups: Vec<TestGroup>,
    /// `None` when nobody recorded them: the tip's are used.
    pub commands: Option<Commands>,
    /// What a breaking change could switch off for its own round: whether and when the verifier runs
    /// (`enabled`, `mode`), whether it reverts, and how long a run may take.
    pub mode: Option<Mode>,
    pub auto_revert: Option<bool>,
    pub timeout_s: Option<u64>,
    /// How often a run is the whole battery, and after how many failures an unstable test is searched
    /// for. Here the smaller number is the stricter one.
    pub full_every: Option<u32>,
    pub flaky_threshold: Option<u32>,
}

/// The smaller of two recorded numbers; an unrecorded one does not count.
fn fewer(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    a.into_iter().chain(b).min()
}

/// What was asked to be stricter than the rules in force and has not been satisfied yet: it is not
/// forgotten if a later change takes it back.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Raised {
    pub green: Option<GreenLevel>,
    /// Groups the rules in force have no group of that name for, as last written.
    pub groups: Vec<TestGroup>,
    /// The verifier's own switches: raised when asked, without waiting for a green that satisfies them.
    pub mode: Option<Mode>,
    pub auto_revert: Option<bool>,
    pub timeout_s: Option<u64>,
    pub full_every: Option<u32>,
    pub flaky_threshold: Option<u32>,
}

impl Raised {
    /// Adds what one version of `jig.toml` asked beyond `base`.
    pub fn note(&mut self, base: &Rules, seen: &Rules) {
        if seen.green > self.green.unwrap_or(base.green).max(base.green) {
            self.green = Some(seen.green);
        }
        if seen.mode > self.mode.max(base.mode) {
            self.mode = seen.mode;
        }
        if seen.auto_revert > self.auto_revert.max(base.auto_revert) {
            self.auto_revert = seen.auto_revert;
        }
        if seen.timeout_s > self.timeout_s.max(base.timeout_s) {
            self.timeout_s = seen.timeout_s;
        }
        let now = fewer(self.full_every, base.full_every);
        if fewer(seen.full_every, now) != now {
            self.full_every = seen.full_every;
        }
        let now = fewer(self.flaky_threshold, base.flaky_threshold);
        if fewer(seen.flaky_threshold, now) != now {
            self.flaky_threshold = seen.flaky_threshold;
        }
        for group in &seen.groups {
            if base.groups.iter().any(|g| g.name == group.name) {
                continue;
            }
            self.groups.retain(|g| g.name != group.name);
            self.groups.push(TestGroup {
                unless_changed: None,
                ..group.clone()
            });
        }
    }

    /// Forgets what a reverted change raised.
    ///
    /// Known limit: who raised a value is not kept. If one change raised it, another lowered it and a
    /// third raised it to the same again, reverting the third forgets the first one's request too.
    pub fn take_back(&mut self, before: &Rules, after: &Rules) {
        if after.green > before.green && self.green == Some(after.green) {
            self.green = None;
        }
        if after.mode > before.mode && self.mode == after.mode {
            self.mode = None;
        }
        if after.auto_revert > before.auto_revert && self.auto_revert == after.auto_revert {
            self.auto_revert = None;
        }
        if after.timeout_s > before.timeout_s && self.timeout_s == after.timeout_s {
            self.timeout_s = None;
        }
        let lowered = |before: Option<u32>, after: Option<u32>| {
            after != before && fewer(before, after) == after
        };
        if lowered(before.full_every, after.full_every) && self.full_every == after.full_every {
            self.full_every = None;
        }
        if lowered(before.flaky_threshold, after.flaky_threshold)
            && self.flaky_threshold == after.flaky_threshold
        {
            self.flaky_threshold = None;
        }
        self.groups.retain(|g| {
            let of_it = |x: &TestGroup| x.name == g.name && x.command == g.command;
            !after.groups.iter().any(of_it) || before.groups.iter().any(of_it)
        });
    }

    pub fn on(&self, base: &Rules) -> Rules {
        let mut rules = base.clone();
        rules.green = rules.green.max(self.green.unwrap_or(GreenLevel::Check));
        rules.groups.extend(self.groups.iter().cloned());
        rules.mode = rules.mode.max(self.mode);
        rules.auto_revert = rules.auto_revert.max(self.auto_revert);
        rules.timeout_s = rules.timeout_s.max(self.timeout_s);
        rules.full_every = fewer(rules.full_every, self.full_every);
        rules.flaky_threshold = fewer(rules.flaky_threshold, self.flaky_threshold);
        rules
    }
}

impl Rules {
    /// The rules a verification of `new` runs under when `old` were in force: the stricter level; the
    /// commands of `old`; a group's skip rule only when `old` had that very group; and every group of
    /// `old` that `new` removes, renames or gives another command, run once more.
    pub fn strictest(old: &Rules, new: &Rules) -> Rules {
        let same = |a: &TestGroup, b: &TestGroup| a.name == b.name && a.command == b.command;
        let mut groups: Vec<TestGroup> = new
            .groups
            .iter()
            .map(|g| {
                let had = old
                    .groups
                    .iter()
                    .any(|o| same(o, g) && o.unless_changed == g.unless_changed);
                TestGroup {
                    unless_changed: g.unless_changed.clone().filter(|_| had),
                    ..g.clone()
                }
            })
            .collect();
        // Without their skip rule: a group that goes away runs once more.
        groups.extend(
            old.groups
                .iter()
                .filter(|o| !new.groups.iter().any(|g| same(o, g)))
                .map(|o| TestGroup {
                    unless_changed: None,
                    ..o.clone()
                }),
        );
        let commands = match (&old.commands, &new.commands) {
            (Some(o), Some(n)) => Some(Commands::kept(o, n)),
            (o, n) => o.clone().or_else(|| n.clone()),
        };
        Rules {
            green: old.green.max(new.green),
            groups,
            commands,
            // `None` is off or unrecorded: both are below any value.
            mode: old.mode.max(new.mode),
            auto_revert: old.auto_revert.max(new.auto_revert),
            timeout_s: old.timeout_s.max(new.timeout_s),
            full_every: fewer(old.full_every, new.full_every),
            flaky_threshold: fewer(old.flaky_threshold, new.flaky_threshold),
        }
    }

    /// What is in force after a green satisfied it and the tip asks for `asked`: nothing gets looser
    /// without a person (`jig verify --accept-rules`). The level, the mode, the reversion and the time
    /// limit only go up; a group of these stays, and stops being skippable if `asked` says so; a new
    /// group joins, and its skip rule waits. Of the commands, only a missing `battery` or `check` is
    /// taken ([`Commands::kept`]): changing or removing one, or adding one that narrows what runs, waits.
    pub fn adopt(&self, asked: &Rules) -> Rules {
        let same = |a: &TestGroup, b: &TestGroup| a.name == b.name && a.command == b.command;
        let mut groups = self.groups.clone();
        for group in &mut groups {
            if asked
                .groups
                .iter()
                .any(|a| same(a, group) && a.unless_changed.is_none())
            {
                group.unless_changed = None;
            }
        }
        for added in &asked.groups {
            if !groups.iter().any(|g| same(g, added)) {
                groups.push(TestGroup {
                    unless_changed: None,
                    ..added.clone()
                });
            }
        }
        let commands = match (&self.commands, &asked.commands) {
            (Some(o), Some(n)) => Some(Commands::kept(o, n)),
            (o, n) => o.clone().or_else(|| n.clone()),
        };
        Rules {
            green: self.green.max(asked.green),
            groups,
            commands,
            mode: self.mode.max(asked.mode),
            auto_revert: self.auto_revert.max(asked.auto_revert),
            timeout_s: self.timeout_s.max(asked.timeout_s),
            full_every: fewer(self.full_every, asked.full_every),
            flaky_threshold: fewer(self.flaky_threshold, asked.flaky_threshold),
        }
    }

    /// Takes back what a change the verifier reverted had put in: `before` and `after` are the rules
    /// around that change. What it added goes; what it replaced returns.
    pub fn take_back(&mut self, before: &Rules, after: &Rules) {
        fn back<T: PartialEq + Clone>(now: &mut T, before: &T, after: &T) {
            if before != after && now == after {
                now.clone_from(before);
            }
        }
        back(&mut self.green, &before.green, &after.green);
        back(&mut self.mode, &before.mode, &after.mode);
        back(
            &mut self.auto_revert,
            &before.auto_revert,
            &after.auto_revert,
        );
        back(&mut self.timeout_s, &before.timeout_s, &after.timeout_s);
        back(&mut self.full_every, &before.full_every, &after.full_every);
        back(
            &mut self.flaky_threshold,
            &before.flaky_threshold,
            &after.flaky_threshold,
        );
        if let (Some(now), Some(b), Some(a)) =
            (&mut self.commands, &before.commands, &after.commands)
        {
            back(&mut now.battery, &b.battery, &a.battery);
            back(&mut now.check, &b.check, &a.check);
            back(&mut now.affected, &b.affected, &a.affected);
            back(&mut now.run_affected, &b.run_affected, &a.run_affected);
            back(&mut now.run_touched, &b.run_touched, &a.run_touched);
        }
        for added in &after.groups {
            let was = before.groups.iter().find(|g| g.name == added.name);
            if was.is_some_and(|g| g.command == added.command) {
                continue;
            }
            let same = |g: &TestGroup| g.name == added.name && g.command == added.command;
            if let Some(at) = self.groups.iter().position(same) {
                match was {
                    Some(g) => self.groups[at] = g.clone(),
                    None => {
                        self.groups.remove(at);
                    }
                }
            }
        }
        // An adopted change of command left the old group beside the new one.
        let mut seen: Vec<(String, String)> = Vec::new();
        self.groups.retain(|g| {
            let key = (g.name.clone(), g.command.clone());
            let first = !seen.contains(&key);
            seen.push(key);
            first
        });
    }
}

/// The error of the key D114 removed, with the line that replaces it.
fn removed_key(value: &toml::Value) -> JigError {
    let line = match value.as_str() {
        Some("any") => "green = \"affected\"",
        _ => "green = \"full\"",
    };
    JigError::invalid(tr!(es: "jig.toml: [verify] export_requires ya no existe (D114): cambia la línea `export_requires = {value}` por `{line}` en [verify]", en: "jig.toml: [verify] export_requires no longer exists (D114): change the line `export_requires = {value}` to `{line}` in [verify]"))
    .with_details(json!({"reason": "removed_key", "key": "export_requires", "replacement": line}))
}

/// When the verifier runs the battery by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Mode {
    /// Only when someone asks.
    Manual,
    /// In the background, when the machine is quiet.
    Idle,
    /// After every change.
    Continuous,
}

impl Mode {
    /// The name used in `jig.toml` and in the panel.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Manual => "manual",
            Mode::Idle => "idle",
            Mode::Continuous => "continuous",
        }
    }
}

/// Default of [`VerifySettings::flaky_threshold`].
pub const DEFAULT_FLAKY_THRESHOLD: u32 = 3;

/// Default of [`VerifySettings::idle_load_below`].
pub const DEFAULT_IDLE_LOAD_BELOW: f64 = 2.0;

/// The settings with defaults filled in, for a project whose verifier is on and has something to run.
#[derive(Debug, Clone)]
pub struct Verify {
    /// The full battery, without the test groups (see [`Verify::whole`]).
    pub command: String,
    /// Whether `command` is a battery and not just `[commands] check` standing in for a missing one.
    pub battery: bool,
    /// `[commands] check`.
    pub check: Option<String>,
    /// What counts as green, and the test groups.
    pub rules: Rules,
    /// Time limit of one run.
    pub timeout: Duration,
    /// Pause between runs.
    pub min_pause: Duration,
    /// Poll interval.
    pub poll: Duration,
    /// Run budget of a culprit search.
    pub max_search_runs: usize,
    /// Whether to revert a reliable culprit.
    pub auto_revert: bool,
    /// The `affected` command.
    pub affected: Option<String>,
    /// The template that runs what it picked.
    pub run_affected: Option<String>,
    /// The template for what the change touches directly.
    pub run_touched: Option<String>,
    /// What `{repeat}` is replaced with.
    pub repeat_touched: u32,
    /// Every Nth verification is full.
    pub full_every: u32,
    /// Whether a quiet queue gets a full run of the tip.
    pub full_when_idle: bool,
    /// Time limit of `affected`.
    pub affected_timeout: Duration,
    /// How often an open incident on an unchanged tip is looked at again.
    pub incident_recheck: Duration,
    /// When it runs by itself.
    pub mode: Mode,
    /// The load (both the one- and the five-minute average) below which `idle` runs.
    pub idle_load_below: f64,
    /// The project's own "busy" condition for `idle`.
    pub busy_when: Option<String>,
    /// The analyzer of failing output, when configured.
    pub format: Option<jig_heal::Format>,
    /// The template that reruns only what failed.
    pub rerun: Option<String>,
    /// The dependency command.
    pub deps: Option<String>,
    /// Rounds in a row a known-unstable test must fail before it is searched for.
    pub flaky_threshold: u32,
}

impl Verify {
    /// The whole battery: `command` and every test group.
    pub(crate) fn whole(&self) -> String {
        let groups: Vec<String> = self
            .rules
            .groups
            .iter()
            .map(|g| g.command.clone())
            .collect();
        crate::affected::compose(Some(&self.command), &groups)
    }

    /// How a selection of `affected` becomes a command (the one path every place uses).
    pub(crate) fn templates(&self) -> crate::affected::Templates<'_> {
        crate::affected::Templates {
            run_affected: self.run_affected.as_deref(),
            run_touched: self.run_touched.as_deref(),
            repeat: self.repeat_touched,
            battery: Some(&self.command),
        }
    }
}

fn bad(message: String) -> JigError {
    JigError::invalid(message)
}

fn check_command(name: &str, command: &Option<String>) -> Result<()> {
    if let Some(c) = command
        && (c.trim().is_empty() || c.contains('\0'))
    {
        return Err(bad(
            tr!(es: "[verify] {name} está vacío o contiene un byte nulo", en: "[verify] {name} is empty or contains a null byte"),
        ));
    }
    Ok(())
}

fn check_range(name: &str, value: Option<u64>, lo: u64, hi: u64) -> Result<()> {
    if let Some(v) = value
        && !(lo..=hi).contains(&v)
    {
        return Err(bad(
            tr!(es: "[verify] {name} debe estar entre {lo} y {hi}, no {v}", en: "[verify] {name} must be between {lo} and {hi}, not {v}"),
        ));
    }
    Ok(())
}

impl VerifySettings {
    /// The labels a runner must have (empty: any).
    pub(crate) fn runs_on(&self) -> &[String] {
        self.runs_on.as_deref().unwrap_or_default()
    }

    /// The same as [`Verify::templates`] for a project whose verifier may be off: `battery` is the
    /// full command (`[verify] command` or `[commands] test`), when there is one.
    pub(crate) fn templates<'a>(
        &'a self,
        battery: Option<&'a str>,
    ) -> crate::affected::Templates<'a> {
        crate::affected::Templates {
            run_affected: self.run_affected.as_deref(),
            run_touched: self.run_touched.as_deref(),
            repeat: self.repeat_touched.unwrap_or(1),
            battery,
        }
    }

    /// Checks every setting; a configuration that fails never enters the trunk.
    pub fn validate(&self) -> Result<()> {
        check_command("command", &self.command)?;
        check_command("affected", &self.affected)?;
        check_command("run_affected", &self.run_affected)?;
        check_command("run_touched", &self.run_touched)?;
        if let Some(t) = &self.run_touched
            && !t.contains("{}")
        {
            return Err(bad(
                tr!(es: "[verify] run_touched debe contener {{}}", en: "[verify] run_touched must contain {{}}"),
            ));
        }
        check_range("repeat_touched", self.repeat_touched.map(u64::from), 1, 20)?;
        check_command("rerun", &self.rerun)?;
        check_command("deps", &self.deps)?;
        if let Some(f) = &self.failure_format {
            jig_heal::Format::parse(f).map_err(|e| bad(format!("[verify] {e}")))?;
        }
        if self.rerun.is_some() && self.failure_format.is_none() {
            return Err(bad(
                tr!(es: "[verify] rerun necesita failure_format (sin analizador no hay nombres que poner)", en: "[verify] rerun needs failure_format (without a parser there are no names to put in)"),
            ));
        }
        if let Some(t) = &self.rerun
            && ![
                "{tests}",
                "{tests_re}",
                "{tests_space}",
                "{test}",
                "{packages}",
                "{package}",
                "{crate}",
            ]
            .iter()
            .any(|p| t.contains(p))
        {
            return Err(bad(
                tr!(es: "[verify] rerun debe contener {{tests}}, {{tests_re}}, {{tests_space}}, {{test}}, {{packages}}, {{package}} o {{crate}}", en: "[verify] rerun must contain {{tests}}, {{tests_re}}, {{tests_space}}, {{test}}, {{packages}}, {{package}} or {{crate}}"),
            ));
        }
        check_range(
            "flaky_threshold",
            self.flaky_threshold.map(u64::from),
            1,
            100,
        )?;
        if let Some(t) = &self.run_affected
            && !t.contains("{}")
        {
            return Err(bad(
                tr!(es: "[verify] run_affected debe contener {{}}", en: "[verify] run_affected must contain {{}}"),
            ));
        }
        check_range("timeout_s", self.timeout_s, 1, MAX_SECONDS)?;
        check_range("min_pause_s", self.min_pause_s, 0, 86_400)?;
        check_range("poll_ms", self.poll_ms, 20, 60_000)?;
        check_range(
            "max_search_runs",
            self.max_search_runs.map(|v| v as u64),
            1,
            64,
        )?;
        check_range("full_every", self.full_every.map(u64::from), 1, 1000)?;
        check_range("affected_timeout_s", self.affected_timeout_s, 1, 3600)?;
        check_range("incident_recheck_s", self.incident_recheck_s, 1, 86_400)?;
        if let Some(m) = &self.mode
            && !matches!(m.as_str(), "manual" | "idle" | "continuous")
        {
            return Err(bad(
                tr!(es: "[verify] mode debe ser \"manual\", \"idle\" o \"continuous\", no {m:?}", en: "[verify] mode must be \"manual\", \"idle\" or \"continuous\", not {m:?}"),
            ));
        }
        if let Some(g) = &self.green
            && !matches!(g.as_str(), "full" | "affected" | "check")
        {
            return Err(bad(
                tr!(es: "[verify] green debe ser \"full\", \"affected\" o \"check\", no {g:?}", en: "[verify] green must be \"full\", \"affected\" or \"check\", not {g:?}"),
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        for group in &self.group {
            let name = &group.name;
            let valid = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
            if !valid {
                return Err(bad(
                    tr!(es: "[[verify.group]] name debe ser letras, dígitos, '-' o '_', no {name:?}", en: "[[verify.group]] name must be letters, digits, '-' or '_', not {name:?}"),
                ));
            }
            if !names.insert(name.as_str()) {
                return Err(bad(
                    tr!(es: "[[verify.group]] '{name}' está repetido", en: "[[verify.group]] '{name}' is repeated"),
                ));
            }
            if group.command.trim().is_empty() || group.command.contains('\0') {
                return Err(bad(
                    tr!(es: "[[verify.group]] '{name}': command está vacío o contiene un byte nulo", en: "[[verify.group]] '{name}': command is empty or contains a null byte"),
                ));
            }
            if let Some(paths) = &group.unless_changed {
                if paths.is_empty() {
                    return Err(bad(
                        tr!(es: "[[verify.group]] '{name}': unless_changed está vacío: quita la clave o da rutas", en: "[[verify.group]] '{name}': unless_changed is empty: remove the key or give paths"),
                    ));
                }
                for p in paths {
                    Glob::new(p).map_err(|e| bad(format!("[[verify.group]] '{name}': {e}")))?;
                }
            }
        }
        if let Some(l) = self.idle_load_below
            && !(0.1..=1000.0).contains(&l)
        {
            return Err(bad(
                tr!(es: "[verify] idle_load_below debe estar entre 0.1 y 1000, no {l}", en: "[verify] idle_load_below must be between 0.1 and 1000, not {l}"),
            ));
        }
        if self
            .busy_when
            .as_deref()
            .is_some_and(|c| c.trim().is_empty())
        {
            return Err(bad(
                tr!(es: "[verify] busy_when no puede estar vacío: pon un comando o quita la clave", en: "[verify] busy_when cannot be empty: give a command or remove the key")
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Whether the verifier is switched on in its old sense (`enabled = true`: it runs after every change
    /// unless `mode` says otherwise).
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// What `health` and every green say when `full_every` is written but `level` never uses it.
    pub(crate) fn ignored_full_every(&self, level: GreenLevel) -> Option<String> {
        let every = self.full_every.filter(|_| level != GreenLevel::Full)?;
        Some(
            tr!(es: "[verify] full_every = {every} no se aplica con green = \"{}\": no hay completos periódicos (jig verify --now --full pide uno)", en: "[verify] full_every = {every} does not apply with green = \"{}\": there are no periodic full runs (jig verify --now --full asks for one)", level.name()),
        )
    }

    /// The error `verify` and `export` answer while the removed key is still written.
    pub fn removed_keys(&self) -> Result<()> {
        match &self.export_requires {
            Some(v) => Err(removed_key(v)),
            None => Ok(()),
        }
    }

    /// Whether the project asked for verification: `enabled = true` or a `mode`, and not off. Without
    /// either, nothing promises that a change gets tested.
    pub fn declared(&self) -> bool {
        self.mode_resolved().is_some() && (self.enabled() || self.mode.is_some())
    }

    /// Whether agents may run tests.
    pub fn agents_test(&self) -> bool {
        self.agents_test.unwrap_or(true)
    }

    /// The mode in force, or `None` when the verifier is off (`enabled = false`).
    pub fn mode_resolved(&self) -> Option<Mode> {
        if self.enabled == Some(false) {
            return None;
        }
        Some(match self.mode.as_deref() {
            Some("idle") => Mode::Idle,
            Some("continuous") => Mode::Continuous,
            Some(_) => Mode::Manual,
            None if self.enabled == Some(true) => Mode::Continuous,
            None => Mode::Manual,
        })
    }
}

impl ProjectConfig {
    /// What counts as green, the test groups and the commands, as written.
    pub fn rules(&self) -> Rules {
        let v = &self.verify;
        Rules {
            green: match v.green.as_deref() {
                Some("check") => GreenLevel::Check,
                Some("affected") => GreenLevel::Affected,
                _ => GreenLevel::Full,
            },
            groups: v.group.clone(),
            commands: Some(Commands {
                battery: v.command.clone().or_else(|| self.commands.test.clone()),
                check: self.commands.check.clone(),
                affected: v.affected.clone(),
                run_affected: v.run_affected.clone(),
                run_touched: v.run_touched.clone(),
            }),
            mode: v.mode_resolved(),
            auto_revert: Some(v.auto_revert.unwrap_or(true)),
            timeout_s: Some(v.timeout_s.unwrap_or_else(|| self.test_timeout_s())),
            full_every: Some(v.full_every.unwrap_or(DEFAULT_FULL_EVERY)),
            flaky_threshold: Some(v.flaky_threshold.unwrap_or(DEFAULT_FLAKY_THRESHOLD)),
        }
    }

    /// The verifier's settings when it is on and has a command to run (`[verify] command` or
    /// `[commands] test`).
    pub fn verify_resolved(&self) -> Option<Verify> {
        self.verify_under(&self.rules())
    }

    /// The same under `rules`: their level, groups, commands, mode, reversion, time limit,
    /// `full_every` and `flaky_threshold`; the rest as written.
    pub fn verify_under(&self, rules: &Rules) -> Option<Verify> {
        let v = &self.verify;
        let mode = rules.mode.or_else(|| v.mode_resolved())?;
        let commands = rules
            .commands
            .clone()
            .or_else(|| self.rules().commands)
            .unwrap_or_default();
        let rules = rules.clone();
        let has_battery = commands.battery.is_some();
        let auto_revert = rules.auto_revert;
        let (full_every, flaky_threshold) = (rules.full_every, rules.flaky_threshold);
        let timeout = Duration::from_secs(
            rules
                .timeout_s
                .or(v.timeout_s)
                .unwrap_or_else(|| self.test_timeout_s()),
        );
        let command = commands.battery.or_else(|| {
            commands
                .check
                .clone()
                .filter(|_| rules.green == GreenLevel::Check)
        })?;
        Some(Verify {
            command,
            battery: has_battery,
            check: commands.check,
            rules,
            timeout,
            min_pause: Duration::from_secs(v.min_pause_s.unwrap_or(0)),
            poll: Duration::from_millis(v.poll_ms.unwrap_or(DEFAULT_POLL_MS)),
            max_search_runs: v.max_search_runs.unwrap_or(DEFAULT_MAX_SEARCH_RUNS),
            auto_revert: auto_revert.or(v.auto_revert).unwrap_or(true),
            affected: commands.affected,
            run_affected: commands.run_affected,
            run_touched: commands.run_touched,
            repeat_touched: v.repeat_touched.unwrap_or(1),
            full_every: full_every.or(v.full_every).unwrap_or(DEFAULT_FULL_EVERY),
            full_when_idle: v.full_when_idle.unwrap_or(false),
            affected_timeout: Duration::from_secs(
                v.affected_timeout_s.unwrap_or(DEFAULT_AFFECTED_TIMEOUT_S),
            ),
            incident_recheck: Duration::from_secs(
                v.incident_recheck_s.unwrap_or(DEFAULT_INCIDENT_RECHECK_S),
            ),
            mode,
            idle_load_below: v.idle_load_below.unwrap_or(DEFAULT_IDLE_LOAD_BELOW),
            busy_when: v.busy_when.clone().filter(|c| !c.trim().is_empty()),
            format: v
                .failure_format
                .as_deref()
                .and_then(|f| jig_heal::Format::parse(f).ok()),
            rerun: v.rerun.clone(),
            deps: v.deps.clone(),
            flaky_threshold: flaky_threshold
                .or(v.flaky_threshold)
                .unwrap_or(DEFAULT_FLAKY_THRESHOLD),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> ProjectConfig {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn it_is_off_by_default_and_takes_the_test_command() {
        let cfg = parse("[commands]\ntest = \"make test\"\n[verify]\nenabled = false\n");
        assert!(cfg.verify_resolved().is_none());
        let cfg = parse("[commands]\ntest = \"make test\"\n[verify]\nenabled = true\n");
        let v = cfg.verify_resolved().unwrap();
        assert_eq!(v.command, "make test");
        assert_eq!(
            v.mode,
            Mode::Continuous,
            "enabled = true keeps its old meaning"
        );
        assert!(v.auto_revert);
        assert_eq!(v.max_search_runs, DEFAULT_MAX_SEARCH_RUNS);
        // Nothing to run: the verifier has no command.
        assert!(
            parse("[verify]\nenabled = true\n")
                .verify_resolved()
                .is_none()
        );
    }

    #[test]
    fn verification_is_only_promised_where_it_was_asked_for() {
        let declared = |extra: &str| parse(extra).verify.declared();
        assert!(!declared(""));
        assert!(!declared("[verify]\nenabled = false\nmode = \"idle\"\n"));
        for asked in ["enabled = true", "mode = \"manual\"", "mode = \"idle\""] {
            assert!(declared(&format!("[verify]\n{asked}\n")), "{asked}");
        }
    }

    #[test]
    fn the_default_mode_is_manual_and_enabled_true_stays_continuous() {
        let t = "[commands]\ntest = \"make test\"\n";
        let mode = |extra: &str| {
            parse(&format!("{t}{extra}"))
                .verify_resolved()
                .map(|v| v.mode)
        };
        assert_eq!(mode(""), Some(Mode::Manual));
        assert_eq!(mode("[verify]\n"), Some(Mode::Manual));
        assert_eq!(mode("[verify]\nenabled = true\n"), Some(Mode::Continuous));
        assert_eq!(mode("[verify]\nmode = \"idle\"\n"), Some(Mode::Idle));
        assert_eq!(
            mode("[verify]\nenabled = true\nmode = \"manual\"\n"),
            Some(Mode::Manual)
        );
        assert_eq!(mode("[verify]\nenabled = false\nmode = \"idle\"\n"), None);
        let v = parse(&format!(
            "{t}[verify]\nmode = \"idle\"\nidle_load_below = 1.5\n"
        ))
        .verify_resolved()
        .unwrap();
        assert!((v.idle_load_below - 1.5).abs() < f64::EPSILON);
        let busy = parse(&format!(
            "{t}[verify]\nmode = \"idle\"\nbusy_when = \"pgrep -x cargo\"\n"
        ));
        assert!(busy.verify.validate().is_ok());
        assert_eq!(
            busy.verify_resolved().unwrap().busy_when.as_deref(),
            Some("pgrep -x cargo")
        );
        assert!(parse(t).verify_resolved().unwrap().busy_when.is_none());
        assert!(
            parse("[verify]\nbusy_when = \"  \"\n")
                .verify
                .validate()
                .is_err()
        );
        for bad_text in ["mode = \"sometimes\"", "idle_load_below = 0.0"] {
            assert!(
                parse(&format!("[verify]\n{bad_text}\n"))
                    .verify
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn green_is_full_by_default_and_the_removed_key_only_fails_when_asked() {
        assert_eq!(parse("[verify]\n").rules().green, GreenLevel::Full);
        assert_eq!(
            parse("[verify]\ngreen = \"check\"\n").rules().green,
            GreenLevel::Check
        );
        for (old, line) in [
            ("any", "green = \"affected\""),
            ("full", "green = \"full\""),
        ] {
            let cfg = parse(&format!("[verify]\nexport_requires = \"{old}\"\n"));
            // Validating (which `land` does) does not fail: the change that replaces the key must enter.
            cfg.validate().unwrap();
            let err = cfg.verify.removed_keys().unwrap_err();
            assert!(err.message.contains(line), "{}", err.message);
        }
    }

    #[test]
    fn the_strictest_rules_drop_new_skips_and_keep_the_higher_level() {
        let old = parse(
            "[verify]\ngreen = \"full\"\n[[verify.group]]\nname = \"a\"\ncommand = \"a\"\nunless_changed = [\"a/**\"]\n",
        )
        .rules();
        let new = parse(
            "[verify]\ngreen = \"check\"\n[[verify.group]]\nname = \"a\"\ncommand = \"a\"\nunless_changed = [\"a/**\"]\n[[verify.group]]\nname = \"b\"\ncommand = \"b\"\nunless_changed = [\"b/**\"]\n",
        )
        .rules();
        let got = Rules::strictest(&old, &new);
        assert_eq!(got.green, GreenLevel::Full);
        assert!(got.groups[0].unless_changed.is_some(), "the old skip stays");
        assert!(
            got.groups[1].unless_changed.is_none(),
            "the new one does not apply yet"
        );
        assert_eq!(Rules::strictest(&new, &new), new);
    }

    #[test]
    fn removing_renaming_or_emptying_a_group_keeps_the_old_one_for_its_verification() {
        let rules = |body: &str| parse(&format!("[verify]\n{body}")).rules();
        let old = rules("[[verify.group]]\nname = \"web\"\ncommand = \"t\"\n");
        for new in [
            "",
            "[[verify.group]]\nname = \"other\"\ncommand = \"t\"\n",
            "[[verify.group]]\nname = \"web\"\ncommand = \"true\"\n",
        ] {
            let new = rules(new);
            let got = Rules::strictest(&old, &new);
            assert!(got.groups.contains(&old.groups[0]), "{got:?}");
            assert_ne!(got, new);
            assert_eq!(Rules::strictest(&got, &new), got, "stable until proven");
        }
    }

    #[test]
    fn bad_values_are_refused_with_their_name() {
        for (text, needle) in [
            ("[verify]\npoll_ms = 5\n", "poll_ms"),
            ("[verify]\nmax_search_runs = 0\n", "max_search_runs"),
            ("[verify]\nrun_affected = \"cargo test\"\n", "{}"),
            ("[verify]\ncommand = \"  \"\n", "command"),
            ("[verify]\nfull_every = 0\n", "full_every"),
            ("[verify]\ngreen = \"fast\"\n", "green"),
            (
                "[[verify.group]]\nname = \"a b\"\ncommand = \"x\"\n",
                "name",
            ),
            (
                "[[verify.group]]\nname = \"w\"\ncommand = \"x\"\nunless_changed = []\n",
                "unless_changed",
            ),
        ] {
            let err = parse(text).verify.validate().unwrap_err();
            assert!(err.message.contains(needle), "{text}: {}", err.message);
        }
        assert!(toml::from_str::<ProjectConfig>("[verify]\nnope = 1\n").is_err());
        // F7: the analyzer must exist, a rerun needs one, and the advisor key is reserved (not accepted).
        for (text, needle) in [
            ("[verify]\nfailure_format = \"(\"\n", "failure_format"),
            ("[verify]\nrerun = \"go test {tests}\"\n", "failure_format"),
            (
                "[verify]\nfailure_format = \"go\"\nrerun = \"go test\"\n",
                "rerun",
            ),
            ("[verify]\nflaky_threshold = 0\n", "flaky_threshold"),
        ] {
            let err = parse(text).verify.validate().unwrap_err();
            assert!(err.message.contains(needle), "{text}: {}", err.message);
        }
        assert!(toml::from_str::<ProjectConfig>("[verify]\nadvisor = \"x\"\n").is_err());
        for (text, needle) in [
            ("[verify]\nrun_touched = \"go test\"\n", "run_touched"),
            ("[verify]\nrepeat_touched = 0\n", "repeat_touched"),
            ("[verify]\nrepeat_touched = 21\n", "repeat_touched"),
        ] {
            let err = parse(text).verify.validate().unwrap_err();
            assert!(err.message.contains(needle), "{text}: {}", err.message);
        }
        let v = parse(
            "[commands]\ntest = \"t\"\n[verify]\nrepeat_touched = 3\nrun_touched = \"go test -count={repeat} {}\"\n",
        );
        v.verify.validate().unwrap();
        assert_eq!(v.verify_resolved().unwrap().repeat_touched, 3);
        parse("[verify]\nfailure_format = \"go\"\nrerun = \"go test {packages} -run '{tests}'\"\ndeps = \"true\"\n")
            .verify
            .validate()
            .unwrap();
        parse("[verify]\nenabled = true\naffected = \"x\"\nrun_affected = \"t {}\"\n")
            .verify
            .validate()
            .unwrap();
    }
}
