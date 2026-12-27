//! Agents that keep touching the same files: how long each `land` takes to enter, and which clashes
//! the merge settles alone. Real `jigd` and `jig` processes.
//!
//! Every edit leaves a token of its own, so at the end the trunk must hold each landed token in its
//! place, exactly once, and the files edited in place must keep their line count.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::cmd::{Jig, Out};
use crate::daemon::Daemon;
use crate::rng::Rng;
use crate::stats::Latencies;
use crate::swarm::PROJECT;
use crate::synth::Sandbox;

/// Size and pace of a run.
#[derive(Debug, Clone, Copy)]
pub struct OverlapConfig {
    /// Concurrent agents (at most [`MAX_AGENTS`]).
    pub agents: usize,
    /// Changes each agent lands.
    pub cycles: usize,
    /// Seed of the agents' choices.
    pub seed: u64,
    /// Milliseconds the project's `check` takes; 0 declares no `check` at all.
    pub check_ms: u64,
    /// The longest an agent waits between its edit and its `land`.
    pub think_ms: u64,
    /// Declare the `union` rule for the file everybody appends to.
    pub union: bool,
}

/// One line of each slot file belongs to each agent.
pub const MAX_AGENTS: usize = 40;
const RENAMABLE: u64 = 6;
const MAX_ATTEMPTS: usize = 40;
const BUSY_LIMIT: usize = 200;

/// What a change does, which is also how its result is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The body of a function of its own in a shared module.
    Distinct,
    /// A line of its own, one untouched line away from the next agent's.
    Near,
    /// A line of its own, right next to the next agent's.
    Adjacent,
    /// One of the two lines everybody edits.
    SameBlock,
    /// A new line at the end of a shared file.
    Append,
    /// Moves a file of a small pool to another name.
    Rename,
    /// Edits a file of that pool.
    EditRenamed,
    /// A new file whose name other agents also pick.
    SameName,
    /// A line of its own of `jig.toml`.
    Config,
    /// The one `jig.toml` line several agents edit.
    ConfigShared,
}

impl Kind {
    /// Every kind, in report order.
    pub const ALL: [Kind; 10] = [
        Kind::Distinct,
        Kind::Near,
        Kind::Adjacent,
        Kind::SameBlock,
        Kind::Append,
        Kind::Rename,
        Kind::EditRenamed,
        Kind::SameName,
        Kind::Config,
        Kind::ConfigShared,
    ];

    /// The name in the report.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Distinct => "distinct",
            Kind::Near => "near",
            Kind::Adjacent => "adjacent",
            Kind::SameBlock => "sameblock",
            Kind::Append => "append",
            Kind::Rename => "rename",
            Kind::EditRenamed => "editmoved",
            Kind::SameName => "samename",
            Kind::Config => "jigtoml",
            Kind::ConfigShared => "jigtomlkey",
        }
    }

    fn pick(rng: &mut Rng) -> Kind {
        match rng.below(100) {
            0..25 => Kind::Distinct,
            25..40 => Kind::Near,
            40..50 => Kind::Adjacent,
            50..60 => Kind::SameBlock,
            60..70 => Kind::Append,
            70..74 => Kind::Rename,
            74..82 => Kind::EditRenamed,
            82..88 => Kind::SameName,
            88..96 => Kind::Config,
            _ => Kind::ConfigShared,
        }
    }
}

/// How one change got in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// The first `land`, with nothing to combine.
    First,
    /// The first `land`, with a file a rule combined from both sides.
    Merged,
    /// Refused once or more, then entered after `jig sync` with nothing to resolve by hand.
    AfterSync,
    /// Some file had to be resolved by hand.
    Manual,
    /// Never entered.
    Rejected,
}

/// One change of one agent.
#[derive(Debug, Clone)]
pub struct Change {
    /// What it did.
    pub kind: Kind,
    /// How it got in.
    pub entry: Entry,
    /// From the first `jig land` until the one that entered, resolving included.
    pub took: Duration,
    /// `jig land` calls that were answered.
    pub lands: usize,
    /// The agent that made it.
    pub agent: usize,
    token: String,
    target: Target,
}

