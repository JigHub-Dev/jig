//! Against a real listener: a caller that takes a piece of a bundle slowly gets all of it, and one
//! that does not take it at all loses its connection and frees its place.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::Response;
use hyper::body::Incoming;
use serde_json::{Value, json};

use super::e2e::{Client, Fixture, PUBLIC};
use super::{now_s, proof, unique};
use crate::answer::PIECES;

fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A project `big` of `len` bytes that do not compress.
fn fixture(len: usize, window_ms: u64) -> Fixture {
    let fx = Fixture::start("idle_timeout_s = 2", "");
    let source = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("big.bin"), noise(len)).unwrap();
    fx.local("import", json!({"project": "big", "dir": source.path()}));
    fx.server.send_window_ms.store(window_ms, Ordering::SeqCst);
    fx
}

/// Asks for a piece and leaves the body unread.
async fn ask(fx: &Fixture, me: &Client, h2: bool) -> Response<Incoming> {
    let token = me.token(fx, 300);
    let p = proof(
        &me.key,
        "POST",
        &format!("{PUBLIC}/v1/git_bundle"),
        &token,
        now_s(),
        &unique(),
    );
    let body = json!({"id": unique(), "op": "git_bundle", "args": {"project": "big"}})
        .to_string()
        .into_bytes();
    let req = Fixture::request("POST", "/v1/git_bundle", Some(&token), Some(&p), body);
    fx.send(h2, req).await
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn a_slow_download_of_a_piece_finishes() {
    // Some 4 MB of answer at about 100 KB/s, past the idle timeout and several windows. The kernel
    // lets the server write in bursts of hundreds of KB, seconds apart: the window has to hold
    // several of them, more so on a loaded machine.
    let fx = fixture(3 << 20, 15_000);
    let me = Client::new("all:read");
    runtime().block_on(async {
        let mut body = ask(&fx, &me, false).await.into_body();
        let started = Instant::now();
        let mut got = 0;
        while let Some(frame) = body.frame().await {
            let frame = frame.unwrap_or_else(|e| {
                panic!(
                    "cut while moving at {got} after {:?}: {e}",
                    started.elapsed()
                )
            });
            got += frame.data_ref().map_or(0, |d| d.len());
            let due = Duration::from_micros(got as u64 * 10);
            tokio::time::sleep(due.saturating_sub(started.elapsed())).await;
        }
        assert!(got > 4_000_000, "{got}");
        assert!(started.elapsed() > Duration::from_secs(30));
    });
}

#[test]
fn a_piece_nobody_takes_costs_the_connection_and_frees_its_place() {
    // The window has to outlast asking for every piece and one more, also on a loaded machine:
    // that is why this takes over 5 s.
    let fx = fixture(5 << 20, 10_000);
    let me = Client::new("all:read");
    runtime().block_on(async {
        // As many as there are places, each one left with its answer unread.
        let mut held = Vec::new();
        for _ in 0..PIECES {
            held.push(ask(&fx, &me, true).await);
        }
        let args = json!({"project": "big"});
        let refused = fx.call(&me, true, "git_bundle", args.clone()).await;
        assert_eq!(
            refused.json()["error"]["details"]["reason"],
            Value::from("bundle_busy"),
            "{}",
            refused.status
        );
        let started = Instant::now();
        while fx.server.pieces.held() > 0 {
            assert!(started.elapsed() < Duration::from_secs(60), "never cut");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for response in held {
            assert!(response.into_body().collect().await.is_err());
        }
        let after = fx.call(&me, true, "git_bundle", args).await;
        assert_eq!(after.status, 200);
    });
}

#[test]
fn what_is_computed_for_a_connection_that_closes_stops() {
    let fx = Fixture::start("", "");
    for n in 0..20 {
        let folder = fx.local(
            "start",
            json!({"project": "demo", "task": format!("t{n}"), "agent": "a"}),
        );
        let path = std::path::Path::new(folder["path"].as_str().unwrap());
        std::fs::write(path.join(format!("n{n}.txt")), "n\n").unwrap();
        fx.local(
            "land",
            json!({"folder": folder["folder"], "agent": "a", "motive": "m"}),
        );
    }
    fx.server.stop_probe.delay_ms.store(200, Ordering::SeqCst);
    let me = Client::new("all:read");
    let steps = || fx.server.stop_probe.steps.load(Ordering::SeqCst);
    let asking = runtime();
    asking.block_on(async {
        let args = json!({"project": "demo", "sync": true});
        let call = fx.call(&me, false, "git_mirror", args);
        let cut = tokio::time::timeout(Duration::from_millis(900), call).await;
        assert!(cut.is_err(), "answered before the caller left");
    });
    // Its connections close with it.
    drop(asking);
    std::thread::sleep(Duration::from_millis(600));
    let seen = steps();
    assert!(seen >= 1, "never ran");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(steps(), seen, "still computing");
    let mirror = fx.local("git_mirror", json!({"project": "demo"}));
    assert_eq!(mirror["exported_up_to"], 0, "{mirror}");
}
