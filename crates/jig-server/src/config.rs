//! The project configuration file `jig.toml`, read from the trunk.

// lang:file

use jig_core::{DEFAULT_MAX_BYTES, Glob, OnDuplicate, Rule, RuleSet, RuleSpec, SequenceRule};
use jig_store::Store;
use jig_types::{Entry, EntryKind, Hash, JigError, Manifest, RelPath};
use jig_types::{msg, tr};
use serde::Deserialize;

use crate::approval::ApprovalSettings;
use crate::util::Result;

/// Name of the configuration file at the root of the tree.
pub const CONFIG_FILE: &str = "jig.toml";

/// Default first port of the per-folder port range.
const DEFAULT_PORT_BASE: u32 = 20_000;
/// Default distance between the port bases of two folders.
const DEFAULT_PORT_STEP: u32 = 10;

/// Default time limit of the `check` command, in seconds.
pub const DEFAULT_CHECK_TIMEOUT_S: u64 = 600;
/// Default time limit of `jig test`, in seconds.
pub const DEFAULT_TEST_TIMEOUT_S: u64 = 1800;
/// Default time limit of the `relocate` and `setup` commands, in seconds.
pub const DEFAULT_PREPARE_TIMEOUT_S: u64 = 600;
/// The longest time limit a project may configure (one week), in seconds.
const MAX_TIMEOUT_S: u64 = 7 * 24 * 3600;
/// The most folders a project may have; bounds the slot, so the port range cannot overflow.
pub const MAX_FOLDERS: u32 = 1000;
/// The highest port number.
const MAX_PORT: u32 = 65_535;

/// The `[commands]` table.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Commands {
    /// Runs the project's tests.
    pub test: Option<String>,
    /// Compiles the project; run before a change lands.
    pub check: Option<String>,
    /// A quick command `jig test` runs for an agent instead of only `check` (optional; the full battery
    /// is `test`, which the server runs, not the agents: contract F6 §3).
    pub agent_test: Option<String>,
    /// Installs dependencies in a folder created without a template.
    pub setup: Option<String>,
    /// Adjusts a folder cloned from the template to its new path.
    pub relocate: Option<String>,
    /// Seconds the `check` command may run before the server kills it (default 600).
    pub check_timeout_s: Option<u64>,
    /// Seconds `jig test` lets the test command run before killing it (default 1800).
    pub test_timeout_s: Option<u64>,
    /// Seconds `relocate` may run before the server kills it (default 600).
    pub relocate_timeout_s: Option<u64>,
    /// Seconds `setup` may run before the server kills it (default 600).
    pub setup_timeout_s: Option<u64>,
    /// Names of server environment variables the commands may see besides the built-in allow-list.
    pub env_passthrough: Vec<String>,
    /// Runs the project's commands (`check`, zones, regeneration, `relocate`, `setup`) with `HOME`
    /// set to a directory inside the folder (`.jig/home`) instead of the server's. Off by default:
    /// measured on this project, a fresh `HOME` makes `rustup` install the toolchain again from the
    /// network and `cargo` lose its offline registry, so the commands would break or go online.
    /// A project whose tools do not need `HOME` (or that points them elsewhere with
    /// `env_passthrough`, e.g. `CARGO_HOME`, `RUSTUP_HOME`) can turn it on.
    pub isolated_home: Option<bool>,
}

/// The `[folders]` table.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct FolderSettings {
    /// Ignored: where folders live is server configuration (`jigd --work`), never part of the trunk.
    pub root: Option<String>,
    /// Paths of the template that are not cloned.
    pub template_exclude: Vec<String>,
    /// Whether written files keep the modification time of their stored content (default false:
    /// files get the time they are written, which build tools rely on).
    pub preserve_mtime: Option<bool>,
}

/// The `[resources]` table.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ResourceSettings {
    /// First port of the range.
    pub port_base: Option<u32>,
    /// Ports reserved per folder.
    pub port_step: Option<u32>,
}

/// One `[[merge.rules]]` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeRuleSetting {
    /// Path patterns the rule covers.
    pub paths: Vec<String>,
    /// `lines`, `none`, `regenerate`, `keys`, `set-lines` or `union`.
    pub rule: String,
    /// Regeneration command (`regenerate` only).
    pub command: Option<String>,
}

