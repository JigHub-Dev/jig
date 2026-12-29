//! The notices of a project (petition P16 §4.5, R4): what broke or could not enter after its author
//! was gone, who took it, and by when. A notice is derived from what the trunk and the approvals
//! already record; only who holds it and how it ended is written (`verify/notices.json`).
//!
//! `broken`: a change the verifier reverted (`R<revert @N>`). `conflict`: a change held for approval
//! that was approved and no longer joins (`C<approval>`). Outside `principal` the id ends in
//! `.<trunk>`. A change that could not be reverted opens an incident, not a notice (not done yet).

// lang:file
// lang:file
use jig_types::tr;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;

use jig_types::{ErrorCode, JigError, LinkKind, Responsible, TxId, trunk::PRINCIPAL};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::state::{self, clip};
use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// Only the author may take a notice this long.
const AUTHOR_MS: u64 = 30 * 60 * 1000;
/// A notice nobody closed is escalated after this long, and dropped after [`EXPIRES_MS`].
const ESCALATE_MS: u64 = 24 * 3600 * 1000;
const EXPIRES_MS: u64 = 7 * 24 * 3600 * 1000;
/// The longest a claim lasts without being renewed, in seconds.
const LEASE_MAX_S: u64 = 900;
/// The most of the output of the tests a notice carries.
const OUTPUT_BYTES: usize = 64 * 1024;
/// The most records searched for the change that reapplies a broken one.
const RECENT_RECORDS: u64 = 5000;
const BOOK: &str = "notices.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Claim {
    sub: String,
    agent: String,
    claimed_ms: u64,
    lease: String,
    until_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Closed {
    by: String,
    ms: u64,
    tx: Option<u64>,
    reason: Option<String>,
    dismissed: bool,
}

/// What is written of the notices of a trunk.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    claims: BTreeMap<String, Claim>,
    closed: BTreeMap<String, Closed>,
    /// The events already in the diary.
    announced: BTreeSet<String>,
    escalated: BTreeSet<String>,
    ended: BTreeSet<String>,
}

/// A notice as the record of the trunk gives it.
#[derive(Debug)]
struct Source {
    id: String,
    kind: &'static str,
    tx: Option<u64>,
    revert_tx: Option<u64>,
    agent: String,
    /// The person `agent` was signed for.
    person: Option<String>,
    /// Whether the trunk is a copy's, where every folder is one session's.
    in_copy: bool,
    responsible: Option<Responsible>,
    tests: Value,
    summary: String,
    output: String,
    created_ms: u64,
    /// How the trunk or the approval itself ended it.
    ended: Option<Closed>,
}

/// Who asks about a notice.
struct Asker {
    agent: Option<String>,
    sub: Option<String>,
    responsible: Option<Responsible>,
    admin: bool,
}

impl Asker {
    fn of(args: &Args<'_>) -> Result<Asker> {
        let agent = args.opt_str("agent")?.map(str::to_string);
        Ok(Asker {
            sub: crate::caller::of(args)
                .map(|c| c.id)
                .or_else(|| agent.clone()),
            agent,
            responsible: crate::caller::responsible_of(args)?,
            admin: args.flag("as_admin"),
        })
    }
}

impl Source {
    /// Whether `agent` is who made the change.
    fn is_of(&self, agent: &str) -> bool {
        crate::cuts::signed_by(&self.agent, self.person.as_deref(), agent, self.in_copy)
    }

    /// Whether `asker` may take it at `now`, leaving aside whether somebody else holds it.
    fn may_take(&self, asker: &Asker, now: u64) -> bool {
        if asker.admin || asker.agent.as_deref().is_some_and(|a| self.is_of(a)) {
            return true;
        }
        // After the author's turn, whoever answers for the same verified party.
        now >= self.created_ms + AUTHOR_MS
            && asker.agent.is_some()
            && asker
                .responsible
                .as_ref()
                .zip(self.responsible.as_ref())
                .is_some_and(|(a, b)| a.verified && b.verified && a.id == b.id)
    }
}

