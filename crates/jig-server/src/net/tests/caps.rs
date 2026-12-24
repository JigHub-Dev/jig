//! What one caller cannot take from the others: blocking threads by leaving its requests half way,
//! and the memory of used DPoP proofs.

use std::time::Duration;

use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use super::e2e::{Client, Fixture};
use super::{now_s, proof, unique};
use crate::net::dpop::TEST_CAPS;
use crate::net::hold::Hold;
use http_body_util::Full;
use hyper::Request;
use hyper::body::Bytes;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Sends `op` on a connection of its own, written by hand so that leaving it is under the test's
/// control.
async fn post(fx: &Fixture, who: Option<&Client>, op: &str) -> TlsStream<TcpStream> {
    send(fx, who, "POST", op, json!({"project": "demo"})).await
}

async fn send(
    fx: &Fixture,
    who: Option<&Client>,
    method: &str,
    op: &str,
    args: Value,
) -> TlsStream<TcpStream> {
    let (query, body) = match method {
        "GET" => ("?project=demo", String::new()),
        _ => (
            "",
            json!({"id": unique(), "op": op, "args": args}).to_string(),
        ),
    };
    let mut head = format!("{method} /v1/{op}{query} HTTP/1.1\r\nhost: jigd.test\r\n");
    if let Some(who) = who {
        let token = who.token(fx, 300);
        let htu = format!("https://jigd.test/v1/{op}");
        let p = proof(&who.key, method, &htu, &token, now_s(), &unique());
        head.push_str(&format!("authorization: DPoP {token}\r\ndpop: {p}\r\n"));
    }
    let request = format!("{head}content-length: {}\r\n\r\n{body}", body.len());
    let tcp = TcpStream::connect(fx.addr()).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut tls = fx.tls(false).connect(name, tcp).await.unwrap();
    tls.write_all(request.as_bytes()).await.unwrap();
    tls.flush().await.unwrap();
    tls
}

/// The status of the answer. The time limit only keeps a failing test from hanging.
async fn status(conn: &mut TlsStream<TcpStream>) -> u16 {
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(20), conn.read_exact(&mut head))
        .await
        .expect("no answer: the request was let in and is running")
        .unwrap();
    std::str::from_utf8(&head[9..]).unwrap().parse().unwrap()
}

/// Goes away without the answer, and returns once the server has closed its side too.
async fn leave(mut conn: TlsStream<TcpStream>) {
    let _ = conn.shutdown().await;
    let _ = conn.read_to_end(&mut Vec::new()).await;
}

/// `most` requests of `who` are left half way; the next ones are refused and run nothing, and
/// `other` is served.
fn leaving_frees_no_place(limits: &str, most: usize, who: Option<Client>, other: Client) {
    let fx = Fixture::start(&format!("[net.limits]\n{limits} = {most}\n"), "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    let hold = Hold::of(&fx.server);
    runtime().block_on(async {
        for n in 1..=most {
            let conn = post(&fx, who.as_ref(), "log").await;
            hold.arrived(n);
            leave(conn).await;
        }
        for _ in 0..10 {
            let mut conn = post(&fx, who.as_ref(), "log").await;
            assert_eq!(status(&mut conn).await, 429);
            leave(conn).await;
        }
        assert_eq!(hold.count(), most, "no more work than the cap");
        let mut served = post(&fx, Some(&other), "log").await;
        hold.arrived(most + 1);
        hold.release();
        assert_eq!(status(&mut served).await, 200);
        // The places come back when the work ends.
        let back = async {
            while status(&mut post(&fx, who.as_ref(), "log").await).await != 200 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), back)
            .await
            .expect("the places never came back");
    });
}

fn person(human: &'static str) -> Client {
    let mut c = Client::new("all:read");
    c.human = Some(human);
    c
}

#[test]
fn leaving_requests_half_way_does_not_free_the_places_of_an_account() {
    leaving_frees_no_place(
        "per_identity_requests",
        3,
        Some(person("ana")),
        person("bob"),
    );
}

