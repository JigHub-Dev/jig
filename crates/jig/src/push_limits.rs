//! What the receiver of `push_apply` refuses in a ficha, looked at before anything is sent. A mirror
//! of the checks of `history_push_check.rs` in `jig-server`: what changes there changes here.

use jig_types::{LinkKind, limits};
use serde_json::Value;

/// How far ahead of the receiver's clock the date of a change may be.
const AHEAD_MS: u64 = 5 * 60 * 1000;
/// The most links of one change, and the most of them an agent declares.
const MAX_LINKS: usize = 1_000;
const MAX_DECLARED: usize = 32;

/// The most characters each text of a ficha may have.
const TEXTS: [(&str, usize); 4] = [
    ("agent", limits::AGENT_PATH_MAX),
    ("model", limits::LABEL_MAX),
    ("task", limits::TASK_MAX),
    ("reason", limits::REASON_MAX),
];

/// Why the receiver would refuse `ficha`, a line as it is sent, at the time `now_ms`.
pub(crate) fn problem(ficha: &Value, now_ms: u64) -> Option<String> {
    let n = ficha["n"].as_u64().unwrap_or(0);
    let earlier = |v: &Value| v.as_u64().is_some_and(|to| to >= 1 && to < n);
    if ficha["date"].as_u64().unwrap_or(0) > now_ms.saturating_add(AHEAD_MS) {
        return Some("tiene fecha futura".into());
    }
    match ficha["kind"]["type"].as_str() {
        Some("revert") if !earlier(&ficha["kind"]["of"]) => {
            return Some("revierte un cambio que no es anterior".into());
        }
        Some("import") if n != 1 => return Some("solo @1 es import".into()),
        _ => {}
    }
    let links = ficha["links"].as_array().map_or(&[][..], Vec::as_slice);
    if links.iter().any(|l| !earlier(&l["to"])) {
        return Some("enlaza con un cambio que no es anterior".into());
    }
    let declared = links.iter().filter(|l| {
        serde_json::from_value::<LinkKind>(l["kind"].clone())
            .is_ok_and(|k| LinkKind::DECLARED.contains(&k))
    });
    if declared.count() > MAX_DECLARED || links.len() > MAX_LINKS {
        return Some("lleva demasiados enlaces".into());
    }
    for (field, max) in TEXTS {
        let length = ficha[field].as_str().map_or(0, |t| t.chars().count());
        if length > max {
            return Some(format!("{field} tiene {length} caracteres y el tope es {max}"));
        }
    }
    for (field, lines) in [
        ("agent", false),
        ("task", true),
        ("reason", true),
        ("notes", true),
    ] {
        let Some(text) = ficha[field].as_str() else {
            continue;
        };
        let text = match lines {
            true => text.replace("\r\n", "\n"),
            false => text.to_string(),
        };
        let control = |c: char| c.is_control() && !(lines && matches!(c, '\n' | '\t'));
        if text.chars().any(control) {
            return Some(format!("{field} lleva caracteres de control"));
        }
    }
    None
}
