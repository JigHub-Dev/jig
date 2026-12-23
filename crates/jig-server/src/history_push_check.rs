//! What a ficha of `push_apply` may say (contract of push, §4): read and checked before anything
//! is written, and the tree each one announces.

use std::collections::BTreeSet;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_store::Store;
use jig_types::{
    Change, ChangeOp, ErrorCode, Hash, JigError, Link, LinkKind, Manifest, TxKind, limits,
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
const NOT_PUBLISHED: &str = "no publicado";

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

/// Whether `text` carries a control character. A long text keeps its line breaks and tabs.
fn has_control(text: &str, lines: bool) -> bool {
    let text = if lines {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    };
    text.chars()
        .any(|c| c.is_control() && !(lines && matches!(c, '\n' | '\t')))
}

pub(super) fn bad_ficha(line: usize, why: &str) -> JigError {
    JigError::new(
        ErrorCode::InvalidArgument,
        format!("la ficha de la línea {line} no sirve: {why}"),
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
            return Err(invalid("too_large", "demasiados cambios de una vez"));
        }
        let value: Value =
            serde_json::from_slice(raw).map_err(|_| bad_ficha(line, "no es JSON"))?;
        let claimed: Vec<&str> = IMPERSONATION
            .into_iter()
            .filter(|f| value.get(f).is_some())
            .collect();
        if !claimed.is_empty() {
            return Err(JigError::new(
                ErrorCode::InvalidArgument,
                "una ficha no dice quién es nadie ni qué se comprobó",
            )
            .with_details(
                json!({"reason": "impersonation_fields", "fields": claimed, "line": line}),
            ));
        }
        let ficha: Ficha = serde_json::from_value(value)
            .map_err(|_| bad_ficha(line, "le falta o le sobra un campo"))?;
        let expected = after + line as u64;
        if ficha.n != expected || ficha.parent != expected - 1 {
            // The first one says where the sender thinks the trunk ends.
            if at == 0 {
                return Err(behind(after));
            }
            return Err(JigError::new(
                ErrorCode::InvalidArgument,
                "las fichas no van seguidas",
            )
            .with_details(
                json!({"reason": "tx_not_contiguous", "expected": expected, "got": ficha.n}),
            ));
        }
        if ficha.date > latest {
            return Err(bad_ficha(line, "tiene fecha futura"));
        }
        match ficha.kind {
            TxKind::Revert { of } if of.0 == 0 || of.0 >= ficha.n => {
                return Err(bad_ficha(line, "revierte un cambio que no es anterior"));
            }
            TxKind::Import if ficha.n != 1 => return Err(bad_ficha(line, "solo @1 es import")),
            TxKind::Origin => return Err(bad_ficha(line, "clase no admitida")),
            _ => {}
        }
        if (ficha.links.iter().flatten()).any(|l| l.to.0 == 0 || l.to.0 >= ficha.n) {
            return Err(bad_ficha(line, "enlaza con un cambio que no es anterior"));
        }
        for (text, max) in [
            (&ficha.agent, limits::AGENT_PATH_MAX),
            (&ficha.model, limits::LABEL_MAX),
            (&ficha.task, limits::TASK_MAX),
            (&ficha.reason, limits::REASON_MAX),
        ] {
            if text.as_ref().is_some_and(|t| t.chars().count() > max) {
                return Err(bad_ficha(line, "un texto pasa de su tope"));
            }
        }
        if ficha
            .agent
            .as_deref()
            .is_some_and(|a| has_control(a, false))
            || [&ficha.task, &ficha.reason, &ficha.notes]
                .into_iter()
                .flatten()
                .any(|t| has_control(t, true))
        {
            return Err(bad_ficha(line, "un texto lleva caracteres de control"));
        }
        // The limit of `land` is for what an agent declares; what the server adds has its own roof.
        let links = ficha.links.as_deref().unwrap_or_default();
        let declared = links
            .iter()
            .filter(|l| LinkKind::DECLARED.contains(&l.kind));
        if declared.count() > crate::dossier::LINKS_MAX || links.len() > MAX_LINKS {
            return Err(bad_ficha(line, "lleva demasiados enlaces"));
        }
        out.push(ficha);
    }
    Ok(out)
}

/// What turns the tree `from` into `to`, in path order.
pub(super) fn difference(from: &Manifest, to: &Manifest) -> Vec<Change> {
    let paths: BTreeSet<_> = from.entries.keys().chain(to.entries.keys()).collect();
    paths
        .into_iter()
        .filter_map(|path| {
            let op = match (from.entries.get(path), to.entries.get(path)) {
                (None, Some(to)) => ChangeOp::Add(*to),
                (Some(from), None) => ChangeOp::Delete(*from),
                (Some(from), Some(to)) if from != to => ChangeOp::Modify {
                    from: *from,
                    to: *to,
                },
                _ => return None,
            };
            Some(Change {
                path: path.clone(),
                op,
            })
        })
        .collect()
}

/// The tree of `ficha`, which follows `previous`: rebuilt from its record, checked to be the manifest
/// it names, and what changes it makes.
pub(super) fn tree(
    store: &Store,
    ficha: &Ficha,
    previous: &Arc<Manifest>,
    previous_hash: Option<Hash>,
) -> Result<(Hash, Arc<Manifest>, Vec<Change>)> {
    let mismatch = || invalid("manifest_mismatch", "un manifiesto no es el que se anuncia");
    let hash = Hash::from_hex(&ficha.manifest).map_err(|_| mismatch())?;
    let tree = match &ficha.manifest_record {
        Some(data) => {
            let record = STANDARD.decode(data).map_err(|_| mismatch())?;
            (store.put_manifest_record(&hash, &record)).map_err(|e| match e.code {
                ErrorCode::QuotaExceeded => e,
                _ => mismatch(),
            })?
        }
        None if previous_hash == Some(hash) => previous.clone(),
        None if previous_hash.is_none() && hash == previous.hash() => {
            store.put_manifest_charged(previous)?;
            previous.clone()
        }
        None => return Err(mismatch()),
    };
    tree.validate()?;
    if tree.has_questionable_names() {
        tree.check_new_names(previous)?;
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
        assert!(!read(|f| f["agent"] = json!("a\nb")));
        let links = |kind: &str, count| json!(vec![json!({"kind": kind, "to": 1}); count]);
        assert!(read(|f| f["links"] = links("follows", 32)));
        assert!(!read(|f| f["links"] = links("follows", 33)));
        assert!(read(|f| f["links"] = links("batch_with", 33)));
        assert!(!read(|f| f["links"] = links("batch_with", 1_001)));
    }
}
