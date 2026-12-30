//! `stats`: how often the changes of each agent, model, person or task end up reverted.
//!
//! Everything comes from what the server already keeps. Who made a change and with which model is in the trunk
//! log (`TxRecord::author`); a reversion is a record of kind `Revert { of }`; a `reapply` leaves a
//! `Reapplies` link in the card of the change that reapplied. The only thing the log does not say is which
//! change an incident blamed (the incident closes and its culprit is forgotten), so the verifier appends one
//! line per incident to `<project>/verify/culprits.jsonl` ([`note_culprit`]); the incident that is open now is
//! read from the verifier's state. Incidents from before that file existed are not counted.
//!
//! To answer fast, one light row per record is kept in memory ([`Index`]), filled from where it stopped the
//! last time. It is derived from the log: dropping it costs one pass to rebuild it, and the rows of a
//! project nobody asks about leave with the rest of the idle memory ([`release_unused`]).

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use jig_types::{JigError, LinkKind, TxKind};
use serde_json::{Value, json};

use crate::cuts::agent_root;
use crate::project::Project;
use crate::util::{Args, Result, lock, now_ms};

/// The longest `culprits.jsonl` kept; past it the older half goes.
const CULPRITS_MAX_BYTES: u64 = 256 * 1024;
/// The most rows `stats` returns for one dimension.
const GROUPS_CAP: usize = 200;
/// The most blocks `every` returns.
const BLOCKS_MAX: usize = 6;
/// Fewer changes than this in a window say nothing about its rate.
const MIN_SAMPLE: u64 = 3;
/// A difference of rates smaller than this is noise.
const FLAT: f64 = 0.02;
/// The longest task a row of `by=task` shows.
const TASK_CHARS: usize = 80;

/// `7d`, `36h`, `90m`, `45s`, `2w` or a plain number of seconds, in seconds.
pub(crate) fn parse_span_s(text: &str) -> Result<u64> {
    let t = text.trim();
    let bad = || {
        JigError::invalid(tr!(
        es: "{text:?}: usa 7d, 36h, 90m, 45s o 2w",
        en: "{text:?}: use 7d, 36h, 90m, 45s or 2w"))
    };
    let (digits, unit) = match t.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => t.split_at(i),
        None => (t, "s"),
    };
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return Err(bad()),
    };
    Ok(n.saturating_mul(mult))
}

/// Appends "this incident blamed `tx`" to the project's `verify/culprits.jsonl` (the verifier calls it when it
/// opens an incident). Best effort: a failure here never touches the verification.
pub(crate) fn note_culprit(store_dir: &Path, incident: u64, tx: u64, ms: u64) {
    use std::io::Write;
    let dir = store_dir.join("verify");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("culprits.jsonl");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > CULPRITS_MAX_BYTES)
        && let Ok(raw) = std::fs::read_to_string(&path)
    {
        let lines: Vec<&str> = raw.lines().collect();
        let keep = lines[lines.len() / 2..].join("\n");
        let text = format!("{keep}\n");
        let _ = jig_fs::write_atomic(&path, text.as_bytes(), jig_fs::WriteOptions::default());
    }
    let line = format!("{}\n", json!({"incident": incident, "tx": tx, "ms": ms}));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// The incidents and the change each one blamed, from `culprits.jsonl`.
fn read_culprits(store_dir: &Path) -> BTreeMap<u64, u64> {
    let mut out = BTreeMap::new();
    let Ok(raw) = std::fs::read_to_string(store_dir.join("verify").join("culprits.jsonl")) else {
        return out;
    };
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let (Some(i), Some(tx)) = (v["incident"].as_u64(), v["tx"].as_u64()) {
            out.insert(i, tx);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Land,
    Revert,
    Other,
}

/// What `stats` needs of one record.
#[derive(Debug)]
struct Row {
    id: u64,
    ms: u64,
    kind: Kind,
    /// For a reversion, the change it reverted.
    of: Option<u64>,
    agent: String,
    model: Option<String>,
    human: Option<String>,
    task: String,
    /// The changes this one reapplies.
    reapplies: Vec<u64>,
}

#[derive(Debug, Default)]
struct Index {
    /// `rows[i].id == i + 1`.
    rows: Vec<Row>,
    /// When `stats` last read them.
    used: Option<Instant>,
}

fn caches() -> &'static Mutex<HashMap<PathBuf, Index>> {
    static CACHES: OnceLock<Mutex<HashMap<PathBuf, Index>>> = OnceLock::new();
    CACHES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lets go of the rows of the trunk in `dir`: its log was rewritten.
pub(crate) fn forget(dir: &Path) {
    lock(caches()).remove(dir);
}

/// Lets go of the rows of the projects `stats` did not read in the last `after`. Whether any left.
pub(crate) fn release_unused(after: Duration) -> bool {
    let mut caches = lock(caches());
    let before = caches.len();
    caches.retain(|_, index| index.used.is_some_and(|used| used.elapsed() < after));
    let left = caches.len() < before;
    if left {
        caches.shrink_to_fit();
    }
    left
}

/// How many rows are kept, of all projects.
pub(crate) fn rows_held() -> u64 {
    lock(caches()).values().map(|i| i.rows.len() as u64).sum()
}

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    entered: u64,
    reverted: u64,
}

