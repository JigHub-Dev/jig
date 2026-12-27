//! What a ficha of `push_apply` may say (contract of push, §4): read and checked before anything
//! is written, and the tree each one announces.

// lang:file
use jig_types::lang::Text;
use jig_types::{msg, tr};
use std::cmp::Ordering;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_store::Store;
use jig_types::{
    Change, ChangeOp, ErrorCode, Hash, JigError, Link, LinkKind, Manifest, TxKind,
    limits::{self, NOTES_MAX_BYTES, has_control},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{behind, invalid};
use crate::util::{Result, now_ms};

/// The most changes of one apply.
const MAX_CHANGES: usize = 10_000;
/// How far ahead of this server's clock the date of a change may be.
const AHEAD_MS: u64 = 5 * 60 * 1000;
/// The most links of one change, those the origin's server added included.
const MAX_LINKS: usize = 1_000;
/// The most bytes of all the commands a ficha declares together, and the most zones.
const COMMAND_MAX: usize = 16 * 1024;
const ZONES_MAX: usize = 100;
/// The fields a sender may say it left out.
const OMITTABLE: [&str; 8] = [
    "agent", "model", "task", "reason", "notes", "check", "zones", "files",
];

/// Fields that would say who someone is or what was checked: a ficha never carries them.
const IMPERSONATION: [&str; 12] = [
    "responsible",
    "human",
    "evidence",
    "by_verifier",
    "approved_by",
    "merged_by",
    "folder",
    "git",
    "origin",
    "verified",
    "author",
    "session",
];

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    pub(super) command: String,
    pub(super) duration_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Origin {
    pub(super) project_id: String,
    #[serde(default)]
    pub(super) check: Option<Command>,
    #[serde(default)]
    pub(super) zones: Vec<Command>,
    #[serde(default)]
    pub(super) agent_test: Option<bool>,
    #[serde(default)]
    pub(super) green: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ficha {
    pub(super) n: u64,
    pub(super) parent: u64,
    pub(super) kind: TxKind,
    pub(super) date: u64,
    #[serde(default)]
    pub(super) agent: Option<String>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) task: Option<String>,
    #[serde(default)]
    pub(super) reason: Option<String>,
    #[serde(default)]
    pub(super) links: Option<Vec<Link>>,
    #[serde(default)]
    pub(super) notes: Option<String>,
    #[serde(default)]
    pub(super) omitted: Vec<String>,
    #[serde(default)]
    pub(super) declared_origin: Option<Origin>,
    pub(super) manifest: String,
    #[serde(default)]
    pub(super) manifest_record: Option<String>,
}

pub(super) fn bad_ficha(line: usize, why: impl std::fmt::Display) -> JigError {
    JigError::new(
        ErrorCode::InvalidArgument,
        tr!(es: "la ficha de la línea {line} no sirve: {why}", en: "the ficha on line {line} is not valid: {why}"),
    )
    .with_details(json!({"reason": "bad_ficha", "line": line}))
}

/// The fichas of a file, each in its place after `after`.
pub(super) fn fichas(text: &[u8], after: u64) -> Result<Vec<Ficha>> {
    let latest = now_ms().saturating_add(AHEAD_MS);
    let mut out: Vec<Ficha> = Vec::new();
    for (at, raw) in text
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        let line = at + 1;
        if out.len() >= MAX_CHANGES {
            return Err(invalid(
                "too_large",
                tr!(es: "demasiados cambios de una vez", en: "too many changes at once"),
            ));
        }
        let value: Value = serde_json::from_slice(raw)
            .map_err(|_| bad_ficha(line, tr!(es: "no es JSON", en: "it is not JSON")))?;
        let claimed: Vec<&str> = IMPERSONATION
            .into_iter()
            .filter(|f| value.get(f).is_some())
            .collect();
        if !claimed.is_empty() {
            return Err(JigError::new(
                ErrorCode::InvalidArgument,
                tr!(es: "una ficha no dice quién es nadie ni qué se comprobó", en: "a ficha does not say who anyone is or what was checked"),
            )
            .with_details(
                json!({"reason": "impersonation_fields", "fields": claimed, "line": line}),
            ));
        }
        // Neither the kind of a change nor its links refuse a field of more by themselves.
        let only = |v: &Value, keys: &[&str]| {
            (v.as_object()).is_none_or(|o| o.keys().all(|k| keys.contains(&k.as_str())))
        };
        let links = value["links"].as_array().into_iter().flatten();
        if !only(&value["kind"], &["type", "of"])
            || !links.into_iter().all(|l| only(l, &["kind", "to"]))
        {
            return Err(bad_ficha(
                line,
                tr!(es: "le sobra un campo", en: "it has a field too many"),
            ));
        }
        // From the bytes: a key said twice is refused.
        let ficha: Ficha = serde_json::from_slice(raw)
            .map_err(|_| bad_ficha(line, tr!(es: "le falta, le sobra o repite un campo", en: "it lacks, has too many or repeats a field")))?;
        let expected = after + line as u64;
        if ficha.n != expected || ficha.parent != expected - 1 {
            // The first one says where the sender thinks the trunk ends.
            if at == 0 {
                return Err(behind(after));
            }
            return Err(JigError::new(
                ErrorCode::InvalidArgument,
                tr!(es: "las fichas no van seguidas", en: "the fichas are not consecutive"),
            )
            .with_details(
                json!({"reason": "tx_not_contiguous", "expected": expected, "got": ficha.n}),
            ));
        }
        if ficha.date > latest {
            return Err(bad_ficha(
                line,
                tr!(es: "tiene fecha futura", en: "it has a date in the future"),
            ));
        }
        match ficha.kind {
            TxKind::Revert { of } if of.0 == 0 || of.0 >= ficha.n => {
                return Err(bad_ficha(
                    line,
                    tr!(es: "revierte un cambio que no es anterior", en: "it reverts a change that is not earlier"),
                ));
            }
            TxKind::Import if ficha.n != 1 => {
                return Err(bad_ficha(
                    line,
                    tr!(es: "solo @1 es import", en: "only @1 is an import"),
                ));
            }
            TxKind::Origin => {
                return Err(bad_ficha(
                    line,
                    tr!(es: "clase no admitida", en: "kind not allowed"),
                ));
            }
            _ => {}
        }
        if (ficha.links.iter().flatten()).any(|l| l.to.0 == 0 || l.to.0 >= ficha.n) {
            return Err(bad_ficha(
                line,
                tr!(es: "enlaza con un cambio que no es anterior", en: "it links to a change that is not earlier"),
            ));
        }
        for (text, max) in [
            (&ficha.agent, limits::AGENT_PATH_MAX),
            (&ficha.model, limits::LABEL_MAX),
            (&ficha.task, limits::TASK_MAX),
            (&ficha.reason, limits::REASON_MAX),
        ] {
            if text.as_ref().is_some_and(|t| t.chars().count() > max) {
                return Err(bad_ficha(
                    line,
                    tr!(es: "un texto pasa de su tope", en: "a text is over its limit"),
                ));
            }
        }
        if (ficha.agent.as_deref()).is_some_and(|a| limits::check_agent("agent", a).is_err()) {
            return Err(bad_ficha(
                line,
                tr!(es: "un nombre de agente pasa de su tope", en: "an agent name is over its limit"),
            ));
        }
        if (ficha.notes.as_ref()).is_some_and(|t| t.len() > NOTES_MAX_BYTES) {
            return Err(bad_ficha(
                line,
                tr!(es: "las notas pasan de su tope", en: "the notes are over their limit"),
            ));
        }
        let origin = ficha.declared_origin.as_ref();
        let green = origin.and_then(|o| o.green.as_deref());
        if green.is_some_and(|g| !matches!(g, "fast" | "full")) {
            return Err(bad_ficha(
                line,
                tr!(es: "green solo dice fast o full", en: "green only says fast or full"),
            ));
        }
        let commands = || {
            origin
                .into_iter()
                .flat_map(|o| o.check.iter().chain(&o.zones))
        };
        if origin.is_some_and(|o| o.zones.len() > ZONES_MAX)
            || commands().map(|c| c.command.len()).sum::<usize>() > COMMAND_MAX
        {
            return Err(bad_ficha(
                line,
                tr!(es: "un comando declarado pasa de su tope", en: "a declared command is over its limit"),
            ));
        }
        let omitted = &ficha.omitted;
        if omitted.len() > OMITTABLE.len()
            || omitted.iter().any(|o| !OMITTABLE.contains(&o.as_str()))
        {
            return Err(bad_ficha(
                line,
                tr!(es: "dice omitido un campo que no existe", en: "it declares omitted a field that does not exist"),
            ));
        }
        if [&ficha.agent, &ficha.model]
            .into_iter()
            .flatten()
            .any(|t| has_control(t, false))
            || [&ficha.task, &ficha.reason, &ficha.notes]
                .into_iter()
                .flatten()
                .chain(commands().map(|c| &c.command))
                .any(|t| has_control(t, true))
        {
            return Err(bad_ficha(
                line,
                tr!(es: "un texto lleva caracteres de control", en: "a text carries control characters"),
            ));
        }
        // The limit of `land` is for what an agent declares; what the server adds has its own roof.
        let links = ficha.links.as_deref().unwrap_or_default();
        let declared = links
            .iter()
            .filter(|l| LinkKind::DECLARED.contains(&l.kind));
        if declared.count() > crate::dossier::LINKS_MAX || links.len() > MAX_LINKS {
            return Err(bad_ficha(
                line,
                tr!(es: "lleva demasiados enlaces", en: "it carries too many links"),
            ));
        }
        out.push(ficha);
    }
    Ok(out)
}

