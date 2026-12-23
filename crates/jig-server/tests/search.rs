//! F10: search by meaning against a real `jigd`, with the deterministic lexical embedder (no model is
//! installed in the temporary home, nothing leaves the machine).

mod common;

use std::time::{Duration, Instant};

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const NET: &str = "/// Where the client address comes from.\nfn client_ip(req: &Request) -> IpAddr {\n    // Trust X-Forwarded-For only behind our proxy.\n    req.header(\"x-forwarded-for\").unwrap_or(req.peer_addr())\n}\n";
const BILLING: &str = "struct Invoice {\n    total_cents: i64,\n}\n\nfn invoice_total(items: &[Item]) -> i64 {\n    items.iter().map(|i| i.price_cents).sum()\n}\n";

fn setup(env: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch_with_env(&[], env);
    let p = synthetic_project(&[("src/net.rs", NET), ("src/billing.rs", BILLING)]);
    d.import("p", p.path(), false);
    (d, p)
}

fn land(d: &Daemon, edits: &[(&str, &str)], motive: &str, notes: Option<&str>) -> u64 {
    let (folder, path) = d.start("p", "tarea", "ana");
    for (rel, text) in edits {
        write(&path, rel, text);
    }
    let mut args = json!({"folder": folder, "agent": "ana", "motive": motive});
    if let Some(n) = notes {
        args["notes"] = json!(n);
    }
    let r = d.ok("land", args);
    assert_eq!(r["landed"], true, "{r}");
    d.ok("release", json!({"folder": folder, "agent": "ana"}));
    r["tx"].as_u64().unwrap()
}

fn search(d: &Daemon, query: &str, mode: &str) -> Value {
    d.ok(
        "search",
        json!({"project": "p", "query": query, "mode": mode}),
    )
}

#[test]
fn answers_with_files_and_changes_and_says_the_engine_is_lexical() {
    let (d, _p) = setup(&[("JIG_SEARCH", "off")]);
    let tx = land(
        &d,
        &[("src/limits.rs", "const WARNING_CAP: usize = 30;\n")],
        "Raise the warning cap",
        Some("Agents were silenced too early by the old cap of 20."),
    );
    let r = search(&d, "¿dónde se calcula la IP del cliente?", "both");
    assert_eq!(r["engine"]["semantic"], false);
    assert!(
        r["engine"]["note"]
            .as_str()
            .unwrap()
            .contains("no hay modelo"),
        "{r}"
    );
    assert_eq!(r["code"][0]["path"], "src/net.rs", "{r}");
    assert!(
        r["code"][0]["snippet"][0]
            .as_str()
            .unwrap()
            .contains("client address"),
        "{r}"
    );
    assert_eq!(r["index"]["state"], "fresh");
    assert_eq!(r["index"]["tip"], r["index"]["trunk_tip"]);

    let r = search(
        &d,
        "qué cambio tocó el tope de avisos warning cap",
        "changes",
    );
    assert_eq!(r["changes"][0]["tx"], tx, "{r}");
    assert_eq!(r["changes"][0]["agent"], "ana");
    assert_eq!(r["code"], json!([]));

    let r = search(&d, "invoice total", "code");
    assert_eq!(r["code"][0]["path"], "src/billing.rs");
    assert_eq!(r["changes"], json!([]));
}

#[test]
fn the_json_answer_has_a_stable_shape_and_repeats_exactly() {
    let (d, _p) = setup(&[("JIG_SEARCH", "off")]);
    let a = search(&d, "client ip", "both");
    let b = search(&d, "client ip", "both");
    assert_eq!(a["code"], b["code"]);
    assert_eq!(a["changes"], b["changes"]);
    let mut keys: Vec<&str> = a.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "changes",
            "code",
            "engine",
            "index",
            "mode",
            "query",
            "reindexed",
            "trunk"
        ]
    );
    let hit = &a["code"][0];
    let mut hk: Vec<&str> = hit
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    hk.sort_unstable();
    assert_eq!(hk, ["end", "path", "score", "snippet", "start"]);
    let ch = &a["changes"][0];
    let mut ck: Vec<&str> = ch.as_object().unwrap().keys().map(String::as_str).collect();
    ck.sort_unstable();
    assert_eq!(
        ck,
        ["agent", "motive", "score", "task", "time_unix_ms", "tx"]
    );
    let bad = d.err(
        "search",
        json!({"project": "p", "query": "x", "mode": "nope"}),
    );
    assert_eq!(bad["code"], "InvalidArgument");
}

