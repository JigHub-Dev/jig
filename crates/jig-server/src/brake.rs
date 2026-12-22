//! The resolver's spend brake (review RB5): a clash is fingerprinted, the outcome of every round is
//! kept durably under that fingerprint, and a clash that was tried (or is cooling down, or whose
//! project, agent or day ran out of budget) never launches the resolver again by itself.
//!
//! State: `<store>/resolver/attempts.json`, written before and after each round.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use jig_core::FileConflict;
use jig_fs::{WriteOptions, write_atomic};
use jig_types::Hash;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::project::Project;
use crate::settings::ResolverSettings;
use crate::util::{Result, lock, now_ms};

/// Reports kept per clash.
const REPORTS_KEPT: usize = 3;
/// Entries kept (the oldest go first).
const ENTRIES_KEPT: usize = 500;
/// The longest cooldown, in seconds.
const COOLDOWN_MAX_S: u64 = 3600;
/// How long a second request for the same clash waits for the first one's round.
const SHARE_WAIT: Duration = Duration::from_secs(3600);
const DAY_MS: u64 = 24 * 3600 * 1000;

/// What was accepted for a clash: the content of each resolved path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AcceptedFiles {
    /// `path -> entry` (`None`: the path was deleted).
    pub files: BTreeMap<String, Option<jig_types::Entry>>,
    /// The resolver's explanation.
    pub explanation: String,
    /// The resolver's command.
    pub resolver: String,
}

/// Everything remembered about one clash.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub rounds: u32,
    pub first_ms: u64,
    pub last_ms: u64,
    /// Consecutive transient failures (time limit, command failure, no verdict).
    pub failures: u32,
    pub last_reason: String,
    pub last_verdict: Option<String>,
    pub reports: Vec<Value>,
    pub accepted: Option<AcceptedFiles>,
}

/// One real run of the resolver.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunStamp {
    ms: u64,
    agent: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    entries: BTreeMap<String, Entry>,
    runs: Vec<RunStamp>,
}

/// In memory: the file lock and who is running which clash.
#[derive(Debug, Default)]
pub(crate) struct BrakeRuntime {
    file: Mutex<()>,
    inflight: Mutex<BTreeSet<String>>,
    freed: Condvar,
}

/// Holds a clash while its round runs; releases it on drop.
pub(crate) struct Inflight<'a> {
    rt: &'a BrakeRuntime,
    key: String,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        lock(&self.rt.inflight).remove(&self.key);
        self.rt.freed.notify_all();
    }
}

/// What the brake says before a round.
#[derive(Debug)]
pub(crate) enum Gate {
    /// Launch the resolver.
    Go,
    /// The same clash was accepted before: reuse it (the checks run again, the model does not).
    Reuse(AcceptedFiles),
    /// Do not launch: why, the last report and when to come back.
    Stop {
        why: &'static str,
        last: Option<Value>,
        retry_after_s: Option<u64>,
    },
}

/// The fingerprint of a clash: the commands that judge it and, for every clashing path, the three
/// contents. It changes by itself when the agent edits the clashing files or the trunk touches them
/// again, so a legitimate retry passes without anyone's help.
pub(crate) fn fingerprint(
    rs: &ResolverSettings,
    check: Option<&str>,
    test: Option<&str>,
    conflicts: &[FileConflict],
) -> String {
    let mut text = String::new();
    let mut add = |k: &str, v: &str| {
        text.push_str(k);
        text.push('\0');
        text.push_str(v);
        text.push('\0');
    };
    add("command", rs.command.as_deref().unwrap_or(""));
    add("check", check.unwrap_or(""));
    add("test", test.unwrap_or(""));
    add("side_test", rs.side_test.as_deref().unwrap_or(""));
    add("test_paths", &rs.test_paths.join("\n"));
    let mut paths: Vec<&FileConflict> = conflicts.iter().collect();
    paths.sort_by(|a, b| a.path.cmp(&b.path));
    for c in paths {
        let h = |e: Option<jig_types::Entry>| e.map_or_else(|| "-".into(), |e| e.hash.to_hex());
        add(
            c.path.as_str(),
            &format!("{} {} {}", h(c.base), h(c.mine), h(c.theirs)),
        );
    }
    Hash::of(text.as_bytes()).to_hex()
}

impl Project {
    fn attempts_path(&self) -> PathBuf {
        self.store.dir().join("resolver").join("attempts.json")
    }