/// What turns the tree `from` into `to`, in path order.
pub(super) fn difference(from: &Manifest, to: &Manifest) -> Vec<Change> {
    let mut before = from.entries.iter().peekable();
    let mut after = to.entries.iter().peekable();
    let mut changes = Vec::new();
    loop {
        // Both are sorted by path: the lower one is only on its side.
        let order = match (before.peek(), after.peek()) {
            (Some((a, _)), Some((b, _))) => a.cmp(b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => break,
        };
        let old = (order != Ordering::Greater)
            .then(|| before.next())
            .flatten();
        let new = (order != Ordering::Less).then(|| after.next()).flatten();
        let (path, op) = match (old, new) {
            (None, Some((path, to))) => (path, ChangeOp::Add(*to)),
            (Some((path, from)), None) => (path, ChangeOp::Delete(*from)),
            (Some((path, from)), Some((_, to))) if from != to => (
                path,
                ChangeOp::Modify {
                    from: *from,
                    to: *to,
                },
            ),
            _ => continue,
        };
        changes.push(Change {
            path: path.clone(),
            op,
        });
    }
    changes
}

/// The path an error is about, when it names one.
fn path_of(e: &JigError) -> Option<&str> {
    ["path", "file"]
        .into_iter()
        .find_map(|key| e.details.get(key).and_then(Value::as_str))
}

/// The causes of this file and of `history_push` for refusing a manifest. `details.cause` carries the
/// Spanish one; the message, the one in the language of the request.
const NOT_A_HASH: Text = msg!(es: "su nombre no es un hash", en: "its name is not a hash");
const NOT_BASE64: Text = msg!(es: "su registro no es base64", en: "its record is not base64");
const NO_RECORD: Text = msg!(es: "falta su registro", en: "its record is missing");
pub(super) const OTHER_SIZE: Text = msg!(
    es: "un tamaño del manifiesto no es el del contenido",
    en: "a size in the manifest is not the one of the content",
);

/// The refusal of the manifest of `@n`: why, and at which path when one is to blame.
pub(super) fn mismatch(n: u64, path: Option<&str>, cause: &str) -> JigError {
    let at = path.map(|p| format!(" ({p})")).unwrap_or_default();
    let mut details = json!({"reason": "manifest_mismatch", "tx": n, "cause": cause});
    if let Some(path) = path {
        details["path"] = json!(path);
    }
    let shown = [NOT_A_HASH, NOT_BASE64, NO_RECORD, OTHER_SIZE]
        .iter()
        .find(|t| t.es == cause)
        .map_or(cause, |t| t.get());
    JigError::new(
        ErrorCode::InvalidArgument,
        tr!(es: "el manifiesto de @{n}{at} no es el que se anuncia: {shown}", en: "the manifest of @{n}{at} is not the one announced: {shown}"),
    )
    .with_details(details)
}

/// `e`, saying that it is about `@n`.
fn in_change(n: u64, mut e: JigError) -> JigError {
    e.message = format!("@{n}: {}", e.message);
    if !e.details.is_object() {
        e.details = json!({});
    }
    e.details["tx"] = json!(n);
    e
}

/// The tree of `ficha`, which follows `previous`: rebuilt from its record, checked to be the manifest
/// it names, and what changes it makes.
pub(super) fn tree(
    store: &Store,
    ficha: &Ficha,
    previous: &Arc<Manifest>,
    previous_hash: Option<Hash>,
) -> Result<(Hash, Arc<Manifest>, Vec<Change>)> {
    let mismatch = |cause: &str, at: Option<&str>| mismatch(ficha.n, at, cause);
    let hash = Hash::from_hex(&ficha.manifest).map_err(|_| mismatch(NOT_A_HASH.es, None))?;
    let tree = match &ficha.manifest_record {
        Some(data) => {
            let record = STANDARD
                .decode(data)
                .map_err(|_| mismatch(NOT_BASE64.es, None))?;
            (store.put_manifest_record(&hash, &record)).map_err(|e| match e.code {
                ErrorCode::QuotaExceeded => e,
                _ => mismatch(&e.message, path_of(&e)),
            })?
        }
        None if previous_hash == Some(hash) => previous.clone(),
        None if previous_hash.is_none() && hash == previous.hash() => {
            store.put_manifest_charged(previous)?;
            previous.clone()
        }
        None => return Err(mismatch(NO_RECORD.es, None)),
    };
    tree.validate().map_err(|e| in_change(ficha.n, e))?;
    if tree.has_questionable_names() {
        (tree.check_new_names(previous)).map_err(|e| in_change(ficha.n, e))?;
    }
    let changes = difference(previous, &tree);
    Ok((hash, tree, changes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(change: impl FnOnce(&mut Value)) -> bool {
        let mut ficha = json!({"n": 3, "parent": 2, "kind": {"type": "land"}, "date": 1,
            "agent": "ana", "task": "t", "reason": "uno\r\n\tdos", "notes": "a\nb",
            "links": [], "manifest": "x"});
        change(&mut ficha);
        fichas(ficha.to_string().as_bytes(), 2).is_ok()
    }

    #[test]
    fn control_characters_and_too_many_links_are_refused() {
        assert!(read(|_| ()));
        for field in ["agent", "task", "reason", "notes"] {
            for bad in ["a\u{1b}[2J", "a\u{0}", "a\rb"] {
                assert!(!read(|f| f[field] = json!(bad)), "{field} {bad:?}");
            }
        }
        for field in ["agent", "model"] {
            assert!(!read(|f| f[field] = json!("a\nb")), "{field}");
        }
        assert!(read(|f| f["notes"] = json!("a".repeat(NOTES_MAX_BYTES))));
        assert!(!read(
            |f| f["notes"] = json!("a".repeat(NOTES_MAX_BYTES + 1))
        ));
        let origin = |green: Value, command: &str| {
            json!({"project_id": "x", "green": green,
                "check": {"command": command, "duration_ms": 1}})
        };
        for green in [json!(null), json!("fast"), json!("full")] {
            assert!(read(|f| f["declared_origin"] = origin(green, "a\nb")));
        }
        assert!(!read(|f| f["declared_origin"] = origin(json!("yes"), "a")));
        assert!(!read(
            |f| f["declared_origin"] = origin(json!(null), "a\u{0}")
        ));
        let long = "a".repeat(COMMAND_MAX + 1);
        assert!(!read(|f| f["declared_origin"] = origin(json!(null), &long)));
        let half = json!({"command": "a".repeat(COMMAND_MAX / 2 + 1), "duration_ms": 1});
        assert!(!read(
            |f| f["declared_origin"] =
                json!({"project_id": "x", "zones": [half.clone(), half.clone()]})
        ));
        let zones = vec![json!({"command": "a", "duration_ms": 1}); ZONES_MAX + 1];
        assert!(!read(
            |f| f["declared_origin"] = json!({"project_id": "x", "zones": zones})
        ));
        assert!(read(|f| f["omitted"] = json!(["notes", "files"])));
        assert!(!read(|f| f["omitted"] = json!(["human"])));
        let links = |kind: &str, count| json!(vec![json!({"kind": kind, "to": 1}); count]);
        assert!(read(|f| f["links"] = links("follows", 32)));
        assert!(!read(|f| f["links"] = links("follows", 33)));
        assert!(read(|f| f["links"] = links("batch_with", 33)));
        assert!(!read(|f| f["links"] = links("batch_with", 1_001)));
    }
}
