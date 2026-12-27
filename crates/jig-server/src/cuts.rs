//! Paper cuts: the stumbles of agents (a timeout, "Too many open files", an unexpected conflict, a command
//! used wrong, the server down) kept, grouped and ranked, so the ones that repeat get fixed.
//!
//! Every error the server answers is recorded here, and the clients send the ones the server cannot see
//! (a socket that does not connect, a time limit) the next time they connect. Errors are grouped by
//! signature: operation, code and the message with paths, numbers, hashes and secrets taken out. A group keeps
//! a count, the first and last time, and up to three examples. It can be marked resolved with the change
//! that fixed it; if the same signature shows up again in a build the fix could be in, it is reopened.
//!
//! Where it lives: `<home>/cuts/cuts.json`, one file, written atomically. It is bounded: at most
//! [`MAX_GROUPS`] groups and [`MAX_BYTES`] bytes; groups not seen for a long time are dropped first
//! (resolved ones sooner), then the least recent. No secret is stored: tokens, keys and passwords
//! that look like one are replaced before anything is kept.

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{ErrorCode, Hash, JigError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// The most groups kept.
pub const MAX_GROUPS: usize = 400;
/// The most bytes `cuts.json` may have; past it the oldest groups go.
pub const MAX_BYTES: usize = 1 << 20;
/// The most examples a group keeps: the first, the second and the latest.
const MAX_EXAMPLES: usize = 3;
/// The longest message an example keeps.
const MAX_MESSAGE: usize = 240;
/// The longest normalized message a signature is made of.
const MAX_NORMALIZED: usize = 160;
/// The most distinct agents, projects and builds a group tells apart.
const MAX_KEYS: usize = 12;
/// The most projects a group keeps apart, for who may only see its own.
const MAX_PROJECT_SLICES: usize = 64;
/// The most events one `cuts_report` carries.
pub const REPORT_MAX_EVENTS: usize = 50;
/// How long an unresolved group may go unseen before it is dropped.
const OPEN_TTL_MS: u64 = 120 * 86_400_000;
/// How long a resolved group may go unseen before it is dropped.
const RESOLVED_TTL_MS: u64 = 30 * 86_400_000;
/// How long the file may lag behind memory.
const FLUSH_EVERY: Duration = Duration::from_secs(2);
/// The bucket for what does not fit in [`MAX_KEYS`].
const OTHERS: &str = "(otros)";

/// One occurrence of a stumble, as it is recorded.
#[derive(Debug, Clone, Default)]
pub struct CutEvent {
    /// The operation (`land`, `status`…); `(conexión)` for what happens before a request exists.
    pub op: String,
    /// The error code.
    pub code: String,
    /// The message the caller got.
    pub message: String,
    /// The project it was about, when known.
    pub project: Option<String>,
    /// The agent (the whole `session/subagent` path), when known.
    pub agent: Option<String>,
    /// The person behind it, when the token or the report says.
    pub human: Option<String>,
    /// `server` or `client`.
    pub source: String,
    /// The version of the binary that saw it.
    pub version: String,
    /// The build (a hash of the binary) that saw it.
    pub build: String,
    /// When, milliseconds since the epoch.
    pub ms: u64,
}

/// What a group keeps of an occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Example {
    /// When.
    pub ms: u64,
    /// The agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// The person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human: Option<String>,
    /// The project.
    #[serde(default)]
    pub project: Option<String>,
    /// The message, without secrets, at most [`MAX_MESSAGE`] characters.
    pub message: String,
    /// `server` or `client`.
    pub source: String,
    /// The version of the binary.
    pub version: String,
    /// The build of the binary.
    #[serde(default)]
    pub build: String,
}

/// The change that fixed a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    /// The `@N` that fixed it.
    pub tx: u64,
    /// The project of that change, when it was named.
    #[serde(default)]
    pub project: Option<String>,
    /// When it was marked.
    pub ms: u64,
    /// Who marked it.
    #[serde(default)]
    pub agent: Option<String>,
    /// A line about the fix.
    #[serde(default)]
    pub note: Option<String>,
    /// The builds that had been seen when it was marked: an occurrence from one of them says nothing
    /// about the fix (it may not be deployed there); one from a build not in the list reopens the group.
    #[serde(default)]
    pub known_builds: Vec<String>,
}

/// What one project has of a group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slice {
    /// How many times it happened there.
    pub count: u64,
    /// The first time.
    pub first_ms: u64,
    /// The last time.
    pub last_ms: u64,
    /// Occurrences by agent.
    #[serde(default)]
    pub agents: BTreeMap<String, u64>,
    /// The first, the second and the latest occurrence.
    #[serde(default)]
    pub examples: Vec<Example>,
}

