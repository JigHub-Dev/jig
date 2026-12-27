//! The `[resolver]` and `[board]` tables of `jig.toml` (contract F3 §A.2 and §B.1).

// lang:file

use jig_types::{msg, tr};
use std::path::PathBuf;
use std::time::Duration;

use jig_core::Glob;
use jig_types::JigError;
use serde::Deserialize;

use crate::util::Result;

/// Default time limit of the resolver's command, in seconds.
pub const DEFAULT_RESOLVER_TIMEOUT_S: u64 = 600;
/// Default attempts of the resolver per `land`.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 2;
/// Default resolvers running at once per project.
pub const DEFAULT_MAX_PARALLEL: usize = 4;
/// The longest time limit a setting may have (one week), in seconds.
const MAX_TIMEOUT_S: u64 = 7 * 24 * 3600;
/// Default of [`ResolverSettings::max_runs_per_day`].
pub const DEFAULT_RUNS_PER_DAY: u32 = 40;
/// Default of [`ResolverSettings::max_runs_per_agent_per_day`].
pub const DEFAULT_RUNS_PER_AGENT_PER_DAY: u32 = 15;
/// Default of [`ResolverSettings::cooldown_s`].
pub const DEFAULT_COOLDOWN_S: u64 = 30;
const MAX_ATTEMPTS: u32 = 5;
const MAX_PARALLEL: usize = 32;

fn bad(message: String) -> JigError {
    JigError::invalid(tr!(es: "jig.toml inválido: {message}", en: "invalid jig.toml: {message}"))
}

/// Operations a resolver may be launched from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveOn {
    /// A `land` that ends in a content conflict.
    Land,
    /// A `sync` that leaves one.
    Sync,
}

/// The `[resolver]` table.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResolverSettings {
    /// Whether the project uses a resolver (default false).
    pub enabled: Option<bool>,
    /// The command (`sh -c`, in the package folder).
    pub command: Option<String>,
    /// Seconds the command may run.
    pub timeout_s: Option<u64>,
    /// Attempts per `land` (1 to 5).
    pub max_attempts: Option<u32>,
    /// Resolvers running at once (1 to 32).
    pub max_parallel: Option<usize>,
    /// `land` and/or `sync`.
    pub on: Option<Vec<String>>,
    /// Names of the server's environment the resolver may see.
    pub env_passthrough: Vec<String>,
    /// Confine the resolver's writes to its package (default true).
    pub sandbox: Option<bool>,
    /// More directories the resolver may write (`~/` is the home directory).
    pub sandbox_write: Vec<String>,
    /// macOS, with `sandbox = false`: still run the command under a permissive sandbox that only marks
    /// its processes, so the server knows them wherever they go (default true). Such a command cannot
    /// use `sandbox-exec` itself.
    pub process_mark: Option<bool>,
    /// Command that runs one side's tests; `{files}` is replaced by its test files.
    pub side_test: Option<String>,
    /// Patterns that say which paths are test files (replace the built-in ones).
    pub test_paths: Vec<String>,
    /// Seconds each test run of the acceptance may take.
    pub test_timeout_s: Option<u64>,
    /// Accept a resolution no test covers (default false).
    pub allow_untested: Option<bool>,
    /// Keep the package of a rejected attempt, for inspection (default false).
    pub keep_failed: Option<bool>,
    /// Let the resolver's command reach the network (default false): a resolver that calls a remote
    /// model needs it, and it is declared here, never assumed (review RB4).
    pub network: Option<bool>,
    /// The most resolver runs a project may start per day (default 40; spend brake, review RB5).
    pub max_runs_per_day: Option<u32>,
    /// The most resolver runs one agent may start per day (default 15).
    pub max_runs_per_agent_per_day: Option<u32>,
    /// Seconds to wait after a transient failure before the same clash may be tried again
    /// (default 30; doubles with each failure, at most one hour).
    pub cooldown_s: Option<u64>,
    /// File with a long-lived model token (`claude setup-token`); the server reads it outside the sandbox
    /// and hands it to the command as `CLAUDE_CODE_OAUTH_TOKEN` (contract F12 §4). `~/` is the home directory.
    pub auth_token_file: Option<String>,
    /// After the resolver ran, run `check` and the tests on a copy rebuilt from the tree the server
    /// takes, not in the folder the model worked in (default true).
    pub verify_on_copy: Option<bool>,
}

impl ResolverSettings {
    /// Whether the resolver is on for the project.
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Whether it may be launched from `op`.
    pub fn runs_on(&self, op: ResolveOn) -> bool {
        if !self.enabled() {
            return false;
        }
        let wanted = match op {
            ResolveOn::Land => "land",
            ResolveOn::Sync => "sync",
        };
        match &self.on {
            None => op == ResolveOn::Land,
            Some(list) => list.iter().any(|o| o == wanted),
        }
    }