/// One `[[merge.sequence]]` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeSequenceSetting {
    /// Path patterns of the numbered files.
    pub paths: Vec<String>,
    /// `renumber` (default), `reject` or `allow`.
    pub on_duplicate: Option<String>,
}

/// The `[merge]` table (contract F2 §A.4).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MergeSettings {
    /// Files larger than this are never merged by content (default 4 MiB).
    pub max_bytes: Option<u64>,
    /// Seconds a regeneration command may run (default 600).
    pub regenerate_timeout_s: Option<u64>,
    /// Rules by file type, first match wins.
    pub rules: Vec<MergeRuleSetting>,
    /// Sets of numbered files.
    pub sequence: Vec<MergeSequenceSetting>,
}

/// The `[batch]` table (contract F2 §B.3).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BatchSettings {
    /// Most milliseconds the first `land` waits for others to join its batch (default 50, 0 to
    /// 5000). It only waits when another `land` is on its way or was just here.
    pub window_ms: Option<u64>,
    /// The most changes in one batch (default 32, 1 to 256).
    pub max_size: Option<usize>,
    /// The most `check` runs a batch may spend looking for culprits (default 12, 1 to 64).
    pub bisect_max_checks: Option<usize>,
    /// Paths of the batch folder kept between runs besides `[folders] template_exclude` and what
    /// the folder had when it was first used (build caches such as `target` or `node_modules`);
    /// everything else the tree does not hold is deleted before each run.
    pub keep: Vec<String>,
}

/// One `[[zones]]` entry: a delicate part of the tree that needs more than `check` to enter.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneSetting {
    /// Name shown to the agents.
    pub name: String,
    /// Path patterns of the zone.
    pub paths: Vec<String>,
    /// Command that must pass on the merged tree; `[commands] test` when absent.
    pub command: Option<String>,
    /// Seconds the command may run (default: the test time limit).
    pub timeout_s: Option<u64>,
    /// `false`: the zone runs nothing before a change enters; it only tells the verifier's commands whether
    /// the change touches it (`JIG_ZONE_<NAME>`, contract F12 §3). Default `true`.
    pub gate: Option<bool>,
}

/// A zone with its patterns compiled.
#[derive(Debug, Clone)]
pub struct Zone {
    /// Name shown to the agents.
    pub name: String,
    /// Compiled patterns.
    pub globs: Vec<Glob>,
    /// The command to run, if any is configured.
    pub command: Option<String>,
    /// Its time limit.
    pub timeout: std::time::Duration,
}

/// Default of [`BatchSettings::window_ms`].
pub const DEFAULT_BATCH_WINDOW_MS: u64 = 50;
/// Default of [`BatchSettings::max_size`].
pub const DEFAULT_BATCH_MAX_SIZE: usize = 32;
/// Default of [`BatchSettings::bisect_max_checks`].
pub const DEFAULT_BISECT_MAX_CHECKS: usize = 12;
const MAX_BATCH_WINDOW_MS: u64 = 5000;
const MAX_BATCH_SIZE: usize = 256;
const MAX_BISECT_CHECKS: usize = 64;

/// A parsed `jig.toml`; every field is optional.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    /// `[commands]`.
    pub commands: Commands,
    /// `[folders]`.
    pub folders: FolderSettings,
    /// `[resources]`.
    pub resources: ResourceSettings,
    /// `[merge]`.
    pub merge: MergeSettings,
    /// `[batch]`.
    pub batch: BatchSettings,
    /// `[[zones]]`.
    pub zones: Vec<ZoneSetting>,
    /// `[approval]` (contract F5 §1.1).
    pub approval: ApprovalSettings,
    /// `[resolver]` (contract F3 §A.2).
    pub resolver: crate::settings::ResolverSettings,
    /// `[repair]` (contract F11).
    pub repair: crate::settings::RepairSettings,
    /// `[board]` (contract F3 §B.1).
    pub board: crate::settings::BoardSettings,
    /// `[verify]` (contract F4 §1).
    pub verify: crate::verify::VerifySettings,
    /// `[agent_kit]` (contract F6 §1.2).
    pub agent_kit: jig_agentkit::AgentKitSettings,
    /// `[memory]`: what hooks recall from the project's history.
    pub memory: crate::settings::MemorySettings,
    /// `[subagents]` (petition P14).
    pub subagents: crate::agent_settings::SubagentSettings,
    /// `[start]` (petition P14).
    pub start: crate::agent_settings::StartSettings,
    /// `[export]`: paths that stay out of public exports.
    pub export: crate::settings::ExportSettings,
    /// `[land]`: the mass-delete brake.
    pub land: crate::settings::LandSettings,
    /// `[names]`: the warning of a name declared twice in a package.
    pub names: crate::settings::NameSettings,
    /// `[clash]`: the notices of two changes to one function.
    pub clash: crate::settings::ClashSettings,
    /// `[scan]`: what a change may not carry (jig 309).
    pub scan: Option<jig_core::review::ScanSection>,
    /// `[project]` (petition P13).
    pub project: crate::settings::ProjectSettings,
    /// `[trunks]` (petition P1).
    pub trunks: crate::settings::TrunkSettings,
    /// `[markers.<name>]` (petition P2): rules that move a marker by themselves.
    pub markers: std::collections::BTreeMap<String, crate::markers_ops::MarkerRule>,
}