fn state_of(source: &Source, book: &Book, now: u64) -> &'static str {
    match book.closed.get(&source.id).or(source.ended.as_ref()) {
        Some(c) if c.dismissed => "dismissed",
        Some(_) => "done",
        None if now >= source.created_ms + EXPIRES_MS => "expired",
        None if book
            .claims
            .get(&source.id)
            .is_some_and(|c| c.until_ms > now) =>
        {
            "claimed"
        }
        None => "pending",
    }
}

fn is_open(state: &str) -> bool {
    matches!(state, "pending" | "claimed")
}

impl Project {
    fn notice_id(&self, letter: char, number: u64) -> String {
        if self.trunk() == PRINCIPAL {
            format!("{letter}{number}")
        } else {
            format!("{letter}{number}.{}", self.trunk())
        }
    }

    /// Every notice of the trunk, newest first.
    fn notice_sources(&self) -> Result<Vec<Source>> {
        let mut out = Vec::new();
        let reverts = self.revert_list()?;
        let tip = self.store.tip().0;
        let mut reapplied: HashMap<u64, (u64, u64, String)> = HashMap::new();
        if let Some(oldest) = reverts.iter().map(|(r, _)| *r).min() {
            let first = oldest.max(tip.saturating_sub(RECENT_RECORDS)).max(1);
            for record in self.store.records(first..=tip)? {
                for link in &record.dossier.links {
                    if link.kind == LinkKind::Reapplies {
                        reapplied.insert(
                            link.to.0,
                            (
                                record.id.0,
                                record.time_unix_ms,
                                record.author.agent.clone(),
                            ),
                        );
                    }
                }
            }
        }
        for (revert_tx, of) in reverts {
            let original = self.store.record(TxId(of))?;
            let revert = self.store.record(TxId(revert_tx))?;
            let report = self.verifier_report(revert_tx, of)?.unwrap_or(Value::Null);
            out.push(Source {
                id: self.notice_id('R', revert_tx),
                kind: "broken",
                tx: Some(of),
                revert_tx: Some(revert_tx),
                agent: original.author.agent,
                person: original.author.human,
                in_copy: self.replica().is_some(),
                responsible: original.author.responsible,
                tests: report.get("tests").cloned().unwrap_or_else(|| json!([])),
                summary: report["summary"]
                    .as_str()
                    .map_or_else(|| clip(&revert.motive, 240), str::to_string),
                output: clip(report["output_tail"].as_str().unwrap_or(""), OUTPUT_BYTES),
                created_ms: revert.time_unix_ms,
                ended: reapplied.get(&of).filter(|(tx, _, _)| *tx > revert_tx).map(
                    |(tx, ms, by)| Closed {
                        by: by.clone(),
                        ms: *ms,
                        tx: Some(*tx),
                        reason: None,
                        dismissed: false,
                    },
                ),
            });
        }
        for stuck in self.stuck_approvals() {
            // An approval keeps no `human`: a verified person answering for it signed it as theirs.
            let person = stuck
                .responsible
                .as_ref()
                .filter(|r| r.verified && r.kind == jig_types::ResponsibleKind::Person)
                .map(|_| crate::cuts::agent_root(&stuck.agent).to_string());
            out.push(Source {
                id: self.notice_id('C', stuck.number),
                kind: "conflict",
                tx: None,
                revert_tx: None,
                agent: stuck.agent,
                person,
                in_copy: self.replica().is_some(),
                responsible: stuck.responsible,
                tests: json!([]),
                summary: stuck.summary,
                output: clip(&stuck.output, OUTPUT_BYTES),
                created_ms: stuck.created_ms,
                ended: stuck.ended.map(|(ms, by, tx)| Closed {
                    by,
                    ms,
                    tx,
                    reason: None,
                    dismissed: tx.is_none(),
                }),
            });
        }
        out.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then(b.id.cmp(&a.id)));
        Ok(out)
    }

    fn notice_book(&self) -> Book {
        state::read_json(self.store.dir(), BOOK)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    fn save_notice_book(&self, book: &Book) -> Result<()> {
        state::write_json(self.store.dir(), BOOK, &serde_json::to_value(book)?, true)
    }

    fn notice_json(&self, s: &Source, book: &Book, asker: &Asker, now: u64) -> Value {
        let state = state_of(s, book, now);
        let claim = book
            .claims
            .get(&s.id)
            .filter(|_| state == "claimed" || state == "done" || state == "dismissed");
        // The lease never leaves the server except to whoever takes the notice.
        let closed = book
            .closed
            .get(&s.id)
            .or(s.ended.as_ref())
            .map(|c| json!({"by": c.by, "ms": c.ms, "tx": c.tx, "reason": c.reason}));
        json!({
            "id": s.id,
            "project": self.base_name(),
            "trunk": self.trunk(),
            "kind": s.kind,
            "tx": s.tx,
            "revert_tx": s.revert_tx,
            "author": {"sub": s.agent, "agent": s.agent, "responsible": s.responsible},
            "tests": s.tests,
            "summary": s.summary,
            "output": s.output,
            "created_ms": s.created_ms,
            "state": state,
            "claimed_by": claim.map(|c| json!({"sub": c.sub, "agent": c.agent})),
            "claimed_ms": claim.map(|c| c.claimed_ms),
            "lease_until_ms": claim.map(|c| c.until_ms),
            "author_until_ms": s.created_ms + AUTHOR_MS,
            "escalate_ms": s.created_ms + ESCALATE_MS,
            "expires_ms": s.created_ms + EXPIRES_MS,
            "escalated": is_open(state) && now >= s.created_ms + ESCALATE_MS,
            "can_claim": state == "pending" && s.may_take(asker, now),
            "closed": closed,
        })
    }

    /// Puts in the diary what happened to the notices since the last look: created, escalated, and
    /// closed by what entered.
    pub(crate) fn sweep_notices(&self, now: u64) -> Result<()> {
        let _turn = lock(&self.inbox);
        let sources = self.notice_sources()?;
        if sources.is_empty() {
            return Ok(());
        }
        let mut book = self.notice_book();
        let mut events = Vec::new();
        for s in &sources {
            let state = state_of(s, &book, now);
            let data = json!({"id": s.id, "tx": s.tx});
            if state == "expired" {
                continue;
            }
            if book.announced.insert(s.id.clone()) {
                events.push(("notice_created", data.clone()));
            }
            if is_open(state)
                && now >= s.created_ms + ESCALATE_MS
                && book.escalated.insert(s.id.clone())
            {
                events.push(("notice_escalated", data.clone()));
            }
            if !is_open(state) && book.ended.insert(s.id.clone()) {
                events.push(("notice_closed", data));
            }
        }
        if events.is_empty() {
            return Ok(());
        }
        self.save_notice_book(&book)?;
        for (kind, data) in events {
            self.emit(kind, data);
        }
        Ok(())
    }
}