    /// The command's time limit.
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_s.unwrap_or(DEFAULT_RESOLVER_TIMEOUT_S))
    }

    /// Attempts per `land`.
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS)
    }

    /// Resolvers at once.
    pub fn max_parallel(&self) -> usize {
        self.max_parallel.unwrap_or(DEFAULT_MAX_PARALLEL)
    }

    /// Whether the resolver's command may use the network.
    pub fn network(&self) -> bool {
        self.network.unwrap_or(false)
    }

    /// Runs per day for the whole project.
    pub fn runs_per_day(&self) -> u32 {
        self.max_runs_per_day.unwrap_or(DEFAULT_RUNS_PER_DAY)
    }

    /// Runs per day for one agent.
    pub fn runs_per_agent_per_day(&self) -> u32 {
        self.max_runs_per_agent_per_day
            .unwrap_or(DEFAULT_RUNS_PER_AGENT_PER_DAY)
    }

    /// The base wait after a transient failure.
    pub fn cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown_s.unwrap_or(DEFAULT_COOLDOWN_S))
    }

    /// Whether writes are confined.
    pub fn sandbox(&self) -> bool {
        self.sandbox.unwrap_or(true)
    }

    /// Whether a model's result is verified on a rebuilt copy.
    pub fn verify_on_copy(&self) -> bool {
        self.verify_on_copy.unwrap_or(true)
    }

    /// Whether an unsandboxed command still carries the process mark.
    pub fn process_mark(&self) -> bool {
        self.process_mark.unwrap_or(true)
    }

    /// The token file, `~/` expanded.
    pub fn auth_token_path(&self) -> Option<PathBuf> {
        self.auth_token_file.as_deref().map(expand_home)
    }

    /// The extra writable directories, `~/` expanded.
    pub fn sandbox_write_dirs(&self) -> Vec<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.sandbox_write
            .iter()
            .map(|p| match (p.strip_prefix("~/"), &home) {
                (Some(rest), Some(h)) => h.join(rest),
                _ => PathBuf::from(p),
            })
            .collect()
    }

    /// The compiled test-file patterns (`None`: use the built-in ones).
    pub fn test_globs(&self) -> Option<Vec<Glob>> {
        if self.test_paths.is_empty() {
            return None;
        }
        self.test_paths.iter().map(|p| Glob::new(p).ok()).collect()
    }

    /// Checks every setting.
    pub fn validate(&self) -> Result<()> {
        let word = |name: &str, v: &Option<String>| -> Result<()> {
            if let Some(v) = v
                && (v.trim().is_empty() || v.contains('\0'))
            {
                return Err(bad(tr!(
                        es: "[resolver] {name} está vacío o contiene un byte nulo",
                        en: "[resolver] {name} is empty or contains a null byte"
                )));
            }
            Ok(())
        };
        word("command", &self.command)?;
        word("side_test", &self.side_test)?;
        check_token_path("resolver", &self.auth_token_file)?;
        if self.enabled() && self.command.is_none() {
            return Err(bad(msg!(
                es: "[resolver] enabled = true necesita command",
                en: "[resolver] enabled = true needs command"
            )
            .get()
            .into()));
        }
        if let Some(side) = &self.side_test
            && !side.contains("{files}")
        {
            return Err(bad(msg!(
                es: "[resolver] side_test debe contener {files}",
                en: "[resolver] side_test must contain {files}"
            )
            .get()
            .into()));
        }
        for (name, limit) in [
            ("timeout_s", self.timeout_s),
            ("test_timeout_s", self.test_timeout_s),
        ] {
            if let Some(limit) = limit
                && !(1..=MAX_TIMEOUT_S).contains(&limit)
            {
                return Err(bad(tr!(
                        es: "[resolver] {name} debe estar entre 1 y {MAX_TIMEOUT_S} segundos, no {limit}",
                        en: "[resolver] {name} must be between 1 and {MAX_TIMEOUT_S} seconds, not {limit}"
                )));
            }
        }
        for (name, limit) in [
            ("max_runs_per_day", self.max_runs_per_day),
            (
                "max_runs_per_agent_per_day",
                self.max_runs_per_agent_per_day,
            ),
        ] {
            if let Some(n) = limit
                && !(1..=10_000).contains(&n)
            {
                return Err(bad(tr!(
                        es: "[resolver] {name} debe estar entre 1 y 10000, no {n}",
                        en: "[resolver] {name} must be between 1 and 10000, not {n}"
                )));
            }
        }
        if let Some(c) = self.cooldown_s
            && !(1..=86_400).contains(&c)
        {
            return Err(bad(tr!(
                    es: "[resolver] cooldown_s debe estar entre 1 y 86400, no {c}",
                    en: "[resolver] cooldown_s must be between 1 and 86400, not {c}"
            )));
        }
        if let Some(n) = self.max_attempts
            && !(1..=MAX_ATTEMPTS).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[resolver] max_attempts debe estar entre 1 y {MAX_ATTEMPTS}, no {n}",
                    en: "[resolver] max_attempts must be between 1 and {MAX_ATTEMPTS}, not {n}"
            )));
        }
        if let Some(n) = self.max_parallel
            && !(1..=MAX_PARALLEL).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[resolver] max_parallel debe estar entre 1 y {MAX_PARALLEL}, no {n}",
                    en: "[resolver] max_parallel must be between 1 and {MAX_PARALLEL}, not {n}"
            )));
        }
        if let Some(on) = &self.on {
            for o in on {
                if o != "land" && o != "sync" {
                    return Err(bad(tr!(
                        es: "[resolver] on: '{o}' no existe (land, sync)",
                        en: "[resolver] on: there is no '{o}' (land, sync)")));
                }
            }
        }
        for name in &self.env_passthrough {
            let mut chars = name.chars();
            let valid = chars
                .next()
                .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(bad(tr!(
                        es: "[resolver] env_passthrough: '{name}' no es un nombre de variable válido",
                        en: "[resolver] env_passthrough: '{name}' is not a valid variable name"
                )));
            }
        }
        for dir in &self.sandbox_write {
            if dir.trim().is_empty() || dir.contains('\0') || dir.contains('"') {
                return Err(bad(tr!(
                        es: "[resolver] sandbox_write: ruta inválida {dir:?}",
                        en: "[resolver] sandbox_write: invalid path {dir:?}"
                )));
            }
        }
        for p in &self.test_paths {
            Glob::new(p).map_err(|e| bad(format!("[resolver] test_paths: {e}")))?;
        }
        Ok(())
    }
}

