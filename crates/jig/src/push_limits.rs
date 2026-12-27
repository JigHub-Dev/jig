// lang:file
//! What the receiver of `push_apply` refuses in a ficha, looked at before anything is sent. A mirror
//! of the checks of `history_push_check.rs` in `jig-server`: what changes there changes here.

use jig_types::limits::has_control;
use jig_types::{LinkKind, limits};
use serde_json::Value;

use crate::dossier_cmd::NOTES_MAX;
use jig_types::{msg, tr};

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
        return Some(
            msg!(es: "tiene fecha futura", en: "has a date in the future")
                .get()
                .into(),
        );
    }
    match ficha["kind"]["type"].as_str() {
        Some("revert") if !earlier(&ficha["kind"]["of"]) => {
            return Some(msg!(es: "revierte un cambio que no es anterior", en: "reverts a change that is not earlier").get().into());
        }
        Some("import") if n != 1 => {
            return Some(
                msg!(es: "solo @1 es import", en: "only @1 is import")
                    .get()
                    .into(),
            );
        }
        _ => {}
    }
    let links = ficha["links"].as_array().map_or(&[][..], Vec::as_slice);
    if links.iter().any(|l| !earlier(&l["to"])) {
        return Some(msg!(es: "enlaza con un cambio que no es anterior", en: "links to a change that is not earlier").get().into());
    }
    let declared = links.iter().filter(|l| {
        serde_json::from_value::<LinkKind>(l["kind"].clone())
            .is_ok_and(|k| LinkKind::DECLARED.contains(&k))
    });
    if declared.count() > MAX_DECLARED || links.len() > MAX_LINKS {
        return Some(
            msg!(es: "lleva demasiados enlaces", en: "has too many links")
                .get()
                .into(),
        );
    }
    for (field, max) in TEXTS {
        let length = ficha[field].as_str().map_or(0, |t| t.chars().count());
        if length > max {
            return Some(
                tr!(es: "{field} tiene {length} caracteres y el tope es {max}", en: "{field} has {length} characters and the limit is {max}"
                ),
            );
        }
    }
    if (ficha["agent"].as_str()).is_some_and(|a| limits::check_agent("agent", a).is_err()) {
        return Some(
            msg!(es: "agent pasa de su tope", en: "agent is over its limit")
                .get()
                .into(),
        );
    }
    if (ficha["notes"].as_str()).is_some_and(|t| t.len() > NOTES_MAX) {
        return Some(
            msg!(es: "las notas pasan de su tope", en: "the notes are over their limit")
                .get()
                .into(),
        );
    }
    let origin = &ficha["declared_origin"];
    if (origin["green"].as_str()).is_some_and(|g| !matches!(g, "fast" | "full")) {
        return Some(
            msg!(es: "green solo dice fast o full", en: "green only says fast or full")
                .get()
                .into(),
        );
    }
    let zones = origin["zones"].as_array().map_or(&[][..], Vec::as_slice);
    let commands = std::iter::once(&origin["check"]).chain(zones);
    let bytes = |c: &Value| c["command"].as_str().map_or(0, str::len);
    if zones.len() > ZONES_MAX || commands.clone().map(bytes).sum::<usize>() > COMMAND_MAX {
        return Some(msg!(es: "un comando declarado pasa de su tope", en: "a declared command is over its limit").get().into());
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
            return Some(
                tr!(es: "{field} lleva caracteres de control", en: "{field} has control characters"),
            );
        }
    }
    None
}
