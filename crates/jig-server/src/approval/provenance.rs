//! Where a change being held comes from. The engine works it out from what it keeps: the card of the
//! change and the records of the held changes that came back to their author.

use std::collections::BTreeMap;

use jig_core::draft;
use jig_types::{Change, ChangeOp, Graft, Hash};

use super::{Approval, ApprovalState, NewApproval};
use crate::project::Project;

/// The three things a new record says about its origin.
#[derive(Default)]
pub(super) struct Origin {
    pub(super) grafted_from: Option<Graft>,
    pub(super) reverts: Option<u64>,
    /// It may carry a recovered graft or revert that cannot be told for sure.
    pub(super) unknown: bool,
}

/// What each path ends as: the hash of its content, or `None` when the change removes it.
fn results(changes: &[Change]) -> BTreeMap<&str, Option<Hash>> {
    changes
        .iter()
        .map(|c| {
            let to = match &c.op {
                ChangeOp::Add(e) => Some(e.hash),
                ChangeOp::Modify { to, .. } => Some(to.hash),
                ChangeOp::Delete(_) => None,
            };
            (c.path.as_str(), to)
        })
        .collect()
}

fn same_graft(a: &Graft, b: &Graft) -> bool {
    (&a.trunk, a.from, a.to) == (&b.trunk, b.from, b.to)
}

impl Project {
    /// The origin of `new`: what the engine did to make it, plus that of the recovered record it
    /// comes from, as told by the engine's own records and never by the caller.
    pub(super) fn origin_of_held(&self, new: &NewApproval<'_>, records: &[Approval]) -> Origin {
        let mut origin = Origin {
            grafted_from: new.dossier.graft.clone(),
            reverts: new.dossier.reverts.map(|tx| tx.0),
            unknown: false,
        };
        let mine = results(new.mine);
        let during = |ms: u64| new.task_started_ms.is_some_and(|since| ms >= since);
        let root = |a: Option<&str>| a.map(crate::cuts::agent_root).map(str::to_string);
        for r in records {
            let came_back = matches!(r.state, ApprovalState::Rejected | ApprovalState::Blocked)
                || r.reclaimed_unix_ms.is_some();
            let known = (r.provenance_v.is_some() && !r.provenance_unknown)
                .then_some((r.grafted_from.as_ref(), r.reverts));
            // An ordinary record adds nothing to what comes out of it.
            if !came_back || known == Some((None, None)) {
                continue;
            }
            // The listed files settle most records without reading their trees.
            if r.files_total <= r.files.len()
                && !r.files.iter().any(|f| mine.contains_key(f.path.as_str()))
            {
                continue;
            }
            let trees = self
                .store
                .read_manifest(&r.base)
                .and_then(|base| Ok(draft(&base, &self.store.read_manifest(&r.photo)?)));
            // Unreadable trees leave only the listed files to go by.
            let (exact, shares, same_result) = match &trees {
                Ok(changes) => {
                    let theirs = results(changes);
                    let shared = || theirs.iter().filter(|(p, _)| mine.contains_key(*p));
                    (
                        theirs == mine,
                        shared().next().is_some(),
                        shared().any(|(p, to)| mine.get(p) == Some(to)),
                    )
                }
                Err(_) => (false, true, false),
            };
            if !shares {
                continue;
            }
            let linked = r
                .reclaimed_into
                .iter()
                .any(|x| x.folder == new.folder && during(x.at_ms));
            let same_party = (new.agent.is_some() && root(new.agent) == root(r.agent.as_deref()))
                || (!new.folder.is_empty() && r.folder == new.folder);
            let sure = linked || exact;
            if !sure && !(same_party && (same_result || r.reclaimed_unix_ms.is_some_and(during))) {
                continue;
            }
            let Some((graft, reverts)) = known else {
                origin.unknown = true;
                continue;
            };
            if let Some(graft) = graft {
                match &origin.grafted_from {
                    Some(have) if same_graft(have, graft) => {}
                    None if sure => origin.grafted_from = Some(graft.clone()),
                    _ => origin.unknown = true,
                }
            }
            if let Some(of) = reverts {
                match origin.reverts {
                    Some(have) if have == of => {}
                    None if sure => origin.reverts = Some(of),
                    _ => origin.unknown = true,
                }
            }
        }
        if origin.unknown {
            origin.grafted_from = None;
            origin.reverts = None;
        }
        origin
    }
}
