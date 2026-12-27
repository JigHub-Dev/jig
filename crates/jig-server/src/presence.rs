//! Who touches what (petition P16 §4.3, R3): one row per agent and trunk, with no content, kept in
//! memory and gone when it expires. An agent announces itself with `presence`; the one that hangs
//! from another says goodbye with `child_finished` in the diary of events.

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet};

use jig_types::{Author, Hash, JigError, Responsible, TxId};
use serde::Serialize;
use serde_json::{Value, json};

use crate::events::cut;
use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// The most bytes of each text of a row.
const TEXT_CAP: usize = 2048;
/// The most paths a row lists; the rest is only counted.
const PATHS_CAP: usize = 200;
/// The life of a row, in seconds: what `ttl_s` admits and what it is without one.
const TTL_MIN_S: u64 = 60;
const TTL_MAX_S: u64 = 900;
/// The most records searched for what an agent entered.
const RECENT_RECORDS: u64 = 2000;

/// The fixed fields of a row, the same in `folders` and in `board`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Row {
    pub id: String,
    pub agent: String,
    pub agent_parent: Option<String>,
    pub parent: Option<String>,
    pub session: Option<String>,
    pub subtask: Option<String>,
    pub task: String,
    pub model: Option<String>,
    pub human: Option<String>,
    pub responsible: Option<Responsible>,
    pub base: u64,
    pub paths: Vec<String>,
    pub omitted_paths: usize,
    pub since_ms: u64,
    pub seen_ms: u64,
    pub expires_ms: u64,
}

/// The rows of one trunk, by agent.
pub(crate) type Registry = BTreeMap<String, Row>;

/// The id of an agent's row: the same for as long as it works on the trunk, also after a restart.
fn row_id(project: &str, agent: &str) -> String {
    let hex = Hash::of(json!([project, agent]).to_string().as_bytes()).to_hex();
    format!("P-{}", &hex[..12])
}

impl Project {
    /// What `child_finished` says of a row that ends at `now`; `unlanded` is `None` when it expired.
    fn row_finished(&self, row: &Row, unlanded: Option<u64>, now: u64) -> Value {
        let tip = self.store.tip().0;
        let first = tip.saturating_sub(RECENT_RECORDS).max(1);
        let in_copy = self.replica().is_some();
        let mine =
            |a: &Author| crate::cuts::signed_by(&a.agent, a.human.as_deref(), &row.agent, in_copy);
        let entered: Vec<u64> = if tip == 0 {
            Vec::new()
        } else {
            self.store
                .records(first..=tip)
                .unwrap_or_default()
                .iter()
                .filter(|r| mine(&r.author) && r.time_unix_ms >= row.since_ms)
                .map(|r| r.id.0)
                .collect()
        };
        json!({
            "id": row.id, "agent": row.agent, "agent_parent": row.agent_parent,
            "parent": row.parent, "session": row.session, "subtask": row.subtask,
            "task": row.task, "since_ms": row.since_ms, "finished_ms": now,
            "duration_ms": now.saturating_sub(row.since_ms), "entered": entered,
            "unlanded": unlanded, "expired": unlanded.is_none(),
        })
    }

    /// Drops the rows that expired by `now`; a child that never said goodbye is announced.
    pub(crate) fn sweep_presence(&self, now: u64) {
        let gone: Vec<Row> = {
            let mut rows = lock(&self.presence);
            let expired: Vec<String> = rows
                .values()
                .filter(|r| r.expires_ms <= now)
                .map(|r| r.agent.clone())
                .collect();
            expired.iter().filter_map(|a| rows.remove(a)).collect()
        };
        for row in gone.iter().filter(|r| r.parent.is_some()) {
            let data = self.row_finished(row, None, now);
            self.emit("child_finished", data);
        }
    }

    /// The live rows, oldest first.
    pub(crate) fn presence_rows(&self) -> Vec<Row> {
        self.sweep_presence(now_ms());
        let mut rows: Vec<Row> = lock(&self.presence).values().cloned().collect();
        rows.sort_by(|a, b| a.since_ms.cmp(&b.since_ms).then(a.agent.cmp(&b.agent)));
        rows
    }
}

/// A `@N` given as a number or as text.
fn tx_of(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().trim_start_matches('@').parse().ok(),
        _ => None,
    }
}

