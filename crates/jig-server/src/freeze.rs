//! Freeze windows: dates in which a trunk, or every trunk of a project, takes no change.
//! A window over the whole project can leave out the trunks its `except` patterns match.
//!
//! They live in `freezes.json` in the project's directory, shared by its trunks, so they hold whatever
//! the way in: the socket, the network or the verifier's own reversions. Only the identities a window
//! names as exempt get through, matched against the verified caller (`sub`, or `local:<user>`), never
//! against anything a client declares.

// lang:file

use jig_types::{msg, tr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{ErrorCode, JigError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

const FILE: &str = "freezes.json";
/// Windows of a project that have not ended.
const MAX_WINDOWS: usize = 20;
const MAX_EXEMPT: usize = 20;
const MAX_EXCEPT: usize = 20;
const MAX_TEXT: usize = 500;

/// Held over every change of a `freezes.json`, with the read that precedes it.
static WRITE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Freeze {
    pub id: u64,
    /// `None`: every trunk of the project.
    pub trunk: Option<String>,
    /// Patterns of the trunks a window without `trunk` leaves out (see `matches`).
    #[serde(default)]
    pub except: Vec<String>,
    pub from_ms: u64,
    pub until_ms: u64,
    #[serde(default)]
    pub exempt: Vec<String>,
    pub reason: Option<String>,
    /// Who set it, as verified.
    pub by: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Freezes {
    last_id: u64,
    windows: Vec<Freeze>,
}

fn file_of(home: &Path, project: &str) -> PathBuf {
    home.join("projects").join(project).join(FILE)
}

/// A file that cannot be read refuses the writes: it never counts as no freeze.
fn load(home: &Path, project: &str) -> Result<Freezes> {
    match std::fs::read(file_of(home, project)) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| {
            JigError::corrupt(tr!(es: "{FILE} de {project}: {e}", en: "{FILE} of {project}: {e}"))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Freezes::default()),
        Err(e) => Err(e.into()),
    }
}

fn save(home: &Path, project: &str, freezes: &Freezes) -> Result<()> {
    write_atomic(
        &file_of(home, project),
        &serde_json::to_vec_pretty(freezes)?,
        WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )?;
    Ok(())
}

/// Whether the trunk name matches the pattern: `*` stands for any characters of one segment, and a
/// last segment that is just `*`, after a `/`, for everything under what precedes it.
fn matches(pattern: &str, name: &str) -> bool {
    let (pattern, deep) = match pattern.strip_suffix("/*") {
        Some(prefix) => (prefix, true),
        None => (pattern, false),
    };
    let mut segments = name.split('/');
    let each = pattern
        .split('/')
        .all(|p| segments.next().is_some_and(|s| segment_matches(p, s)));
    // With `/*` something has to be left under the prefix; without it, nothing.
    each && segments.next().is_some() == deep
}

fn segment_matches(pattern: &str, segment: &str) -> bool {
    let Some((head, rest)) = pattern.split_once('*') else {
        return pattern == segment;
    };
    let Some(mut left) = segment.strip_prefix(head) else {
        return false;
    };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let tail = parts.pop().unwrap_or_default();
    for part in parts {
        let Some(at) = left.find(part) else {
            return false;
        };
        left = &left[at + part.len()..];
    }
    left.ends_with(tail)
}

/// The refusal of a write on `trunk` by `who`, if a window in force keeps it out.
pub(crate) fn check(home: &Path, project: &str, trunk: &str, who: Option<&str>) -> Result<()> {
    let now = now_ms();
    // The one that ends last says when to come back.
    let holding = load(home, project)?
        .windows
        .into_iter()
        .filter(|f| f.from_ms <= now && now < f.until_ms)
        .filter(|f| match f.trunk.as_deref() {
            Some(t) => t == trunk,
            None => !f.except.iter().any(|p| matches(p, trunk)),
        })
        .filter(|f| !who.is_some_and(|w| f.exempt.iter().any(|e| e == w)))
        .max_by_key(|f| f.until_ms);
    let Some(f) = holding else {
        return Ok(());
    };
    let reason = f.reason.as_deref().map(|r| format!(": {r}"));
    Err(JigError::new(
        ErrorCode::Forbidden,
        tr!(
                es: "el tronco {trunk} de {project} está congelado (ventana {}){}",
                en: "trunk {trunk} of {project} is frozen (window {}){}",
            f.id,
            reason.unwrap_or_default()
        ),
    )
    .with_details(json!({
        "reason": "frozen", "trunk": trunk, "freeze": f.id, "until_ms": f.until_ms,
    })))
}

impl Server {
    /// `freeze_set(project, trunk?, except?, from_ms?, until_ms, exempt?, reason?)`.
    pub(crate) fn freeze_set(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        self.project(name)?;
        let trunk = args.opt_str("trunk")?.filter(|t| !t.is_empty());
        if let Some(t) = trunk {
            self.trunk_project(name, t)?;
        }
        let except: Vec<String> = match args.0.get("except").filter(|v| !v.is_null()) {
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| {
                JigError::invalid(
                    msg!(
                        es: "'except' es una lista de patrones de tronco",
                        en: "'except' is a list of trunk patterns"
                    )
                    .get(),
                )
            })?,
            None => Vec::new(),
        };
        if trunk.is_some() && !except.is_empty() {
            return Err(JigError::invalid(
                msg!(
                    es: "'except' solo vale en una ventana sin 'trunk'",
                    en: "'except' is only valid in a window without 'trunk'"
                )
                .get(),
            ));
        }
        if except.len() > MAX_EXCEPT {
            return Err(JigError::invalid(tr!(
                    es: "como mucho {MAX_EXCEPT} patrones en 'except'",
                    en: "at most {MAX_EXCEPT} patterns in 'except'"
            )));
        }
        for pattern in &except {
            // A pattern follows the rules of a trunk name, with `*` as one more character.
            if jig_types::trunk::valid_name(&pattern.replace('*', "a")).is_err() {
                return Err(JigError::invalid(tr!(
                        es: "patrón de tronco inválido en 'except': {pattern:?}",
                        en: "invalid trunk pattern in 'except': {pattern:?}"
                )));
            }
        }
        let now = now_ms();
        let from_ms = args.opt_u64("from_ms")?.unwrap_or(now);
        let until_ms = args.u64("until_ms")?;
        if until_ms <= from_ms || until_ms <= now {
            return Err(JigError::invalid(
                msg!(
                    es: "'until_ms' tiene que ser posterior a 'from_ms' y a ahora",
                    en: "'until_ms' must be later than 'from_ms' and than now"
                )
                .get(),
            ));
        }
        let exempt: Vec<String> = match args.0.get("exempt").filter(|v| !v.is_null()) {
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| {
                JigError::invalid(
                    msg!(
                        es: "'exempt' es una lista de identidades",
                        en: "'exempt' is a list of identities"
                    )
                    .get(),
                )
            })?,
            None => Vec::new(),
        };
        let reason = args.opt_str("reason")?.filter(|r| !r.is_empty());
        if exempt.len() > MAX_EXEMPT
            || exempt.iter().any(|e| e.is_empty() || e.len() > MAX_TEXT)
            || reason.is_some_and(|r| r.len() > MAX_TEXT)
        {
            return Err(JigError::invalid(tr!(
                    es: "como mucho {MAX_EXEMPT} identidades exceptuadas; ellas y 'reason', hasta {MAX_TEXT} bytes",
                    en: "at most {MAX_EXEMPT} exempt identities; they and 'reason', up to {MAX_TEXT} bytes"
            )));
        }
        let _write = lock(&WRITE);
        let mut freezes = load(&self.home, name)?;
        freezes.windows.retain(|f| f.until_ms > now);
        if freezes.windows.len() >= MAX_WINDOWS {
            return Err(JigError::invalid(tr!(
                    es: "el proyecto {name} ya tiene {MAX_WINDOWS} ventanas sin acabar: quita alguna con freeze_remove",
                    en: "project {name} already has {MAX_WINDOWS} unfinished windows: remove one with freeze_remove"
            )));
        }
        freezes.last_id += 1;
        let freeze = Freeze {
            id: freezes.last_id,
            trunk: trunk.map(str::to_string),
            except,
            from_ms,
            until_ms,
            exempt,
            reason: reason.map(str::to_string),
            by: crate::caller::of(args).map(|c| c.id),
        };
        freezes.windows.push(freeze.clone());
        save(&self.home, name, &freezes)?;
        // What was waiting to enter it goes with the access.
        if from_ms <= now {
            crate::history::drop_uploads_to(&self.home, name);
        }
        Ok(json!({"project": name, "freeze": freeze}))
    }

    /// `freeze_remove(project, id)`.
    pub(crate) fn freeze_remove(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        self.project(name)?;
        let id = args.u64("id")?;
        let _write = lock(&WRITE);
        let mut freezes = load(&self.home, name)?;
        let before = freezes.windows.len();
        freezes.windows.retain(|f| f.id != id);
        if freezes.windows.len() == before {
            return Err(JigError::not_found(tr!(
                    es: "el proyecto {name} no tiene la ventana {id}",
                    en: "project {name} has no window {id}"
            )));
        }
        save(&self.home, name, &freezes)?;
        Ok(json!({"project": name, "removed": id}))
    }

    /// `freezes(project)`: the windows that have not ended.
    pub(crate) fn freezes_op(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        self.project(name)?;
        let now = now_ms();
        let mut freezes = load(&self.home, name)?.windows;
        freezes.retain(|f| f.until_ms > now);
        Ok(json!({"project": name, "now_ms": now, "freezes": freezes}))
    }
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn a_star_stays_in_its_segment_unless_it_ends_the_pattern() {
        assert!(matches("propuesta/*", "propuesta/x"));
        assert!(matches("propuesta/*", "propuesta/ana/x"));
        assert!(!matches("propuesta/*", "propuesta"));
        assert!(!matches("propuesta/*", "propuestas/x"));
        assert!(matches("v*", "v1"));
        assert!(!matches("v*", "v1/x"));
        assert!(matches("*-wip", "a-wip"));
        assert!(matches("r*.*.x", "r1.2.x"));
        assert!(!matches("a*a", "a"));
        assert!(!matches("principal", "principal2"));
    }
}