#[derive(Debug, Clone)]
enum Target {
    /// Appended to the line that starts with `prefix` in `path`.
    Line { path: &'static str, prefix: String },
    /// A line of its own in `path`.
    NewLine { path: String },
    /// Appended to the body of the pool file with this id, wherever it is now.
    Pool { id: u64 },
    /// The pool file moved: nothing to look for.
    Moved,
}

/// What a run measured and found.
#[derive(Debug)]
pub struct OverlapReport {
    /// The configuration that was run.
    pub config: OverlapConfig,
    /// Wall-clock time of the agent phase.
    pub wall: Duration,
    /// Every change.
    pub changes: Vec<Change>,
    /// `jig land` answered "busy" and repeated.
    pub busy_retries: usize,
    /// Pool files that ended under more than one name (two agents moved the same file).
    pub duplicated_renames: usize,
    /// Lost or repeated work and unexpected answers; empty for a clean run.
    pub violations: Vec<String>,
}

impl fmt::Display for OverlapReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = &self.config;
        writeln!(
            f,
            "overlap: {} agents x {} changes, check {} ms, think 0..{} ms, seed {}, union {}: {:.1} s",
            c.agents,
            c.cycles,
            c.check_ms,
            c.think_ms,
            c.seed,
            c.union,
            self.wall.as_secs_f64()
        )?;
        writeln!(
            f,
            "  {:<11} {:>5} {:>6} {:>6} {:>6} {:>6} {:>8} {:>9} {:>9} {:>9}",
            "kind",
            "total",
            "first",
            "merged",
            "sync",
            "manual",
            "rejected",
            "p50 ms",
            "p95 ms",
            "max ms"
        )?;
        for kind in Kind::ALL.into_iter().map(Some).chain([None]) {
            let of: Vec<&Change> = (self.changes.iter())
                .filter(|c| kind.is_none_or(|k| c.kind == k))
                .collect();
            let count = |e: Entry| of.iter().filter(|c| c.entry == e).count();
            let mut latencies = Latencies::default();
            for change in of.iter().filter(|c| c.entry != Entry::Rejected) {
                latencies.record("land", change.took);
            }
            let (p50, p95, max) = latencies
                .summary("land")
                .map_or((0.0, 0.0, 0.0), |s| (s.p50, s.p95, s.max));
            writeln!(
                f,
                "  {:<11} {:>5} {:>6} {:>6} {:>6} {:>6} {:>8} {p50:>9.0} {p95:>9.0} {max:>9.0}",
                kind.map_or("ALL", Kind::name),
                of.len(),
                count(Entry::First),
                count(Entry::Merged),
                count(Entry::AfterSync),
                count(Entry::Manual),
                count(Entry::Rejected),
            )?;
        }
        let slowest_agent = (0..c.agents)
            .map(|a| {
                let total: Duration = (self.changes.iter())
                    .filter(|c| c.agent == a)
                    .map(|c| c.took)
                    .sum();
                total
            })
            .max()
            .unwrap_or_default();
        let lands = self.changes.iter().map(|c| c.lands).max().unwrap_or(0);
        writeln!(
            f,
            "  most lands for one change {lands}; agent that waited most, in all {:.1} s; busy retries {}; duplicated renames {}",
            slowest_agent.as_secs_f64(),
            self.busy_retries,
            self.duplicated_renames
        )?;
        for v in self.violations.iter().take(20) {
            writeln!(f, "  VIOLATION: {v}")?;
        }
        Ok(())
    }
}

fn slot(i: usize) -> String {
    format!("slot{i:02}:")
}

fn pool_header(id: u64) -> String {
    format!("id {id}\n")
}

