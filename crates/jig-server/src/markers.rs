//! Markers of the trunk (petition P2): names for a change of the trunk, `@v1.4` or `@produccion`.
//!
//! A marker is server metadata, not a record of the trunk: creating or moving one costs no `@N`
//! and changes no hash. It lives in `<store>/markers/marks.log`, append-only, one JSON object per
//! line (`create`, `move`, `delete`, each with who, when, from where to where and why); the state
//! is whatever the lines add up to. `<store>/markers/greens.log` keeps when `@verde` and
//! `@verde-completo` moved, so a rule with `min_age` can find "the last one older than 24 h".
//!
//! `@verde`, `@verde-completo` and `@punta` are reserved: the server resolves them and nobody can
//! create or move them. A fixed marker never moves; a deleted name is never used again.

// lang:file

use jig_fs::os::OpenOptionsExt;
use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jig_types::{ErrorCode, JigError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::util::{Result, lock};

/// The names the server owns.
pub const RESERVED: [&str; 3] = ["verde", "verde-completo", "punta"];
/// The longest marker name.
pub const MAX_NAME: usize = 64;
/// The most marker names a project may have used (alive or deleted): a bound against runaway agents.
pub const MAX_MARKERS: usize = 10_000;
/// The most lines of `greens.log` kept; the file is rewritten without the oldest when it doubles.
const GREENS_KEEP: usize = 2000;

/// Whether `name` is written as a marker name: `[a-z][a-z0-9._-]*`, never only digits.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= MAX_NAME
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Whether `token` (without the `@`) looks like a marker name rather than a number or `tip`.
pub fn looks_like_name(token: &str) -> bool {
    token.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && token != "tip"
}

/// One line of `marks.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub seq: u64,
    pub time_ms: u64,
    /// `create`, `move` or `delete`.
    pub op: String,
    pub name: String,
    /// `fixed` or `moving` (on `create`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Where it points after the line (absent on `delete`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx: Option<u64>,
    /// Where it pointed before (on `move`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u64>,
    /// Who: an agent, or `regla:<name>` when a rule moved it.
    pub by: String,
    pub reason: String,
}

/// A marker as it stands now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub name: String,
    pub kind: String,
    pub tx: u64,
    pub created_by: String,
    pub created_ms: u64,
    pub reason: String,
    pub history: Vec<Line>,
}

impl Marker {
    pub fn fixed(&self) -> bool {
        self.kind == "fixed"
    }
}

/// What the lines add up to.
#[derive(Debug, Default)]
pub struct State {
    pub live: BTreeMap<String, Marker>,
    /// Every name a deleted marker had: they are not used again.
    pub deleted: BTreeSet<String>,
    pub next_seq: u64,
}

impl State {
    fn from_lines(lines: &[Line]) -> State {
        let mut state = State {
            next_seq: 1,
            ..State::default()
        };
        for l in lines {
            state.next_seq = state.next_seq.max(l.seq + 1);
            match l.op.as_str() {
                "create" => {
                    state.live.insert(
                        l.name.clone(),
                        Marker {
                            name: l.name.clone(),
                            kind: l.kind.clone().unwrap_or_else(|| "moving".into()),
                            tx: l.tx.unwrap_or(0),
                            created_by: l.by.clone(),
                            created_ms: l.time_ms,
                            reason: l.reason.clone(),
                            history: vec![l.clone()],
                        },
                    );
                }
                "move" => {
                    if let Some(m) = state.live.get_mut(&l.name) {
                        m.tx = l.tx.unwrap_or(m.tx);
                        m.history.push(l.clone());
                    }
                }
                "delete" => {
                    state.live.remove(&l.name);
                    state.deleted.insert(l.name.clone());
                }
                _ => {}
            }
        }
        state
    }
}

/// The marker store of one project.
#[derive(Debug)]
pub struct Markers {
    dir: PathBuf,
    /// Serializes writers; the state is re-read from the file for each operation (a few KB).
    write: Mutex<()>,
}

fn invalid(message: impl Into<String>) -> JigError {
    JigError::new(ErrorCode::InvalidArgument, message)
}

impl Markers {
    pub fn open(store_dir: &Path) -> Markers {
        Markers {
            dir: store_dir.join("markers"),
            write: Mutex::new(()),
        }
    }

    fn marks_path(&self) -> PathBuf {
        self.dir.join("marks.log")
    }

    fn greens_path(&self) -> PathBuf {
        self.dir.join("greens.log")
    }

    fn read_lines(&self) -> Vec<Line> {
        read_jsonl(&self.marks_path())
    }

