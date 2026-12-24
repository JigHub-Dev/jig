//! What the receiver of `push_apply` refuses in a ficha, looked at before anything is sent. A mirror
//! of the checks of `history_push_check.rs` in `jig-server`: what changes there changes here.

use jig_types::limits::has_control;
use jig_types::{LinkKind, limits};
use serde_json::Value;

use crate::dossier_cmd::NOTES_MAX;

/// How far ahead of the receiver's clock the date of a change may be.
const AHEAD_MS: u64 = 5 * 60 * 1000;
/// The most links of one change, and the most of them an agent declares.
const MAX_LINKS: usize = 1_000;
const MAX_DECLARED: usize = 32;

/// The most bytes of all the commands of a ficha together, and the most zones.
pub(crate) const COMMAND_MAX: usize = 16 * 1024;
pub(crate) const ZONES_MAX: usize = 100;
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
            return Some(format!(
                "{field} tiene {length} caracteres y el tope es {max}"
            ));
        }
    }
    if (ficha["agent"].as_str()).is_some_and(|a| limits::check_agent("agent", a).is_err()) {
        return Some("agent pasa de su tope".into());
    }
    if (ficha["notes"].as_str()).is_some_and(|t| t.len() > NOTES_MAX) {
        return Some("las notas pasan de su tope".into());
    }
    let origin = &ficha["declared_origin"];
    if (origin["green"].as_str()).is_some_and(|g| !matches!(g, "fast" | "full")) {
        return Some("green solo dice fast o full".into());
    }
    let zones = origin["zones"].as_array().map_or(&[][..], Vec::as_slice);
    let commands = std::iter::once(&origin["check"]).chain(zones);
    let bytes = |c: &Value| c["command"].as_str().map_or(0, str::len);
    if zones.len() > ZONES_MAX || commands.clone().map(bytes).sum::<usize>() > COMMAND_MAX {
        return Some("un comando declarado pasa de su tope".into());
    }
    let texts = [
        ("agent", &ficha["agent"], false),
        ("model", &ficha["model"], false),
        ("task", &ficha["task"], true),
        ("reason", &ficha["reason"], true),
        ("notes", &ficha["notes"], true),
    ];
    for (field, text, lines) in
        (texts.into_iter()).chain(commands.map(|c| ("command", &c["command"], true)))
    {
        if text.as_str().is_some_and(|t| has_control(t, lines)) {
            return Some(format!("{field} lleva caracteres de control"));
        }
    }
    None
}