/// A group of occurrences with the same signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    /// Short identifier: the first 8 hexadecimal digits of the signature hash.
    pub id: String,
    /// The operation.
    pub op: String,
    /// The error code.
    pub code: String,
    /// The message with paths, numbers, hashes and secrets taken out.
    pub message: String,
    /// How many times it happened.
    pub count: u64,
    /// The first time.
    pub first_ms: u64,
    /// The last time.
    pub last_ms: u64,
    /// The first, the second and the latest occurrence.
    pub examples: Vec<Example>,
    /// Occurrences by agent (the whole path).
    #[serde(default)]
    pub agents: BTreeMap<String, u64>,
    /// Occurrences by project.
    #[serde(default)]
    pub projects: BTreeMap<String, u64>,
    /// Builds it was seen in, oldest first.
    #[serde(default)]
    pub builds: Vec<String>,
    /// The fix, when it is marked resolved.
    #[serde(default)]
    pub resolved: Option<Resolved>,
    /// Occurrences after it was marked resolved that came from a build the fix could not be in.
    #[serde(default)]
    pub since_resolved: u64,
    /// How many times it was reopened.
    #[serde(default)]
    pub reopened: u32,
    /// The change of the last fix that did not hold, when it was reopened.
    #[serde(default)]
    pub failed_fix: Option<u64>,
    /// The same, apart for each project.
    #[serde(default)]
    pub by_project: BTreeMap<String, Slice>,
}

/// Whether every occurrence of `c` was of `project`: none of another and none of no project.
fn only_of(c: &Cut, project: &str) -> bool {
    c.projects.len() == 1 && c.projects.get(project) == Some(&c.count)
}

/// `c` as who may only see `project` sees it: nothing that another project put there, neither in the
/// counts, the agents, the examples nor the fix. `None` when it has nothing of that project.
fn seen_by(c: &Cut, project: &str) -> Option<Cut> {
    let mut seen = if only_of(c, project) {
        c.clone()
    } else {
        let slice = c.by_project.get(project)?;
        Cut {
            count: slice.count,
            first_ms: slice.first_ms,
            last_ms: slice.last_ms,
            examples: slice.examples.clone(),
            agents: slice.agents.clone(),
            projects: BTreeMap::from([(project.to_string(), slice.count)]),
            builds: Vec::new(),
            since_resolved: 0,
            reopened: 0,
            ..c.clone()
        }
    };
    // A `@N` belongs to a project, and so do the person and the note of the fix.
    seen.failed_fix = None;
    seen.by_project = BTreeMap::new();
    if let Some(r) = &mut seen.resolved
        && r.project.as_deref() != Some(project)
    {
        r.tx = 0;
        r.project = None;
        r.agent = None;
        r.note = None;
    }
    Some(seen)
}

/// What `cuts.json` holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Disk {
    #[serde(default)]
    cuts: Vec<Cut>,
    /// Groups dropped to stay within the limits.
    #[serde(default)]
    dropped: u64,
}

#[derive(Debug, Default)]
struct Inner {
    cuts: BTreeMap<String, Cut>,
    dropped: u64,
    dirty: bool,
    last_flush: Option<Instant>,
}

/// The paper cuts of one server.
#[derive(Debug)]
pub struct CutsLog {
    path: PathBuf,
    inner: Mutex<Inner>,
}

// ------------------------------------------------------------------------------------------------
// Normalizing and redacting.
// ------------------------------------------------------------------------------------------------

/// Characters a token may be wrapped in without being part of it.
fn is_wrap(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':' | '.' | '<' | '>'
    )
}

/// Whether a name says its value is a secret.
fn secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "authorization",
        "credential",
        "bearer",
    ]
    .iter()
    .any(|w| k.contains(w))
        || k == "key"
        || k.ends_with("_key")
        || k.ends_with("-key")
}

/// Whether a token looks like a credential: long, made of the characters tokens are made of, and mixing
/// letters with digits (or the three-part shape of a JWT).
fn looks_secret(core: &str) -> bool {
    if core.starts_with("eyJ") && core.matches('.').count() == 2 && core.len() >= 30 {
        return true;
    }
    for prefix in [
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "glpat-",
        "pk_",
        "rk_",
    ] {
        if core.starts_with(prefix) && core.len() >= prefix.len() + 8 {
            return true;
        }
    }
    core.len() >= 24
        && core
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '=' | '.'))
        && core.chars().any(|c| c.is_ascii_digit())
        && core.chars().any(|c| c.is_ascii_alphabetic())
        && !core.contains("..")
}

fn is_hexish(core: &str) -> bool {
    core.len() >= 8 && core.chars().all(|c| c.is_ascii_hexdigit())
}

/// Replaces what must not be stored: credentials in `key=value` pairs, after `Bearer`, and long token-like words.
/// With `keep_paths` false it also takes out paths, which the signature does not want.
fn scrub(text: &str, keep_paths: bool, home: Option<&str>, numbers: bool) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut after_bearer = false;
    for raw in text.split_whitespace() {
        let lead_len = raw.len() - raw.trim_start_matches(is_wrap).len();
        let core_end = raw.trim_end_matches(is_wrap).len().max(lead_len);
        let (lead, rest) = raw.split_at(lead_len);
        let core = &rest[..core_end - lead_len];
        let tail = &rest[core.len()..];
        let word = if core.is_empty() {
            core.to_string()
        } else if after_bearer {
            "<secreto>".to_string()
        } else if let Some((key, value)) = core
            .split_once('=')
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        {
            if secret_key(key) || looks_secret(value) {
                format!("{key}=<secreto>")
            } else {
                word_of(core, keep_paths, home, numbers)
            }
        } else if looks_secret(core) {
            "<secreto>".to_string()
        } else {
            word_of(core, keep_paths, home, numbers)
        };
        after_bearer = core.eq_ignore_ascii_case("bearer");
        out.push(format!("{lead}{word}{tail}"));
    }
    out.join(" ")
}

