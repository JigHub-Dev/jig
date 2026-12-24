//! The stream of every readable project, `/v1/tip` and `Jig-Tip`: what a token may not read never
//! shows, access lost stops it at once, and what cannot be replayed is said.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use serde_json::{Value, json};

use super::e2e::{Client, Fixture, PUBLIC, Reply};
use super::{now_s, proof, unique};
use crate::events::{DELETED_KEPT, NEWS_BUFFER, RETAIN};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn project(fx: &Fixture, name: &str) {
    let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), "# x\n").unwrap();
    fx.local("import", json!({"project": name, "dir": dir.path()}));
}

/// A fixture with `demo` and `alpha`, which sorts before it.
fn two(net_extra: &str, issuer_extra: &str) -> Fixture {
    let fx = Fixture::start(net_extra, issuer_extra);
    project(&fx, "alpha");
    fx
}

fn emit(fx: &Fixture, name: &str, mark: &str) {
    fx.server
        .project(name)
        .unwrap()
        .emit("note", json!({"mark": mark}));
}

fn epoch(fx: &Fixture, name: &str) -> String {
    fx.server
        .project(name)
        .unwrap()
        .events()
        .epoch()
        .to_string()
}

/// A `GET` with a fresh proof.
fn get(fx: &Fixture, who: &Client, path_and_query: &str, ttl: u64) -> Request<Full<Bytes>> {
    let token = who.token(fx, ttl);
    let path = path_and_query.split('?').next().unwrap();
    let htu = format!("{PUBLIC}{path}");
    let p = proof(&who.key, "GET", &htu, &token, now_s(), &unique());
    Fixture::request("GET", path_and_query, Some(&token), Some(&p), vec![])
}

async fn tip(fx: &Fixture, who: &Client, query: &str) -> Reply {
    fx.exec(true, get(fx, who, &format!("/v1/tip?{query}"), 300))
        .await
}

struct Stream {
    body: Incoming,
    seen: String,
    ended: bool,
}

impl Stream {
    async fn respond(
        fx: &Fixture,
        who: &Client,
        last: Option<&str>,
        ttl: u64,
    ) -> Response<Incoming> {
        let mut req = get(fx, who, "/v1/events?all=1", ttl);
        if let Some(last) = last {
            req.headers_mut()
                .insert("last-event-id", last.parse().unwrap());
        }
        fx.send(true, req).await
    }

    async fn open(fx: &Fixture, who: &Client, last: Option<&str>) -> Stream {
        Stream::open_for(fx, who, last, 300).await
    }

    async fn open_for(fx: &Fixture, who: &Client, last: Option<&str>, ttl: u64) -> Stream {
        let response = Stream::respond(fx, who, last, ttl).await;
        assert_eq!(response.status(), 200);
        let mut stream = Stream {
            body: response.into_body(),
            seen: String::new(),
            ended: false,
        };
        // The first cursor: from here on, what is emitted is seen.
        stream.until("id: v3").await;
        stream
    }

    /// Reads until `text` has come or the stream ends. The limit only keeps a broken test from
    /// hanging.
    async fn until(&mut self, text: &str) {
        while !self.ended && !self.seen.contains(text) {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.body.frame())
                .await
                .unwrap_or_else(|_| panic!("no {text} in: {}", self.seen));
            match frame {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.seen.push_str(&String::from_utf8_lossy(data));
                    }
                }
                _ => self.ended = true,
            }
        }
        assert!(self.seen.contains(text), "no {text} in: {}", self.seen);
    }

    async fn end(&mut self) {
        while !self.ended {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.body.frame())
                .await
                .unwrap_or_else(|_| panic!("the stream did not end: {}", self.seen));
            match frame {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.seen.push_str(&String::from_utf8_lossy(data));
                    }
                }
                _ => self.ended = true,
            }
        }
    }

    /// Reads until `text` has come and the block it is in is whole.
    async fn block_with(&mut self, text: &str) {
        self.until(text).await;
        while !self.ended && !self.seen.ends_with("\n\n") {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.body.frame())
                .await
                .unwrap_or_else(|_| panic!("a block was cut: {}", self.seen));
            match frame {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.seen.push_str(&String::from_utf8_lossy(data));
                    }
                }
                _ => self.ended = true,
            }
        }
    }

    fn last_id(&self) -> String {
        self.seen
            .lines()
            .filter_map(|l| l.strip_prefix("id: "))
            .next_back()
            .unwrap()
            .to_string()
    }

    /// The `data` of the events called `name`.
    fn events(&self, name: &str) -> Vec<Value> {
        let header = format!("event: {name}\n");
        self.seen
            .split("\n\n")
            .filter(|block| block.contains(&header))
            .filter_map(|block| block.lines().find_map(|l| l.strip_prefix("data: ")))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }
}

