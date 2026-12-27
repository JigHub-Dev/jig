//! `GET /v1/events?all=1`: one stream of server-sent events for every project the token may read
//! (`docs/PROTOCOLO.md`, «Un flujo para todos los proyectos»).
//!
//! Every event of every diary carries a stamp that orders them all (see `events::stamp`), and the
//! stream sends them in that order. So the cursor is one number, `v3.<stamp in hex>`, whatever the
//! number of projects: everything up to it has been sent. What cannot be replayed from it is said
//! with a `reset` event.
//!
//! The stream reads when an append tells of news (`events::news`), not on a clock, and only the
//! diary the news name. It looks at every diary when it starts and when it has lagged behind the
//! news, and then opens only those that have something past its cursor.
//!
//! Nothing of a project the token may not read is looked at, named or counted; access is looked at
//! again for every frame, and a revoked or expired token ends the stream.

// lang:begin

use jig_types::lang::Lang;
use jig_types::{msg, tr};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::channel::Channel;
use hyper::Response;
use hyper::body::Frame;
use hyper::header;
use jig_net::serve::Conn;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use super::auth::Principal;
use super::http::{Audit, Body, Shared, refuse, said_in};
use super::policy::{self, Refusal};
use super::scope::{self, Class, Where};
use crate::events::{DELETED_KEPT, Leave, deletions, news, news_past, stamp};
use crate::project::Project;
use crate::server::Server;
use crate::util::lock;

/// How often a quiet stream looks whether it has to end. No diary is read for that.
const RECHECK: Duration = Duration::from_millis(500);
/// What is waited after news, so that a burst of appends is read in one round.
const GATHER: Duration = Duration::from_millis(20);
/// The most events of one diary in one round, so a busy project does not starve the others.
const PER_DIARY: usize = 100;
/// How often an identity that opens the stream is written down again in the diaries it follows.
const FOLLOW_AGAIN_MS: u64 = 600_000;
/// The most follows remembered.
const FOLLOWS_MAX: usize = 50_000;

/// One step of the stream.
struct Item {
    /// Its place in the order of all the diaries.
    at: u64,
    /// The diary it comes from; none for what is said about one that is not there.
    source: Option<Arc<Project>>,
    /// The event name and data; `None` only moves the cursor (left out by `types`).
    frame: Option<(String, Value)>,
}

/// What a stream has left to read.
struct Backlog {
    news: broadcast::Receiver<Arc<str>>,
    /// The instances with something to read.
    pending: HashSet<Arc<str>>,
    /// Every diary has to be looked at: the stream is new, or it lagged behind the news.
    all: bool,
    /// A deletion was told of.
    deleted: bool,
    /// The count of deletions when they were last read.
    deletions: u64,
}

impl Backlog {
    fn new(news: broadcast::Receiver<Arc<str>>) -> Backlog {
        Backlog {
            news,
            pending: HashSet::new(),
            all: true,
            deleted: false,
            deletions: 0,
        }
    }

    fn note(&mut self, who: &Principal, instance: Arc<str>) {
        if instance.is_empty() {
            self.deleted = true;
        } else if may_see(who, &instance) {
            self.pending.insert(instance);
        }
    }