impl Server {
    fn notice_trunks(&self, args: &Args<'_>) -> Result<Vec<std::sync::Arc<Project>>> {
        let name = args.str("project")?;
        let root = self.project(name)?;
        match args.opt_str("trunk")?.filter(|t| !t.is_empty()) {
            Some(t) => Ok(vec![self.trunk_project(name, t)?]),
            None => Ok(root
                .family
                .names()
                .iter()
                .filter_map(|t| root.family.get(t))
                .collect()),
        }
    }

    /// The open notices whose author is `agent`: what `presence` hands back to it.
    pub(crate) fn author_notices(&self, project: &Project, agent: &str) -> Result<Vec<Value>> {
        let now = now_ms();
        project.sweep_notices(now)?;
        let book = project.notice_book();
        let asker = Asker {
            agent: Some(agent.to_string()),
            sub: Some(agent.to_string()),
            responsible: None,
            admin: false,
        };
        Ok(project
            .notice_sources()?
            .iter()
            .filter(|s| s.is_of(agent) && is_open(state_of(s, &book, now)))
            .take(20)
            .map(|s| project.notice_json(s, &book, &asker, now))
            .collect())
    }

    /// `notices(project, trunk?, state?, mine?, after?, limit?)`.
    pub(crate) fn notices_op(&self, args: &Args<'_>) -> Result<Value> {
        let wanted = args.opt_str("state")?.unwrap_or("open");
        if !matches!(wanted, "open" | "closed" | "all") {
            return Err(JigError::invalid(
                tr!(es: "'state' es open, closed o all", en: "'state' is open, closed or all"),
            ));
        }
        let limit = args.0["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let mine = args.flag("mine");
        let asker = Asker::of(args)?;
        let now = now_ms();
        let mut all: Vec<(u64, String, Value)> = Vec::new();
        for project in self.notice_trunks(args)? {
            project.sweep_notices(now)?;
            let book = project.notice_book();
            for s in project.notice_sources()? {
                let open = is_open(state_of(&s, &book, now));
                if (wanted == "open" && !open) || (wanted == "closed" && open) {
                    continue;
                }
                let notice = project.notice_json(&s, &book, &asker, now);
                if mine && notice["can_claim"] != true {
                    continue;
                }
                all.push((s.created_ms, s.id, notice));
            }
        }
        all.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let start = match args.opt_str("after")? {
            None => 0,
            Some(after) => all
                .iter()
                .position(|(_, id, _)| id == after)
                .map_or(all.len(), |i| i + 1),
        };
        let more = all.len() > start + limit;
        let page: Vec<Value> = all
            .iter()
            .skip(start)
            .take(limit)
            .map(|(_, _, n)| n.clone())
            .collect();
        let next = more.then(|| page.last().map(|n| n["id"].clone())).flatten();
        Ok(json!({"project": args.str("project")?, "now_ms": now, "notices": page, "next": next}))
    }

    /// The trunk and the notice `id` names.
    fn notice_at(&self, args: &Args<'_>) -> Result<(std::sync::Arc<Project>, String)> {
        let name = args.str("project")?;
        let id = args.str("id")?.to_string();
        let trunk = id.split_once('.').map_or(PRINCIPAL, |(_, t)| t);
        Ok((self.trunk_project(name, trunk)?, id))
    }

    /// `notice_claim(project, id, lease?, lease_s?)`: takes a notice, or renews the claim.
    pub(crate) fn notice_claim(&self, args: &Args<'_>) -> Result<Value> {
        let (project, id) = self.notice_at(args)?;
        let asker = Asker::of(args)?;
        let agent = asker
            .agent
            .clone()
            .ok_or_else(|| JigError::invalid(tr!(es: "falta 'agent'", en: "'agent' is missing")))?;
        let lease_s = args.0["lease_s"]
            .as_u64()
            .unwrap_or(LEASE_MAX_S)
            .clamp(1, LEASE_MAX_S);
        let held = args.opt_str("lease")?;
        let now = now_ms();
        project.sweep_notices(now)?;
        let _turn = lock(&project.inbox);
        let source = project.open_notice(&id, now)?;
        let mut book = project.notice_book();
        let current = book.claims.get(&id).filter(|c| c.until_ms > now).cloned();
        let lease = match (held, current) {
            (Some(token), Some(c)) if c.lease == token => c,
            (Some(_), _) => return Err(lease_lost()),
            (None, Some(c)) => {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "el aviso {id} ya lo tiene {}", en: "notice {id} is already taken by {}", c.agent),
                )
                .with_details(json!({
                    "reason": "claimed",
                    "claimed_by": {"sub": c.sub, "agent": c.agent},
                    "lease_until_ms": c.until_ms,
                })));
            }
            (None, None) => {
                if !source.may_take(&asker, now) {
                    let until = source.created_ms + AUTHOR_MS;
                    return Err(JigError::new(
                        ErrorCode::Forbidden,
                        tr!(es: "el aviso {id} no es tuyo: es de {}", en: "notice {id} is not yours: it belongs to {}", source.agent),
                    )
                    .with_details(json!({"reason": "not_yours", "author_until_ms": until})));
                }
                let random = std::collections::hash_map::RandomState::new().hash_one((&id, now));
                let again = std::collections::hash_map::RandomState::new().hash_one((&agent, now));
                Claim {
                    sub: asker.sub.clone().unwrap_or_else(|| agent.clone()),
                    agent: agent.clone(),
                    claimed_ms: now,
                    lease: format!("N-{random:016x}{again:016x}"),
                    until_ms: now,
                }
            }
        };
        let lease = Claim {
            until_ms: now + lease_s * 1000,
            ..lease
        };
        let fresh = held.is_none();
        book.claims.insert(id.clone(), lease.clone());
        project.save_notice_book(&book)?;
        if fresh {
            project.emit(
                "notice_claimed",
                json!({"id": id, "tx": source.tx, "claimed_by": {"sub": lease.sub, "agent": lease.agent}}),
            );
        }
        Ok(json!({
            "notice": project.notice_json(&source, &book, &asker, now),
            "lease": lease.lease,
        }))
    }

    /// `notice_close(project, id, lease, tx? | dismissed: true, reason)`.
    pub(crate) fn notice_close(&self, args: &Args<'_>) -> Result<Value> {
        let (project, id) = self.notice_at(args)?;
        let asker = Asker::of(args)?;
        let token = args.str("lease")?;
        let dismissed = args.flag("dismissed");
        let reason = args
            .opt_str("reason")?
            .map(str::trim)
            .filter(|r| !r.is_empty());
        let tx = args.0.get("tx").and_then(|v| match v {
            Value::String(s) => s.trim_start_matches('@').parse().ok(),
            v => v.as_u64(),
        });
        if dismissed == tx.is_some() || (dismissed && reason.is_none()) {
            return Err(JigError::invalid(
                tr!(es: "cierra con tx: @N (el cambio que lo arregla) o con dismissed: true y reason", en: "close with tx: @N (the change that fixes it) or with dismissed: true and reason"),
            ));
        }
        if tx.is_some_and(|t| t == 0 || t > project.store.tip().0) {
            return Err(JigError::not_found(
                tr!(es: "ese @N no existe en el tronco", en: "that @N does not exist on the trunk"),
            ));
        }
        let now = now_ms();
        project.sweep_notices(now)?;
        let _turn = lock(&project.inbox);
        let source = project.open_notice(&id, now)?;
        let mut book = project.notice_book();
        let Some(claim) = book
            .claims
            .get(&id)
            .filter(|c| c.lease == token && c.until_ms > now)
        else {
            return Err(lease_lost());
        };
        let closed = Closed {
            by: claim.agent.clone(),
            ms: now,
            tx,
            reason: reason.map(str::to_string),
            dismissed,
        };
        book.closed.insert(id.clone(), closed);
        book.ended.insert(id.clone());
        project.save_notice_book(&book)?;
        project.emit("notice_closed", json!({"id": id, "tx": source.tx}));
        Ok(json!({"notice": project.notice_json(&source, &book, &asker, now)}))
    }

    /// Looks at the notices of every trunk, at most once every few seconds: the events do not wait
    /// for somebody to ask.
    pub(crate) fn sweep_inboxes_if_due(&self) {
        {
            let mut last = lock(&self.last_sweep);
            if last.elapsed() < std::time::Duration::from_secs(10) {
                return;
            }
            *last = std::time::Instant::now();
        }
        let now = now_ms();
        for project in self.opened_instances() {
            project.sweep_presence(now);
            if let Err(e) = project.sweep_notices(now) {
                self.log_event(json!({"event": "notice_sweep_failed", "project": project.name, "message": e.message}));
            }
        }
    }
}