impl ProjectConfig {
    /// Reads `jig.toml` from `manifest`; an absent file gives the defaults.
    pub fn from_manifest(store: &Store, manifest: &Manifest) -> Result<ProjectConfig> {
        let path = RelPath::new(CONFIG_FILE)?;
        ProjectConfig::from_entry(store, manifest.get(&path).copied())
    }

    /// As [`ProjectConfig::from_manifest`] for the manifest `hash`, without loading its tree: for
    /// what goes through many versions.
    pub(crate) fn from_stored(store: &Store, hash: &Hash) -> Result<ProjectConfig> {
        let path = RelPath::new(CONFIG_FILE)?;
        ProjectConfig::from_entry(store, store.manifest_peek(hash, &path)?)
    }

    fn from_entry(store: &Store, entry: Option<Entry>) -> Result<ProjectConfig> {
        let Some(entry) = entry.filter(|e| matches!(e.kind, EntryKind::File { .. })) else {
            return Ok(ProjectConfig::default());
        };
        let text = String::from_utf8(store.read(&entry.hash)?).map_err(|_| {
            JigError::invalid(
                msg!(es: "jig.toml no es texto UTF-8", en: "jig.toml is not UTF-8 text").get(),
            )
        })?;
        toml::from_str(&text).map_err(|e| {
            let error =
                JigError::invalid(tr!(es: "jig.toml inválido: {e}", en: "invalid jig.toml: {e}"));
            match e.span() {
                Some(at) => {
                    let line = 1 + text[..at.start].matches('\n').count();
                    error.with_details(serde_json::json!({"line": line}))
                }
                None => error,
            }
        })
    }