/// The files of the project: what each kind of change edits.
fn project(dir: &Path, check_ms: u64, union: bool) {
    let put = |rel: &str, text: String| {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    };
    let slots =
        |f: &dyn Fn(usize) -> String| -> String { (0..MAX_AGENTS).map(f).collect::<String>() };
    put(
        "code/module.rs",
        slots(&|i| {
            format!(
                "fn f{i:02}() {{\n    // {} base\n    run();\n}}\n\n",
                slot(i)
            )
        }),
    );
    put(
        "code/near.rs",
        slots(&|i| format!("// {} base\n// ----\n", slot(i))),
    );
    put(
        "code/adjacent.rs",
        slots(&|i| format!("// {} base\n", slot(i))),
    );
    put(
        "code/block.rs",
        "fn shared() {\n    // slot00: base\n    // slot01: base\n}\n".into(),
    );
    put("code/registry.rs", "// entries\n".into());
    for id in 0..RENAMABLE {
        put(
            &format!("pool/f{id}.txt"),
            format!(
                "{}{}",
                pool_header(id),
                slots(&|i| format!("{} base\n\n", slot(i)))
            ),
        );
    }
    let check = match check_ms {
        0 => String::new(),
        ms => format!("check = \"sleep {:.3}\"\n", ms as f64 / 1000.0),
    };
    put(
        "jig.toml",
        format!(
            "[commands]\n{check}# key: base\ntest = \"true\"\n\n{}\n[resources]\nport_base = 30000\n{}",
            slots(&|i| format!("# {} base\n\n", slot(i))),
            if union {
                "\n[[merge.rules]]\npaths = [\"code/registry.rs\"]\nrule = \"union\"\n"
            } else {
                ""
            }
        ),
    );
}

/// `text` with ` +token` at the end of the first line that holds `marker`.
fn append_to_line(text: &str, marker: &str, token: &str) -> Option<String> {
    let at = text.find(marker)?;
    let end = at + text[at..].find('\n')?;
    Some(format!("{} +{token}{}", &text[..end], &text[end..]))
}

struct Run<'a> {
    jig: &'a Jig,
    scratch: &'a Path,
    violations: &'a Mutex<Vec<String>>,
    config: OverlapConfig,
}

struct Agent<'a> {
    run: &'a Run<'a>,
    jig: Jig,
    id: usize,
    busy_retries: usize,
}