    fn read_attempts(&self) -> File {
        std::fs::read(self.attempts_path())
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    fn write_attempts(&self, file: &File) -> Result<()> {
        let path = self.attempts_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_atomic(
            &path,
            &serde_json::to_vec(file)?,
            WriteOptions {
                mode: 0o600,
                durable: true,
            },
        )?;
        Ok(())
    }

    /// Waits for whoever is resolving the same clash, then takes it.
    pub(crate) fn brake_enter(&self, key: &str) -> Inflight<'_> {
        let rt = &self.resolver.brake;
        let deadline = Instant::now() + SHARE_WAIT;
        let mut held = lock(&rt.inflight);
        while held.contains(key) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            held = rt
                .freed
                .wait_timeout(held, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        held.insert(key.to_string());
        Inflight {
            rt,
            key: key.to_string(),
        }
    }

    /// The decision before a round. `retry` is `jig land --retry-resolver`.
    pub(crate) fn brake_check(
        &self,
        key: &str,
        rs: &ResolverSettings,
        agent: &str,
        retry: bool,
    ) -> Gate {
        let _file = lock(&self.resolver.brake.file);
        let mut file = self.read_attempts();
        let now = now_ms();
        let entry = file.entries.get(key).cloned().unwrap_or_default();
        if let Some(accepted) = &entry.accepted {
            return Gate::Reuse(accepted.clone());
        }
        let last = entry.reports.last().cloned();
        let spent = entry.rounds >= rs.max_attempts()
            || matches!(
                entry.last_verdict.as_deref(),
                Some("contradictorio" | "no puedo")
            );
        if retry {
            // The person asked again: the clash starts over (it still costs budget).
            if let Some(e) = file.entries.get_mut(key) {
                e.rounds = 0;
                e.failures = 0;
                e.last_verdict = None;
            }
            let _ = self.write_attempts(&file);
        } else if spent {
            return Gate::Stop {
                why: "already_tried",
                last,
                retry_after_s: None,
            };
        } else if entry.failures > 0 {
            let wait = rs
                .cooldown()
                .as_secs()
                .saturating_mul(1u64 << (entry.failures - 1).min(20))
                .min(COOLDOWN_MAX_S);
            let ready = entry.last_ms + wait * 1000;
            if now < ready {
                return Gate::Stop {
                    why: "cooldown",
                    last,
                    retry_after_s: Some((ready - now).div_ceil(1000)),
                };
            }
        }
        let recent: Vec<&RunStamp> = file
            .runs
            .iter()
            .filter(|r| now.saturating_sub(r.ms) < DAY_MS)
            .collect();
        let by_agent = recent.iter().filter(|r| r.agent == agent).count() as u32;
        if recent.len() as u32 >= rs.runs_per_day() || by_agent >= rs.runs_per_agent_per_day() {
            return Gate::Stop {
                why: "budget",
                last,
                retry_after_s: None,
            };
        }
        Gate::Go
    }

    /// A round is about to run: it costs one run of the budget (written before, so a crash still pays).
    pub(crate) fn brake_charge(&self, key: &str, agent: &str) -> Result<()> {
        let _file = lock(&self.resolver.brake.file);
        let mut file = self.read_attempts();
        let now = now_ms();
        file.runs.retain(|r| now.saturating_sub(r.ms) < DAY_MS);
        file.runs.push(RunStamp {
            ms: now,
            agent: agent.to_string(),
        });
        let entry = file.entries.entry(key.to_string()).or_default();
        if entry.first_ms == 0 {
            entry.first_ms = now;
        }
        self.write_attempts(&file)
    }

    /// What a round came to.
    pub(crate) fn brake_record(
        &self,
        key: &str,
        reason: &str,
        verdict: Option<&str>,
        report: Value,
        accepted: Option<AcceptedFiles>,
    ) -> Result<()> {
        let _file = lock(&self.resolver.brake.file);
        let mut file = self.read_attempts();
        let transient = matches!(reason, "timeout" | "command_failed" | "no_verdict");
        let entry = file.entries.entry(key.to_string()).or_default();
        entry.rounds += 1;
        entry.last_ms = now_ms();
        entry.last_reason = reason.to_string();
        entry.last_verdict = verdict.map(str::to_string);
        entry.failures = if transient { entry.failures + 1 } else { 0 };
        entry.reports.push(report);
        let excess = entry.reports.len().saturating_sub(REPORTS_KEPT);
        entry.reports.drain(..excess);
        if accepted.is_some() {
            entry.accepted = accepted;
        }
        if file.entries.len() > ENTRIES_KEPT {
            let mut by_age: Vec<(u64, String)> = file
                .entries
                .iter()
                .map(|(k, e)| (e.last_ms, k.clone()))
                .collect();
            by_age.sort();
            for (_, k) in by_age.into_iter().take(file.entries.len() - ENTRIES_KEPT) {
                file.entries.remove(&k);
            }
        }
        self.write_attempts(&file)
    }

    /// The clash entered the trunk: what was accepted for it is no longer needed.
    pub(crate) fn brake_done(&self, key: &str) {
        let _file = lock(&self.resolver.brake.file);
        let mut file = self.read_attempts();
        if let Some(e) = file.entries.get_mut(key) {
            e.accepted = None;
            let _ = self.write_attempts(&file);
        }
    }

    /// The counters the board and `jig land` show.
    pub(crate) fn brake_counters(&self, rs: &ResolverSettings, agent: Option<&str>) -> Value {
        let _file = lock(&self.resolver.brake.file);
        let file = self.read_attempts();
        let now = now_ms();
        let recent: Vec<&RunStamp> = file
            .runs
            .iter()
            .filter(|r| now.saturating_sub(r.ms) < DAY_MS)
            .collect();
        let agent_runs = agent.map(|a| recent.iter().filter(|r| r.agent == a).count());
        let cooling = file
            .entries
            .values()
            .filter(|e| e.failures > 0 && e.accepted.is_none())
            .count();
        let spent = file
            .entries
            .values()
            .filter(|e| e.rounds >= rs.max_attempts() && e.accepted.is_none())
            .count();
        json!({
            "runs_today": recent.len(),
            "max_runs_per_day": rs.runs_per_day(),
            "agent_runs_today": agent_runs,
            "max_runs_per_agent_per_day": rs.runs_per_agent_per_day(),
            "clashes_tried": file.entries.len(),
            "clashes_spent": spent,
            "clashes_cooling": cooling,
        })
    }
}

impl Project {
    /// `resolver_status(project)`: whether the resolver is on and what it has spent (review RB5): the
    /// source the board's resolver panel reads.
    pub fn resolver_status(&self) -> Result<Value> {
        let cfg = self.tip_config()?;
        let rs = &cfg.resolver;
        Ok(json!({
            "project": self.name,
            "enabled": rs.enabled(),
            "command": rs.command,
            "sandbox": self.agent_sandbox(rs.sandbox()),
            "network": rs.network(),
            "max_attempts": rs.max_attempts(),
            "budget": self.brake_counters(rs, None),
        }))
    }
}