    /// Time limit of the `check` command.
    pub fn check_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.commands
                .check_timeout_s
                .unwrap_or(DEFAULT_CHECK_TIMEOUT_S),
        )
    }

    /// Time limit of `jig test`, in seconds.
    pub fn test_timeout_s(&self) -> u64 {
        self.commands
            .test_timeout_s
            .unwrap_or(DEFAULT_TEST_TIMEOUT_S)
    }

    /// Time limit of `relocate`.
    pub fn relocate_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.commands
                .relocate_timeout_s
                .unwrap_or(DEFAULT_PREPARE_TIMEOUT_S),
        )
    }

    /// Time limit of `setup`.
    pub fn setup_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.commands
                .setup_timeout_s
                .unwrap_or(DEFAULT_PREPARE_TIMEOUT_S),
        )
    }

    /// Time limit of a regeneration command.
    pub fn regenerate_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.merge
                .regenerate_timeout_s
                .unwrap_or(DEFAULT_PREPARE_TIMEOUT_S),
        )
    }

    /// The merge rules of the project followed by the factory ones; validates every entry.
    pub fn rule_set(&self) -> Result<RuleSet> {
        let m = &self.merge;
        let mut rules = Vec::new();
        for (i, r) in m.rules.iter().enumerate() {
            let at = format!("[[merge.rules]] n.º {}", i + 1);
            let globs = compile_globs(&r.paths, &at)?;
            let rule = match r.rule.as_str() {
                "lines" => Rule::Lines,
                "none" => Rule::None,
                "keys" => Rule::Keys,
                "set-lines" => Rule::SetLines,
                "union" => Rule::Union,
                "regenerate" => Rule::Regenerate(r.command.clone()),
                other => {
                    return Err(bad(tr!(
                            es: "{at}: la regla '{other}' no existe (lines, none, regenerate, keys, set-lines, union)",
                            en: "{at}: there is no rule '{other}' (lines, none, regenerate, keys, set-lines, union)"
                    )));
                }
            };
            if let Some(command) = &r.command
                && (r.rule != "regenerate" || command.trim().is_empty() || command.contains('\0'))
            {
                return Err(bad(tr!(
                        es: "{at}: command solo vale con rule = \"regenerate\" y no puede estar vacío",
                        en: "{at}: command is only valid with rule = \"regenerate\" and cannot be empty"
                )));
            }
            rules.push(RuleSpec { globs, rule });
        }
        let mut sequences = Vec::new();
        for (i, s) in m.sequence.iter().enumerate() {
            let at = format!("[[merge.sequence]] n.º {}", i + 1);
            let on_duplicate = match s.on_duplicate.as_deref() {
                None | Some("renumber") => OnDuplicate::Renumber,
                Some("reject") => OnDuplicate::Reject,
                Some("allow") => OnDuplicate::Allow,
                Some(other) => {
                    return Err(bad(tr!(
                            es: "{at}: on_duplicate '{other}' no existe (renumber, reject, allow)",
                            en: "{at}: there is no on_duplicate '{other}' (renumber, reject, allow)"
                    )));
                }
            };
            sequences.push(SequenceRule {
                globs: compile_globs(&s.paths, &at)?,
                on_duplicate,
            });
        }
        let max_bytes = m.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        if !(MIN_MERGE_BYTES..=MAX_MERGE_BYTES).contains(&max_bytes) {
            return Err(bad(tr!(
                    es: "[merge] max_bytes debe estar entre {MIN_MERGE_BYTES} y {MAX_MERGE_BYTES}, no {max_bytes}",
                    en: "[merge] max_bytes must be between {MIN_MERGE_BYTES} and {MAX_MERGE_BYTES}, not {max_bytes}"
            )));
        }
        if let Some(limit) = m.regenerate_timeout_s
            && !(1..=MAX_TIMEOUT_S).contains(&limit)
        {
            return Err(bad(tr!(
                    es: "[merge] regenerate_timeout_s debe estar entre 1 y {MAX_TIMEOUT_S} segundos, no {limit}",
                    en: "[merge] regenerate_timeout_s must be between 1 and {MAX_TIMEOUT_S} seconds, not {limit}"
            )));
        }
        Ok(RuleSet::with_factory(rules, sequences, max_bytes))
    }

    /// How long the first `land` of a batch waits for company.
    pub fn batch_window(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.batch.window_ms.unwrap_or(DEFAULT_BATCH_WINDOW_MS))
    }

    /// The most changes in a batch.
    pub fn batch_max_size(&self) -> usize {
        self.batch.max_size.unwrap_or(DEFAULT_BATCH_MAX_SIZE)
    }

    /// The paths the batch folder keeps between runs: the template's excluded paths and
    /// `[batch] keep`.
    pub fn batch_keep(&self) -> Result<Vec<RelPath>> {
        let mut keep = self.template_exclude()?;
        for p in &self.batch.keep {
            keep.push(RelPath::new(p.trim_end_matches('/'))?);
        }
        Ok(keep)
    }

    /// The most `check` runs of a batch.
    pub fn bisect_max_checks(&self) -> usize {
        self.batch
            .bisect_max_checks
            .unwrap_or(DEFAULT_BISECT_MAX_CHECKS)
    }

    /// The delicate zones, validated and compiled.
    pub fn zone_list(&self) -> Result<Vec<Zone>> {
        let mut zones = Vec::new();
        for (i, z) in self.zones.iter().enumerate() {
            let at = format!("[[zones]] n.º {}", i + 1);
            if z.name.trim().is_empty() {
                return Err(bad(
                    tr!(es: "{at}: name no puede estar vacío", en: "{at}: name cannot be empty"),
                ));
            }
            if let Some(command) = &z.command
                && (command.trim().is_empty() || command.contains('\0'))
            {
                return Err(bad(tr!(
                        es: "{at}: command está vacío o contiene un byte nulo",
                        en: "{at}: command is empty or contains a null byte"
                )));
            }
            if let Some(limit) = z.timeout_s
                && !(1..=MAX_TIMEOUT_S).contains(&limit)
            {
                return Err(bad(tr!(
                        es: "{at}: timeout_s debe estar entre 1 y {MAX_TIMEOUT_S} segundos, no {limit}",
                        en: "{at}: timeout_s must be between 1 and {MAX_TIMEOUT_S} seconds, not {limit}"
                )));
            }
            zones.push(Zone {
                name: z.name.clone(),
                globs: compile_globs(&z.paths, &at)?,
                command: if z.gate == Some(false) {
                    None
                } else {
                    z.command.clone().or_else(|| self.commands.test.clone())
                },
                timeout: std::time::Duration::from_secs(
                    z.timeout_s.unwrap_or(self.test_timeout_s()),
                ),
            });
        }
        Ok(zones)
    }

    /// Whether `apply` keeps the stored modification time of written files.
    pub fn preserve_mtime(&self) -> bool {
        self.folders.preserve_mtime.unwrap_or(false)
    }

    /// The port base of the folder in slot `slot` (saturating; `validate` guarantees it fits for
    /// every slot up to [`MAX_FOLDERS`]).
    pub fn port_base(&self, slot: u32) -> u32 {
        self.resources
            .port_base
            .unwrap_or(DEFAULT_PORT_BASE)
            .saturating_add(
                slot.saturating_mul(self.resources.port_step.unwrap_or(DEFAULT_PORT_STEP)),
            )
    }

    /// The paths of the template that must not be cloned.
    pub fn template_exclude(&self) -> Result<Vec<RelPath>> {
        self.folders
            .template_exclude
            .iter()
            .map(|p| RelPath::new(p.trim_end_matches('/')))
            .collect()
    }

    /// One-line notices about settings the server ignores.
    pub fn notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if self.folders.root.is_some() {
            notices.push(
                msg!(
                    es: "jig.toml: [folders] root se ignora; dónde viven las carpetas lo decide el servidor (jigd --work)",
                    en: "jig.toml: [folders] root is ignored; the server decides where folders live (jigd --work)"
                ).get()
                    .to_string(),
            );
        }
        notices
    }

    /// Checks every setting; a configuration that fails never enters the trunk.
    pub fn validate(&self) -> Result<()> {
        let c = &self.commands;
        for (name, command) in [
            ("test", &c.test),
            ("check", &c.check),
            ("agent_test", &c.agent_test),
            ("setup", &c.setup),
            ("relocate", &c.relocate),
        ] {
            if let Some(command) = command
                && (command.trim().is_empty() || command.contains('\0'))
            {
                return Err(bad(tr!(
                        es: "[commands] {name} está vacío o contiene un byte nulo",
                        en: "[commands] {name} is empty or contains a null byte"
                )));
            }
        }
        for (name, limit) in [
            ("check_timeout_s", c.check_timeout_s),
            ("test_timeout_s", c.test_timeout_s),
            ("relocate_timeout_s", c.relocate_timeout_s),
            ("setup_timeout_s", c.setup_timeout_s),
        ] {
            if let Some(limit) = limit
                && !(1..=MAX_TIMEOUT_S).contains(&limit)
            {
                return Err(bad(tr!(
                        es: "[commands] {name} debe estar entre 1 y {MAX_TIMEOUT_S} segundos, no {limit}",
                        en: "[commands] {name} must be between 1 and {MAX_TIMEOUT_S} seconds, not {limit}"
                )));
            }
        }
        for name in &c.env_passthrough {
            let mut chars = name.chars();
            let valid = chars
                .next()
                .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            if !valid {
                return Err(bad(tr!(
                        es: "[commands] env_passthrough: '{name}' no es un nombre de variable válido",
                        en: "[commands] env_passthrough: '{name}' is not a valid variable name"
                )));
            }
        }
        for excluded in &self.folders.template_exclude {
            let trimmed = excluded.trim_end_matches('/');
            RelPath::new(trimmed).map_err(|e| {
                bad(tr!(
                        es: "[folders] template_exclude: '{excluded}' no es una ruta relativa válida ({})",
                        en: "[folders] template_exclude: '{excluded}' is not a valid relative path ({})",
                    e.message
                ))
            })?;
        }
        self.rule_set()?;
        self.zone_list()?;
        self.approval.validate()?;
        self.resolver.validate()?;
        self.repair.validate_with(&self.resolver)?;
        self.board.validate()?;
        self.land.validate()?;
        if let Some(scan) = &self.scan {
            scan.validate().map_err(bad)?;
        }
        for pattern in &self.export.private {
            Glob::new(pattern).map_err(|e| bad(format!("[export] private: {e}")))?;
        }
        self.verify.validate()?;
        match self.verify.green.as_deref() {
            Some("affected") if self.verify.affected.is_none() => {
                return Err(bad(
                    "[verify] green = \"affected\" necesita [verify] affected".into(),
                ));
            }
            Some("check") if self.commands.check.is_none() => {
                return Err(bad(
                    "[verify] green = \"check\" necesita [commands] check".into()
                ));
            }
            _ => {}
        }
        self.agent_kit.validate().map_err(bad)?;
        self.subagents.validate().map_err(bad)?;
        self.start.validate().map_err(bad)?;
        crate::markers_ops::validate(&self.markers)?;
        let b = &self.batch;
        if let Some(ms) = b.window_ms
            && ms > MAX_BATCH_WINDOW_MS
        {
            return Err(bad(tr!(
                    es: "[batch] window_ms debe estar entre 0 y {MAX_BATCH_WINDOW_MS}, no {ms}",
                    en: "[batch] window_ms must be between 0 and {MAX_BATCH_WINDOW_MS}, not {ms}"
            )));
        }
        if let Some(n) = b.max_size
            && !(1..=MAX_BATCH_SIZE).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[batch] max_size debe estar entre 1 y {MAX_BATCH_SIZE}, no {n}",
                    en: "[batch] max_size must be between 1 and {MAX_BATCH_SIZE}, not {n}"
            )));
        }
        for path in &b.keep {
            if RelPath::new(path.trim_end_matches('/')).is_err() {
                return Err(bad(tr!(
                        es: "[batch] keep: '{path}' no es una ruta relativa válida",
                        en: "[batch] keep: '{path}' is not a valid relative path"
                )));
            }
        }
        if let Some(n) = b.bisect_max_checks
            && !(1..=MAX_BISECT_CHECKS).contains(&n)
        {
            return Err(bad(tr!(
                    es: "[batch] bisect_max_checks debe estar entre 1 y {MAX_BISECT_CHECKS}, no {n}",
                    en: "[batch] bisect_max_checks must be between 1 and {MAX_BISECT_CHECKS}, not {n}"
            )));
        }
        let base = self.resources.port_base.unwrap_or(DEFAULT_PORT_BASE);
        let step = self.resources.port_step.unwrap_or(DEFAULT_PORT_STEP);
        let last = MAX_FOLDERS
            .checked_mul(step)
            .and_then(|span| span.checked_add(base))
            .filter(|last| (1..=MAX_PORT).contains(last) && base >= 1);
        if last.is_none() {
            return Err(bad(tr!(
                    es: "[resources] port_base = {base} y port_step = {step} no caben en los puertos hasta 65535 para {MAX_FOLDERS} carpetas",
                    en: "[resources] port_base = {base} and port_step = {step} do not fit in the ports up to 65535 for {MAX_FOLDERS} folders"
            )));
        }
        Ok(())
    }
}

/// Smallest and largest `[merge] max_bytes`: 1 KiB and 256 MiB.
const MIN_MERGE_BYTES: u64 = 1024;
const MAX_MERGE_BYTES: u64 = 256 * 1024 * 1024;

fn compile_globs(paths: &[String], at: &str) -> Result<Vec<Glob>> {
    if paths.is_empty() {
        return Err(bad(
            tr!(es: "{at}: paths no puede estar vacío", en: "{at}: paths cannot be empty"),
        ));
    }
    paths
        .iter()
        .map(|p| Glob::new(p).map_err(|e| bad(format!("{at}: {e}"))))
        .collect()
}

fn bad(message: String) -> JigError {
    JigError::invalid(tr!(es: "jig.toml inválido: {message}", en: "invalid jig.toml: {message}"))
}