#[test]
fn a_new_land_recomputes_only_what_changed() {
    let (d, _p) = setup(&[("JIG_SEARCH", "off")]);
    let first = search(&d, "client ip", "both");
    let rows = first["index"]["rows"].as_u64().unwrap();
    assert!(rows > 30, "{first}");
    assert_eq!(first["index"]["update"]["embedded"].as_u64().unwrap(), rows);

    land(
        &d,
        &[(
            "src/net.rs",
            "fn client_ip_v2(req: &Request) -> IpAddr {\n    req.peer_addr()\n}\n",
        )],
        "Simplify client ip",
        None,
    );
    let second = search(&d, "client ip v2", "both");
    let stats = &second["index"]["update"];
    assert_eq!(stats["files_changed"], 1, "{second}");
    assert_eq!(stats["embedded"], 2, "one chunk and one card: {second}");
    assert_eq!(second["code"][0]["path"], "src/net.rs");
    assert_eq!(second["changes"][0]["motive"], "Simplify client ip");
}

#[test]
fn a_damaged_index_is_rebuilt_and_reindex_starts_from_zero() {
    let (mut d, _p) = setup(&[("JIG_SEARCH", "off")]);
    let before = search(&d, "client ip", "code");
    d.stop();
    let dir = d.home.path().join("search/p/hash-v1-256");
    let vectors = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("vectors."))
        .unwrap()
        .path();
    let mut raw = std::fs::read(&vectors).unwrap();
    raw[0] ^= 0xff;
    std::fs::write(&vectors, raw).unwrap();
    d.restart();
    let after = search(&d, "client ip", "code");
    assert_eq!(after["code"], before["code"]);
    assert!(
        after["index"]["update"]["embedded"].as_u64().unwrap() > 30,
        "rebuilt: {after}"
    );

    // `--reindex` throws the index away and builds it again.
    let r = d.ok(
        "search",
        json!({"project": "p", "query": "client ip", "mode": "code", "reindex": true}),
    );
    assert_eq!(r["reindexed"], true);
    assert_eq!(r["index"]["update"]["embedded"], r["index"]["rows"]);
    assert_eq!(r["code"], before["code"]);
    // Missing directory: the same.
    d.stop();
    std::fs::remove_dir_all(&dir).unwrap();
    d.restart();
    assert_eq!(search(&d, "client ip", "code")["code"], before["code"]);
}

#[test]
fn land_does_not_wait_for_the_index() {
    // The background indexer is held back for 6 s; a land must come back long before.
    let (d, _p) = setup(&[("JIG_SEARCH_TEST_DELAY_MS", "6000")]);
    let started = Instant::now();
    let tx = land(
        &d,
        &[("src/new.rs", "fn brand_new() {}\n")],
        "A change",
        None,
    );
    assert!(
        started.elapsed() < Duration::from_millis(4500),
        "land took {:?}",
        started.elapsed()
    );
    let status = d.ok("search", json!({"project": "p"}));
    assert_ne!(
        status["index"]["state"], "fresh",
        "the index cannot be ready yet: {status}"
    );
    // The background indexer gets there by itself.
    assert!(
        wait_until(Duration::from_secs(40), || {
            let s = d.ok("search", json!({"project": "p"}));
            s["index"]["tip"] == json!(tx) && s["index"]["state"] == "fresh"
        }),
        "the index did not catch up"
    );
}

#[test]
fn turned_off_a_search_from_the_network_builds_nothing() {
    let (d, _p) = setup(&[("JIG_SEARCH", "off")]);
    let r = d.call(
        "search",
        json!({"project": "p", "query": "client ip", "over_network": true}),
    );
    assert_eq!(r["error"]["details"]["reason"], "search_off", "{r}");
    assert!(!d.home.path().join("search/p").exists());
}

#[test]
fn an_index_that_does_not_fit_the_ceiling_is_refused_and_the_rest_works() {
    let (mut d, _p) = setup(&[("JIG_SEARCH", "off")]);
    d.stop();
    std::fs::write(
        d.home.path().join("jigd.toml"),
        "[memory]\nindex_cache_mb = 0\n",
    )
    .unwrap();
    d.restart();
    let r = d.call("search", json!({"project": "p", "query": "client ip"}));
    assert_eq!(r["error"]["details"]["reason"], "search_too_large", "{r}");
    d.ok("tree", json!({"project": "p"}));
}