fn word_of(core: &str, keep_paths: bool, home: Option<&str>, numbers: bool) -> String {
    if !keep_paths && (core.contains('/') || core.starts_with('~')) {
        return "<ruta>".to_string();
    }
    if keep_paths
        && let Some(h) = home.filter(|h| h.len() > 1)
        && core.starts_with(h)
    {
        return format!("~{}", &core[h.len()..]);
    }
    if !numbers {
        return core.to_string();
    }
    if is_hexish(core)
        && core.chars().any(|c| c.is_ascii_digit())
        && core.chars().any(|c| c.is_ascii_alphabetic())
    {
        return "<hash>".to_string();
    }
    let mut out = String::with_capacity(core.len());
    let mut in_digits = false;
    for c in core.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('N');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(c);
        }
    }
    out
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

/// The message as the signature sees it: no paths, numbers, hashes or secrets, on one line.
pub fn normalize(message: &str) -> String {
    clip(&scrub(message, false, None, true), MAX_NORMALIZED)
}

/// The message as an example keeps it: secrets out, the home directory as `~`, at most [`MAX_MESSAGE`] characters.
pub fn redact(message: &str, home: Option<&str>) -> String {
    clip(&scrub(message, true, home, false), MAX_MESSAGE)
}

/// The id of a signature: 8 hexadecimal digits.
pub fn signature_id(op: &str, code: &str, normalized: &str) -> String {
    let h = Hash::of(format!("{op}\u{0}{code}\u{0}{normalized}").as_bytes()).to_hex();
    h[..8].to_string()
}

/// The root of an agent identity: `session/subagent/…` is `session` (P14).
pub fn agent_root(agent: &str) -> &str {
    agent.split('/').next().unwrap_or(agent)
}

/// Whether what was signed as `signed`, for `person`, is `agent`'s. A person's own session signs what
/// their agents enter as `<person>/<agent>` (`net::policy::signer`): that is the session's, asked by
/// the person, and in a copy, where every folder is that session's, also the agent's by its own name.
pub(crate) fn signed_by(signed: &str, person: Option<&str>, agent: &str, in_copy: bool) -> bool {
    signed == agent
        || person
            .and_then(|p| Some((p, signed.strip_prefix(p)?.strip_prefix('/')?)))
            .is_some_and(|(p, name)| agent == p || in_copy && agent == name)
}

/// The name of an error code as the protocol writes it.
pub fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "Unknown".to_string())
}

// ------------------------------------------------------------------------------------------------
// The log.
// ------------------------------------------------------------------------------------------------

fn bump(map: &mut BTreeMap<String, u64>, key: &str) {
    let key = if map.contains_key(key) || map.len() < MAX_KEYS {
        key
    } else {
        OTHERS
    };
    *map.entry(key.to_string()).or_default() += 1;
}

/// The first, the second and the latest.
fn keep_example(examples: &mut Vec<Example>, example: Example) {
    if examples.len() < MAX_EXAMPLES {
        examples.push(example);
    } else if let Some(last) = examples.last_mut() {
        *last = example;
    }
}

impl CutsLog {
    /// Opens the log of `home`; a file that is missing or unreadable gives an empty one.
    pub fn open(home: &std::path::Path) -> CutsLog {
        let path = home.join("cuts").join("cuts.json");
        let disk: Disk = std::fs::read(&path)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let inner = Inner {
            cuts: disk.cuts.into_iter().map(|c| (c.id.clone(), c)).collect(),
            dropped: disk.dropped,
            dirty: false,
            last_flush: None,
        };
        CutsLog {
            path,
            inner: Mutex::new(inner),
        }
    }

