//! The zone board and the notices about zones other folders occupy (contract F3 §B).
//!
//! Everything here is read from the folder cards (their latest photo against their base) and the
//! trunk log; nothing scans a folder, locks anything or blocks anybody.

use std::collections::{BTreeMap, BTreeSet};

use jig_types::{Change, TxId};
use serde_json::{Value, json};

use crate::card::{FolderCard, FolderState};
use crate::config::ProjectConfig;
use crate::project::Project;
use crate::util::{Result, lock, now_ms};

/// How many paths of a folder the board lists.
const PATHS_CAP: usize = 30;
/// How many paths a notice lists.
const SAME_PATHS_CAP: usize = 8;

/// A busy folder and what its latest photo says it changes.
struct Occupant {
    card: FolderCard,
    paths: Vec<String>,
    idle_s: Option<u64>,
}

impl Occupant {
    fn zones(&self, cfg: &ProjectConfig) -> BTreeMap<String, Vec<&str>> {
        let mut zones: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for p in &self.paths {
            zones.entry(cfg.board.zone_of(p)).or_default().push(p);
        }
        zones
    }

    fn who(&self) -> Value {
        json!({
            "folder": self.card.id,
            "agent": self.card.agent,
            "responsible": self.card.responsible.as_ref().map(|r| &r.id),
            "task": self.card.task,
        })
    }
}

fn secs_since(then_ms: u64, now: u64) -> u64 {
    now.saturating_sub(then_ms) / 1000
}

impl Project {
    /// The busy folders (except `except`) with their drafts according to their latest photo.
    fn occupants(&self, except: Option<&str>, now: u64) -> Result<Vec<Occupant>> {
        let mut out = Vec::new();
        for card in self.list_cards()? {
            if card.state != FolderState::Busy || Some(card.id.as_str()) == except {
                continue;
            }
            let changes: Vec<Change> = self.card_draft(&card)?;
            let idle_s = card.photos.last().map(|p| secs_since(p.time, now));
            let paths = changes
                .iter()
                .map(|c| c.path.as_str().to_string())
                .collect();
            out.push(Occupant {
                card,
                paths,
                idle_s,
            });
        }
        Ok(out)
    }

    /// `board(project)`: who works where, which zones are hot and what the trunk changed lately.
    pub fn board(&self) -> Result<Value> {
        let mut board = self.board_inner()?;
        if let Some(folders) = board["folders"].as_array_mut() {
            folders.extend(self.presence_rows().iter().map(|r| json!(r)));
        }
        if let Ok(status) = self.resolver_status()
            && status["enabled"] == true
        {
            board["resolver"] = status;
        }
        // F4 and F5 in the same place (review): `@verde`, the incident, the latest reversions and the
        // changes waiting for a person, read from their own sources.
        if let Some(trunk) = self.trunk_view(None) {
            board["trunk"] = trunk;
        }
        let concerns = self.concerns_view(None, 10);
        if !concerns.is_empty() {
            board["concerns"] = Value::Array(concerns);
        }
        let open = self.list_approvals();
        board["approvals"] = json!({
            "pending": open.iter().filter(|a| a.state_name() == "pending").count(),
            "approved": open.iter().filter(|a| a.state_name() == "approved").count(),
            "blocked": open.iter().filter(|a| a.state_name() == "blocked").count(),
        });
        let reverts: Vec<Value> = self
            .revert_list()
            .unwrap_or_default()
            .iter()
            .rev()
            .take(3)
            .filter_map(|(r, of)| self.revert_summary(*r, *of).ok())
            .collect();
        if !reverts.is_empty() {
            board["reverts"] = Value::Array(reverts);
        }
        let repairs = self.ext.hooks.verify.repairs(self);
        if !repairs.is_empty() {
            board["repairs"] = Value::Array(repairs);
        }
        Ok(board)
    }