impl Counts {
    fn rate(&self) -> Option<f64> {
        (self.entered > 0).then(|| round4(self.reverted as f64 / self.entered as f64))
    }

    fn json(&self) -> Value {
        json!({"entered": self.entered, "reverted": self.reverted, "rate": self.rate()})
    }
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

#[derive(Debug, Default)]
struct Acc {
    total: Counts,
    incidents: u64,
    reapplied: u64,
    first_tx: u64,
    last_tx: u64,
    last_ms: u64,
    recent: Counts,
    previous: Counts,
    blocks: Vec<Counts>,
}

/// How a window is chosen.
#[derive(Clone, Copy)]
enum Windows {
    /// `recent` seconds against the `previous` seconds before them.
    Time {
        now: u64,
        recent: u64,
        previous: u64,
    },
    /// Blocks of this many changes, the newest first.
    Every(u64),
}

/// The dimensions `by` accepts.
const DIMENSIONS: [&str; 4] = ["agent", "model", "human", "task"];

fn key_of(row: &Row, by: &str, detail: bool) -> String {
    match by {
        "agent" if detail => row.agent.clone(),
        "agent" => agent_root(&row.agent).to_string(),
        "model" => row
            .model
            .clone()
            .unwrap_or_else(|| msg!(es: "(sin modelo)", en: "(no model)").es.into()),
        "human" => row
            .human
            .clone()
            .unwrap_or_else(|| msg!(es: "(sin humano)", en: "(no human)").es.into()),
        _ => {
            let t: String = row.task.chars().take(TASK_CHARS).collect();
            if t.is_empty() {
                msg!(es: "(sin tarea)", en: "(no task)").es.into()
            } else {
                t
            }
        }
    }
}

fn tx_num(args: &Args<'_>, key: &str) -> Result<Option<u64>> {
    match args.0.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| JigError::invalid(tr!(es: "'{key}' inválido", en: "invalid '{key}'"))),
        Some(Value::String(s)) => {
            s.trim()
                .trim_start_matches('@')
                .parse()
                .map(Some)
                .map_err(|_| {
                    JigError::invalid(tr!(
                es: "'{key}' inválido: {s}; usa un número @N",
                en: "invalid '{key}': {s}; use an @N number"))
                })
        }
        Some(_) => Err(JigError::invalid(
            tr!(es: "'{key}' inválido", en: "invalid '{key}'"),
        )),
    }
}

/// `since`: `@N`, a span (`30d`) or milliseconds since the epoch. Returns the lowest `(tx, ms)`.
fn since_floor(text: &str, now: u64) -> Result<(u64, u64)> {
    let t = text.trim();
    if let Some(n) = t.strip_prefix('@') {
        let tx = n.parse().map_err(|_| {
            JigError::invalid(tr!(
                es: "--since {t:?}: usa 30d, @N o milisegundos",
                en: "--since {t:?}: use 30d, @N or milliseconds"))
        })?;
        return Ok((tx, 0));
    }
    if t.len() >= 12
        && let Ok(ms) = t.parse::<u64>()
    {
        return Ok((0, ms));
    }
    Ok((0, now.saturating_sub(parse_span_s(t)?.saturating_mul(1000))))
}