/// Default time limit of the repairer's command, in seconds.
pub const DEFAULT_REPAIR_TIMEOUT_S: u64 = 900;
/// Default attempts of the repairer per reverted change.
pub const DEFAULT_REPAIR_ATTEMPTS: u32 = 1;
/// The most attempts a setting may ask for.
const MAX_REPAIR_ATTEMPTS: u32 = 2;
/// Default of [`RepairSettings::max_runs_per_day`].
pub const DEFAULT_REPAIR_RUNS_PER_DAY: u32 = 20;

/// The `[repair]` table (contract F11): an agent fixes a change the verifier reverted and enters it again.
/// Off by default. It reuses the resolver's launcher, sandbox, clean environment and quota, and what it
/// does not set itself it takes from `[resolver]`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepairSettings {
    /// Whether reversions are repaired by themselves (default false). `jig repair @N --once` ignores it.
    pub enabled: Option<bool>,
    /// The command (`sh -c`, in the package folder); without it, `[resolver] command`.
    pub command: Option<String>,
    /// Seconds the command may run.
    pub timeout_s: Option<u64>,
    /// Attempts per reverted change (1 or 2, default 1).
    pub max_attempts: Option<u32>,
    /// Repairers (and resolvers) running at once; without it, `[resolver] max_parallel`.
    pub max_parallel: Option<usize>,
    /// Names of the server's environment the repairer may see; without it, the resolver's.
    pub env_passthrough: Option<Vec<String>>,
    /// Confine the repairer's writes to its package (default: the resolver's, true).
    pub sandbox: Option<bool>,
    /// See `[resolver] process_mark`.
    pub process_mark: Option<bool>,
    /// More directories the repairer may write; without it, the resolver's.
    pub sandbox_write: Option<Vec<String>>,
    /// Let the repairer's command reach the network; without it, the resolver's (false).
    pub network: Option<bool>,
    /// Accept a result that deletes, skips or removes the tests that failed (default false).
    pub allow_test_changes: Option<bool>,
    /// Seconds each of the server's checks of the result may take (`check`, the failing tests, the
    /// affected tests); default `[commands] test_timeout_s`.
    pub test_timeout_s: Option<u64>,
    /// Also repeat the tests the change affects, with `[verify] affected` and `run_affected` (default true).
    pub affected: Option<bool>,
    /// When `affected` says the whole battery, run `[verify] command` too (default false: a full
    /// battery is the verifier's job, after the repair enters).
    pub full_verify: Option<bool>,
    /// The most automatic repairs a project may start per day (default 20).
    pub max_runs_per_day: Option<u32>,
    /// Keep the package of a rejected attempt, for inspection (default false).
    pub keep_failed: Option<bool>,
    /// `[resolver] verify_on_copy` for the repairer's result (default true; not inherited).
    pub verify_on_copy: Option<bool>,
    /// Patterns that say which paths are test files; without them, `[resolver] test_paths`, then the built-in ones.
    pub test_paths: Option<Vec<String>>,
    /// Token file (see `[resolver] auth_token_file`); without it, the resolver's.
    pub auth_token_file: Option<String>,
}