    /// The markers as they stand now.
    pub fn state(&self) -> State {
        State::from_lines(&self.read_lines())
    }

    fn append(&self, line: &Line) -> Result<()> {
        append_jsonl(&self.dir, &self.marks_path(), &serde_json::to_value(line)?)
    }

    /// Creates a marker that points at `tx`. `exists` tells whether `tx` is a change of the trunk.
    pub fn create(
        &self,
        name: &str,
        kind: &str,
        tx: u64,
        by: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<Marker> {
        let _g = lock(&self.write);
        check_name(name)?;
        if !matches!(kind, "fixed" | "moving") {
            return Err(invalid(
                tr!(es: "el tipo de marcador debe ser fixed o moving, no {kind}", en: "the marker type must be fixed or moving, not {kind}"
                ),
            ));
        }
        let state = self.state();
        if state.live.contains_key(name) {
            let error = JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el marcador @{name} ya existe (apunta a @{}): {}", en: "marker @{name} already exists (it points to @{}): {}",
                    state.live[name].tx,
                    if state.live[name].fixed() {
                        msg!(es: "un marcador fijo no se mueve ni se recrea; elige otro nombre", en: "a fixed marker is neither moved nor recreated; choose another name").get()
                    } else {
                        msg!(es: "para cambiarlo usa jig mark move", en: "use jig mark move to change it").get()
                    }
                ),
            )
            .with_details(serde_json::json!({"reason": "exists"}));
            return Err(if state.live[name].fixed() {
                error
            } else {
                error.with_next(tr!(es: "jig mark move {name} @N \"motivo\"", en: "jig mark move {name} @N \"reason\""))
            });
        }
        if state.deleted.contains(name) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el nombre @{name} lo tuvo un marcador borrado y no se reutiliza: elige otro", en: "the name @{name} belonged to a deleted marker and is not reused: choose another"
                ),
            ));
        }
        if state.live.len() + state.deleted.len() >= MAX_MARKERS {
            return Err(invalid(
                tr!(es: "el proyecto ya usó {MAX_MARKERS} nombres de marcador", en: "the project has already used {MAX_MARKERS} marker names"
                ),
            ));
        }
        let line = Line {
            seq: state.next_seq,
            time_ms: now_ms,
            op: "create".into(),
            name: name.into(),
            kind: Some(kind.into()),
            tx: Some(tx),
            from: None,
            by: by.into(),
            reason: reason.into(),
        };
        self.append(&line)?;
        Ok(State::from_lines(&self.read_lines()).live[name].clone())
    }

    /// Moves a moving marker to `tx`.
    pub fn move_to(
        &self,
        name: &str,
        tx: u64,
        by: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<Marker> {
        let _g = lock(&self.write);
        if RESERVED.contains(&name) {
            return Err(reserved(name));
        }
        let state = self.state();
        let Some(m) = state.live.get(name) else {
            return Err(unknown(name, &state));
        };
        if m.fixed() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "@{name} es un marcador fijo (apunta a @{}) y no se mueve: crea otro con un nombre nuevo", en: "@{name} is a fixed marker (it points to @{}) and does not move: create another with a new name",
                    m.tx
                ),
            )
            .with_details(serde_json::json!({"reason": "fixed"})));
        }
        if m.tx == tx {
            return Ok(m.clone());
        }
        let line = Line {
            seq: state.next_seq,
            time_ms: now_ms,
            op: "move".into(),
            name: name.into(),
            kind: None,
            tx: Some(tx),
            from: Some(m.tx),
            by: by.into(),
            reason: reason.into(),
        };
        self.append(&line)?;
        Ok(State::from_lines(&self.read_lines()).live[name].clone())
    }

    /// Deletes a marker (the history stays and the name is not used again).
    pub fn delete(&self, name: &str, by: &str, reason: &str, now_ms: u64) -> Result<Marker> {
        let _g = lock(&self.write);
        if RESERVED.contains(&name) {
            return Err(reserved(name));
        }
        let state = self.state();
        let Some(m) = state.live.get(name) else {
            return Err(unknown(name, &state));
        };
        let line = Line {
            seq: state.next_seq,
            time_ms: now_ms,
            op: "delete".into(),
            name: name.into(),
            kind: None,
            tx: None,
            from: Some(m.tx),
            by: by.into(),
            reason: reason.into(),
        };
        self.append(&line)?;
        Ok(m.clone())
    }

    /// Notes that `marker` (`verde` or `verde-completo`) moved to `tx` at `time_ms`.
    pub fn record_green(&self, marker: &str, tx: u64, time_ms: u64) {
        let _g = lock(&self.write);
        let path = self.greens_path();
        let mut lines: Vec<Value> = read_jsonl(&path);
        if lines
            .last()
            .is_some_and(|l: &Value| l["marker"] == marker && l["tx"] == tx)
        {
            return;
        }
        let entry = json!({"marker": marker, "tx": tx, "time_ms": time_ms});
        if lines.len() >= GREENS_KEEP * 2 {
            lines.drain(..lines.len() - GREENS_KEEP);
            lines.push(entry);
            let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
            let _ = std::fs::create_dir_all(&self.dir);
            let _ = jig_fs::write_atomic(
                &path,
                body.as_bytes(),
                jig_fs::WriteOptions {
                    mode: 0o600,
                    durable: false,
                },
            );
            return;
        }
        let _ = append_jsonl(&self.dir, &path, &entry);
    }

    /// Where `marker` (reserved: from the green history; defined: from its own lines) pointed over
    /// time: `(time_ms, tx)` oldest first.
    pub fn history_of(&self, marker: &str) -> Vec<(u64, u64)> {
        if matches!(marker, "verde" | "verde-completo") {
            return read_jsonl::<Value>(&self.greens_path())
                .into_iter()
                .filter(|l| l["marker"] == marker)
                .filter_map(|l| Some((l["time_ms"].as_u64()?, l["tx"].as_u64()?)))
                .collect();
        }
        self.read_lines()
            .into_iter()
            .filter(|l| l.name == marker && matches!(l.op.as_str(), "create" | "move"))
            .filter_map(|l| Some((l.time_ms, l.tx?)))
            .collect()
    }
}