impl Project {
    /// `stats`: reversion rate by agent and by model (see the module). Arguments: `from`, `to`, `since`,
    /// `by` (a list of `agent`, `model`, `human`, `task`, separated by commas; default `agent,model`),
    /// `detail` (agents by their whole `session/subagent` path), `agent`, `model`, `human`, `task` (filters),
    /// `recent` and `previous` (spans, default `7d` and `30d`), `every` (blocks of N changes instead) and `limit`.
    pub(crate) fn stats_op(&self, args: &Args<'_>) -> Result<Value> {
        let now = now_ms();
        let tip = self.store.tip().0;
        let (mut lo, hi) = (
            tx_num(args, "from")?.unwrap_or(1).max(1),
            tx_num(args, "to")?.unwrap_or(tip).min(tip),
        );
        let mut floor_ms = 0;
        if let Some(s) = args.opt_str("since")? {
            let (tx, ms) = since_floor(s, now)?;
            lo = lo.max(tx);
            floor_ms = ms;
        }
        let by: Vec<String> = args
            .opt_str("by")?
            .unwrap_or("agent,model")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if by.is_empty() || by.iter().any(|b| !DIMENSIONS.contains(&b.as_str())) {
            return Err(JigError::invalid(
                msg!(
                    es: "by: usa agent, model, human o task (puedes juntar varios con comas)",
                    en: "by: use agent, model, human or task (you can join several with commas)"
                )
                .get(),
            ));
        }
        let detail = args.flag("detail");
        let windows = match args.opt_u64("every")? {
            Some(0) => {
                return Err(JigError::invalid(
                    msg!(es: "every: tiene que ser 1 o más", en: "every: must be 1 or more").get(),
                ));
            }
            Some(n) => Windows::Every(n),
            None => Windows::Time {
                now,
                recent: args
                    .opt_str("recent")?
                    .map_or(Ok(7 * 86_400), parse_span_s)?,
                previous: args
                    .opt_str("previous")?
                    .map_or(Ok(30 * 86_400), parse_span_s)?,
            },
        };
        let limit = args
            .opt_u64("limit")?
            .unwrap_or(50)
            .clamp(1, GROUPS_CAP as u64) as usize;
        let f_agent = args.opt_str("agent")?;
        let f_model = args.opt_str("model")?;
        let f_human = args.opt_str("human")?;
        let f_task = args.opt_str("task")?.map(str::to_lowercase);

        // The incidents and the change each blamed, with the one that is open now.
        let mut culprits = read_culprits(self.store.dir());
        if let Some(open) = self.vstate(|s| s.incident.as_ref().map(|i| (i.id, i.responsible.tx))) {
            culprits.entry(open.0).or_insert(open.1);
        }
        let mut blamed: HashMap<u64, u64> = HashMap::new();
        for tx in culprits.values() {
            *blamed.entry(*tx).or_default() += 1;
        }

        let mut caches = lock(caches());
        let index = caches.entry(self.store.dir().to_path_buf()).or_default();
        index.used = Some(Instant::now());
        let have = index.rows.len() as u64;
        if have < tip {
            for r in self.store.records(have + 1..=tip)? {
                index.rows.push(Row {
                    id: r.id.0,
                    ms: r.time_unix_ms,
                    kind: match r.kind {
                        TxKind::Land => Kind::Land,
                        TxKind::Revert { .. } => Kind::Revert,
                        _ => Kind::Other,
                    },
                    of: match r.kind {
                        TxKind::Revert { of } => Some(of.0),
                        _ => None,
                    },
                    agent: r.author.agent.clone(),
                    model: r.author.model.clone(),
                    human: r.author.human.clone(),
                    task: r.task.clone(),
                    reapplies: r
                        .dossier
                        .links
                        .iter()
                        .filter(|l| l.kind == LinkKind::Reapplies)
                        .map(|l| l.to.0)
                        .collect(),
                });
            }
        }
        let rows = &index.rows;

        let mut reverted: HashSet<u64> = HashSet::new();
        let mut reapplied: HashSet<u64> = HashSet::new();
        for r in rows {
            if let (Kind::Revert, Some(of)) = (r.kind, r.of) {
                reverted.insert(of);
            }
            reapplied.extend(r.reapplies.iter().copied());
        }

        let selected: Vec<&Row> = rows
            .iter()
            .filter(|r| r.kind == Kind::Land && r.id >= lo && r.id <= hi && r.ms >= floor_ms)
            .filter(|r| f_agent.is_none_or(|a| r.agent == a || agent_root(&r.agent) == a))
            .filter(|r| f_model.is_none_or(|m| r.model.as_deref() == Some(m)))
            .filter(|r| f_human.is_none_or(|h| r.human.as_deref() == Some(h)))
            .filter(|r| {
                f_task
                    .as_deref()
                    .is_none_or(|t| r.task.to_lowercase().contains(t))
            })
            .collect();

        // For `every`: the block each selected change falls in, counting from the newest.
        let block_of = |pos: usize| -> Option<usize> {
            match windows {
                Windows::Every(n) => {
                    let b = ((selected.len() - 1 - pos) as u64 / n) as usize;
                    (b < BLOCKS_MAX).then_some(b)
                }
                Windows::Time { .. } => None,
            }
        };
        let blocks_n = match windows {
            Windows::Every(n) => {
                (selected.len() as u64).div_ceil(n).min(BLOCKS_MAX as u64) as usize
            }
            Windows::Time { .. } => 0,
        };

        let mut tables = serde_json::Map::new();
        for dim in &by {
            let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
            for (pos, r) in selected.iter().enumerate() {
                let acc = groups.entry(key_of(r, dim, detail)).or_default();
                let was_reverted = reverted.contains(&r.id);
                acc.total.entered += 1;
                acc.total.reverted += u64::from(was_reverted);
                acc.reapplied += u64::from(was_reverted && reapplied.contains(&r.id));
                acc.incidents += blamed.get(&r.id).copied().unwrap_or(0);
                if acc.first_tx == 0 || r.id < acc.first_tx {
                    acc.first_tx = r.id;
                }
                acc.last_tx = acc.last_tx.max(r.id);
                acc.last_ms = acc.last_ms.max(r.ms);
                if let Windows::Time {
                    now,
                    recent,
                    previous,
                } = windows
                {
                    let age = now.saturating_sub(r.ms) / 1000;
                    let slot = if age <= recent {
                        Some(&mut acc.recent)
                    } else if age <= recent.saturating_add(previous) {
                        Some(&mut acc.previous)
                    } else {
                        None
                    };
                    if let Some(c) = slot {
                        c.entered += 1;
                        c.reverted += u64::from(was_reverted);
                    }
                }
                if let Some(b) = block_of(pos) {
                    if acc.blocks.len() <= b {
                        acc.blocks.resize(b + 1, Counts::default());
                    }
                    acc.blocks[b].entered += 1;
                    acc.blocks[b].reverted += u64::from(was_reverted);
                }
            }
            let mut list: Vec<(String, Acc)> = groups.into_iter().collect();
            list.sort_by(|a, b| {
                b.1.total
                    .entered
                    .cmp(&a.1.total.entered)
                    .then(a.0.cmp(&b.0))
            });
            let shown = list.len().min(limit);
            let rows_json: Vec<Value> = list
                .iter()
                .take(limit)
                .map(|(key, a)| group_json(key, a, &windows, blocks_n))
                .collect();
            tables.insert(
                dim.clone(),
                json!({"groups": rows_json, "total_groups": list.len(), "shown": shown}),
            );
        }

        let mut total = Counts::default();
        let (mut incidents, mut reapplied_n) = (0u64, 0u64);
        for r in &selected {
            let was = reverted.contains(&r.id);
            total.entered += 1;
            total.reverted += u64::from(was);
            reapplied_n += u64::from(was && reapplied.contains(&r.id));
            incidents += blamed.get(&r.id).copied().unwrap_or(0);
        }
        let window = match windows {
            Windows::Time {
                now,
                recent,
                previous,
            } => json!({
                "mode": "time", "now_ms": now, "recent_s": recent, "previous_s": previous,
            }),
            Windows::Every(n) => {
                let blocks: Vec<Value> = (0..blocks_n)
                    .map(|b| {
                        let newest = selected.len() - b * n as usize;
                        let oldest = newest.saturating_sub(n as usize);
                        json!({
                            "block": b,
                            "from": selected[oldest].id,
                            "to": selected[newest - 1].id,
                        })
                    })
                    .collect();
                json!({"mode": "every", "every": n, "blocks": blocks})
            }
        };
        Ok(json!({
            "project": self.name,
            "tip": tip,
            "range": {"from": lo, "to": hi},
            "by": by,
            "detail": detail,
            "window": window,
            "totals": {
                "entered": total.entered,
                "reverted": total.reverted,
                "rate": total.rate(),
                "incidents": incidents,
                "reapplied": reapplied_n,
            },
            "incidents_known": culprits.len(),
            "tables": Value::Object(tables),
        }))
    }
}

