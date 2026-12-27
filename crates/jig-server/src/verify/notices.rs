//! Reversions as the agents see them: notices, `show` and `log` annotations (contract F4 §3.1).

use std::collections::{BTreeMap, HashSet};

use jig_types::{TxId, TxKind};
use serde_json::{Value, json};

use super::state::{self, clip};
use crate::project::Project;
use crate::util::{Result, lock};

/// The longest original motive repeated in a notice.
const MOTIVE_BYTES: usize = 200;

impl Project {
    /// Every `(revert tx, reverted tx)` pair of the trunk log, in order. The log is scanned once and
    /// afterwards only what was appended.
    pub(crate) fn revert_list(&self) -> Result<Vec<(u64, u64)>> {
        let mut index = lock(&self.ext.verify.reverts);
        let tip = self.store.tip().0;
        if index.scanned_to < tip {
            for record in self.store.records_touched(index.scanned_to + 1..=tip)? {
                if let TxKind::Revert { of } = record.kind {
                    index.list.push((record.id.0, of.0));
                }
            }
            index.scanned_to = tip;
        }
        Ok(index.list.clone())
    }

    /// The pairs of [`Project::revert_list`] that still hold: a revert that was itself reverted
    /// undoes nothing, so what it had undone is back. The changes not in force are the `of` of these.
    pub(crate) fn reverts_in_force(&self) -> Result<Vec<(u64, u64)>> {
        let mut undone = HashSet::new();
        let mut list = self.revert_list()?;
        list.reverse();
        // Whatever reverts a revert is later than it: seen first.
        list.retain(|(revert, of)| {
            !undone.contains(revert) && {
                undone.insert(*of);
                true
            }
        });
        list.reverse();
        Ok(list)
    }

    /// The change that last put the content of `tx`, which is in force, into the trunk: `tx` itself,
    /// or the revert of its revert.
    pub(crate) fn restored_at(&self, tx: u64) -> u64 {
        // Every revert of `tx`, of that revert and so on switches its content: the last one set it.
        let mut chain = HashSet::from([tx]);
        let mut latest = tx;
        for (revert, of) in self.revert_list().unwrap_or_default() {
            if chain.contains(&of) {
                chain.insert(revert);
                latest = latest.max(revert);
            }
        }
        latest
    }

    /// The stored report of the reversion of `of`, if it exists.
    pub(crate) fn revert_report(&self, of: u64) -> Option<Value> {
        state::read_json(self.store.dir(), &format!("reports/{of}.json"))
    }

    /// The report of the reversion the verifier entered as `revert_tx`, `None` when the record is not
    /// the verifier's. A report names its record (number and time): one left by an earlier or
    /// unfinished reversion of the same change belongs to no other.
    pub(crate) fn verifier_report(&self, revert_tx: u64, of: u64) -> Result<Option<Value>> {
        let record = self.store.record(TxId(revert_tx))?;
        if !record.by_verifier {
            return Ok(None);
        }
        Ok(self.revert_report(of).filter(|r| {
            r["revert"].as_u64() == Some(revert_tx)
                && r["time_ms"].as_u64() == Some(record.time_unix_ms)
        }))
    }

    /// One reversion as a notice or a panel line.
    pub(crate) fn revert_summary(&self, revert_tx: u64, of: u64) -> Result<Value> {
        let report = self.verifier_report(revert_tx, of)?;
        let original = self.store.record(TxId(of))?;
        let tests = report
            .as_ref()
            .and_then(|r| r["tests"].as_array().cloned())
            .unwrap_or_default();
        let revert = self.store.record(TxId(revert_tx))?;
        let summary = report
            .as_ref()
            .and_then(|r| r["summary"].as_str().map(str::to_string))
            .unwrap_or_else(|| clip(&revert.motive, 240));
        let time_ms = revert.time_unix_ms;
        Ok(json!({
            "kind": "reverted",
            "tx": of,
            "revert_tx": revert_tx,
            "by_verifier": self.store.record(TxId(revert_tx))?.by_verifier,
            "agent": original.author.agent,
            "folder": original.folder,
            "motive": clip(&original.motive, MOTIVE_BYTES),
            "test": tests.first(),
            "tests": tests,
            "summary": summary,
            "time_ms": time_ms,
            "report": format!("jig show @{revert_tx}"),
            "recover": format!("jig reapply @{of}"),
            "repair": self.ext.hooks.verify.repair_of(self, of),
        }))
    }

    /// The reversions of `agent`'s changes it has not been told about, once: the cursor moves after the
    /// list is built, and a crash in between repeats a notice instead of losing it.
    pub(crate) fn notices_for(&self, agent: &str) -> Result<Vec<Value>> {
        let _turn = lock(&self.ext.verify.cursor_lock);
        let list = self.revert_list()?;
        if list.is_empty() {
            return Ok(Vec::new());
        }
        let mut cursors: BTreeMap<String, u64> = state::read_json(self.store.dir(), "cursors.json")
            .and_then(|v| serde_json::from_value(v["agents"].clone()).ok())
            .unwrap_or_default();
        let seen = cursors.get(agent).copied().unwrap_or(0);
        // Everything up to the newest reversion of the snapshot is examined now.
        let newest = list.last().map_or(seen, |(r, _)| (*r).max(seen));
        let mut out = Vec::new();
        for (revert_tx, of) in list.into_iter().filter(|(r, _)| *r > seen) {
            let original = self.store.record(TxId(of))?;
            let by = &original.author;
            let in_copy = self.replica().is_some();
            if crate::cuts::signed_by(&by.agent, by.human.as_deref(), agent, in_copy) {
                out.push(self.revert_summary(revert_tx, of)?);
            }
        }
        if newest > seen {
            cursors.insert(agent.to_string(), newest);
            state::write_json(
                self.store.dir(),
                "cursors.json",
                &json!({"agents": cursors}),
                true,
            )?;
        }
        Ok(out)
    }
}