fn check_name(name: &str) -> Result<()> {
    if RESERVED.contains(&name) {
        return Err(reserved(name));
    }
    if !valid_name(name) {
        return Err(invalid(
            tr!(es: "'{name}' no es un nombre de marcador: empieza por una letra minúscula y sigue con minúsculas, dígitos, '.', '_' o '-' (hasta {MAX_NAME}); un número solo sería un @N", en: "'{name}' is not a marker name: start with a lowercase letter and go on with lowercase letters, digits, '.', '_' or '-' (up to {MAX_NAME}); a number on its own would be an @N"
            ),
        ));
    }
    Ok(())
}

fn reserved(name: &str) -> JigError {
    invalid(
        tr!(es: "@{name} es un marcador del servidor (verde, verde-completo y punta): no se crea, no se mueve y no se borra; elige otro nombre", en: "@{name} is a server marker (verde, verde-completo and punta): it is not created, moved or deleted; choose another name"
        ),
    )
}

/// `NotFound` listing the markers that exist and the closest name.
pub fn unknown(name: &str, state: &State) -> JigError {
    let mut names: Vec<String> = RESERVED.iter().map(|s| s.to_string()).collect();
    names.extend(state.live.keys().cloned());
    let near = names
        .iter()
        .map(|n| (distance(n, name), n))
        .min()
        .filter(|(d, _)| *d <= 3.max(name.len() / 3))
        .map(|(_, n)| tr!(es: " ¿Quisiste decir @{n}?", en: " Did you mean @{n}?"))
        .unwrap_or_default();
    let list: Vec<String> = names.iter().map(|n| format!("@{n}")).collect();
    JigError::new(
        ErrorCode::NotFound,
        tr!(es: "no existe el marcador @{name}.{near} Existen: {}. Para crear uno: jig mark create {name} @N \"motivo\"", en: "there is no marker @{name}.{near} There are: {}. To create one: jig mark create {name} @N \"reason\"",
            list.join(", ")
        ),
    )
    .with_details(json!({"name": name, "markers": names}))
}

/// Levenshtein distance.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let complete = bytes.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
    bytes[..complete]
        .split(|c| *c == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect()
}

/// Appends one line durably; a file that a crash left without its last newline is completed first.
fn append_jsonl(dir: &Path, path: &Path, value: &Value) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    if let Ok(bytes) = std::fs::read(path)
        && !bytes.is_empty()
        && bytes.last() != Some(&b'\n')
    {
        // Cut the half line a crash left.
        let keep = bytes.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
        OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(keep as u64)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(format!("{value}\n").as_bytes())?;
    file.sync_data()?;
    Ok(())
}