fn reader_of_demo() -> Client {
    Client::new("project:demo:read")
}

/// The `seq` of every `note` of `project` the streams have brought, in the order they came.
fn notes_of(streams: &[&Stream], project: &str) -> Vec<u64> {
    streams
        .iter()
        .flat_map(|stream| stream.events("note"))
        .filter(|e| e["project"] == project)
        .map(|e| e["seq"].as_u64().unwrap())
        .collect()
}

#[test]
fn no_event_of_concurrent_appends_is_lost_across_a_reconnection() {
    const EACH: usize = 150;
    const NAMES: [&str; 3] = ["alpha", "demo", "gamma"];
    let fx = two("", "");
    project(&fx, "gamma");
    let heads = NAMES.map(|name| fx.server.project(name).unwrap().events().head());
    runtime().block_on(async {
        let who = Client::new("all:read");
        let mut first = Stream::open(&fx, &who, None).await;
        let writers = NAMES.map(|name| {
            let project = fx.server.project(name).unwrap();
            std::thread::spawn(move || {
                for n in 0..EACH {
                    let mark = if n + 1 == EACH { "last" } else { "more" };
                    project.emit("note", json!({"mark": format!("{mark}-{}", project.name)}));
                }
            })
        });
        first.block_with("event: note").await;
        let kept = first.last_id();
        let mut second = Stream::open(&fx, &who, Some(&kept)).await;
        for name in NAMES {
            second.block_with(&format!("last-{name}")).await;
        }
        for writer in writers {
            writer.join().unwrap();
        }
        for (name, head) in NAMES.iter().zip(heads) {
            let all: Vec<u64> = (head + 1..=head + EACH as u64).collect();
            assert_eq!(notes_of(&[&first, &second], name), all, "{name}");
        }
        assert!(second.events("reset").is_empty(), "{}", second.seen);
    });
}

#[test]
fn a_subscriber_that_does_not_read_holds_no_append_and_loses_nothing() {
    let fx = two("", "");
    let demo = fx.server.project("demo").unwrap();
    let head = demo.events().head();
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        let (done, appended) = std::sync::mpsc::channel();
        let writer = Arc::clone(&demo);
        std::thread::spawn(move || {
            for n in 0..500 {
                writer.emit("note", json!({"mark": format!("n{n}.")}));
            }
            done.send(()).unwrap();
        });
        // Nothing is read meanwhile.
        appended
            .recv_timeout(Duration::from_secs(20))
            .expect("the appends waited for the subscriber");
        stream.block_with("n499.").await;
        let all: Vec<u64> = (head + 1..=head + 500).collect();
        assert_eq!(notes_of(&[&stream], "demo"), all);
    });
}

#[test]
fn a_quiet_diary_is_not_loaded_for_a_subscriber_and_is_replayed_from_disk() {
    let fx = two("", "");
    runtime().block_on(async {
        let who = Client::new("all:read");
        // "From now", without a stream left behind that could read `alpha`.
        let kept = format!("v3.{:x}", crate::events::stamp());
        emit(&fx, "alpha", "while-away");
        let alpha = fx.server.project("alpha").unwrap();
        assert!(alpha.events().release(Duration::ZERO));
        let mut live = Stream::open(&fx, &who, None).await;
        emit(&fx, "demo", "news");
        live.until("news").await;
        assert_eq!(alpha.events().held(), 0);
        let mut back = Stream::open(&fx, &who, Some(&kept)).await;
        back.until("while-away").await;
        back.until("news").await;
    });
}