impl Agent<'_> {
    fn problem(&self, message: String) {
        self.run
            .violations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("agent {}: {message}", self.id));
    }

    fn call(&mut self, cwd: &Path, args: &[&str]) -> Out {
        let mut retries = 0;
        loop {
            let out = self.jig.run(cwd, args);
            if out.code != 5 || retries >= BUSY_LIMIT {
                return out;
            }
            retries += 1;
            self.busy_retries += 1;
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// The trunk's version of `path`; `None` when the trunk does not have it.
    fn trunk(&mut self, path: &str) -> Option<String> {
        let cwd = self.run.scratch.to_path_buf();
        let out = self.call(&cwd, &["cat", "--project", PROJECT, path]);
        (out.code == 0).then_some(out.stdout)
    }

    /// The pool file with `id` in `folder`, relative.
    fn pool_file(folder: &Path, id: u64) -> Option<String> {
        let header = pool_header(id);
        let mut names: Vec<String> = std::fs::read_dir(folder.join("pool"))
            .ok()?
            .flatten()
            .filter(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.starts_with(&header)))
            .map(|e| format!("pool/{}", e.file_name().to_string_lossy()))
            .collect();
        names.sort();
        names.into_iter().next()
    }

    fn write(folder: &Path, path: &str, text: &str) {
        let target = folder.join(path);
        let _ = std::fs::create_dir_all(target.parent().expect("parent"));
        std::fs::write(target, text).expect("edit");
    }

    /// Makes a change of `kind` in `folder`: where to look for it, and the path edited (`old>new`
    /// for a move).
    fn edit(&self, folder: &Path, kind: Kind, rng: &mut Rng, token: &str) -> (Target, String) {
        let line = |path: &'static str, prefix: String| {
            let text = std::fs::read_to_string(folder.join(path)).expect("read");
            let next = append_to_line(&text, &prefix, token).expect("the slot line");
            Self::write(folder, path, &next);
            (Target::Line { path, prefix }, path.to_string())
        };
        let new_line = |path: String| {
            let mut text = std::fs::read_to_string(folder.join(&path)).unwrap_or_default();
            text.push_str(&format!("// {token}\n"));
            Self::write(folder, &path, &text);
            (Target::NewLine { path: path.clone() }, path)
        };
        match kind {
            Kind::Distinct => line("code/module.rs", slot(self.id)),
            Kind::Near => line("code/near.rs", slot(self.id)),
            Kind::Adjacent => line("code/adjacent.rs", slot(self.id)),
            Kind::SameBlock => line("code/block.rs", slot(rng.below(2) as usize)),
            Kind::Config => line("jig.toml", slot(self.id)),
            Kind::ConfigShared => line("jig.toml", "# key:".into()),
            Kind::Append => new_line("code/registry.rs".into()),
            Kind::SameName => new_line(format!("new/n{}.rs", rng.below(12))),
            Kind::Rename => {
                let id = rng.below(RENAMABLE);
                let old = Self::pool_file(folder, id).expect("a pool file");
                let new = format!("pool/f{id}-{token}.txt");
                std::fs::rename(folder.join(&old), folder.join(&new)).expect("rename");
                (Target::Moved, format!("{old}>{new}"))
            }
            Kind::EditRenamed => {
                let id = rng.below(RENAMABLE);
                let path = Self::pool_file(folder, id).expect("a pool file");
                let text = std::fs::read_to_string(folder.join(&path)).expect("read");
                let next = append_to_line(&text, &slot(self.id), token).expect("the slot line");
                Self::write(folder, &path, &next);
                (Target::Pool { id }, path)
            }
        }
    }

    /// What an agent does with a path `sync` could not merge: its change made again on the trunk's
    /// version.
    fn resolve(&mut self, folder: &Path, path: &str, target: &Target, token: &str, edited: &str) {
        let theirs = self.trunk(path);
        let take = match (target, theirs) {
            (Target::Line { prefix, .. }, Some(t)) => {
                let next = append_to_line(&t, prefix, token).expect("the slot line in the trunk");
                Self::write(folder, path, &next);
                None
            }
            (Target::NewLine { .. }, Some(t)) => {
                Self::write(folder, path, &format!("{t}// {token}\n"));
                None
            }
            (Target::Pool { .. }, Some(t)) => {
                let next = append_to_line(&t, &slot(self.id), token).expect("the slot line");
                Self::write(folder, path, &next);
                None
            }
            // The file this change edits moved: give up the old path and edit it where it is now.
            (Target::Pool { id }, None) => {
                let out = self.call(folder, &["resolve", "--json", path, "--theirs"]);
                if out.code != 0 {
                    self.problem(format!("resolve {path} --theirs: {}", out.stdout.trim()));
                }
                if let Some(now) = Self::pool_file(folder, *id) {
                    let text = std::fs::read_to_string(folder.join(&now)).expect("read");
                    let next = append_to_line(&text, &slot(self.id), token).expect("the slot line");
                    Self::write(folder, &now, &next);
                }
                return;
            }
            // The file this change moves was edited: the new name takes the trunk's content.
            (Target::Moved, Some(t)) => {
                if let Some((_, new)) = edited.split_once('>') {
                    Self::write(folder, new, &t);
                }
                Some("--mine")
            }
            (_, None) => Some("--mine"),
        };
        let mut args = vec!["resolve", "--json", path];
        args.extend(take);
        let mut out = self.call(folder, &args);
        // Without conflict marks (two new files of one name) the file as it stands is "mine".
        if take.is_none() && out.json()["error"]["details"]["reason"] == "not_marked" {
            out = self.call(folder, &["resolve", "--json", path, "--mine"]);
        }
        // Refused because the trunk moved again: the next `land` says so and the loop goes on.
        let reason = out.json()["error"]["details"]["reason"].clone();
        if out.code != 0 && reason != "stale_marks" {
            self.problem(format!("resolve {path}: {}", out.stdout.trim()));
        }
    }

    fn change(&mut self, cycle: usize, rng: &mut Rng) -> Option<Change> {
        let kind = Kind::pick(rng);
        let token = format!("t{:02}x{cycle:03}", self.id);
        let cwd = self.run.scratch.to_path_buf();
        let task = format!("agent-{:02}-{cycle}", self.id);
        let out = self.call(&cwd, &["start", "--json", "--project", PROJECT, &task]);
        let Some(folder) = out.result()["path"].as_str().map(PathBuf::from) else {
            self.problem(format!("start: {}", out.stdout.trim()));
            return None;
        };
        let (target, edited) = self.edit(&folder, kind, rng, &token);
        thread::sleep(Duration::from_millis(
            rng.below(self.run.config.think_ms + 1),
        ));
        let started = Instant::now();
        let (mut lands, mut manual, mut synced) = (0, false, false);
        let entry = loop {
            let out = self.call(&folder, &["land", "--json", &token]);
            lands += 1;
            if out.code == 0 && out.result()["landed"] == true {
                let joined = out.result()["joined"]
                    .as_array()
                    .is_some_and(|j| !j.is_empty());
                break match (manual, synced, joined) {
                    (true, _, _) => Entry::Manual,
                    (false, true, _) => Entry::AfterSync,
                    (false, false, true) => Entry::Merged,
                    _ => Entry::First,
                };
            }
            if out.code != 3 || lands >= MAX_ATTEMPTS {
                self.problem(format!(
                    "{} {token}: land ended with {}: {}",
                    kind.name(),
                    out.code,
                    out.stdout.trim()
                ));
                break Entry::Rejected;
            }
            synced = true;
            let sync = self.call(&folder, &["sync", "--json"]);
            if sync.code != 0 && sync.code != 3 {
                self.problem(format!("sync: {}", sync.stdout.trim()));
            }
            let conflicts: Vec<String> = (sync.result()["conflicts"].as_array().into_iter())
                .flatten()
                .filter_map(|c| c["path"].as_str().map(str::to_string))
                .collect();
            for path in conflicts {
                manual = true;
                self.resolve(&folder, &path, &target, &token, &edited);
            }
        };
        let took = started.elapsed();
        let out = self.call(&folder, &["release", "--json"]);
        // A change that never entered leaves a draft the folder cannot be released with.
        if out.code != 0 && entry != Entry::Rejected {
            self.problem(format!("release: {}", out.stdout.trim()));
        }
        Some(Change {
            kind,
            entry,
            took,
            lands,
            agent: self.id,
            token,
            target,
        })
    }
}