/// `~/` expanded; `None` for an empty setting.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
        _ => PathBuf::from(path),
    }
}

fn check_token_path(table: &str, path: &Option<String>) -> Result<()> {
    if let Some(p) = path
        && (p.trim().is_empty() || p.contains('\0') || !(p.starts_with('/') || p.starts_with("~/")))
    {
        return Err(bad(tr!(
                es: "[{table}] auth_token_file debe ser una ruta absoluta o empezar por ~/",
                en: "[{table}] auth_token_file must be an absolute path or start with ~/"
        )));
    }
    Ok(())
}

impl RepairSettings {
    /// Whether reversions are repaired by themselves.
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Whether the repairer's result is verified on a rebuilt copy.
    pub fn verify_on_copy(&self) -> bool {
        self.verify_on_copy.unwrap_or(true)
    }

    /// The command to run, from `[repair]` or else `[resolver]`.
    pub fn command(&self, resolver: &ResolverSettings) -> Option<String> {
        self.command
            .clone()
            .or_else(|| resolver.command.clone())
            .filter(|c| !c.trim().is_empty())
    }

    /// The command's time limit.
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_s.unwrap_or(DEFAULT_REPAIR_TIMEOUT_S))
    }

    /// Attempts per reverted change.
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts.unwrap_or(DEFAULT_REPAIR_ATTEMPTS)
    }

    /// Repairers and resolvers at once.
    pub fn max_parallel(&self, resolver: &ResolverSettings) -> usize {
        self.max_parallel.unwrap_or_else(|| resolver.max_parallel())
    }

    /// The server's environment names the command may see.
    pub fn env_passthrough(&self, resolver: &ResolverSettings) -> Vec<String> {
        self.env_passthrough
            .clone()
            .unwrap_or_else(|| resolver.env_passthrough.clone())
    }

    /// Whether the command's writes are confined.
    pub fn sandbox(&self, resolver: &ResolverSettings) -> bool {
        self.sandbox.unwrap_or_else(|| resolver.sandbox())
    }

    pub fn process_mark(&self, resolver: &ResolverSettings) -> bool {
        self.process_mark.unwrap_or_else(|| resolver.process_mark())
    }

    /// The extra writable directories, `~/` expanded.
    pub fn sandbox_write_dirs(&self, resolver: &ResolverSettings) -> Vec<PathBuf> {
        match &self.sandbox_write {
            None => resolver.sandbox_write_dirs(),
            Some(list) => {
                let own = ResolverSettings {
                    sandbox_write: list.clone(),
                    ..ResolverSettings::default()
                };
                own.sandbox_write_dirs()
            }
        }
    }

    /// Whether the command may use the network.
    pub fn network(&self, resolver: &ResolverSettings) -> bool {
        self.network.unwrap_or_else(|| resolver.network())
    }

    /// The token file, from `[repair]` or else `[resolver]`.
    pub fn auth_token_path(&self, resolver: &ResolverSettings) -> Option<PathBuf> {
        self.auth_token_file
            .as_deref()
            .map(expand_home)
            .or_else(|| resolver.auth_token_path())
    }

    /// Whether a repair may delete or disable the failing tests.
    pub fn allow_test_changes(&self) -> bool {
        self.allow_test_changes.unwrap_or(false)
    }

    /// Whether the affected tests are repeated.
    pub fn affected(&self) -> bool {
        self.affected.unwrap_or(true)
    }

    /// Whether a whole-battery selection runs the battery.
    pub fn full_verify(&self) -> bool {
        self.full_verify.unwrap_or(false)
    }

    /// Automatic repairs per day.
    pub fn runs_per_day(&self) -> u32 {
        self.max_runs_per_day.unwrap_or(DEFAULT_REPAIR_RUNS_PER_DAY)
    }

    /// The compiled test-file patterns (`None`: use the built-in ones).
    pub fn test_globs(&self, resolver: &ResolverSettings) -> Option<Vec<Glob>> {
        match &self.test_paths {
            Some(list) if !list.is_empty() => list.iter().map(|p| Glob::new(p).ok()).collect(),
            _ => resolver.test_globs(),
        }
    }

    /// Checks every setting.
    pub fn validate(&self) -> Result<()> {
        check_token_path("repair", &self.auth_token_file)?;
        if let Some(c) = &self.command
            && (c.trim().is_empty() || c.contains('\0'))
        {
            return Err(bad(msg!(
                es: "[repair] command está vacío o contiene un byte nulo",
                en: "[repair] command is empty or contains a null byte"
            )
            .get()
            .into()));
        }
        for (name, limit) in [
            ("timeout_s", self.timeout_s),
            ("test_timeout_s", self.test_timeout_s),
        ] {
            if let Some(limit) = limit
                && !(1..=MAX_TIMEOUT_S).contains(&limit)
            {
                return Err(bad(tr!(
                        es: "[repair] {name} debe estar entre 1 y {MAX_TIMEOUT_S} segundos, no {limit}",
                        en: "[repair] {name} must be between 1 and {MAX_TIMEOUT_S} seconds, not {limit}"
                )));
            }
        }
        if let Some(n) = self.max_attempts
            && !(1..=MAX_REPAIR_ATTEMPTS).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[repair] max_attempts debe estar entre 1 y {MAX_REPAIR_ATTEMPTS}, no {n}",
                    en: "[repair] max_attempts must be between 1 and {MAX_REPAIR_ATTEMPTS}, not {n}"
            )));
        }
        if let Some(n) = self.max_parallel
            && !(1..=MAX_PARALLEL).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[repair] max_parallel debe estar entre 1 y {MAX_PARALLEL}, no {n}",
                    en: "[repair] max_parallel must be between 1 and {MAX_PARALLEL}, not {n}"
            )));
        }
        if let Some(n) = self.max_runs_per_day
            && !(1..=10_000).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[repair] max_runs_per_day debe estar entre 1 y 10000, no {n}",
                    en: "[repair] max_runs_per_day must be between 1 and 10000, not {n}"
            )));
        }
        for name in self.env_passthrough.iter().flatten() {
            let mut chars = name.chars();
            let valid = chars
                .next()
                .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(bad(tr!(
                        es: "[repair] env_passthrough: '{name}' no es un nombre de variable válido",
                        en: "[repair] env_passthrough: '{name}' is not a valid variable name"
                )));
            }
        }
        for dir in self.sandbox_write.iter().flatten() {
            if dir.trim().is_empty() || dir.contains('\0') || dir.contains('"') {
                return Err(bad(tr!(
                        es: "[repair] sandbox_write: ruta inválida {dir:?}",
                        en: "[repair] sandbox_write: invalid path {dir:?}"
                )));
            }
        }
        for p in self.test_paths.iter().flatten() {
            Glob::new(p).map_err(|e| bad(format!("[repair] test_paths: {e}")))?;
        }
        Ok(())
    }

    /// With `enabled = true` there must be a command to run (its own or the resolver's).
    pub fn validate_with(&self, resolver: &ResolverSettings) -> Result<()> {
        self.validate()?;
        if self.enabled() && self.command(resolver).is_none() {
            return Err(bad(msg!(
                es: "[repair] enabled = true necesita command (o [resolver] command)",
                en: "[repair] enabled = true needs command (or [resolver] command)"
            )
            .get()
            .into()));
        }
        Ok(())
    }
}