#[test]
fn a_subscriber_that_lagged_behind_the_news_still_gets_every_event() {
    let fx = two("", "");
    let head = |name: &str| fx.server.project(name).unwrap().events().head();
    let (alpha, demo) = (head("alpha"), head("demo"));
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &Client::new("all:read"), None).await;
        // Past the first look at every diary: what comes next is read by what the news name.
        emit(&fx, "demo", "settled");
        stream.block_with("settled").await;
        let (reached, listed) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let here = Arc::as_ptr(&fx.server) as usize;
        crate::net::all_events::AFTER_LISTING.lock().unwrap().push((
            here,
            Box::new(move || {
                reached.send(()).unwrap();
                let _ = wait.recv();
            }),
        ));
        emit(&fx, "demo", "wakes-a-round");
        listed.recv_timeout(Duration::from_secs(20)).unwrap();
        // The only news of `alpha` is pushed out of the buffer while the stream is held.
        emit(&fx, "alpha", "pushed-out");
        for n in 0..NEWS_BUFFER * 2 {
            emit(&fx, "demo", &format!("n{n}."));
        }
        go.send(()).unwrap();
        stream.block_with("pushed-out").await;
        stream
            .block_with(&format!("n{}.", NEWS_BUFFER * 2 - 1))
            .await;
        assert_eq!(notes_of(&[&stream], "alpha"), [alpha + 1]);
        // `settled`, `wakes-a-round` and the rest.
        let all: Vec<u64> = (demo + 1..=demo + 2 + NEWS_BUFFER as u64 * 2).collect();
        assert_eq!(notes_of(&[&stream], "demo"), all);
    });
}

/// The CPU time this process has taken, as `ps` says it.
fn cpu_time() -> String {
    let pid = std::process::id().to_string();
    let ps = std::process::Command::new("ps")
        .args(["-o", "time=", "-p", &pid])
        .output()
        .unwrap();
    String::from_utf8_lossy(&ps.stdout).trim().to_string()
}

/// Not a check, a measure: many projects, subscribers that keep reading and a steady writer. Run it
/// alone, in release, with `--ignored --nocapture`; `BENCH_PROJECTS`, `BENCH_SUBSCRIBERS`,
/// `BENCH_RATE` (appends a second) and `BENCH_SECONDS` size it. It prints the CPU time of the
/// process before and after the writing.
#[test]
#[ignore = "a measure, run by hand: minutes to make the projects"]
fn bench_the_stream_of_many_projects() {
    let size = |name: &str, or: usize| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(or)
    };
    let projects = size("BENCH_PROJECTS", 1000);
    let subscribers = size("BENCH_SUBSCRIBERS", 20);
    let rate = size("BENCH_RATE", 100);
    let seconds = size("BENCH_SECONDS", 60);
    let fx = two(
        "[net.limits]\nper_identity_streams = 20\nper_ip_streams = 20\n",
        "",
    );
    let names: Vec<String> = (0..projects).map(|n| format!("bench-{n:04}")).collect();
    for name in &names {
        project(&fx, name);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let who = Client::new("all:read");
        for _ in 0..subscribers {
            let mut stream = Stream::open(&fx, &who, None).await;
            tokio::spawn(async move { while stream.body.frame().await.is_some() {} });
        }
        let before = cpu_time();
        let mut pace = tokio::time::interval(Duration::from_secs(1) / rate as u32);
        for n in 0..rate * seconds {
            pace.tick().await;
            emit(&fx, &names[n % names.len()], "bench");
        }
        println!(
            "projects {projects} subscribers {subscribers} appends/s {rate} for {seconds} s: cpu {before} -> {}",
            cpu_time()
        );
    });
}

#[test]
fn a_reader_of_one_project_never_sees_another() {
    let fx = two("", "");
    emit(&fx, "alpha", "secret-before");
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        emit(&fx, "alpha", "secret-after");
        emit(&fx, "demo", "mine");
        stream.until("mine").await;
        emit(&fx, "demo", "mine-again");
        stream.until("mine-again").await;
        assert!(!stream.seen.contains("alpha"), "{}", stream.seen);
        assert!(!stream.seen.contains("secret"), "{}", stream.seen);
    });
}

#[test]
fn a_public_project_is_not_in_the_stream_before_or_after_it_goes_private() {
    let fx = two("", "");
    fx.local(
        "project_access",
        json!({"project": "alpha", "public": true}),
    );
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        emit(&fx, "alpha", "while-public");
        fx.local(
            "project_access",
            json!({"project": "alpha", "public": false}),
        );
        emit(&fx, "alpha", "while-private");
        emit(&fx, "demo", "mine");
        stream.until("mine").await;
        assert!(!stream.seen.contains("alpha"), "{}", stream.seen);
    });
}