    fn board_inner(&self) -> Result<Value> {
        let now = now_ms();
        let (tip, cfg) = self.tip_with_config()?;
        let occupants = self.occupants(None, now)?;
        let mut folders = Vec::new();
        // Who is in each zone and with which files: the folders of this server, and whoever only
        // announced itself from another machine (`presence`).
        let mut by_zone: BTreeMap<String, Vec<(Value, Vec<String>)>> = BTreeMap::new();
        for row in self.presence_rows() {
            let mut zones: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for p in &row.paths {
                zones
                    .entry(cfg.board.zone_of(p))
                    .or_default()
                    .push(p.clone());
            }
            for (zone, files) in zones {
                let who = json!({
                    "folder": row.id,
                    "agent": row.agent,
                    "responsible": row.responsible.as_ref().map(|r| &r.id),
                    "task": row.task,
                });
                by_zone.entry(zone).or_default().push((who, files));
            }
        }
        for o in &occupants {
            let zones = o.zones(&cfg);
            let mut zone_list: Vec<(&String, usize)> =
                zones.iter().map(|(z, p)| (z, p.len())).collect();
            zone_list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            for (zone, files) in &zones {
                let files = files.iter().map(|f| f.to_string()).collect();
                by_zone
                    .entry(zone.clone())
                    .or_default()
                    .push((o.who(), files));
            }
            let listed: Vec<&str> = o.paths.iter().map(String::as_str).take(PATHS_CAP).collect();
            folders.push(json!({
                "folder": o.card.id,
                "agent": o.card.agent,
                "responsible": o.card.responsible.as_ref().map(|r| &r.id),
                "task": o.card.task,
                "base_tx": o.card.base_tx,
                "behind": tip.0.saturating_sub(o.card.base_tx),
                "age_s": o.card.task_started_ms.map(|t| secs_since(t, now)),
                "idle_s": o.idle_s,
                "files": o.paths.len(),
                "paths": listed,
                "paths_more": o.paths.len().saturating_sub(PATHS_CAP),
                "zones": zone_list.iter().map(|(z, n)| json!({"zone": z, "files": n})).collect::<Vec<_>>(),
            }));
        }
        let mut hot = Vec::new();
        for (zone, members) in &by_zone {
            if members.len() < cfg.board.hot_threshold() {
                continue;
            }
            let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
            for p in members.iter().flat_map(|(_, files)| files) {
                *seen.entry(p).or_default() += 1;
            }
            let shared: Vec<&str> = seen
                .into_iter()
                .filter(|(_, n)| *n >= 2)
                .map(|(p, _)| p)
                .take(PATHS_CAP)
                .collect();
            hot.push(json!({
                "zone": zone,
                "folders": members.iter().map(|(who, files)| {
                    let mut w = who.clone();
                    w["files"] = json!(files.len());
                    w
                }).collect::<Vec<_>>(),
                "shared_paths": shared,
            }));
        }
        hot.sort_by(|a, b| {
            let n = |v: &Value| v["folders"].as_array().map_or(0, Vec::len);
            n(b).cmp(&n(a))
                .then(a["zone"].as_str().cmp(&b["zone"].as_str()))
        });
        Ok(json!({
            "project": self.name,
            "tip": tip.0,
            "now_ms": now,
            "folders": folders,
            "hot_zones": hot,
            "recent": self.recent_kept(tip, &cfg)?,
        }))
    }

    /// [`Project::recent_by_zone`], worked out once for each tip.
    fn recent_kept(&self, tip: TxId, cfg: &ProjectConfig) -> Result<Value> {
        if let Some((of, recent)) = &*lock(&self.recent)
            && *of == tip
        {
            return Ok(recent.clone());
        }
        let recent = self.recent_by_zone(tip, cfg)?;
        *lock(&self.recent) = Some((tip, recent.clone()));
        Ok(recent)
    }