/// A duration such as `24h`, `90m`, `30s` or `7d`, in milliseconds.
pub fn parse_age(text: &str) -> Option<u64> {
    let t = text.trim();
    let (num, unit) = t.split_at(t.len().checked_sub(1)?);
    let n: u64 = num.parse().ok()?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(secs)?.checked_mul(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Markers) {
        let d = tempfile::tempdir().unwrap();
        let m = Markers::open(d.path());
        (d, m)
    }

    #[test]
    fn names_follow_the_rule() {
        for ok in ["v1.4", "produccion", "release-2026-12", "a", "x_y"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "14", "1.4", "V1", "-a", ".a", "a b", "a@b", "a:b", "ñ"] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(!valid_name(&"a".repeat(MAX_NAME + 1)));
    }

    #[test]
    fn fixed_markers_do_not_move_and_names_are_not_reused() {
        let (_d, m) = store();
        let v = m.create("v1.4", "fixed", 50, "ana", "versión", 10).unwrap();
        assert_eq!((v.tx, v.kind.as_str()), (50, "fixed"));
        assert!(
            m.move_to("v1.4", 51, "ana", "x", 11)
                .unwrap_err()
                .message
                .contains("fijo")
        );
        assert!(m.create("v1.4", "fixed", 52, "ana", "x", 12).is_err());
        m.delete("v1.4", "ana", "error", 13).unwrap();
        let again = m.create("v1.4", "fixed", 52, "ana", "x", 14).unwrap_err();
        assert!(
            again.message.contains("no se reutiliza"),
            "{}",
            again.message
        );
        assert!(m.state().live.is_empty());
        assert!(m.state().deleted.contains("v1.4"));
    }

    #[test]
    fn reserved_and_invalid_names_are_refused() {
        let (_d, m) = store();
        for name in ["verde", "verde-completo", "punta"] {
            assert!(m.create(name, "moving", 1, "a", "r", 1).is_err(), "{name}");
            assert!(m.move_to(name, 1, "a", "r", 1).is_err());
            assert!(m.delete(name, "a", "r", 1).is_err());
        }
        for name in ["12", "Prod", "a b"] {
            assert!(m.create(name, "moving", 1, "a", "r", 1).is_err(), "{name}");
        }
    }

    #[test]
    fn moving_markers_keep_their_history_and_survive_a_reopen() {
        let (d, m) = store();
        m.create("produccion", "moving", 5, "ana", "primera", 1)
            .unwrap();
        m.move_to("produccion", 9, "regla:produccion", "sigue", 2)
            .unwrap();
        m.move_to("produccion", 9, "x", "igual", 3).unwrap(); // already there: nothing is written
        let reopened = Markers::open(d.path());
        let s = reopened.state();
        let p = &s.live["produccion"];
        assert_eq!(p.tx, 9);
        assert_eq!(p.history.len(), 2);
        assert_eq!((p.history[1].from, p.history[1].tx), (Some(5), Some(9)));
        assert_eq!(p.history[1].by, "regla:produccion");
        assert_eq!(s.next_seq, 3);
    }

    #[test]
    fn a_half_written_line_is_cut_and_the_next_write_survives() {
        let (d, m) = store();
        m.create("a", "moving", 1, "x", "r", 1).unwrap();
        let path = d.path().join("markers/marks.log");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"seq\":2,\"time_ms\":");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(m.state().live.len(), 1);
        m.create("b", "moving", 2, "x", "r", 2).unwrap();
        assert_eq!(m.state().live.len(), 2);
    }

    #[test]
    fn unknown_names_list_the_existing_ones_and_the_closest() {
        let (_d, m) = store();
        m.create("produccion", "moving", 1, "a", "r", 1).unwrap();
        let e = m.move_to("produccon", 2, "a", "r", 1).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert!(
            e.message.contains("@produccion") && e.message.contains("Quisiste decir"),
            "{}",
            e.message
        );
    }

    #[test]
    fn green_history_answers_per_marker_and_does_not_repeat() {
        let (_d, m) = store();
        m.record_green("verde-completo", 5, 100);
        m.record_green("verde-completo", 5, 101);
        m.record_green("verde", 6, 102);
        m.record_green("verde-completo", 8, 200);
        assert_eq!(m.history_of("verde-completo"), vec![(100, 5), (200, 8)]);
        assert_eq!(m.history_of("verde"), vec![(102, 6)]);
    }

    #[test]
    fn ages_parse() {
        assert_eq!(parse_age("24h"), Some(86_400_000));
        assert_eq!(parse_age("90m"), Some(5_400_000));
        assert_eq!(parse_age("7d"), Some(604_800_000));
        assert_eq!(parse_age("30s"), Some(30_000));
        for bad in ["", "h", "24", "1.5h", "-1h", "3w"] {
            assert_eq!(parse_age(bad), None, "{bad}");
        }
    }
}