#[test]
fn a_token_without_any_read_scope_is_refused() {
    let fx = two("", "");
    runtime().block_on(async {
        let response = Stream::respond(&fx, &Client::new("project:demo:land"), None, 300).await;
        assert_eq!(response.status(), 403);
    });
}

#[test]
fn a_cursor_that_is_not_one_is_refused_and_says_to_start_over() {
    let fx = two("", "");
    runtime().block_on(async {
        for bad in ["v2,demo:a:1", "v3.zz", "v2,demo~x:a:1,demo~y:a:1"] {
            let response = Stream::respond(&fx, &reader_of_demo(), Some(bad), 300).await;
            assert_eq!(response.status(), 400, "{bad}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let answer: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(answer["error"]["details"]["reason"], "cursor_unusable");
        }
        // Nothing of a cursor comes back in a frame.
        let injected = "/v1/events?all=1&after=v3.1%0Aevent:%20land_entered%0Adata:%20x";
        let response = fx
            .send(true, get(&fx, &reader_of_demo(), injected, 300))
            .await;
        assert_eq!(response.status(), 400);
    });
}

#[test]
fn the_cursor_stays_small_and_resumes_exactly_with_many_projects() {
    let fx = Fixture::start("max_header_bytes = 4096", "");
    for n in 0..90 {
        let name = format!("project-number-{n:03}");
        project(&fx, &name);
        emit(&fx, &name, "old");
    }
    runtime().block_on(async {
        let who = Client::new("all:read");
        let mut stream = Stream::open(&fx, &who, None).await;
        emit(&fx, "project-number-007", "first");
        stream.until("first").await;
        let last = stream.last_id();
        assert!(last.len() < 24, "{last}");
        drop(stream);
        emit(&fx, "project-number-080", "while-away");
        emit(&fx, "project-number-003", "while-away-too");
        let mut stream = Stream::open(&fx, &who, Some(&last)).await;
        stream.until("while-away-too").await;
        let marks: Vec<String> = stream
            .events("note")
            .iter()
            .map(|e| e["mark"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(marks, ["while-away", "while-away-too"], "{}", stream.seen);
        assert!(stream.events("reset").is_empty(), "{}", stream.seen);
    });
}

#[test]
fn opening_the_stream_is_written_in_each_diary_it_covers() {
    let fx = two("", "");
    runtime().block_on(async {
        let _stream = Stream::open(&fx, &Client::new("all:read all:note"), None).await;
        for name in ["demo", "alpha"] {
            let events = fx.local(
                "events",
                json!({"project": name, "after": 0, "limit": 1000}),
            );
            assert!(
                events["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["type"] == "access" && e["all"] == true && e["sub"] == "agent-x"),
                "{name}: {events}"
            );
        }
    });
}

#[test]
fn streams_are_not_opened_without_end() {
    // Room for all of them at once: a place is only free half a second after its stream is left.
    let fx = two(
        "max_sse_streams = 400\n[net.limits]\nper_identity_streams = 100\nper_ip_streams = 100\nper_ip_connections = 256",
        "",
    );
    runtime().block_on(async {
        let who = reader_of_demo();
        for _ in 0..60 {
            let response = Stream::respond(&fx, &who, None, 300).await;
            assert_eq!(response.status(), 200);
        }
        // Their places are free again: what is refused now is the rate.
        let mut refused = None;
        for _ in 0..200 {
            let response = Stream::respond(&fx, &who, None, 300).await;
            if response.status() == 429 {
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let answer: Value = serde_json::from_slice(&body).unwrap();
                if answer["error"]["details"]["reason"] == "stream_rate" {
                    refused = Some(answer);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(refused.is_some());
    });
}

#[test]
fn who_copied_a_project_is_not_told_to_the_readers_of_the_source() {
    let fx = two("", "");
    // Only who may write the source is written in its diary.
    let mut admin = Client::new("all:read all:create project:demo:land");
    admin.sub = "bob-the-copier";
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        let reply = fx
            .call(
                &admin,
                true,
                "project_copy",
                json!({"project": "demo", "as": "hiddencopy"}),
            )
            .await;
        assert_eq!(reply.status, 200);
        emit(&fx, "demo", "after-the-copy");
        stream.until("after-the-copy").await;
        assert!(stream.seen.contains("project_copy"), "{}", stream.seen);
        for absent in ["hiddencopy", "bob-the-copier"] {
            assert!(!stream.seen.contains(absent), "{absent}: {}", stream.seen);
        }
    });
}

async fn of_demo(fx: &Fixture, last: Option<&str>) -> Stream {
    let mut request = get(fx, &reader_of_demo(), "/v1/events?project=demo", 300);
    if let Some(last) = last {
        request
            .headers_mut()
            .insert("last-event-id", last.parse().unwrap());
    }
    let response = fx.send(true, request).await;
    assert_eq!(response.status(), 200);
    let mut stream = Stream {
        body: response.into_body(),
        seen: String::new(),
        ended: false,
    };
    stream.until("retry:").await;
    stream
}

#[test]
fn the_stream_of_a_project_ends_when_it_is_deleted() {
    let fx = two("", "");
    runtime().block_on(async {
        let mut stream = of_demo(&fx, None).await;
        fx.local(
            "project_delete",
            json!({"project": "demo", "confirm": "demo"}),
        );
        project(&fx, "demo");
        emit(&fx, "demo", "new-incarnation");
        stream.end().await;
        assert!(stream.seen.contains("project_gone"), "{}", stream.seen);
        assert!(!stream.seen.contains("new-incarnation"), "{}", stream.seen);
    });
}

#[test]
fn a_seq_of_another_diary_resets_the_stream_of_a_project() {
    let fx = two("", "");
    runtime().block_on(async {
        let mut stream = of_demo(&fx, Some("1.abc123")).await;
        stream.until("diary_replaced").await;
        emit(&fx, "demo", "next");
        stream.until("next").await;
        assert!(
            stream.last_id().ends_with(&epoch(&fx, "demo")),
            "{}",
            stream.seen
        );
    });
}

#[test]
fn the_tip_refuses_what_it_cannot_read_without_saying_where_it_lives() {
    let fx = two("", "");
    runtime().block_on(async {
        let who = reader_of_demo();
        let bad = tip(&fx, &who, "project=demo&since=x").await;
        assert_eq!(bad.status, 400);
        let missing = tip(&fx, &who, "project=demo&trunk=nope").await;
        assert_eq!(missing.status, 404);
        let home = fx.home.path().display().to_string();
        assert!(!missing.json().to_string().contains(&home));
    });
}

#[test]
fn a_token_with_less_scope_resumes_without_the_project_it_lost() {
    let fx = two("", "");
    runtime().block_on(async {
        let both = Client::new("project:demo:read project:alpha:read");
        let mut stream = Stream::open(&fx, &both, None).await;
        emit(&fx, "alpha", "seen-once");
        stream.until("seen-once").await;
        let last = stream.last_id();
        drop(stream);
        emit(&fx, "alpha", "not-any-more");
        let mut stream = Stream::open(&fx, &reader_of_demo(), Some(&last)).await;
        emit(&fx, "demo", "mine");
        stream.until("mine").await;
        assert!(!stream.seen.contains("alpha"), "{}", stream.seen);
    });
}

#[test]
fn a_revoked_token_closes_the_stream_before_anything_else() {
    let fx = two("", "revoked_file = \"revoked.txt\"");
    let revoked = fx.home.path().join("revoked.txt");
    std::fs::write(&revoked, "").unwrap();
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        let jti = fx
            .access_log()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|r| r["op"] == "events")
            .and_then(|r| r["jti"].as_str().map(str::to_string))
            .unwrap();
        std::fs::write(&revoked, format!("{jti}\n")).unwrap();
        emit(&fx, "demo", "after-revocation");
        stream.end().await;
        assert!(stream.seen.contains("token_revoked"), "{}", stream.seen);
        assert!(!stream.seen.contains("after-revocation"), "{}", stream.seen);
    });
}

#[test]
fn a_revoked_token_closes_the_stream_of_one_project() {
    let fx = two("sse_keepalive_s = 30", "revoked_file = \"revoked.txt\"");
    let revoked = fx.home.path().join("revoked.txt");
    std::fs::write(&revoked, "").unwrap();
    runtime().block_on(async {
        let request = get(&fx, &reader_of_demo(), "/v1/events?project=demo", 300);
        let response = fx.send(true, request).await;
        assert_eq!(response.status(), 200);
        let mut stream = Stream {
            body: response.into_body(),
            seen: String::new(),
            ended: false,
        };
        stream.until("retry:").await;
        let jti = fx
            .access_log()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|r| r["op"] == "events")
            .and_then(|r| r["jti"].as_str().map(str::to_string))
            .unwrap();
        // With nothing new to send, and a heartbeat far away.
        std::fs::write(&revoked, format!("{jti}\n")).unwrap();
        stream.end().await;
        assert!(stream.seen.contains("event: reauth"), "{}", stream.seen);
        assert!(stream.seen.contains("token_revoked"), "{}", stream.seen);
    });
}

#[test]
fn nothing_emitted_after_a_revocation_is_sent_however_fast_events_come() {
    let fx = two("", "revoked_file = \"revoked.txt\"");
    let revoked = fx.home.path().join("revoked.txt");
    std::fs::write(&revoked, "").unwrap();
    let project = fx.server.project("demo").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let after = Arc::new(AtomicBool::new(false));
    let writer = std::thread::spawn({
        let (stop, after) = (Arc::clone(&stop), Arc::clone(&after));
        move || {
            while !stop.load(Ordering::SeqCst) {
                let mark = if after.load(Ordering::SeqCst) {
                    "too-late"
                } else {
                    "in-time"
                };
                project.emit("note", json!({"mark": mark}));
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    });
    runtime().block_on(async {
        let mut all = Stream::open(&fx, &reader_of_demo(), None).await;
        let mut one = of_demo(&fx, None).await;
        all.until("in-time").await;
        one.until("in-time").await;
        let jtis: String = fx
            .access_log()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter_map(|r| r["jti"].as_str().map(|jti| format!("{jti}\n")))
            .collect();
        std::fs::write(&revoked, jtis).unwrap();
        after.store(true, Ordering::SeqCst);
        all.end().await;
        one.end().await;
        for stream in [&all, &one] {
            assert!(stream.seen.contains("token_revoked"));
            assert!(!stream.seen.contains("too-late"));
        }
    });
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
}

#[test]
fn an_expired_token_closes_the_stream() {
    let fx = two("", "");
    runtime().block_on(async {
        let mut stream = Stream::open_for(&fx, &reader_of_demo(), None, 2).await;
        stream.end().await;
        assert!(stream.seen.contains("token_expired"), "{}", stream.seen);
    });
}

#[test]
fn a_deleted_project_sends_nothing_more_and_a_new_one_of_its_name_resets() {
    let fx = two("", "");
    emit(&fx, "alpha", "first-life");
    runtime().block_on(async {
        let all = Client::new("all:read");
        let mut stream = Stream::open(&fx, &all, None).await;
        let kept = stream.last_id();
        let alpha = fx.server.project("alpha").unwrap();
        fx.local(
            "project_delete",
            json!({"project": "alpha", "confirm": "alpha"}),
        );
        alpha.emit("note", json!({"mark": "from-the-grave"}));
        stream.until("project_gone").await;
        emit(&fx, "demo", "mine");
        stream.until("mine").await;
        assert!(!stream.seen.contains("from-the-grave"), "{}", stream.seen);
        assert_eq!(stream.events("reset").len(), 1, "{}", stream.seen);

        project(&fx, "alpha");
        emit(&fx, "alpha", "second-life");
        let mut stream = Stream::open(&fx, &all, Some(&kept)).await;
        stream.until("second-life").await;
        let reasons: Vec<Value> = stream
            .events("reset")
            .iter()
            .map(|r| r["reason"].clone())
            .collect();
        assert_eq!(reasons, ["project_gone", "diary_new"], "{}", stream.seen);
    });
}

#[test]
fn what_cannot_be_replayed_is_a_reset() {
    let fx = two("", "");
    emit(&fx, "demo", "one");
    runtime().block_on(async {
        let who = reader_of_demo();
        // Ahead of this server.
        let mut stream = Stream::open(&fx, &who, Some("v3.ffffffffffffff")).await;
        stream.until("cursor_ahead").await;
        assert_eq!(stream.events("reset")[0]["type"], "reset");

        // Older than what is kept.
        let project = fx.server.project("demo").unwrap();
        for _ in 0..RETAIN * 2 + 10 {
            project.emit("note", json!({}));
        }
        let mut stream = Stream::open(&fx, &who, Some("v3.1")).await;
        stream.until("cursor_expired").await;
    });
}

#[test]
fn what_is_not_read_leaves_no_gap_in_what_is() {
    let fx = two("", "");
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        for n in 0..5 {
            emit(&fx, "alpha", "hidden");
            emit(&fx, "demo", &format!("n{n}"));
        }
        stream.until("n4").await;
        let seqs: Vec<u64> = stream
            .events("note")
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
        assert!(stream.events("reset").is_empty(), "{}", stream.seen);
    });
}

#[test]
fn a_copy_made_from_a_project_is_not_named_to_who_may_not_read_it() {
    let fx = two("", "");
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &reader_of_demo(), None).await;
        fx.server.project("demo").unwrap().emit(
            "derivative_created",
            json!({"derived": "alpha", "cut_tx": 1, "by": "someone"}),
        );
        stream.until("derivative_created").await;
        assert!(!stream.seen.contains("alpha"), "{}", stream.seen);
        assert!(!stream.seen.contains("someone"), "{}", stream.seen);

        // The same over the operation.
        let reply = fx
            .call(
                &reader_of_demo(),
                true,
                "events",
                json!({"project": "demo", "after": 0, "limit": 1000}),
            )
            .await;
        assert!(!reply.json().to_string().contains("alpha"));
    });
}