    /// The latest trunk records grouped by zone, newest first.
    fn recent_by_zone(&self, tip: TxId, cfg: &ProjectConfig) -> Result<Value> {
        let take = cfg.board.recent() as u64;
        let first = (tip.0 + 1).saturating_sub(take).max(1);
        if tip.0 == 0 || first > tip.0 {
            return Ok(json!([]));
        }
        struct Seen {
            changes: u64,
            last_tx: u64,
            motive: String,
            agent: String,
        }
        let mut zones: BTreeMap<String, Seen> = BTreeMap::new();
        for record in self.store.records(first..=tip.0)? {
            let touched: BTreeSet<String> = record
                .changes
                .iter()
                .map(|c| cfg.board.zone_of(c.path.as_str()))
                .collect();
            for zone in touched {
                let seen = zones.entry(zone).or_insert(Seen {
                    changes: 0,
                    last_tx: 0,
                    motive: String::new(),
                    agent: String::new(),
                });
                seen.changes += 1;
                if record.id.0 >= seen.last_tx {
                    seen.last_tx = record.id.0;
                    seen.motive = record.motive.clone();
                    seen.agent = record.author.agent.clone();
                }
            }
        }
        let mut list: Vec<(String, Seen)> = zones.into_iter().collect();
        list.sort_by(|a, b| b.1.last_tx.cmp(&a.1.last_tx).then(a.0.cmp(&b.0)));
        Ok(Value::Array(
            list.into_iter()
                .map(|(zone, s)| {
                    json!({
                        "zone": zone,
                        "changes": s.changes,
                        "last_tx": s.last_tx,
                        "last_motive": s.motive,
                        "last_agent": s.agent,
                    })
                })
                .collect(),
        ))
    }

    /// For `start`: the zones other folders have changes in (a fact, never a lock).
    pub(crate) fn occupied_zones(&self, except: &str, cfg: &ProjectConfig) -> Result<Value> {
        let now = now_ms();
        let mut zones: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for o in self.occupants(Some(except), now)? {
            for (zone, paths) in o.zones(cfg) {
                let mut w = o.who();
                w["files"] = json!(paths.len());
                w["idle_s"] = json!(o.idle_s);
                zones.entry(zone).or_default().push(w);
            }
        }
        Ok(Value::Array(
            zones
                .into_iter()
                .map(|(zone, folders)| json!({"zone": zone, "folders": folders}))
                .collect(),
        ))
    }

    /// For `sync`, `status` and `test`: where the caller's draft touches a zone (or a path) another
    /// folder also changes, according to that folder's latest photo.
    pub(crate) fn overlap_notices(
        &self,
        mine_id: &str,
        cfg: &ProjectConfig,
        my_paths: &[String],
    ) -> Result<Value> {
        if my_paths.is_empty() {
            return Ok(json!([]));
        }
        let now = now_ms();
        let mut mine_by_zone: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for p in my_paths {
            mine_by_zone
                .entry(cfg.board.zone_of(p))
                .or_default()
                .push(p);
        }
        let others = self.occupants(Some(mine_id), now)?;
        let mut out = Vec::new();
        for (zone, mine) in &mine_by_zone {
            let mut who = Vec::new();
            for o in &others {
                let theirs: Vec<&str> = o
                    .paths
                    .iter()
                    .map(String::as_str)
                    .filter(|p| cfg.board.zone_of(p) == *zone)
                    .collect();
                if theirs.is_empty() {
                    continue;
                }
                let same: Vec<&str> = theirs
                    .iter()
                    .copied()
                    .filter(|p| mine.contains(p))
                    .take(SAME_PATHS_CAP)
                    .collect();
                let mut w = o.who();
                w["files"] = json!(theirs.len());
                w["same_paths"] = json!(same);
                w["idle_s"] = json!(o.idle_s);
                who.push(w);
            }
            if !who.is_empty() {
                out.push(json!({"zone": zone, "mine": mine.len(), "others": who}));
            }
        }
        Ok(Value::Array(out))
    }
}