fn group_json(key: &str, a: &Acc, windows: &Windows, blocks_n: usize) -> Value {
    let mut v = json!({
        "key": key,
        "entered": a.total.entered,
        "reverted": a.total.reverted,
        "rate": a.total.rate(),
        "incidents": a.incidents,
        "reapplied": a.reapplied,
        "first_tx": a.first_tx,
        "last_tx": a.last_tx,
        "last_ms": a.last_ms,
    });
    match windows {
        Windows::Time { .. } => {
            let trend = match (a.recent.rate(), a.previous.rate()) {
                (Some(r), Some(p))
                    if a.recent.entered >= MIN_SAMPLE && a.previous.entered >= MIN_SAMPLE =>
                {
                    let d = round4(r - p);
                    let label = if d > FLAT {
                        "up"
                    } else if d < -FLAT {
                        "down"
                    } else {
                        "flat"
                    };
                    json!({"delta": d, "direction": label})
                }
                _ => json!({"delta": null, "direction": "insufficient"}),
            };
            v["recent"] = a.recent.json();
            v["previous"] = a.previous.json();
            v["trend"] = trend;
        }
        Windows::Every(_) => {
            let series: Vec<Value> = (0..blocks_n)
                .map(|b| a.blocks.get(b).copied().unwrap_or_default().json())
                .collect();
            v["series"] = json!(series);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_parse_and_garbage_does_not() {
        assert_eq!(parse_span_s("7d").unwrap(), 7 * 86_400);
        assert_eq!(parse_span_s("36h").unwrap(), 36 * 3600);
        assert_eq!(parse_span_s("90m").unwrap(), 5400);
        assert_eq!(parse_span_s("2w").unwrap(), 2 * 604_800);
        assert_eq!(parse_span_s("45").unwrap(), 45);
        for bad in ["", "d", "7x", "-3d", "1.5h"] {
            assert!(parse_span_s(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn culprits_are_appended_read_back_and_rotated() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_culprits(dir.path()).is_empty());
        note_culprit(dir.path(), 1, 10, 5);
        note_culprit(dir.path(), 2, 20, 6);
        note_culprit(dir.path(), 2, 21, 7);
        let got = read_culprits(dir.path());
        assert_eq!(got.get(&1), Some(&10));
        assert_eq!(got.get(&2), Some(&21), "the last line for an incident wins");
        let path = dir.path().join("verify/culprits.jsonl");
        let big = "{\"incident\":9,\"tx\":9,\"ms\":9}\n".repeat(12_000);
        std::fs::write(&path, big).unwrap();
        note_culprit(dir.path(), 3, 30, 8);
        assert!(std::fs::metadata(&path).unwrap().len() < CULPRITS_MAX_BYTES);
        assert_eq!(read_culprits(dir.path()).get(&3), Some(&30));
    }

    #[test]
    fn a_since_is_a_span_a_change_or_a_time() {
        assert_eq!(since_floor("@12", 1_000).unwrap(), (12, 0));
        assert_eq!(
            since_floor("1700000000000", 1_000).unwrap(),
            (0, 1_700_000_000_000)
        );
        assert_eq!(
            since_floor("1d", 100_000_000).unwrap(),
            (0, 100_000_000 - 86_400_000)
        );
        assert!(since_floor("pronto", 1).is_err());
    }

    #[test]
    fn rates_and_trends_say_when_there_is_too_little_to_say() {
        let c = Counts {
            entered: 8,
            reverted: 2,
        };
        assert_eq!(c.rate(), Some(0.25));
        assert_eq!(Counts::default().rate(), None);
        let acc = Acc {
            total: Counts {
                entered: 12,
                reverted: 3,
            },
            recent: Counts {
                entered: 4,
                reverted: 2,
            },
            previous: Counts {
                entered: 8,
                reverted: 1,
            },
            ..Acc::default()
        };
        let w = Windows::Time {
            now: 0,
            recent: 1,
            previous: 1,
        };
        let v = group_json("a", &acc, &w, 0);
        assert_eq!(v["trend"]["direction"], "up");
        assert_eq!(v["recent"]["rate"], 0.5);
        let few = Acc {
            recent: Counts {
                entered: 1,
                reverted: 1,
            },
            previous: Counts {
                entered: 8,
                reverted: 1,
            },
            ..Acc::default()
        };
        assert_eq!(
            group_json("a", &few, &w, 0)["trend"]["direction"],
            "insufficient"
        );
    }
}