#[test]
fn the_tip_says_nothing_of_a_project_the_token_may_not_read() {
    let fx = two("", "");
    runtime().block_on(async {
        let who = reader_of_demo();
        let mine = tip(&fx, &who, "project=demo").await;
        assert_eq!(mine.status, 200);
        assert_eq!(mine.headers["jig-tip"], "demo principal @1");
        assert_eq!(mine.headers["etag"], "\"tip-1\"");

        let other = tip(&fx, &who, "project=alpha&since=0").await;
        let ghost = tip(&fx, &who, "project=ghost&since=0").await;
        for reply in [&other, &ghost] {
            assert_eq!(reply.status, 403);
            assert!(!reply.headers.contains_key("jig-tip"));
            assert!(!reply.headers.contains_key("etag"));
        }
        assert_eq!(
            other.json().to_string().replace("alpha", "ghost"),
            ghost.json().to_string()
        );

        // Nor the answer of an operation, to a token that acts there and does not read.
        let writer = Client::new("project:alpha:land project:demo:read");
        let reply = fx
            .call(
                &writer,
                true,
                "start",
                json!({"project": "alpha", "task": "t"}),
            )
            .await;
        assert!(!reply.headers.contains_key("jig-tip"));
    });
}

#[test]
fn a_proof_for_the_tip_or_the_stream_is_used_once() {
    let fx = two("", "");
    runtime().block_on(async {
        let who = reader_of_demo();
        let token = who.token(&fx, 300);
        let htu = format!("{PUBLIC}/v1/tip");
        let p = proof(&who.key, "GET", &htu, &token, now_s(), &unique());
        let request = || {
            Fixture::request(
                "GET",
                "/v1/tip?project=demo",
                Some(&token),
                Some(&p),
                vec![],
            )
        };
        assert_eq!(fx.exec(true, request()).await.status, 200);
        assert_eq!(fx.exec(true, request()).await.status, 401);
    });
}