    /// Records one occurrence. Never fails: a log that cannot be written must not make an error worse.
    pub fn record(&self, event: &CutEvent) {
        let home = std::env::var("HOME").ok();
        let normalized = normalize(&event.message);
        // A folder of another trunk is `<project>~<trunk>-NN`: the project is what comes before.
        let project = event
            .project
            .as_deref()
            .map(|p| p.split('~').next().unwrap_or(p));
        let id = signature_id(&event.op, &event.code, &normalized);
        let example = Example {
            ms: event.ms,
            agent: event.agent.clone(),
            human: event.human.clone(),
            project: project.map(str::to_string),
            message: redact(&event.message, home.as_deref()),
            source: event.source.clone(),
            version: event.version.clone(),
            build: event.build.clone(),
        };
        let mut inner = lock(&self.inner);
        let fresh = !inner.cuts.contains_key(&id);
        let cut = inner.cuts.entry(id.clone()).or_insert_with(|| Cut {
            id: id.clone(),
            op: event.op.clone(),
            code: event.code.clone(),
            message: normalized.clone(),
            count: 0,
            first_ms: event.ms,
            last_ms: event.ms,
            examples: Vec::new(),
            agents: BTreeMap::new(),
            projects: BTreeMap::new(),
            builds: Vec::new(),
            resolved: None,
            since_resolved: 0,
            reopened: 0,
            failed_fix: None,
            by_project: BTreeMap::new(),
        });
        cut.count += 1;
        cut.first_ms = cut.first_ms.min(event.ms);
        cut.last_ms = cut.last_ms.max(event.ms);
        bump(&mut cut.agents, event.agent.as_deref().unwrap_or("?"));
        if let Some(p) = project {
            bump(&mut cut.projects, p);
            if cut.by_project.contains_key(p) || cut.by_project.len() < MAX_PROJECT_SLICES {
                let slice = cut.by_project.entry(p.to_string()).or_insert(Slice {
                    first_ms: event.ms,
                    ..Slice::default()
                });
                slice.count += 1;
                slice.first_ms = slice.first_ms.min(event.ms);
                slice.last_ms = slice.last_ms.max(event.ms);
                bump(&mut slice.agents, event.agent.as_deref().unwrap_or("?"));
                keep_example(&mut slice.examples, example.clone());
            }
        }
        if !event.build.is_empty() && !cut.builds.contains(&event.build) {
            cut.builds.push(event.build.clone());
            if cut.builds.len() > MAX_KEYS {
                cut.builds.remove(0);
            }
        }
        keep_example(&mut cut.examples, example);
        if let Some(r) = &cut.resolved {
            // A fix that was marked is only judged by a build it could be in.
            if !event.build.is_empty() && !r.known_builds.contains(&event.build) {
                cut.failed_fix = Some(r.tx);
                cut.resolved = None;
                cut.reopened += 1;
                cut.since_resolved = 0;
            } else {
                cut.since_resolved += 1;
            }
        }
        inner.dirty = true;
        prune(&mut inner, event.ms);
        let due = fresh || inner.last_flush.is_none_or(|t| t.elapsed() >= FLUSH_EVERY);
        if due {
            self.flush_locked(&mut inner);
        }
    }

    /// Writes the file when something changed since the last write.
    pub fn flush(&self) {
        let mut inner = lock(&self.inner);
        if inner.dirty {
            self.flush_locked(&mut inner);
        }
    }

    fn flush_locked(&self, inner: &mut Inner) {
        // Keep the file within its size: shed the groups that matter least until it fits.
        let mut bytes;
        loop {
            let disk = Disk {
                cuts: inner.cuts.values().cloned().collect(),
                dropped: inner.dropped,
            };
            bytes = serde_json::to_vec(&disk).unwrap_or_default();
            if bytes.len() <= MAX_BYTES || inner.cuts.len() <= 1 {
                break;
            }
            let Some(worst) = least_valuable(&inner.cuts) else {
                break;
            };
            inner.cuts.remove(&worst);
            inner.dropped += 1;
        }
        inner.last_flush = Some(Instant::now());
        if let Some(dir) = self.path.parent()
            && std::fs::create_dir_all(dir).is_err()
        {
            return;
        }
        let written = write_atomic(
            &self.path,
            &bytes,
            WriteOptions {
                mode: 0o600,
                durable: false,
            },
        );
        if written.is_ok() {
            inner.dirty = false;
        }
    }

    /// How many groups are open (not resolved).
    pub fn open_count(&self) -> usize {
        lock(&self.inner)
            .cuts
            .values()
            .filter(|c| c.resolved.is_none())
            .count()
    }

    /// Marks a group resolved by `tx`, or reopens it. `id` may be a prefix of at least 4 digits. With
    /// `only`, who asks sees one project: it may mark a group that is of that project and no other.
    pub fn resolve(
        &self,
        id: &str,
        fix: Option<(u64, Option<String>)>,
        agent: Option<&str>,
        note: Option<&str>,
        server_build: &str,
        only: Option<&str>,
    ) -> Result<Value> {
        let mut inner = lock(&self.inner);
        let key = match only {
            None => find(&inner.cuts, id)?,
            Some(project) => {
                let key = find(&visible_to(&inner.cuts, project), id)?;
                if !only_of(&inner.cuts[&key], project) {
                    return Err(JigError::forbidden(
                        tr!(
                            es: "el tropiezo {key} no es solo de {project}",
                            en: "stumble {key} does not belong to {project} alone"),
                        "all:land",
                        msg!(
                            es: "pide a quien administra el servidor que lo marque",
                            en: "ask the server administrator to mark it"
                        )
                        .get(),
                    ));
                }
                key
            }
        };
        let Some(cut) = inner.cuts.get_mut(&key) else {
            return Err(JigError::not_found(
                tr!(es: "no hay tropiezo {id}", en: "there is no stumble {id}"),
            ));
        };
        match fix {
            Some((tx, project)) => {
                let mut known = cut.builds.clone();
                if !server_build.is_empty() && !known.iter().any(|b| b == server_build) {
                    known.push(server_build.to_string());
                }
                cut.resolved = Some(Resolved {
                    tx,
                    project,
                    ms: now_ms(),
                    agent: agent.map(str::to_string),
                    note: note.map(|n| clip(&scrub(n, true, None, false), 200)),
                    known_builds: known,
                });
                cut.since_resolved = 0;
            }
            None => {
                if cut.resolved.is_none() {
                    return Err(JigError::invalid(
                        tr!(es: "el tropiezo {key} ya está abierto", en: "stumble {key} is already open"
                        ),
                    ));
                }
                cut.failed_fix = cut.resolved.as_ref().map(|r| r.tx);
                cut.resolved = None;
                cut.reopened += 1;
            }
        }
        let view = match only.and_then(|p| seen_by(cut, p)) {
            Some(seen) => view(&seen, true),
            None => view(cut, true),
        };
        inner.dirty = true;
        self.flush_locked(&mut inner);
        Ok(view)
    }

