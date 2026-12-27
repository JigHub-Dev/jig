//! Small helpers shared by the server modules.

// lang:file

use jig_types::tr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

use jig_core::ConflictKind;
use jig_types::{Change, ChangeOp, ErrorCode, JigError};
use serde_json::{Value, json};

/// The file of a server's settings, under its home.
pub const NET_CONFIG_FILE: &str = "jigd.toml";

/// Result alias of the server crate.
pub type Result<T> = std::result::Result<T, JigError>;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Locks a mutex, ignoring poisoning (a panicking request must not wedge the server).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Typed access to the `args` object of a request.
pub struct Args<'a>(pub &'a Value);

impl Args<'_> {
    /// A required string argument.
    pub fn str(&self, key: &str) -> Result<&str> {
        self.opt_str(key)?
            .ok_or_else(|| JigError::missing_argument(key))
    }

    /// An optional string argument.
    pub fn opt_str(&self, key: &str) -> Result<Option<&str>> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(JigError::invalid(tr!(
                    es: "el argumento '{key}' debe ser texto",
                    en: "argument '{key}' must be a string"
            ))),
        }
    }

    /// A required unsigned integer argument.
    pub fn u64(&self, key: &str) -> Result<u64> {
        self.opt_u64(key)?
            .ok_or_else(|| JigError::missing_argument(key))
    }

    /// An optional unsigned integer argument.
    pub fn opt_u64(&self, key: &str) -> Result<Option<u64>> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                JigError::invalid(tr!(
                    es: "el argumento '{key}' debe ser un entero positivo",
                    en: "argument '{key}' must be a positive integer"))
            }),
        }
    }

    /// An optional boolean argument, `false` when absent.
    pub fn flag(&self, key: &str) -> bool {
        self.0.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
}

/// The most entries one `limit` of `tree` or `diff` asks for.
pub const LIST_LIMIT_MAX: u64 = 10_000;

/// A `limit` argument of a list, from 1 to `LIST_LIMIT_MAX`.
pub fn list_limit(limit: u64) -> Result<usize> {
    if (1..=LIST_LIMIT_MAX).contains(&limit) {
        Ok(limit as usize)
    } else {
        Err(JigError::invalid(tr!(
                es: "el argumento 'limit' va de 1 a {LIST_LIMIT_MAX}",
                en: "the 'limit' argument goes from 1 to {LIST_LIMIT_MAX}"
        )))
    }
}

/// The wire name of a change operation.
pub fn op_name(op: &ChangeOp) -> &'static str {
    match op {
        ChangeOp::Add(_) => "add",
        ChangeOp::Modify { .. } => "modify",
        ChangeOp::Delete(_) => "delete",
    }
}

/// The wire name of a conflict kind.
pub fn conflict_kind(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::ModifyModify => "modify_modify",
        ConflictKind::ModifyDelete => "modify_delete",
        ConflictKind::DeleteModify => "delete_modify",
        ConflictKind::AddAdd => "add_add",
        ConflictKind::FileDirectory => "file_directory",
        ConflictKind::CaseCollision => "case_collision",
        ConflictKind::SequenceDuplicate => "sequence_duplicate",
    }
}

/// `[{path, op}]` for the first `cap` changes.
pub fn change_list(changes: &[Change], cap: usize) -> Value {
    Value::Array(
        changes
            .iter()
            .take(cap)
            .map(|c| json!({"path": c.path.as_str(), "op": op_name(&c.op)}))
            .collect(),
    )
}

/// Counts of added, modified and deleted paths plus a capped path list.
pub fn change_summary(changes: &[Change], cap: usize) -> Value {
    let count = |name: &str| changes.iter().filter(|c| op_name(&c.op) == name).count();
    json!({
        "added": count("add"),
        "modified": count("modify"),
        "deleted": count("delete"),
        "total": changes.len(),
        "changes": change_list(changes, cap),
    })
}

/// Whether `s` is usable as a folder identifier (no path separators, no leading dot).
pub fn valid_folder_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.starts_with('.')
        // `~` and `+` belong to the folders of a trunk other than the first (`p~v1-01`, P1).
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+'))
}

/// Fault injection for the crash tests: the process dies at the named point when `JIG_FAULT` says
/// so; `point#n` dies the n-th time it is reached.
pub(crate) fn crash_point(name: &str) {
    static REACHED: AtomicU32 = AtomicU32::new(0);
    let Ok(wanted) = std::env::var("JIG_FAULT") else {
        return;
    };
    let (point, nth) = wanted.split_once('#').unwrap_or((&wanted, "1"));
    if point == name && REACHED.fetch_add(1, Ordering::SeqCst) + 1 == nth.parse().unwrap_or(1) {
        std::process::abort();
    }
}

/// A `Busy`-style retryable error with a Spanish message.
pub fn busy(message: impl Into<String>) -> JigError {
    JigError::new(ErrorCode::Busy, message)
}

/// A number of its own for each value, for what is kept about it in a cache of the process (a name
/// or a path can be used again by another project).
#[derive(Debug)]
pub(crate) struct InstanceId(pub(crate) u64);

impl Default for InstanceId {
    fn default() -> InstanceId {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        InstanceId(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}