    /// Takes in the news already told.
    fn drain(&mut self, who: &Principal) {
        // Those queued now: appends that keep coming do not hold the round back.
        for _ in 0..self.news.len() {
            match self.news.try_recv() {
                Ok(instance) => self.note(who, instance),
                Err(TryRecvError::Lagged(_)) => self.all = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }

    fn due(&self) -> bool {
        self.all || self.deleted || !self.pending.is_empty()
    }
}

/// What one round finds.
struct Round {
    items: Vec<Item>,
    /// The stamp up to which `items` is all there is.
    complete: u64,
    /// A diary could not be read: it is asked again later, news or not.
    stuck: bool,
}

/// Reads a cursor; `None` when it is not one of these. `v3` alone is the oldest there is.
fn parse_cursor(text: &str) -> Option<u64> {
    let text = text.trim();
    if text == "v3" {
        return Some(0);
    }
    let hex = text.strip_prefix("v3.")?;
    if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

fn write_cursor(mark: u64) -> String {
    format!("v3.{mark:x}")
}

/// The same check as `GET` on the events of the project `instance` belongs to.
fn may_see(who: &Principal, instance: &str) -> bool {
    let project = instance.split('~').next().unwrap_or(instance);
    scope::permits(&who.scopes, Class::Read, "events", Where::Project(project))
}

/// The diaries the token may read now.
fn readable(server: &Server, who: &Principal) -> Vec<Arc<Project>> {
    server
        .all_instances()
        .into_iter()
        .filter(|p| !p.is_retired() && may_see(who, &p.name))
        .collect()
}

/// The cursor that means "from now".
fn now_mark(server: &Server, who: &Principal) -> u64 {
    for project in readable(server, who) {
        match project.ext.events.get() {
            Some(log) => {
                log.head_for_reader();
            }
            // Not open: it is noted without opening it, unless its end needs a look.
            None if news_past(project.store.dir(), u64::MAX) => {
                project.events().head_for_reader();
            }
            None => {}
        }
    }
    stamp()
}

/// Writes in each diary that is about to be followed who follows it, so that its owners can tell.
/// Not at every reconnection.
fn record_follow(sh: &Shared, who: &Principal) {
    let now = sh.now_ms();
    for project in readable(&sh.server, who) {
        // By person, so that the many agents of one are one follower.
        // Written only for who may change the project: reading one is not enough to write there.
        if !super::scope::writes_on(&who.scopes, project.base_name()) {
            continue;
        }
        let key = format!("{}\n{}", super::http::person_of(who), project.name);
        {
            let mut follows = lock(&sh.follows);
            if follows
                .get(&key)
                .is_some_and(|at| now.saturating_sub(*at) < FOLLOW_AGAIN_MS)
            {
                continue;
            }
            if follows.len() >= FOLLOWS_MAX {
                follows.retain(|_, at| now.saturating_sub(*at) < FOLLOW_AGAIN_MS);
            }
            // All of them recent: the oldest one makes room.
            if follows.len() >= FOLLOWS_MAX
                && let Some(oldest) = follows
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(key, _)| key.clone())
            {
                follows.remove(&oldest);
            }
            follows.insert(key, now);
        }
        project.emit(
            "access",
            json!({
                "sub": who.sub,
                "human": who.human,
                "op": "events",
                "all": true,
                "project": project.base_name(),
                // lang:end
                "tronco": null,
                // lang:begin
                "result": "ok",
                "act": who.act,
                "time": now,
            }),
        );
    }
}

fn reset(reason: &str) -> Value {
    json!({"type": "reset", "reason": reason})
}

fn reset_of(reason: &str, project: &str, trunk: &str) -> Value {
    let mut data = reset(reason);
    data["project"] = json!(project);
    data["trunk"] = json!(trunk);
    data
}

/// What a test does between the listing of the projects and the reading of their diaries, once,
/// for the server at that address.
#[cfg(test)]
pub(super) type Pause = (usize, Box<dyn FnOnce() + Send>);
#[cfg(test)]
pub(super) static AFTER_LISTING: std::sync::Mutex<Vec<Pause>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn pause_after_listing(server: &Server) {
    let here = std::ptr::from_ref(server) as usize;
    let pause = {
        let mut pauses = lock(&AFTER_LISTING);
        let found = pauses.iter().position(|(server, _)| *server == here);
        found.map(|i| pauses.swap_remove(i))
    };
    if let Some((_, run)) = pause {
        run();
    }
}

/// What waits past `mark`, in order.
fn collect(
    server: &Server,
    who: &Principal,
    mark: u64,
    types: Option<&HashSet<String>>,
    backlog: &mut Backlog,
) -> Round {
    // Taken before the news are read and the projects listed: whatever is stamped before it has been
    // told of, and whatever is said later waits for the next round instead of being passed over.
    let mut below = stamp();
    backlog.drain(who);
    let all = std::mem::take(&mut backlog.all);
    let named = std::mem::take(&mut backlog.pending);
    let projects = if all {
        readable(server, who)
    } else {
        let open = server.projects.read().unwrap_or_else(|e| e.into_inner());
        let found = named.iter().filter_map(|name| open.get(&**name));
        found.filter(|p| !p.is_retired()).cloned().collect()
    };
    #[cfg(test)]
    pause_after_listing(server);
    let mut items = Vec::new();
    let said = |at: u64, source: Option<Arc<Project>>, data: Value| Item {
        at,
        source,
        frame: Some(("reset".to_string(), data)),
    };
    let mut stuck = false;
    let mut newest = Vec::new();
    for project in &projects {
        // One that is not open has had no append in this process, so none is named: only a look at
        // every diary finds it, by what its files hold.
        let log = match project.ext.events.get() {
            Some(log) => log,
            None if news_past(project.store.dir(), mark) => project.events(),
            None => continue,
        };
        let page = log.since(mark, below, PER_DIARY);
        if page.unread {
            below = below.min(mark + 1);
            stuck = true;
        }
        newest.push((project, page.newest));
        if page.more
            && let Some((last, _)) = page.events.last()
        {
            below = below.min(last + 1);
        }
        let lost = |at: u64, reason: &str| {
            let mut data = reset_of(reason, project.base_name(), project.trunk());
            data["head"] = json!(page.head);
            said(at, Some(Arc::clone(project)), data)
        };
        // From the oldest there is (`mark` 0) there is nothing the reader had before.
        if mark > 0 && page.born > mark && page.head > 0 {
            items.push(lost(page.born, "diary_new"));
        }
        if mark > 0 && page.lost > mark {
            items.push(lost(page.lost, "diary_replaced"));
        }
        if let Some(oldest) = page.dropped_before.filter(|oldest| *oldest > mark) {
            items.push(lost(oldest.saturating_sub(1), "cursor_expired"));
        }
        for (at, mut event) in page.events {
            policy::redact_event(&who.scopes, &mut event);
            server.scrub_kept(&mut event);
            let kind = event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message")
                .to_string();
            let wanted = types.is_none_or(|set| set.contains(&kind));
            items.push(Item {
                at,
                source: Some(Arc::clone(project)),
                frame: wanted.then_some((kind, event)),
            });
        }
    }
    // What is left past `below`, held back by a busy diary or appended meanwhile, is read next.
    for (project, newest) in newest {
        if newest >= below {
            backlog.pending.insert(project.name.as_str().into());
        }
    }
    let told = deletions();
    let deleted = std::mem::take(&mut backlog.deleted) || told != backlog.deletions;
    backlog.deletions = told;
    if mark > 0 && (all || deleted) {
        let gone = server.deleted_diaries();
        // More deletions than are remembered since the cursor: which ones cannot be said.
        if gone.len() >= DELETED_KEPT && gone.first().is_some_and(|(at, _)| *at > mark) {
            items.push(said(mark + 1, None, reset("cursor_expired")));
        }
        for (at, instance) in gone {
            if at > mark && may_see(who, &instance) {
                let (project, trunk) = instance.split_once('~').unwrap_or((&instance, "principal"));
                let data = reset_of("project_gone", project, &trunk.replace('+', "/"));
                items.push(said(at, None, data));
            }
        }
    }
    items.retain(|item| item.at < below);
    // Stable: a reset stays before the event of its own stamp.
    items.sort_by_key(|item| item.at);
    Round {
        items,
        complete: below - 1,
        stuck,
    }
}

/// Why the token is no longer good, if it is not.
pub(super) fn closed(sh: &Shared, who: &Principal) -> Option<&'static str> {
    if sh.now_ms() / 1000 >= who.exp {
        return Some("token_expired");
    }
    sh.auth.is_revoked(who).then_some("token_revoked")
}

/// As [`closed`], for a request already let in: with the leeway its token got on arrival, so that
/// none is refused only for that.
pub(super) fn lapsed(sh: &Shared, who: &Principal) -> Option<&'static str> {
    if sh.auth.is_revoked(who) {
        return Some("token_revoked");
    }
    (sh.now_ms() / 1000 >= sh.auth.good_until(who)).then_some("token_expired")
}

