//! Which Git commit is each `@N` (petition P4.7). The server's bare mirror (`<project dir>/git-mirror/<project>.git`)
//! is linear and deterministic: commit number `n` of `main` is `@n`, so the index `@N -> commit` is the
//! mirror itself, read in pages. `<project>.state.json` beside it remembers how far the mirror got and
//! when, so reading the state never exports anything: a change that entered after the last export is
//! `exported: false` with no commit, never an invented SHA.

use std::collections::BTreeMap;
use std::path::PathBuf;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{JigError, TxId};
use serde_json::{Value, json};

use crate::project::Project;
use crate::util::{Args, Result, now_ms};
use jig_git::{git, run_git};

/// The most entries `git_index` returns in one page.
const PAGE: u64 = 1000;

struct MirrorState {
    head: String,
    tx: u64,
    time_ms: u64,
}

impl Project {
    fn mirror_state_path(&self) -> PathBuf {
        self.mirrors().join(format!("{}.state.json", self.name))
    }

    /// Notes that the mirror now holds `@1..=tx` and ends at commit `head`.
    pub(crate) fn mirror_note(&self, head: &str, tx: u64) {
        let body = json!({"head": head, "tx": tx, "time_ms": now_ms()});
        let _ = write_atomic(
            &self.mirror_state_path(),
            body.to_string().as_bytes(),
            WriteOptions {
                mode: 0o600,
                durable: false,
            },
        );
    }

    fn mirror_state(&self) -> Option<MirrorState> {
        let v: Value =
            serde_json::from_slice(&std::fs::read(self.mirror_state_path()).ok()?).ok()?;
        // A mirror directory that is gone or rebuilt shorter than the note says is not to be trusted.
        if !self.mirror_dir().exists() {
            return None;
        }
        Some(MirrorState {
            head: v["head"].as_str()?.to_string(),
            tx: v["tx"].as_u64()?,
            time_ms: v["time_ms"].as_u64().unwrap_or(0),
        })
    }

    /// `git_mirror(project, sync?)`: where the server's Git mirror of the trunk is and how far it
    /// reaches. With `sync: true` it is first brought up to date (what `git-remote-jig` asks); without
    /// it nothing is exported and `lag` says how many changes are not in it yet.
    pub fn git_mirror(&self, sync: bool) -> Result<Value> {
        if sync {
            self.mirror_sync()?;
        }
        let tip = self.store.tip().0;
        let state = self.mirror_state();
        let up_to = state.as_ref().map_or(0, |s| s.tx);
        Ok(json!({
            "project": self.name,
            "path": state.as_ref().map(|_| self.mirror_dir()),
            "head_commit": state.as_ref().map(|s| s.head.as_str()),
            "exported_up_to": up_to,
            "tip": tip,
            "lag": tip.saturating_sub(up_to),
            "last_export_ms": state.as_ref().map(|s| s.time_ms),
            "branches": if state.is_some() { json!(["main"]) } else { json!([]) },
            "synced": sync,
        }))
    }

    /// The commits of `@from..=@to` (both within the mirror's reach `up_to`), as `(tx, sha)`.
    fn mirror_shas(&self, from: u64, to: u64, up_to: u64) -> Result<Vec<(u64, String)>> {
        if from == 0 || from > to || to > up_to {
            return Ok(Vec::new());
        }
        let mut cmd = git(Some(&self.mirror_dir()));
        cmd.args([
            "rev-list",
            "--first-parent",
            &format!("--skip={}", up_to - to),
            &format!("--max-count={}", to - from + 1),
            "refs/heads/main",
        ]);
        let out = run_git(cmd, "rev-list")?;
        Ok(out
            .lines()
            .enumerate()
            .map(|(i, sha)| (to - i as u64, sha.to_string()))
            .collect())
    }

    /// The SHAs `@tx` came from in the repository it was imported or pushed from: its own commit and,
    /// for a merge, the ones it brought in.
    fn origin_of(&self, tx: u64) -> (Option<String>, Vec<String>) {
        match self.store.record(TxId(tx)) {
            Ok(r) => match r.dossier.git {
                Some(g) => (Some(g.commit), g.merged),
                None => (r.dossier.snapshot_of, Vec::new()),
            },
            Err(_) => (None, Vec::new()),
        }
    }