#[test]
fn leaving_anonymous_requests_half_way_does_not_free_the_places_of_an_address() {
    leaving_frees_no_place("per_ip_public", 2, None, person("bob"));
}

/// The same over HTTP/2, where one request is cancelled and its connection stays.
#[test]
fn resetting_streams_does_not_free_the_places_of_an_account() {
    let fx = Fixture::start("[net.limits]\nper_identity_requests = 3\n", "");
    let hold = Hold::of(&fx.server);
    let ana = person("ana");
    runtime().block_on(async {
        let name = ServerName::try_from("localhost").unwrap();
        let tcp = TcpStream::connect(fx.addr()).await.unwrap();
        let tls = fx.tls(true).connect(name, tcp).await.unwrap();
        let (sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(conn);
        let log = || {
            let token = ana.token(&fx, 300);
            let htu = "https://jigd.test/v1/log";
            let p = proof(&ana.key, "POST", htu, &token, now_s(), &unique());
            let body = json!({"id": unique(), "op": "log", "args": {"project": "demo"}});
            let body = body.to_string().into_bytes();
            let req = Fixture::request("POST", "/v1/log", Some(&token), Some(&p), body);
            let mut sender = sender.clone();
            async move { sender.send_request(req).await.unwrap().status().as_u16() }
        };
        // Answered after the server has read what was sent before it, the reset included.
        let ping = || {
            let req = Fixture::request("GET", "/v1/health", None, None, vec![]);
            let mut sender = sender.clone();
            async move { sender.send_request(req).await.unwrap().status() }
        };
        for n in 1..=3 {
            let sent = tokio::spawn(log());
            // The request leaves while this thread yields; the hold is waited for elsewhere.
            while hold.count() < n {
                assert!(!sent.is_finished(), "request {n} was answered");
                tokio::task::yield_now().await;
            }
            sent.abort();
            let _ = sent.await;
            assert_eq!(ping().await, 200);
        }
        for _ in 0..10 {
            let status = tokio::time::timeout(Duration::from_secs(20), log())
                .await
                .expect("no answer: the request was let in and is running");
            assert_eq!(status, 429);
        }
        assert_eq!(hold.count(), 3, "no more work than the cap");
        hold.release();
    });
}

/// Asks until the place is there again, well before the 30 s an abandoned wait would last.
async fn freed(fx: &Fixture, who: &Client, method: &str, op: &str) {
    let ask = async {
        while status(&mut send(fx, Some(who), method, op, json!({"project": "demo"})).await).await
            != 200
        {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), ask)
        .await
        .expect("the abandoned wait still holds its place");
}

#[test]
fn leaving_a_wait_for_events_frees_its_place_at_once() {
    let fx = Fixture::start("[net.limits]\nper_identity_requests = 1\n", "");
    let ana = person("ana");
    let head = fx.local("events", json!({"project": "demo"}))["cursor"].clone();
    let hold = Hold::of(&fx.server);
    runtime().block_on(async {
        let args = json!({"project": "demo", "after": head, "wait_ms": 30_000});
        let waiting = send(&fx, Some(&ana), "POST", "events", args).await;
        hold.arrived(1);
        hold.release();
        leave(waiting).await;
        freed(&fx, &ana, "POST", "log").await;
    });
}

#[test]
fn leaving_an_event_stream_frees_its_place_at_once() {
    let fx = Fixture::start(
        "sse_keepalive_s = 30\n[net.limits]\nper_identity_streams = 1\n",
        "",
    );
    let ana = person("ana");
    runtime().block_on(async {
        let mut open = send(&fx, Some(&ana), "GET", "events", Value::Null).await;
        assert_eq!(status(&mut open).await, 200);
        leave(open).await;
        freed(&fx, &ana, "GET", "events").await;
    });
}

#[test]
fn a_cancelled_write_keeps_its_place_until_it_is_done() {
    let fx = Fixture::start("[net.limits]\nper_identity_requests = 1\n", "");
    let mut admin = Client::new("project:demo:admin project:demo:read");
    admin.human = Some("ana");
    let hold = Hold::of(&fx.server);
    let public = || fx.server.project("demo").unwrap().is_public();
    runtime().block_on(async {
        let args = json!({"project": "demo", "public": true});
        let write = send(&fx, Some(&admin), "POST", "project_access", args).await;
        hold.arrived(1);
        leave(write).await;
        assert_eq!(status(&mut post(&fx, Some(&admin), "log").await).await, 429);
        assert!(!public(), "still to be done");
        hold.release();
        freed(&fx, &admin, "POST", "log").await;
        assert!(public(), "it ran to the end");
    });
}

#[test]
fn the_configured_ceiling_answers_429_and_goes_on_record_once() {
    let fx = Fixture::start("max_dpop_proofs = 3", "");
    runtime().block_on(async {
        for _ in 0..3 {
            let mut conn = post(&fx, Some(&person("ana")), "log").await;
            assert_eq!(status(&mut conn).await, 200);
        }
        for human in ["ana", "bob", "carl"] {
            let mut conn = post(&fx, Some(&person(human)), "log").await;
            assert_eq!(status(&mut conn).await, 429);
        }
    });
    assert_eq!(fx.access_log().matches("max_dpop_proofs").count(), 1);
}

#[test]
fn a_person_over_their_share_of_proofs_gets_429_and_a_light_one_does_not() {
    TEST_CAPS.set(Some((3, 6, 1, usize::MAX)));
    let fx = Fixture::start("", "");
    TEST_CAPS.set(None);
    runtime().block_on(async {
        // Two persons fill the whole memory.
        for human in ["ana", "bob"] {
            for _ in 0..3 {
                let mut conn = post(&fx, Some(&person(human)), "log").await;
                assert_eq!(status(&mut conn).await, 200);
            }
        }
        let reply = fx
            .call(&person("ana"), false, "log", json!({"project": "demo"}))
            .await;
        assert_eq!(reply.status, 429);
        assert_eq!(reply.json()["error"]["details"]["reason"], "dpop_proofs");
        assert!(reply.headers.contains_key("retry-after"));
        let light = fx
            .call(&person("carl"), false, "log", json!({"project": "demo"}))
            .await;
        assert_eq!(light.status, 200);
    });
}

/// A request of `who` for `op`, as forwarded for `from` when it is given.
async fn asked(fx: &Fixture, who: &Client, project: &str, from: Option<&str>) -> u16 {
    let headers: Vec<(&str, &str)> = from.map(|a| ("x-forwarded-for", a)).into_iter().collect();
    let args = json!({"project": project});
    fx.call_id(who, false, "log", args, &unique(), &headers)
        .await
        .status
}

/// One request with its proof, to be sent as many times as wanted.
fn signed(fx: &Fixture, who: &Client, op: &str, args: Value) -> impl Fn() -> Request<Full<Bytes>> {
    let token = who.token(fx, 300);
    let path = format!("/v1/{op}");
    let htu = format!("{}{path}", super::e2e::PUBLIC);
    let p = proof(&who.key, "POST", &htu, &token, now_s(), &unique());
    let body = json!({"id": unique(), "op": op, "args": args}).to_string();
    move || {
        let body = body.clone().into_bytes();
        Fixture::request("POST", &path, Some(&token), Some(&p), body)
    }
}

#[test]
fn a_proof_whose_request_was_refused_as_busy_cannot_be_used_again() {
    let fx = Fixture::start("[net.limits]\nper_identity_requests = 1\n", "");
    let ana = person("ana");
    let hold = Hold::of(&fx.server);
    let refused = signed(&fx, &ana, "log", json!({"project": "demo"}));
    runtime().block_on(async {
        let mut first = post(&fx, Some(&ana), "log").await;
        hold.arrived(1);
        assert_eq!(fx.exec(false, refused()).await.status, 429);
        hold.release();
        assert_eq!(status(&mut first).await, 200);
        freed(&fx, &ana, "POST", "log").await;
        assert_eq!(fx.exec(false, refused()).await.status, 401);
    });
}

#[test]
fn a_proof_whose_request_was_forbidden_or_malformed_cannot_be_used_again() {
    let fx = Fixture::start("", "");
    let bob = person("bob");
    runtime().block_on(async {
        for (op, args, refusal) in [
            ("project_access", json!({"project": "demo"}), 403),
            ("log", json!("not an object"), 400),
        ] {
            let request = signed(&fx, &bob, op, args);
            assert_eq!(fx.exec(false, request()).await.status, refusal);
            assert_eq!(fx.exec(false, request()).await.status, 401);
        }
    });
}

#[test]
fn an_address_behind_a_trusted_proxy_has_its_own_cap_on_proofs() {
    TEST_CAPS.set(Some((10, 1000, 1, 2)));
    let fx = Fixture::start(
        "behind_proxy = true\ntrusted_proxies = [\"127.0.0.1/32\"]",
        "",
    );
    TEST_CAPS.set(None);
    runtime().block_on(async {
        let from = Some("203.0.113.7");
        assert_eq!(asked(&fx, &person("ana"), "demo", from).await, 200);
        assert_eq!(asked(&fx, &person("bob"), "demo", from).await, 200);
        assert_eq!(asked(&fx, &person("carl"), "demo", from).await, 429);
        let elsewhere = Some("203.0.113.8");
        assert_eq!(asked(&fx, &person("carl"), "demo", elsewhere).await, 200);
        // The proxy speaking for itself is not an address to count.
        for _ in 0..5 {
            assert_eq!(asked(&fx, &person("dora"), "demo", None).await, 200);
        }
    });
}

#[test]
fn the_people_a_listed_client_carries_share_no_address() {
    TEST_CAPS.set(Some((10, 1000, 1, 2)));
    // As a web client: the exception names the service, its client also signs the people's tokens.
    let fx = Fixture::start(
        &format!(
            "[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"web-app\"\n",
            super::ISS
        ),
        "",
    );
    TEST_CAPS.set(None);
    runtime().block_on(async {
        for human in ["ana", "bob", "carl", "dora"] {
            assert_eq!(asked(&fx, &person(human), "demo", None).await, 200);
        }
    });
}

#[test]
fn refusals_for_room_do_not_flood_the_access_log() {
    TEST_CAPS.set(Some((1, 1000, 1, usize::MAX)));
    let fx = Fixture::start("", "");
    TEST_CAPS.set(None);
    let ana = person("ana");
    runtime().block_on(async {
        assert_eq!(asked(&fx, &ana, "demo", None).await, 200);
        for _ in 0..20 {
            assert_eq!(asked(&fx, &ana, "demo", None).await, 429);
        }
    });
    assert_eq!(fx.access_log().matches("TooBusy").count(), 1);
}

#[test]
fn health_says_that_the_clock_went_back() {
    let fx = Fixture::start("", "");
    let health = || fx.local("health", json!({})).to_string();
    assert!(!health().contains("retrocedió"));
    let replay = crate::net::dpop::Replay::default();
    replay.set_back_for_test(fx.server.dpop_clock.get().unwrap(), 100);
    assert!(health().contains("retrocedió 100 s"), "{}", health());
}

#[test]
fn an_exception_may_hold_the_dpop_proofs_it_was_given() {
    let limits = format!(
        "[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"web-app\"\n\
         dpop_proofs = 6\n",
        super::ISS
    );
    TEST_CAPS.set(Some((3, 1000, 1, usize::MAX)));
    let fx = Fixture::start(&limits, "");
    TEST_CAPS.set(None);
    runtime().block_on(async {
        for (sub, passing) in [("web-app", 6), ("agent-x", 3)] {
            let mut who = Client::new("all:read");
            who.sub = sub;
            let mut passed = 0;
            for _ in 0..8 {
                let r = fx
                    .call(&who, false, "log", json!({"project": "demo"}))
                    .await;
                passed += u32::from(r.status == 200);
            }
            assert_eq!(passed, passing, "{sub}");
        }
    });
}