/// Default of [`LandSettings::mass_delete_min`].
pub const DEFAULT_MASS_DELETE_MIN: usize = 20;
/// Default of [`LandSettings::mass_delete_percent`].
pub const DEFAULT_MASS_DELETE_PERCENT: u8 = 30;
/// Default of [`LandSettings::clobber_keep_percent`].
pub const DEFAULT_CLOBBER_KEEP_PERCENT: u8 = 20;
/// Default of [`LandSettings::clobber_removed_lines`].
pub const DEFAULT_CLOBBER_REMOVED_LINES: usize = 50;

/// The `[trunks]` table (P1), read from the tip of the first trunk.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct TrunkSettings {
    /// How many trunks a project may have open, `principal` included (default 8).
    pub max: Option<usize>,
    /// How long a trunk may go without a change before it closes by itself: `14d` (default), `36h`,
    /// `90m`, `45s`, or `off`.
    pub idle_close: Option<String>,
    /// Which trunks that applies to: names or prefixes ending in `*` (default `external` and
    /// `propuesta/*`). `principal` and a trunk created with `--keep` are never closed.
    pub idle_close_for: Option<Vec<String>>,
    /// Another time for the trunks a name or prefix (`propuesta/*`) matches:
    /// `idle_close_by = { "propuesta/*" = "44d" }`. The longest match wins; the rest use `idle_close`.
    /// It does not add trunks to `idle_close_for`.
    pub idle_close_by: std::collections::BTreeMap<String, String>,
}

/// The `[project]` table (P13).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectSettings {
    /// `true`: a `land` from an identity with no responsible (declared or verified) fails with
    /// `Forbidden`, and `start` warns about it. Off by default.
    pub require_responsible: bool,
}

/// The `[memory]` table. Keys it does not know are ignored, so a newer project opens in an older jig.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct MemorySettings {
    /// The warning before writing over what another just did; off unless the project turns it on.
    pub file_card: Option<bool>,
}

/// The `[export]` table: what may not leave the server in a public export.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExportSettings {
    /// Paths (patterns) that make `jig export` and `jig git export` fail without `--include-private`.
    pub private: Vec<String>,
}