    /// The list: `state` is `open` (default), `resolved` or `all`; `order` is `count` (default) or `recent`.
    pub fn list(&self, q: &ListQuery) -> Result<Value> {
        let inner = lock(&self.inner);
        let scoped = q.only.as_deref().map(|p| visible_to(&inner.cuts, p));
        let cuts = scoped.as_ref().unwrap_or(&inner.cuts);
        if let Some(id) = &q.id {
            let key = find(cuts, id)?;
            let cut = &cuts[&key];
            return Ok(json!({"cuts": [view(cut, true)], "total": 1}));
        }
        let mut list: Vec<&Cut> = cuts
            .values()
            .filter(|c| match q.state.as_str() {
                "resolved" => c.resolved.is_some(),
                "all" => true,
                _ => c.resolved.is_none(),
            })
            .filter(|c| c.last_ms >= q.since_ms)
            .filter(|c| q.op.as_deref().is_none_or(|op| c.op == op))
            .filter(|c| {
                q.project
                    .as_deref()
                    .is_none_or(|p| c.projects.contains_key(p))
            })
            .collect();
        let total = list.len();
        if q.order == "recent" {
            list.sort_by(|a, b| b.last_ms.cmp(&a.last_ms).then(b.count.cmp(&a.count)));
        } else {
            list.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_ms.cmp(&a.last_ms)));
        }
        let open = cuts.values().filter(|c| c.resolved.is_none()).count();
        Ok(json!({
            "cuts": list.iter().take(q.limit).map(|c| view(c, q.detail)).collect::<Vec<_>>(),
            "total": total,
            "open": open,
            "resolved": cuts.len() - open,
            "dropped": if scoped.is_some() { 0 } else { inner.dropped },
            "order": q.order,
            "state": q.state,
        }))
    }
}

/// What `cuts` asks for.
#[derive(Debug)]
pub struct ListQuery {
    pub state: String,
    pub order: String,
    pub limit: usize,
    pub since_ms: u64,
    pub op: Option<String>,
    pub project: Option<String>,
    pub id: Option<String>,
    pub detail: bool,
    /// Who asks sees this project alone.
    pub only: Option<String>,
}

/// The groups as who sees `project` alone sees them.
fn visible_to(cuts: &BTreeMap<String, Cut>, project: &str) -> BTreeMap<String, Cut> {
    cuts.iter()
        .filter_map(|(id, c)| seen_by(c, project).map(|c| (id.clone(), c)))
        .collect()
}

fn find(cuts: &BTreeMap<String, Cut>, id: &str) -> Result<String> {
    let id = id.trim().trim_start_matches('#').to_ascii_lowercase();
    if id.len() < 4 {
        return Err(JigError::invalid(
            msg!(
                es: "el identificador de un tropiezo tiene al menos 4 caracteres (jig cuts los muestra)",
                en: "a stumble id has at least 4 characters (jig cuts shows them)"
            ).get(),
        ));
    }
    let hits: Vec<&String> = cuts.keys().filter(|k| k.starts_with(&id)).collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(JigError::not_found(tr!(
                es: "no hay tropiezo {id}; jig cuts --all los lista",
                en: "there is no stumble {id}; jig cuts --all lists them"
        ))),
        _ => Err(JigError::invalid(tr!(
                es: "{id} coincide con varios tropiezos; escribe más caracteres",
                en: "{id} matches several stumbles; type more characters"
        ))),
    }
}

/// How a group is shown. `detail` adds every example and the builds.
fn view(c: &Cut, detail: bool) -> Value {
    let state = match (&c.resolved, c.reopened) {
        (Some(_), _) => "resuelto",
        (None, 0) => "abierto",
        (None, _) => "reabierto",
    };
    let mut agents: Vec<(&String, &u64)> = c.agents.iter().collect();
    agents.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let examples: Vec<&Example> = if detail {
        c.examples.iter().collect()
    } else {
        c.examples.last().into_iter().collect()
    };
    let mut v = json!({
        "id": c.id,
        "op": c.op,
        "code": c.code,
        "message": c.message,
        "count": c.count,
        "first_ms": c.first_ms,
        "last_ms": c.last_ms,
        "state": state,
        "reopened": c.reopened,
        "failed_fix": c.failed_fix,
        "since_resolved": c.since_resolved,
        "resolved": c.resolved.as_ref().map(|r| json!({
            "tx": (r.tx > 0).then_some(r.tx), "project": r.project, "ms": r.ms, "agent": r.agent, "note": r.note,
        })),
        "agents": agents.iter().take(5).map(|(a, n)| json!({"agent": a, "count": n})).collect::<Vec<_>>(),
        "projects": c.projects,
        "examples": examples,
    });
    if detail {
        v["builds"] = json!(c.builds);
    }
    v
}

/// The group to drop first: resolved before open, then the one seen longest ago.
fn least_valuable(cuts: &BTreeMap<String, Cut>) -> Option<String> {
    cuts.values()
        .min_by_key(|c| (c.resolved.is_none(), c.last_ms, c.count))
        .map(|c| c.id.clone())
}

