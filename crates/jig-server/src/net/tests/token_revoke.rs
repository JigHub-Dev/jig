//! `token_revoke` over the network: who may ask it, what it refuses from then on and what it closes.

use std::time::Duration;

use http_body_util::BodyExt;
use serde_json::json;

use super::e2e::{Client, Fixture, PUBLIC, Reply};
use super::{now_s, proof, unique};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn bot() -> Client {
    let mut bot = Client::new("all:read");
    bot.sub = "bot";
    bot
}

async fn log_with(fx: &Fixture, who: &Client, iat: u64) -> Reply {
    let token = who.token_at(fx, iat, 300);
    let htu = format!("{PUBLIC}/v1/log");
    let p = proof(&who.key, "POST", &htu, &token, now_s(), &unique());
    let body = json!({"id": unique(), "op": "log", "args": {"project": "demo"}});
    let req = Fixture::request(
        "POST",
        "/v1/log",
        Some(&token),
        Some(&p),
        body.to_string().into(),
    );
    fx.exec(true, req).await
}

#[test]
fn older_tokens_of_that_sub_are_refused_at_once() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let (bot, other) = (bot(), Client::new("all:read"));
        let now = now_s();
        assert_eq!(log_with(&fx, &bot, now - 20).await.status, 200);
        let args = json!({"sub": "bot", "before": now - 10});
        for (scope, status) in [
            ("all:read all:runners", 403),
            ("project:demo:*", 403),
            ("all:tokens", 200),
        ] {
            let reply = fx
                .call(&Client::new(scope), true, "token_revoke", args.clone())
                .await;
            assert_eq!(reply.status, status, "{scope}: {:?}", reply.json());
        }
        assert_eq!(log_with(&fx, &bot, now - 20).await.status, 401);
        assert_eq!(log_with(&fx, &bot, now - 10).await.status, 200);
        assert_eq!(log_with(&fx, &other, now - 20).await.status, 200);
        let admin = Client::new("all:admin");
        let reply = fx.call(&admin, true, "token_revoke", args).await;
        assert_eq!(reply.json()["result"]["revoked"], true);
    });
}

#[test]
fn an_open_stream_of_that_sub_ends() {
    let fx = Fixture::start("sse_keepalive_s = 30", "");
    runtime().block_on(async {
        let response = fx.sse(&bot(), "project=demo").await;
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        fx.local("token_revoke", json!({"sub": "bot", "before": now_s() + 1}));
        let mut seen = String::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), body.frame()).await;
            let Some(Ok(frame)) = frame.expect("the stream did not end") else {
                break;
            };
            if let Some(data) = frame.data_ref() {
                seen.push_str(&String::from_utf8_lossy(data));
            }
        }
        assert!(seen.contains("token_revoked"), "{seen}");
    });
}