impl Project {
    /// The notice `id`, which must still be open.
    fn open_notice(&self, id: &str, now: u64) -> Result<Source> {
        let source = self
            .notice_sources()?
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| {
                JigError::not_found(tr!(es: "no hay un aviso {id}", en: "there is no notice {id}"))
            })?;
        let state = state_of(&source, &self.notice_book(), now);
        if !is_open(state) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el aviso {id} ya está {state}", en: "notice {id} is already {state}"),
            )
            .with_details(json!({"reason": "notice_closed", "state": state})));
        }
        Ok(source)
    }
}

fn lease_lost() -> JigError {
    JigError::new(ErrorCode::Gone, tr!(es: "el arrendamiento de este aviso ya no vale", en: "the lease on this notice is no longer valid"))
        .with_details(json!({"reason": "lease_lost"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Source {
        Source {
            id: "R7".into(),
            kind: "broken",
            tx: Some(6),
            revert_tx: Some(7),
            agent: "ana".into(),
            person: None,
            in_copy: false,
            responsible: Some(Responsible {
                kind: jig_types::ResponsibleKind::Org,
                id: "acme".into(),
                display: None,
                verified: true,
            }),
            tests: json!([]),
            summary: String::new(),
            output: String::new(),
            created_ms: 1000,
            ended: None,
        }
    }

    #[test]
    fn an_approved_change_that_clashes_is_a_notice_that_one_takes_and_closes() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        std::fs::write(
            src.path().join("jig.toml"),
            "[[approval.zones]]\nname = \"a\"\npaths = [\"a.txt\"]\n",
        )
        .unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let call = |op: &str, args: Value| {
            let line = json!({"id": "", "op": op, "args": args}).to_string();
            server.handle_line(line.as_bytes())
        };
        let ok = |op: &str, args: Value| {
            let reply = call(op, args);
            assert_eq!(reply["ok"], true, "{reply}");
            reply["result"].clone()
        };
        ok("import", json!({"project": "demo", "dir": src.path()}));
        let hold = |agent: &str| {
            let started = ok(
                "start",
                json!({"project": "demo", "task": agent, "agent": agent}),
            );
            let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
            std::fs::write(path.join("a.txt"), format!("de {agent}\n")).unwrap();
            let args = json!({"folder": started["folder"], "motive": agent, "agent": agent});
            ok("land", args)["approval"].clone()
        };
        let (first, second) = (hold("eva"), hold("ana"));
        for id in [first, second] {
            ok(
                "approve",
                json!({"project": "demo", "id": id, "by": "jefa", "human": "jefa"}),
            );
        }
        let list = ok("notices", json!({"project": "demo", "agent": "bea"}));
        let notice = &list["notices"][0];
        assert_eq!(notice["kind"], "conflict", "{list}");
        assert_eq!(notice["author"]["agent"], "ana");
        assert_eq!(notice["can_claim"], false);
        let id = notice["id"].clone();
        let claim = |agent: &str| {
            call(
                "notice_claim",
                json!({"project": "demo", "id": id, "agent": agent}),
            )
        };
        assert_eq!(claim("bea")["error"]["details"]["reason"], "not_yours");
        let taken = claim("ana");
        assert_eq!(taken["result"]["notice"]["state"], "claimed", "{taken}");
        assert_eq!(claim("ana")["error"]["details"]["reason"], "claimed");
        let list = ok("notices", json!({"project": "demo"}));
        assert!(!list.to_string().contains("lease\":"), "{list}");
        let close = |lease: &Value| {
            call(
                "notice_close",
                json!({"project": "demo", "id": id, "lease": lease, "dismissed": true, "reason": "ya no hace falta", "agent": "ana"}),
            )
        };
        assert_eq!(close(&json!("otro"))["error"]["code"], "Gone");
        let done = close(&taken["result"]["lease"]);
        assert_eq!(done["result"]["notice"]["state"], "dismissed", "{done}");
        assert_eq!(claim("ana")["error"]["details"]["reason"], "notice_closed");
        let events = ok("events", json!({"project": "demo", "after": 0})).to_string();
        for kind in ["notice_created", "notice_claimed", "notice_closed"] {
            assert!(events.contains(kind), "{kind}: {events}");
        }
    }

    #[test]
    fn the_author_goes_first_and_the_deadlines_move_the_state() {
        let s = source();
        let other = Asker {
            agent: Some("bea".into()),
            sub: None,
            responsible: s.responsible.clone(),
            admin: false,
        };
        let author = Asker {
            agent: Some("ana".into()),
            sub: None,
            responsible: None,
            admin: false,
        };
        assert!(s.may_take(&author, 1001));
        assert!(!s.may_take(&other, 1000 + AUTHOR_MS - 1));
        assert!(s.may_take(&other, 1000 + AUTHOR_MS));
        let declared = Asker {
            responsible: s.responsible.clone().map(|r| Responsible {
                verified: false,
                ..r
            }),
            ..other
        };
        assert!(!s.may_take(&declared, 1000 + AUTHOR_MS));
        let mut book = Book::default();
        assert_eq!(state_of(&s, &book, 1001), "pending");
        book.claims.insert(
            "R7".into(),
            Claim {
                sub: "ana".into(),
                agent: "ana".into(),
                claimed_ms: 1001,
                lease: "l".into(),
                until_ms: 2000,
            },
        );
        assert_eq!(state_of(&s, &book, 1999), "claimed");
        assert_eq!(state_of(&s, &book, 2000), "pending");
        assert_eq!(state_of(&s, &book, 1000 + EXPIRES_MS), "expired");
    }
}