fn prune(inner: &mut Inner, now: u64) {
    let stale: Vec<String> = inner
        .cuts
        .values()
        .filter(|c| {
            let ttl = if c.resolved.is_some() {
                RESOLVED_TTL_MS
            } else {
                OPEN_TTL_MS
            };
            now.saturating_sub(c.last_ms) > ttl
        })
        .map(|c| c.id.clone())
        .collect();
    for id in stale {
        inner.cuts.remove(&id);
        inner.dropped += 1;
    }
    while inner.cuts.len() > MAX_GROUPS {
        let Some(worst) = least_valuable(&inner.cuts) else {
            break;
        };
        inner.cuts.remove(&worst);
        inner.dropped += 1;
    }
}

// ------------------------------------------------------------------------------------------------
// The operations.
// ------------------------------------------------------------------------------------------------

/// `cuts`: the list of groups.
pub(crate) fn cuts_op(log: &CutsLog, args: &Args<'_>) -> Result<Value> {
    let state = args.opt_str("state")?.unwrap_or("open");
    if !["open", "resolved", "all"].contains(&state) {
        return Err(JigError::invalid(tr!(
                es: "state {state:?}: usa open, resolved o all",
                en: "state {state:?}: use open, resolved or all"
        )));
    }
    let order = args.opt_str("order")?.unwrap_or("count");
    if !["count", "recent"].contains(&order) {
        return Err(JigError::invalid(tr!(
                es: "order {order:?}: usa count o recent",
                en: "order {order:?}: use count or recent"
        )));
    }
    let since_ms = match args.opt_str("since")? {
        None => 0,
        Some(s) => {
            let secs = crate::stats::parse_span_s(s)?;
            now_ms().saturating_sub(secs.saturating_mul(1000))
        }
    };
    let q = ListQuery {
        state: state.to_string(),
        order: order.to_string(),
        limit: args.opt_u64("limit")?.unwrap_or(20).clamp(1, 200) as usize,
        since_ms,
        op: args.opt_str("op")?.map(str::to_string),
        project: args.opt_str("project")?.map(str::to_string),
        id: args.opt_str("id")?.map(str::to_string),
        detail: args.flag("detail"),
        only: args.opt_str("only_project")?.map(str::to_string),
    };
    log.list(&q)
}

/// `cuts_report`: errors a client saw that the server did not. They are kept like the server's own.
pub(crate) fn report_op(log: &CutsLog, args: &Args<'_>) -> Result<Value> {
    let events = args
        .0
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            JigError::invalid(
                msg!(es: "falta 'events' (una lista)", en: "'events' is missing (a list)").get(),
            )
        })?;
    if events.len() > REPORT_MAX_EVENTS {
        return Err(JigError::invalid(tr!(
                es: "un informe lleva a lo sumo {REPORT_MAX_EVENTS} eventos, no {}",
                en: "a report carries at most {REPORT_MAX_EVENTS} events, not {}",
            events.len()
        )));
    }
    let now = now_ms();
    let text = |e: &Value, k: &str, max: usize| {
        e.get(k)
            .and_then(Value::as_str)
            .map(|s| clip(s, max))
            .filter(|s| !s.is_empty())
    };
    let mut accepted = 0u64;
    for e in events {
        let Some(op) = text(e, "op", 40) else {
            continue;
        };
        // What the client says about when is believed only within a month.
        let ms = e
            .get("ms")
            .and_then(Value::as_u64)
            .filter(|m| *m <= now && now - *m <= 30 * 86_400_000)
            .unwrap_or(now);
        log.record(&CutEvent {
            op,
            code: text(e, "code", 40).unwrap_or_else(|| "Unavailable".into()),
            message: text(e, "message", 600).unwrap_or_default(),
            project: text(e, "project", 128),
            agent: text(e, "agent", 128).filter(|a| !crate::caller::names_the_daemon(a)),
            human: text(e, "human", 128),
            source: "client".into(),
            version: text(e, "version", 40).unwrap_or_default(),
            build: text(e, "build", 40).unwrap_or_default(),
            ms,
        });
        accepted += 1;
    }
    Ok(json!({"accepted": accepted}))
}