async fn eventually_open(fx: &Fixture, who: &Client) {
    let freed = async {
        loop {
            if Stream::respond(fx, who, None, 300).await.status() == 200 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), freed)
        .await
        .expect("the place never came back");
}

#[test]
fn the_stream_counts_among_the_streams_of_a_person_and_frees_its_place() {
    let fx = two(
        "sse_keepalive_s = 30\n[net.limits]\nper_identity_streams = 1\n",
        "",
    );
    runtime().block_on(async {
        let who = reader_of_demo();
        let first = Stream::open(&fx, &who, None).await;
        let second = Stream::respond(&fx, &who, None, 300).await;
        assert_eq!(second.status(), 429);
        assert!(second.headers().contains_key("retry-after"));
        drop(first);
        eventually_open(&fx, &who).await;
    });
}

#[test]
fn the_stream_counts_among_the_streams_of_an_address() {
    let fx = two("[net.limits]\nper_ip_streams = 1\n", "");
    runtime().block_on(async {
        let mut ana = reader_of_demo();
        ana.human = Some("ana");
        let mut bob = reader_of_demo();
        bob.human = Some("bob");
        let _first = Stream::open(&fx, &ana, None).await;
        let second = Stream::respond(&fx, &bob, None, 300).await;
        assert_eq!(second.status(), 429);
        let body = second.into_body().collect().await.unwrap().to_bytes();
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["error"]["details"]["reason"], "ip");
    });
}