/// The `[names]` table. A table of its own, so a `jig` that does not know it reads past it.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NameSettings {
    /// `false`: `land` says nothing of Go names declared twice in a package (default `true`).
    pub repeated: Option<bool>,
}

/// The `[clash]` table. A table of its own, so a `jig` that does not know it reads past it.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClashSettings {
    /// `true`: the hooks of the agent kit tell an agent that another folder of this machine, or
    /// the trunk, is changing the same function (default `false`).
    pub notices: Option<bool>,
}

/// The `[land]` table: the brake on a draft that loses many files and the filter of what is not
/// source (`landfilter`). It is read from the trunk's
/// `jig.toml`, never from the draft's, so a draft cannot switch off its own brake.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LandSettings {
    /// Files a draft may lose without `--allow-mass-delete` (default 20).
    pub mass_delete_min: Option<usize>,
    /// Percentage of the folder's base a draft may lose (0 to 100, default 30); the limit is the
    /// larger of the two.
    pub mass_delete_percent: Option<u8>,
    /// `false` turns the brake off (default `true`).
    pub mass_delete_guard: Option<bool>,
    /// A file is a likely clobber when a change keeps less than this percentage of its lines with
    /// text (0 to 100, default 20)...
    pub clobber_keep_percent: Option<u8>,
    /// ...and removes more than this many (default 50). Such a `land` needs `--replace <path>`.
    pub clobber_removed_lines: Option<usize>,
    /// `false` turns the clobber brake off (default `true`).
    pub clobber_guard: Option<bool>,
    /// Paths (patterns) that enter although the filter of what is not source would refuse them.
    pub allow: Vec<String>,
    /// The biggest file that may enter (default 10 MiB).
    pub max_file_bytes: Option<u64>,
}

impl LandSettings {
    /// Whether the brake is on.
    pub fn guard_on(&self) -> bool {
        self.mass_delete_guard.unwrap_or(true)
    }

    /// Whether the clobber brake is on.
    pub fn clobber_on(&self) -> bool {
        self.clobber_guard.unwrap_or(true)
    }

    /// The percentage of a file a change has to keep.
    pub fn clobber_keep(&self) -> usize {
        usize::from(
            self.clobber_keep_percent
                .unwrap_or(DEFAULT_CLOBBER_KEEP_PERCENT),
        )
    }

    /// The lines a change may remove from a file whatever it keeps.
    pub fn clobber_removed(&self) -> usize {
        self.clobber_removed_lines
            .unwrap_or(DEFAULT_CLOBBER_REMOVED_LINES)
    }

    /// The most files a draft may lose without confirming, for a base of `base_files` files.
    pub fn mass_delete_limit(&self, base_files: usize) -> usize {
        let min = self.mass_delete_min.unwrap_or(DEFAULT_MASS_DELETE_MIN);
        let percent = usize::from(
            self.mass_delete_percent
                .unwrap_or(DEFAULT_MASS_DELETE_PERCENT),
        );
        min.max(base_files.saturating_mul(percent) / 100)
    }

    /// Checks the percentage, the exceptions and the size limit.
    pub fn validate(&self) -> Result<()> {
        for pattern in &self.allow {
            jig_core::Glob::new(pattern).map_err(|e| bad(format!("[land] allow: {e}")))?;
        }
        if self.max_file_bytes == Some(0) {
            return Err(bad(msg!(
                es: "[land] max_file_bytes debe ser mayor que 0",
                en: "[land] max_file_bytes must be greater than 0"
            )
            .get()
            .into()));
        }
        if let Some(p) = self.mass_delete_percent
            && p > 100
        {
            return Err(bad(tr!(
                    es: "[land] mass_delete_percent debe estar entre 0 y 100, no {p}",
                    en: "[land] mass_delete_percent must be between 0 and 100, not {p}"
            )));
        }
        if let Some(p) = self.clobber_keep_percent
            && p > 100
        {
            return Err(bad(tr!(
                    es: "[land] clobber_keep_percent debe estar entre 0 y 100, no {p}",
                    en: "[land] clobber_keep_percent must be between 0 and 100, not {p}"
            )));
        }
        Ok(())
    }
}

/// Directories that group projects rather than being a zone themselves.
const DEFAULT_CONTAINERS: [&str; 14] = [
    "crates", "packages", "apps", "services", "libs", "lib", "pkg", "cmd", "src", "backend",
    "frontend", "web", "internal", "modules",
];
/// The deepest a default zone goes.
const MAX_ZONE_DEPTH: usize = 3;
const MAX_HOT_THRESHOLD: usize = 100;
const MAX_RECENT: usize = 500;

/// The `[board]` table.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BoardSettings {
    /// Path prefixes that are zones; the longest that contains a path wins.
    pub zones: Vec<String>,
    /// Fixed number of directory levels for paths no prefix covers.
    pub depth: Option<usize>,
    /// Directories that only group zones (replace the built-in list).
    pub containers: Option<Vec<String>>,
    /// Folders in one zone at once that make it hot (default 2).
    pub hot_threshold: Option<usize>,
    /// How many latest trunk records the board looks at (default 20).
    pub recent: Option<usize>,
}