/// Looks for every landed token in the trunk; returns the problems and the duplicated pool files.
fn audit(run: &Run<'_>, changes: &[Change]) -> (Vec<String>, usize) {
    let mut agent = Agent {
        run,
        jig: run.jig.clone(),
        id: 0,
        busy_retries: 0,
    };
    let dest = run.scratch.join("final");
    let out = run.jig.run(
        run.scratch,
        &[
            "export",
            "--json",
            "--project",
            PROJECT,
            &dest.to_string_lossy(),
        ],
    );
    let mut problems = Vec::new();
    if out.code != 0 {
        problems.push(format!("export: {}", out.stdout.trim()));
        return (problems, 0);
    }
    let read = |path: &str| std::fs::read_to_string(dest.join(path)).unwrap_or_default();
    let pool: Vec<String> = std::fs::read_dir(dest.join("pool"))
        .map(|d| {
            d.flatten()
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect()
        })
        .unwrap_or_default();
    let mut duplicated = 0;
    for id in 0..RENAMABLE {
        match pool
            .iter()
            .filter(|t| t.starts_with(&pool_header(id)))
            .count()
        {
            0 => problems.push(format!("pool file {id} vanished")),
            1 => {}
            _ => duplicated += 1,
        }
    }
    for change in changes.iter().filter(|c| c.entry != Entry::Rejected) {
        let token = &change.token;
        let holds = |text: &str| text.matches(token.as_str()).count();
        let (found, ok) = match &change.target {
            Target::Line { path, prefix } => {
                let text = read(path);
                let there = text
                    .lines()
                    .any(|l| l.contains(prefix.as_str()) && l.contains(token.as_str()));
                (holds(&text), there && holds(&text) == 1)
            }
            Target::NewLine { path } => {
                let n = holds(&read(path));
                (n, n == 1)
            }
            Target::Pool { id } => {
                // Under a duplicated file only one of the copies has to hold it.
                let n: usize = pool
                    .iter()
                    .filter(|t| t.starts_with(&pool_header(*id)))
                    .map(|t| holds(t))
                    .sum();
                (n, n >= 1)
            }
            Target::Moved => (1, true),
        };
        if !ok {
            problems.push(format!(
                "{} {token}: landed, but the trunk holds it {found} times or in the wrong place",
                change.kind.name()
            ));
        }
    }
    for (path, lines) in [
        ("code/module.rs", MAX_AGENTS * 5),
        ("code/near.rs", MAX_AGENTS * 2),
        ("code/adjacent.rs", MAX_AGENTS),
        ("code/block.rs", 4),
        (
            "jig.toml",
            7 + usize::from(run.config.check_ms > 0)
                + MAX_AGENTS * 2
                + if run.config.union { 4 } else { 0 },
        ),
    ] {
        let now = agent.trunk(path).map_or(0, |t| t.lines().count());
        if now != lines {
            problems.push(format!("{path} has {now} lines, expected {lines}"));
        }
    }
    (problems, duplicated)
}