#[test]
fn a_project_stream_takes_only_the_whole_id() {
    let fx = two("", "");
    runtime().block_on(async {
        let who = reader_of_demo();
        for bad in ["7", "v3.ff", "7.", "7.zz", "x.ab"] {
            let mut req = get(&fx, &who, "/v1/events?project=demo", 300);
            req.headers_mut()
                .insert("last-event-id", bad.parse().unwrap());
            let reply = fx.exec(true, req).await;
            assert_eq!(reply.status, 400, "{bad}");
            assert!(
                reply.json().to_string().contains("cursor_unusable"),
                "{bad}"
            );
        }
        let reply = fx
            .exec(true, get(&fx, &who, "/v1/events?project=demo&after=3", 300))
            .await;
        assert_eq!(reply.status, 400);
    });
}

#[test]
fn a_project_made_while_the_diaries_are_read_is_not_passed_over() {
    let fx = two("", "");
    runtime().block_on(async {
        let mut stream = Stream::open(&fx, &Client::new("all:read"), None).await;
        let (reached, listed) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let here = Arc::as_ptr(&fx.server) as usize;
        crate::net::all_events::AFTER_LISTING.lock().unwrap().push((
            here,
            Box::new(move || {
                reached.send(()).unwrap();
                let _ = wait.recv();
            }),
        ));
        emit(&fx, "demo", "wakes-a-round");
        listed.recv_timeout(Duration::from_secs(20)).unwrap();
        project(&fx, "gamma");
        emit(&fx, "gamma", "born-meanwhile");
        emit(&fx, "demo", "said-after");
        go.send(()).unwrap();
        stream.until("born-meanwhile").await;
        stream.until("said-after").await;
    });
}