impl Server {
    /// `cuts_resolve`: marks a group resolved by `tx` (the `@N` that fixed it), or with `reopen` opens it again.
    /// Arguments: `id`, `tx`, `project` (checks that `tx` exists there), `note`, `agent`, `reopen`.
    pub(crate) fn cuts_resolve(&self, args: &Args<'_>) -> Result<Value> {
        let id = args.str("id")?;
        let agent = args.opt_str("agent")?;
        // Written by the transport for a token that does not reach the whole server.
        let only = args.opt_str("only_project")?;
        if args.flag("reopen") {
            return self.cuts.resolve(id, None, agent, None, self.build(), only);
        }
        let tx = crate::server::tx_arg(args)?.ok_or_else(|| {
            JigError::invalid(
                msg!(
                    es: "falta 'tx': el @N del cambio que lo arregló (o reopen para abrirlo otra vez)",
                    en: "'tx' is missing: the @N of the change that fixed it (or reopen to open it again)"
                ).get(),
            )
        })?;
        let project = match only {
            Some(p) => Some(p),
            None => args.opt_str("project")?,
        };
        if let Some(name) = project {
            let tip = self.project(name)?.store.tip().0;
            if tx == 0 || tx > tip {
                return Err(JigError::not_found(tr!(
                        es: "@{tx} no existe en {name}; el tronco llega a @{tip}",
                        en: "@{tx} does not exist in {name}; trunk goes up to @{tip}"
                )));
            }
        }
        self.cuts.resolve(
            id,
            Some((tx, project.map(str::to_string))),
            agent,
            args.opt_str("note")?,
            self.build(),
            only,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_persons_session_signed_is_the_persons_and_in_a_copy_the_agents() {
        assert!(signed_by("eva", None, "eva", false));
        assert!(signed_by("ana/x", Some("ana"), "ana", false));
        assert!(signed_by("ana/x", Some("ana"), "x", true));
        // On the server another identity may be called `x`.
        assert!(!signed_by("ana/x", Some("ana"), "x", false));
        assert!(!signed_by("ana/x", Some("eva"), "ana", true));
        assert!(!signed_by("anab/x", Some("ana"), "ana", true));
        assert!(!signed_by("sesion/hija", None, "sesion", true));
    }

    fn event(op: &str, code: &str, message: &str, build: &str) -> CutEvent {
        CutEvent {
            op: op.into(),
            code: code.into(),
            message: message.into(),
            project: Some("demo".into()),
            agent: Some("s1/sub".into()),
            human: None,
            source: "server".into(),
            version: "0.1.0".into(),
            build: build.into(),
            ms: now_ms(),
        }
    }

    fn log() -> (tempfile::TempDir, CutsLog) {
        let dir = tempfile::tempdir().unwrap();
        let log = CutsLog::open(dir.path());
        (dir, log)
    }

    #[test]
    fn the_signature_ignores_paths_numbers_and_hashes() {
        let a = normalize(
            "No se pudo abrir /Users/ana/jig-work/demo/demo-03/a.rs: Too many open files (os error 24)",
        );
        let b = normalize("No se pudo abrir /tmp/x/b.rs: Too many open files (os error 24)");
        assert_eq!(a, b);
        assert!(a.contains("Too many open files"), "{a}");
        assert!(!a.contains("24"), "{a}");
        assert_eq!(
            normalize("el cambio @123 choca con 3f9a1c7e2b en 4 archivos"),
            normalize("el cambio @9 choca con aa11bb22cc en 17 archivos")
        );
        assert_ne!(
            normalize("timeout esperando al servidor"),
            normalize("Too many open files")
        );
    }

    #[test]
    fn secrets_never_reach_the_log() {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhIn0.c2lnbmF0dXJlMTIzNDU2";
        let msg = format!(
            "fallo con token={secret} y Authorization: Bearer {jwt} password=hunter2 api_key=abc"
        );
        for text in [normalize(&msg), redact(&msg, Some("/Users/ana"))] {
            assert!(!text.contains(secret), "{text}");
            assert!(!text.contains(jwt), "{text}");
            assert!(!text.contains("hunter2"), "{text}");
            assert!(!text.contains("=abc"), "{text}");
            assert!(text.contains("<secreto>"), "{text}");
        }
        let kept = redact("abrir /Users/ana/proyecto/a.rs falló", Some("/Users/ana"));
        assert_eq!(kept, "abrir ~/proyecto/a.rs falló");
        let (dir, log) = log();
        log.record(&event(
            "land",
            "Io",
            &format!("clave sk-{}", "x1".repeat(20)),
            "b1",
        ));
        log.flush();
        let raw = std::fs::read_to_string(dir.path().join("cuts/cuts.json")).unwrap();
        assert!(!raw.contains("x1x1x1"), "{raw}");
    }

    #[test]
    fn occurrences_group_by_signature_with_count_and_three_examples() {
        let (_dir, log) = log();
        for n in 0..6 {
            log.record(&event(
                "land",
                "Io",
                &format!("Too many open files (os error {n})"),
                "b1",
            ));
        }
        log.record(&event("land", "Conflict", "choca", "b1"));
        let v = log
            .list(&ListQuery {
                state: "all".into(),
                order: "count".into(),
                limit: 10,
                since_ms: 0,
                op: None,
                project: None,
                id: None,
                detail: true,
                only: None,
            })
            .unwrap();
        let cuts = v["cuts"].as_array().unwrap();
        assert_eq!(cuts.len(), 2, "{v}");
        assert_eq!(cuts[0]["count"], 6, "{v}");
        assert_eq!(cuts[0]["code"], "Io");
        assert_eq!(cuts[0]["examples"].as_array().unwrap().len(), 3);
        assert!(
            cuts[0]["examples"][2]["message"]
                .as_str()
                .unwrap()
                .contains("os error 5")
        );
        assert_eq!(cuts[0]["agents"][0]["agent"], "s1/sub");
    }

    #[test]
    fn a_resolved_cut_reopens_only_when_a_new_build_sees_it_again() {
        let (_dir, log) = log();
        log.record(&event("land", "Io", "Too many open files", "b1"));
        let id = log
            .list(&ListQuery {
                state: "all".into(),
                order: "count".into(),
                limit: 5,
                since_ms: 0,
                op: None,
                project: None,
                id: None,
                detail: false,
                only: None,
            })
            .unwrap()["cuts"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let v = log
            .resolve(
                &id,
                Some((42, Some("jig".into()))),
                Some("a"),
                Some("sube el límite"),
                "b1",
                None,
            )
            .unwrap();
        assert_eq!(v["state"], "resuelto");
        assert_eq!(v["resolved"]["tx"], 42);
        assert_eq!(log.open_count(), 0);
        // The same build again: the fix is not deployed there, it stays resolved.
        log.record(&event("land", "Io", "Too many open files", "b1"));
        assert_eq!(log.open_count(), 0);
        // A build the fix could be in still fails: reopened, and it says which fix did not hold.
        log.record(&event("land", "Io", "Too many open files", "b2"));
        assert_eq!(log.open_count(), 1);
        let v = log
            .list(&ListQuery {
                state: "open".into(),
                order: "count".into(),
                limit: 5,
                since_ms: 0,
                op: None,
                project: None,
                id: Some(id.clone()),
                detail: false,
                only: None,
            })
            .unwrap();
        assert_eq!(v["cuts"][0]["state"], "reabierto", "{v}");
        assert_eq!(v["cuts"][0]["failed_fix"], 42);
        // Reopening by hand needs a resolved cut.
        assert!(log.resolve(&id, None, None, None, "b2", None).is_err());
        log.resolve(&id, Some((50, None)), None, None, "b2", None)
            .unwrap();
        let v = log.resolve(&id, None, None, None, "b2", None).unwrap();
        assert_eq!(v["reopened"], 2);
    }

    #[test]
    fn the_log_survives_a_restart_and_stays_within_its_limits() {
        let dir = tempfile::tempdir().unwrap();
        {
            let log = CutsLog::open(dir.path());
            log.record(&event("status", "Unavailable", "jigd no responde", "b1"));
            log.flush();
        }
        let again = CutsLog::open(dir.path());
        assert_eq!(again.open_count(), 1);
        for n in 0..(MAX_GROUPS + 30) {
            again.record(&event(&format!("op{n}"), "Io", "falla", "b1"));
        }
        assert!(lock(&again.inner).cuts.len() <= MAX_GROUPS);
        again.flush();
        let size = std::fs::metadata(dir.path().join("cuts/cuts.json"))
            .unwrap()
            .len();
        assert!(size as usize <= MAX_BYTES, "{size}");
    }

    #[test]
    fn an_agent_path_has_a_root() {
        assert_eq!(agent_root("s1/sub/sub2"), "s1");
        assert_eq!(agent_root("metricas"), "metricas");
        assert_eq!(signature_id("a", "b", "c").len(), 8);
    }

    #[test]
    fn who_sees_one_project_counts_and_resolves_nothing_of_another() {
        let (_dir, log) = log();
        let of = |project: &str, agent: &str, message: &str| CutEvent {
            project: Some(project.into()),
            agent: Some(agent.into()),
            ..event("land", "Io", message, "b1")
        };
        // One stumble of both, one of `b` alone and one of `a` alone.
        log.record(&of("a", "de-a", "disco lleno"));
        log.record(&of("b", "de-b", "disco lleno"));
        log.record(&of("b", "de-b", "disco lleno"));
        log.record(&of("b", "de-b", "sin permiso"));
        log.record(&of("a", "de-a", "sin red"));
        let ask = |only: Option<&str>, id: Option<String>| {
            log.list(&ListQuery {
                state: "all".into(),
                order: "count".into(),
                limit: 10,
                since_ms: 0,
                op: None,
                project: None,
                id,
                detail: true,
                only: only.map(str::to_string),
            })
        };
        let mine = ask(Some("a"), None).unwrap();
        assert_eq!(
            (mine["total"].as_u64(), mine["open"].as_u64()),
            (Some(2), Some(2))
        );
        let text = mine.to_string();
        assert!(!text.contains("de-b") && !text.contains("\"b\""), "{text}");
        for cut in mine["cuts"].as_array().unwrap() {
            assert_eq!(cut["count"], 1, "{cut}");
        }
        let id_of = |message: &str| signature_id("land", "Io", &normalize(message));
        let shared = id_of("disco lleno");
        assert!(ask(Some("a"), Some(id_of("sin permiso"))).is_err());
        let resolve = |id: &str, only: Option<&str>| {
            log.resolve(
                id,
                Some((3, only.map(str::to_string))),
                None,
                None,
                "b1",
                only,
            )
        };
        assert_eq!(
            resolve(&shared, Some("a")).unwrap_err().code,
            ErrorCode::Forbidden
        );
        assert_eq!(
            resolve(&id_of("sin permiso"), Some("a")).unwrap_err().code,
            ErrorCode::NotFound
        );
        resolve(&id_of("sin red"), Some("a")).unwrap();
        // The whole server may, and `a` does not learn which change of another project fixed it.
        log.resolve(
            &shared,
            Some((77, Some("b".into()))),
            Some("de-b"),
            Some("de b"),
            "b1",
            None,
        )
        .unwrap();
        let seen = ask(Some("a"), Some(shared)).unwrap();
        assert_eq!(seen["cuts"][0]["state"], "resuelto", "{seen}");
        assert!(seen["cuts"][0]["resolved"]["tx"].is_null(), "{seen}");
        assert!(!seen.to_string().contains("de b"), "{seen}");
    }
}