/// Runs the scenario.
pub fn run(config: OverlapConfig) -> OverlapReport {
    assert!(config.agents <= MAX_AGENTS, "one line per agent");
    let sandbox = Sandbox::new();
    project(&sandbox.src(), config.check_ms, config.union);
    let user = sandbox.user_home();
    let mut daemon = Daemon::start(
        &sandbox.home(),
        &sandbox.work(),
        Some(&user),
        &sandbox.scratch().join("jigd.err"),
    );
    let jig = Jig::new(&sandbox.home(), Some(&user));
    let scratch = sandbox.scratch();
    let src = sandbox.src().to_string_lossy().into_owned();
    let imported = jig.run(
        &scratch,
        &["import", "--json", "--project", PROJECT, "--template", &src],
    );
    assert_eq!(imported.code, 0, "import failed: {}", imported.stdout);
    let violations = Mutex::new(Vec::new());
    let shared = Run {
        jig: &jig,
        scratch: &scratch,
        violations: &violations,
        config,
    };
    let started = Instant::now();
    let done: Vec<(Vec<Change>, usize)> = thread::scope(|s| {
        let handles: Vec<_> = (0..config.agents)
            .map(|id| {
                let shared = &shared;
                s.spawn(move || {
                    let mut agent = Agent {
                        run: shared,
                        jig: shared.jig.as_agent(&format!("agent-{id:02}")),
                        id,
                        busy_retries: 0,
                    };
                    let mut rng = Rng::new(config.seed ^ ((id as u64 + 1) << 32));
                    let changes = (0..config.cycles)
                        .filter_map(|cycle| agent.change(cycle, &mut rng))
                        .collect();
                    (changes, agent.busy_retries)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("an agent thread panicked"))
            .collect()
    });
    let wall = started.elapsed();
    let busy_retries = done.iter().map(|(_, b)| b).sum();
    let changes: Vec<Change> = done.into_iter().flat_map(|(c, _)| c).collect();
    let (audit_problems, duplicated_renames) = audit(&shared, &changes);
    daemon.kill9();
    let mut problems = violations.into_inner().unwrap_or_else(|e| e.into_inner());
    problems.extend(audit_problems);
    if daemon.stderr_text().contains("panicked") {
        problems.push(format!("jigd panicked: {}", daemon.stderr_text()));
    }
    OverlapReport {
        config,
        wall,
        changes,
        busy_retries,
        duplicated_renames,
        violations: problems,
    }
}