impl BoardSettings {
    /// Folders needed to call a zone hot.
    pub fn hot_threshold(&self) -> usize {
        self.hot_threshold.unwrap_or(2)
    }

    /// Records the board looks back over.
    pub fn recent(&self) -> usize {
        self.recent.unwrap_or(20)
    }

    /// The zone of a project path (contract F3 §B.1).
    pub fn zone_of(&self, path: &str) -> String {
        let comps: Vec<&str> = path.split('/').collect();
        let dirs = &comps[..comps.len().saturating_sub(1)];
        let mut best: Option<&str> = None;
        for prefix in &self.zones {
            let prefix = prefix.trim_matches('/');
            let n = prefix.split('/').count();
            let inside = !prefix.is_empty() && comps.len() > n && comps[..n].join("/") == prefix;
            if inside && best.is_none_or(|b| prefix.len() > b.len()) {
                best = Some(prefix);
            }
        }
        if let Some(prefix) = best {
            return prefix.to_string();
        }
        if dirs.is_empty() {
            return ".".to_string();
        }
        if let Some(depth) = self.depth {
            return dirs[..depth.clamp(1, dirs.len())].join("/");
        }
        let is_container = |dir: &str| match &self.containers {
            Some(list) => list.iter().any(|c| c == dir),
            None => DEFAULT_CONTAINERS.contains(&dir),
        };
        let mut depth = 1;
        while depth < dirs.len() && depth < MAX_ZONE_DEPTH && is_container(dirs[depth - 1]) {
            depth += 1;
        }
        dirs[..depth].join("/")
    }

    /// Checks every setting.
    pub fn validate(&self) -> Result<()> {
        for z in &self.zones {
            let trimmed = z.trim_matches('/');
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.split('/').any(|c| c.is_empty() || c == "..")
            {
                return Err(bad(tr!(
                        es: "[board] zones: '{z}' no es un prefijo de ruta válido",
                        en: "[board] zones: '{z}' is not a valid path prefix"
                )));
            }
        }
        if let Some(d) = self.depth
            && !(1..=8).contains(&d)
        {
            return Err(bad(tr!(
                es: "[board] depth debe estar entre 1 y 8, no {d}",
                en: "[board] depth must be between 1 and 8, not {d}")));
        }
        if let Some(n) = self.hot_threshold
            && !(2..=MAX_HOT_THRESHOLD).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[board] hot_threshold debe estar entre 2 y {MAX_HOT_THRESHOLD}, no {n}",
                    en: "[board] hot_threshold must be between 2 and {MAX_HOT_THRESHOLD}, not {n}"
            )));
        }
        if let Some(n) = self.recent
            && !(1..=MAX_RECENT).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[board] recent debe estar entre 1 y {MAX_RECENT}, no {n}",
                    en: "[board] recent must be between 1 and {MAX_RECENT}, not {n}"
            )));
        }
        Ok(())
    }
}