impl Server {
    /// `presence(project, agent, task, base, paths?, session?, parent?, subtask?, model?, human?,
    /// since_ms?, ttl_s?, end?)`.
    pub(crate) fn presence_op(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let agent = args.str("agent")?.trim().to_string();
        if agent.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "'agent' no puede estar vacío", en: "'agent' cannot be empty").get(),
            ));
        }
        let now = now_ms();
        project.sweep_presence(now);
        let id = row_id(&project.name, &agent);
        if let Some(end) = args.0.get("end").filter(|e| !e.is_null()) {
            let unlanded = end["unlanded"].as_u64().ok_or_else(|| {
                JigError::invalid(
                    msg!(es: "'end' es {unlanded: <entero>}", en: "'end' is {unlanded: <integer>}")
                        .get(),
                )
            })?;
            let row = lock(&project.presence).remove(&agent);
            if let Some(row) = row.filter(|r| r.parent.is_some()) {
                let data = project.row_finished(&row, Some(unlanded), now);
                project.emit("child_finished", data);
            }
            return Ok(json!({
                "id": id,
                "overlaps": [],
                "notices": self.author_notices(&project, &agent)?,
            }));
        }
        let task = cut(args.str("task")?.trim().to_string(), TEXT_CAP);
        let base = tx_of(args.0.get("base")).ok_or_else(|| {
            JigError::invalid(
                msg!(
                    es: "'base' es el @N sobre el que se trabaja",
                    en: "'base' is the @N being worked on"
                )
                .get(),
            )
        })?;
        let ttl = match args.0.get("ttl_s").filter(|v| !v.is_null()) {
            None => TTL_MAX_S,
            Some(v) => v
                .as_u64()
                .filter(|n| (TTL_MIN_S..=TTL_MAX_S).contains(n))
                .ok_or_else(|| {
                    JigError::invalid(tr!(
                        es: "'ttl_s' va de {TTL_MIN_S} a {TTL_MAX_S}",
                        en: "'ttl_s' goes from {TTL_MIN_S} to {TTL_MAX_S}"))
                })?,
        };
        let mut paths: Vec<String> = args
            .0
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(|p| cut(p.to_string(), TEXT_CAP)))
            .collect();
        let omitted_paths = paths.len().saturating_sub(PATHS_CAP);
        paths.truncate(PATHS_CAP);
        let text = |key: &str| -> Result<Option<String>> {
            Ok(args
                .opt_str(key)?
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| cut(t.to_string(), TEXT_CAP)))
        };
        let responsible = crate::caller::responsible_of(args)?;
        let (parent, session, subtask) = (text("parent")?, text("session")?, text("subtask")?);
        let (model, human) = (text("model")?, text("human")?);
        let since = args.0.get("since_ms").and_then(Value::as_u64);
        let (row, born, overlaps) = {
            let mut rows = lock(&project.presence);
            let agent_parent = parent
                .as_ref()
                .and_then(|p| rows.values().find(|r| &r.id == p))
                .map(|r| r.agent.clone());
            let old = rows.get(&agent);
            let row = Row {
                id: id.clone(),
                agent: agent.clone(),
                agent_parent: agent_parent.or_else(|| old.and_then(|o| o.agent_parent.clone())),
                parent,
                session,
                subtask,
                task,
                model,
                human,
                responsible,
                base,
                paths,
                omitted_paths,
                since_ms: old.map_or_else(|| since.map_or(now, |s| s.min(now)), |o| o.since_ms),
                seen_ms: now,
                expires_ms: now + ttl * 1000,
            };
            let born = old.is_none() && row.parent.is_some();
            let mine: BTreeSet<String> = row.paths.iter().cloned().collect();
            let overlaps: Vec<Value> = rows
                .values()
                .filter(|o| o.agent != agent)
                .filter_map(|o| {
                    let shared: Vec<&str> = o
                        .paths
                        .iter()
                        .map(String::as_str)
                        .filter(|p| mine.contains(*p))
                        .collect();
                    (!shared.is_empty()).then(
                        || json!({"id": o.id, "agent": o.agent, "task": o.task, "paths": shared}),
                    )
                })
                .collect();
            rows.insert(agent.clone(), row.clone());
            (row, born, overlaps)
        };
        if born {
            project.emit(
                "child_started",
                json!({
                    "id": row.id, "agent": row.agent, "agent_parent": row.agent_parent,
                    "parent": row.parent, "session": row.session, "subtask": row.subtask,
                    "task": row.task, "started_ms": row.since_ms,
                }),
            );
        }
        // The tip is only there so that a client knows how far behind `base` is.
        let TxId(tip) = project.store.tip();
        Ok(json!({
            "id": id,
            "tip": tip,
            "overlaps": overlaps,
            "notices": self.author_notices(&project, &agent)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::server::Server;
    use crate::util::now_ms;

    #[test]
    fn a_row_has_its_fields_and_a_child_says_goodbye_with_what_it_entered() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let ok = |op: &str, args: Value| -> Value {
            let line = json!({"id": "", "op": op, "args": args}).to_string();
            let reply = server.handle_line(line.as_bytes());
            assert_eq!(reply["ok"], true, "{reply}");
            reply["result"].clone()
        };
        ok("import", json!({"project": "demo", "dir": src.path()}));
        let announce = |agent: &str, more: Value| {
            let mut args = json!({"project": "demo", "agent": agent, "task": "t", "base": "@1", "paths": ["a.txt"]});
            for (k, v) in more.as_object().unwrap() {
                args[k] = v.clone();
            }
            ok("presence", args)
        };
        let parent = announce("jefe", json!({"since_ms": 5}));
        let child = announce("hijo", json!({"parent": parent["id"], "ttl_s": 60}));
        assert_eq!(child["overlaps"][0]["agent"], "jefe", "{child}");
        let rows = ok("folders", json!({"project": "demo"}))["folders"].clone();
        assert_eq!(rows[0]["agent"], "jefe", "{rows}");
        assert_eq!(rows[0]["since_ms"], 5);
        assert_eq!(rows[1]["agent_parent"], "jefe", "{rows}");
        assert_eq!(rows[1]["omitted_paths"], 0);

        ok(
            "presence",
            json!({"project": "demo", "agent": "hijo", "end": {"unlanded": 2}}),
        );
        announce("otro", json!({"parent": parent["id"], "ttl_s": 60}));
        // The second child never says goodbye: it expires.
        let project = server.project("demo").unwrap();
        project.sweep_presence(now_ms() + 61_000);
        let events = ok("events", json!({"project": "demo", "after": 0})).to_string();
        assert!(events.contains("\"expired\":false"), "{events}");
        assert!(events.contains("\"expired\":true"), "{events}");
    }

    #[test]
    fn a_persons_session_finds_what_its_agent_entered_and_its_notice() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let ok = |op: &str, args: Value| -> Value {
            let line = json!({"id": "", "op": op, "args": args}).to_string();
            let reply = server.handle_line(line.as_bytes());
            assert_eq!(reply["ok"], true, "{reply}");
            reply["result"].clone()
        };
        ok("import", json!({"project": "demo", "dir": src.path()}));
        let row = json!({"project": "demo", "agent": "ana", "task": "t", "base": "@1",
                         "parent": "P-x", "since_ms": 0});
        ok("presence", row.clone());
        // As the network signs the land of an agent under a person's own session.
        let signed = json!({"project": "demo", "task": "t", "agent": "ana/x", "human": "ana"});
        let folder = ok("start", signed);
        let path = std::path::PathBuf::from(folder["path"].as_str().unwrap());
        std::fs::write(path.join("a.txt"), "dos\n").unwrap();
        let args = json!({"folder": folder["folder"], "motive": "m", "agent": "ana/x"});
        let tx = ok("land", args)["tx"].clone();
        ok(
            "revert",
            json!({"project": "demo", "tx": tx, "motive": "rompe"}),
        );
        let said = ok("presence", row);
        assert_eq!(said["notices"][0]["tx"], tx, "{said}");
        assert_eq!(said["notices"][0]["can_claim"], true, "{said}");
        let ended = json!({"project": "demo", "agent": "ana", "end": {"unlanded": 0}});
        ok("presence", ended);
        // `folders` also lists the folder this test works in: only a presence row has a `P-` id.
        let rows = ok("folders", json!({"project": "demo"}))["folders"].clone();
        let announced = |r: &Value| r["id"].as_str().is_some_and(|id| id.starts_with("P-"));
        assert!(!rows.as_array().unwrap().iter().any(announced), "{rows}");
        let events = ok("events", json!({"project": "demo", "after": 0}));
        let entered = format!("\"entered\":[{tx}]");
        assert!(events.to_string().contains(&entered), "{events}");
    }
}