    /// `git_index(project, origin)`: which `@N` holds each original SHA (whole or a prefix of at
    /// least 7 characters).
    fn origin_lookup(&self, wanted: &Value) -> Result<Value> {
        let list: Vec<&Value> = match wanted {
            Value::Array(items) => items.iter().collect(),
            one => vec![one],
        };
        if list.is_empty() || list.len() as u64 > PAGE {
            return Err(JigError::invalid(format!(
                "'origin' admite de 1 a {PAGE} SHA"
            )));
        }
        let shas = list
            .into_iter()
            .map(|v| {
                v.as_str()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| (7..=64).contains(&s.len()))
                    .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| {
                        JigError::invalid("'origin': cada SHA es de 7 a 64 cifras hexadecimales")
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let tip = self.store.tip().0;
        let mut known: BTreeMap<String, (u64, bool)> = BTreeMap::new();
        if tip > 0 {
            for n in 1..=tip {
                jig_git::check_stop()?;
                let record = self.store.record(TxId(n))?;
                let tx = record.id.0;
                let own = match &record.dossier.git {
                    Some(g) => {
                        for sha in &g.merged {
                            known.entry(sha.clone()).or_insert((tx, true));
                        }
                        Some(g.commit.clone())
                    }
                    None => record.dossier.snapshot_of.clone(),
                };
                if let Some(sha) = own {
                    known.entry(sha).or_insert((tx, false));
                }
            }
        }
        let mut matches = Vec::new();
        let mut missing = Vec::new();
        for sha in shas {
            let mut found = known
                .range(sha.clone()..)
                .take_while(|(full, _)| full.starts_with(&sha));
            match (found.next(), found.next()) {
                (Some((full, (tx, merged))), None) => matches.push(
                    json!({"origin": sha, "origin_commit": full, "tx": tx, "merged": merged}),
                ),
                (Some(_), Some(_)) => {
                    return Err(JigError::invalid(format!(
                        "'origin': {sha} es el comienzo de varios SHA; da más cifras"
                    )));
                }
                (None, _) => missing.push(sha),
            }
        }
        Ok(json!({"project": self.name, "tip": tip, "matches": matches, "missing": missing}))
    }

    /// `git_index(project, from, to?)`: `[{tx, commit, exported}]` for `@from..=@to`, at most 1000 per
    /// page (`more` and `next_from` continue). A change the mirror does not hold yet has
    /// `commit: null, exported: false`.
    pub(crate) fn git_index_op(&self, args: &Args<'_>) -> Result<Value> {
        if let Some(wanted) = args.0.get("origin").filter(|v| !v.is_null()) {
            return self.origin_lookup(wanted);
        }
        let tip = self.store.tip().0;
        let from = args.opt_u64("from")?.unwrap_or(1).max(1);
        let want_to = args.opt_u64("to")?.unwrap_or(tip).min(tip);
        let to = want_to.min(from.saturating_add(PAGE - 1));
        let up_to = self.mirror_state().map_or(0, |s| s.tx);
        let shas: std::collections::HashMap<u64, String> = self
            .mirror_shas(from, to.min(up_to), up_to)?
            .into_iter()
            .collect();
        let entries: Vec<Value> = (from..=to)
            .map(|tx| {
                let sha = shas.get(&tx);
                let (origin, merged) = self.origin_of(tx);
                let mut entry = json!({"tx": tx, "commit": sha, "exported": sha.is_some(), "origin_commit": origin});
                if !merged.is_empty() {
                    entry["origin_merged"] = json!(merged);
                }
                entry
            })
            .collect();
        Ok(json!({
            "project": self.name,
            "from": from,
            "to": to,
            "tip": tip,
            "exported_up_to": up_to,
            "entries": entries,
            "more": to < want_to,
            "next_from": if to < want_to { json!(to + 1) } else { Value::Null },
        }))
    }

    /// Fills `git_commit` (and `git_exported`) in the records of a `log` answer and in a `show`
    /// answer from the mirror, without exporting anything.
    pub(crate) fn annotate_git(&self, result: &mut Value) {
        let up_to = self.mirror_state().map_or(0, |s| s.tx);
        let txs: Vec<u64> = match result.get("records").and_then(Value::as_array) {
            Some(records) => records.iter().filter_map(|r| r["tx"].as_u64()).collect(),
            None => result["tx"].as_u64().into_iter().collect(),
        };
        let (Some(lo), Some(hi)) = (txs.iter().min().copied(), txs.iter().max().copied()) else {
            return;
        };
        let shas: std::collections::HashMap<u64, String> = self
            .mirror_shas(lo, hi.min(up_to), up_to)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let fill = |r: &mut Value| {
            let Some(tx) = r["tx"].as_u64() else { return };
            if let (Some(origin), merged) = self.origin_of(tx) {
                r["origin_commit"] = json!(origin);
                if !merged.is_empty() {
                    r["origin_merged"] = json!(merged);
                }
            }
            match shas.get(&tx) {
                Some(sha) => {
                    r["git_commit"] = json!(sha);
                    r["git_exported"] = json!(true);
                }
                None => r["git_exported"] = json!(false),
            }
        };
        if let Some(records) = result.get_mut("records").and_then(Value::as_array_mut) {
            records.iter_mut().for_each(fill);
        } else {
            fill(result);
        }
    }
}