/// What is lost when a resolver or repairer is configured without its isolation: `None` when nothing
/// is. `jig health` says it and every such run logs it. `ports` are the TCP ports jigd listens on.
pub fn isolation_warning(
    sandbox: bool,
    process_mark: bool,
    network: bool,
    ports: &[u16],
) -> Option<String> {
    if sandbox {
        // `bwrap` and Landlock of the kernels in use cannot filter by port (`sandbox-exec` does).
        if !cfg!(target_os = "linux") || !network || ports.is_empty() {
            return None;
        }
        let list: Vec<String> = ports.iter().map(u16::to_string).collect();
        return Some(tr!(
                es: "con network = true, en Linux el comando puede conectarse a los puertos TCP de jigd ({}): \
             ahí solo los protege su token. Pon network = false, o sirve el tablero y la red desde un \
             sitio al que este comando no llegue",
                en: "with network = true, on Linux the command can connect to jigd's TCP ports ({}): only their token protects them there. Set network = false, or serve the board and the network from a place this command cannot reach",
            list.join(", ")
        ));
    }
    let mut text = msg!(
        es: "sin aislamiento (sandbox = false): el comando puede leer los tokens del tablero y de \
                    la red y conectarse a sus puertos, leer tus credenciales, escribir en todo lo que tu \
                    usuario puede y pedir a otros servicios que arranquen procesos",
        en: "no sandbox (sandbox = false): the command can read the board and network tokens and connect to their ports, read your credentials, write everything your user can and ask other services to start processes"
    ).get()
        .to_string();
    if !process_mark && cfg!(target_os = "macos") {
        text.push_str(
            msg!(
                es: "; y sin marca de proceso (process_mark = false) jigd solo reconoce sus procesos mientras \
             siguen en su árbol",
                en: "; and without a process mark (process_mark = false) jigd only recognizes its processes while they stay in its tree"
            ).get(),
        );
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn land_settings_default_limits_and_validation() {
        let d = LandSettings::default();
        assert!(d.guard_on() && d.validate().is_ok());
        assert_eq!(d.mass_delete_limit(10), 20);
        assert_eq!(d.mass_delete_limit(1000), 300);
        let custom = LandSettings {
            mass_delete_min: Some(5),
            mass_delete_percent: Some(50),
            ..Default::default()
        };
        assert_eq!(custom.mass_delete_limit(8), 5);
        assert_eq!(custom.mass_delete_limit(100), 50);
        let zero = LandSettings {
            mass_delete_percent: Some(0),
            ..Default::default()
        };
        assert_eq!(zero.mass_delete_limit(1000), 20);
        let off = LandSettings {
            mass_delete_guard: Some(false),
            ..Default::default()
        };
        assert!(!off.guard_on());
        let invalid = LandSettings {
            mass_delete_percent: Some(101),
            ..Default::default()
        };
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .message
                .contains("mass_delete_percent")
        );
    }

    #[test]
    fn default_zones_follow_the_first_and_second_directory_level() {
        let b = BoardSettings::default();
        assert_eq!(b.zone_of("crates/jig-server/src/a.rs"), "crates/jig-server");
        assert_eq!(
            b.zone_of("backend/internal/bids/x.go"),
            "backend/internal/bids"
        );
        assert_eq!(b.zone_of("backend/main.go"), "backend");
        assert_eq!(b.zone_of("docs/F3.md"), "docs");
        assert_eq!(b.zone_of("docs/f3/INFORME.md"), "docs");
        assert_eq!(b.zone_of("README.md"), ".");
        assert_eq!(b.zone_of("web/app/page.tsx"), "web/app");
        assert_eq!(b.zone_of("src/deep/er/est/x.rs"), "src/deep");
    }

    #[test]
    fn configured_prefixes_depth_and_containers_override_the_default() {
        let b = BoardSettings {
            zones: vec!["web/app".into(), "web/app/admin".into(), "docs/".into()],
            ..Default::default()
        };
        assert_eq!(b.zone_of("web/app/admin/x.tsx"), "web/app/admin");
        assert_eq!(b.zone_of("web/app/page.tsx"), "web/app");
        assert_eq!(b.zone_of("web/appx/page.tsx"), "web/appx");
        assert_eq!(b.zone_of("docs/f3/INFORME.md"), "docs");
        assert_eq!(b.zone_of("docs"), ".");
        let fixed = BoardSettings {
            depth: Some(2),
            ..Default::default()
        };
        assert_eq!(fixed.zone_of("a/b/c/d.rs"), "a/b");
        assert_eq!(fixed.zone_of("a/d.rs"), "a");
        let custom = BoardSettings {
            containers: Some(vec!["docs".into()]),
            ..Default::default()
        };
        assert_eq!(custom.zone_of("docs/f3/x.md"), "docs/f3");
        assert_eq!(custom.zone_of("crates/x/y.rs"), "crates");
    }

    #[test]
    fn resolver_settings_validate_and_default_to_off() {
        let off = ResolverSettings::default();
        assert!(!off.enabled() && !off.runs_on(ResolveOn::Land));
        assert!(off.validate().is_ok());
        let on = ResolverSettings {
            enabled: Some(true),
            command: Some("sh x.sh".into()),
            ..Default::default()
        };
        assert!(on.validate().is_ok());
        assert!(on.runs_on(ResolveOn::Land) && !on.runs_on(ResolveOn::Sync));
        let both = ResolverSettings {
            on: Some(vec!["land".into(), "sync".into()]),
            ..on.clone()
        };
        assert!(both.runs_on(ResolveOn::Sync));
        let broken = [
            ResolverSettings {
                command: None,
                ..on.clone()
            },
            ResolverSettings {
                command: Some(" ".into()),
                ..on.clone()
            },
            ResolverSettings {
                max_attempts: Some(0),
                ..on.clone()
            },
            ResolverSettings {
                max_parallel: Some(99),
                ..on.clone()
            },
            ResolverSettings {
                timeout_s: Some(0),
                ..on.clone()
            },
            ResolverSettings {
                on: Some(vec!["test".into()]),
                ..on.clone()
            },
            ResolverSettings {
                side_test: Some("run".into()),
                ..on.clone()
            },
            ResolverSettings {
                env_passthrough: vec!["1BAD".into()],
                ..on.clone()
            },
            ResolverSettings {
                test_paths: vec!["a/**b".into()],
                ..on.clone()
            },
        ];
        for s in broken {
            assert!(s.validate().is_err(), "{s:?}");
        }
    }
}