pub(super) fn reauth(reason: &str) -> Bytes {
    Bytes::from(format!(
        "event: reauth\ndata: {}\n\n",
        json!({"reason": reason})
    ))
}

pub(super) async fn serve(
    sh: Arc<Shared>,
    _conn: Conn,
    who: Principal,
    address: Option<String>,
    last: Option<String>,
    types: Option<HashSet<String>>,
    asked: Lang,
) -> Response<Body> {
    // Said as the header asks, written down in Spanish.
    let denied = |status: u16, code: &'static str, message: &dyn Fn() -> String, details: Value| {
        let kept = said_in(Lang::Es, message);
        sh.audit(Audit {
            who: Some(&who),
            op: "events",
            project: None,
            folder: None,
            result: code,
            status,
            reason: Some(&kept),
            stream: true,
            anonymous: false,
        });
        refuse(
            &Refusal::new(status, code, said_in(asked, message)).with_details(details),
            Value::Null,
        )
    };
    // Any project will do: what each one shows is decided diary by diary.
    if !scope::permits(&who.scopes, Class::Read, "events", Where::Any) {
        let needed = "project:<nombre>:read";
        return denied(
            403,
            "Forbidden",
            &|| {
                tr!(
                    es: "el token no tiene el alcance {needed}",
                    en: "the token does not have the {needed} scope")
            },
            json!({"reason": "scope", "needed": needed}),
        );
    }
    let cursor = match last.as_deref().map(parse_cursor) {
        Some(None) => {
            return denied(
                400,
                "InvalidArgument",
                &|| {
                    msg!(
                        es: "el cursor no sirve: empieza sin Last-Event-ID y vuelve a leer el estado",
                        en: "the cursor is not valid: start without Last-Event-ID and read the state again"
                    ).get().to_string()
                },
                json!({"reason": "cursor_unusable"}),
            );
        }
        Some(cursor) => cursor,
        None => None,
    };
    let taken = said_in(asked, || {
        super::http::take_place(&sh, &who, "events", true, address)
    });
    let permit = match taken {
        Ok(place) => place,
        Err(response) => return response,
    };
    sh.audit(Audit {
        who: Some(&who),
        op: "events",
        project: None,
        folder: None,
        result: "ok",
        status: 200,
        reason: None,
        stream: true,
        anonymous: false,
    });
    // One frame waiting at most, so that little is already on its way when access is lost.
    let (mut tx, channel) = Channel::<Bytes>::new(1);
    let keepalive = sh.cfg.sse_keepalive;
    // The stream is gone when its body is dropped: the task ends then and frees its place.
    let leave = Leave::default();
    let gone = leave.on_drop();
    let sh = Arc::clone(&sh);
    tokio::spawn(async move {
        let _permit = permit;
        macro_rules! send {
            ($bytes:expr) => {
                if tx.send(Frame::data($bytes)).await.is_err() {
                    return;
                }
            };
        }
        send!(Bytes::from_static(b"retry: 3000\n\n"));
        // Before the first round, so that no append falls between a round and the wait for the next.
        let mut backlog = Backlog::new(news());
        let who = Arc::new(who);
        let (shared, asking) = (Arc::clone(&sh), Arc::clone(&who));
        // Written down before the start is taken, so that the stream does not tell itself.
        let Ok(now) = tokio::task::spawn_blocking(move || {
            record_follow(&shared, &asking);
            now_mark(&shared.server, &asking)
        })
        .await
        else {
            return;
        };
        let mut mark = cursor.unwrap_or(now);
        if mark > now {
            // Ahead of this server: from here on, and said.
            mark = now;
            send!(Bytes::from(format!(
                "id: {}\nevent: reset\ndata: {}\n\n",
                write_cursor(mark),
                reset("cursor_ahead")
            )));
        }
        // So that a client that reconnects before any event keeps its place.
        send!(Bytes::from(format!("id: {}\n\n", write_cursor(mark))));
        let types = Arc::new(types);
        let mut sent_at = Instant::now();
        let mut stuck = false;
        while !leave.left() {
            if sh.server.draining() {
                send!(Bytes::from_static(super::http::SHUTTING_DOWN_FRAME));
                return;
            }
            if let Some(why) = closed(&sh, &who) {
                send!(reauth(why));
                return;
            }
            // What could not be read waits a moment.
            if stuck || !backlog.due() {
                if sent_at.elapsed() >= keepalive {
                    send!(Bytes::from_static(b": keepalive\n\n"));
                    sent_at = Instant::now();
                }
                let token_left = who.exp.saturating_mul(1000).saturating_sub(sh.now_ms());
                let wait = RECHECK
                    .min(keepalive.saturating_sub(sent_at.elapsed()))
                    .min(Duration::from_millis(token_left))
                    .max(Duration::from_millis(10));
                tokio::select! {
                    told = backlog.news.recv() => {
                        match told {
                            Ok(instance) => backlog.note(&who, instance),
                            Err(RecvError::Lagged(_)) => backlog.all = true,
                            Err(RecvError::Closed) => return,
                        }
                        tokio::time::sleep(GATHER).await;
                        backlog.drain(&who);
                    }
                    () = tokio::time::sleep(wait) => {}
                }
                stuck = false;
                continue;
            }
            let server = Arc::clone(&sh.server);
            let (wanted, asking) = (Arc::clone(&types), Arc::clone(&who));
            let Ok((round, back)) = tokio::task::spawn_blocking(move || {
                let types = wanted.as_ref().as_ref();
                let round = collect(&server, &asking, mark, types, &mut backlog);
                (round, backlog)
            })
            .await
            else {
                return;
            };
            backlog = back;
            let Round {
                items,
                complete,
                stuck: unread,
            } = round;
            stuck = unread;
            if items.is_empty() {
                mark = mark.max(complete);
                continue;
            }
            let mut unsent = false;
            let mut items = items.into_iter().peekable();
            while let Some(item) = items.next() {
                if let Some(why) = closed(&sh, &who) {
                    send!(reauth(why));
                    return;
                }
                if item
                    .source
                    .as_ref()
                    .is_some_and(|p| p.is_retired() || !may_see(&who, &p.name))
                {
                    continue;
                }
                // Among several of one stamp the cursor waits for the last: resuming repeats them
                // rather than skip one.
                if items.peek().is_none_or(|next| next.at != item.at) {
                    mark = item.at;
                }
                match item.frame {
                    Some((kind, data)) => {
                        send!(Bytes::from(format!(
                            "id: {}\nevent: {kind}\ndata: {data}\n\n",
                            write_cursor(mark)
                        )));
                        sent_at = Instant::now();
                        unsent = false;
                    }
                    None => unsent = true,
                }
            }
            mark = mark.max(complete);
            if unsent {
                send!(Bytes::from(format!("id: {}\n\n", write_cursor(mark))));
                sent_at = Instant::now();
            }
        }
    });
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(
            channel
                .map_frame(move |frame| {
                    let _ = &gone;
                    frame
                })
                .boxed_unsync(),
        )
        .expect("a valid response")
}

// lang:end
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_is_one_short_number_and_nothing_else_is_read() {
        assert_eq!(write_cursor(255), "v3.ff");
        assert_eq!(parse_cursor("v3.ff"), Some(255));
        assert_eq!(parse_cursor("v3"), Some(0));
        assert!(write_cursor(u64::MAX).len() <= 19);
        for bad in [
            "",
            "12",
            "v2,demo:a:1",
            "v3.",
            "v3.x",
            "v3.+1",
            "v3.1\nevent: x",
            "v3.11111111111111111",
        ] {
            assert_eq!(parse_cursor(bad), None, "{bad:?}");
        }
    }
}