#[test]
fn a_deletion_is_stamped_before_the_birth_of_its_successor() {
    let fx = two("", "");
    emit(&fx, "alpha", "first-life");
    fx.local(
        "project_delete",
        json!({"project": "alpha", "confirm": "alpha"}),
    );
    project(&fx, "alpha");
    let born = fx
        .server
        .project("alpha")
        .unwrap()
        .events()
        .since(0, u64::MAX, 0)
        .born;
    let (gone, _) = fx.server.deleted_diaries().pop().unwrap();
    assert!(gone < born, "{gone} {born}");
}

#[test]
fn a_cursor_older_than_the_deletions_remembered_is_told_to_start_over() {
    let fx = two("", "");
    runtime().block_on(async {
        let who = reader_of_demo();
        let stream = Stream::open(&fx, &who, None).await;
        let kept = stream.last_id();
        drop(stream);
        let names: Vec<String> = (0..=DELETED_KEPT).map(|n| format!("x{n}")).collect();
        fx.server.record_deleted(names.iter().map(String::as_str));
        assert_eq!(fx.server.deleted_diaries().len(), DELETED_KEPT);
        let mut stream = Stream::open(&fx, &who, Some(&kept)).await;
        stream.until("cursor_expired").await;
        assert!(!stream.seen.contains("x1000"), "{}", stream.seen);
    });
}

#[test]
fn a_trunk_that_cannot_be_read_is_an_error_and_not_an_empty_list() {
    let fx = two("", "");
    let log = fx.home.path().join("projects/demo/log/trunk.log");
    let mut bytes = std::fs::read(&log).unwrap();
    *bytes.last_mut().unwrap() ^= 0xff;
    // In place: the server holds this file open.
    std::fs::write(&log, bytes).unwrap();
    runtime().block_on(async {
        let reply = tip(&fx, &Client::new("all:read"), "project=demo&since=0").await;
        assert_eq!(reply.status, 500);
        let home = fx.home.path().display().to_string();
        assert!(!reply.json().to_string().contains(&home));
    });
}
