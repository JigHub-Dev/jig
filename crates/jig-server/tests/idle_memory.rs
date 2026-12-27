//! A quiet server lets its caches go. A process of its own: they are shared by all servers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use jig_server::Server;
use serde_json::json;

#[test]
fn a_server_without_requests_lets_go_of_the_manifests_and_search_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), "a\n").unwrap();
    let server = Server::open(&dir.path().join("home"), &dir.path().join("work"))
        .unwrap()
        .with_idle_release(Duration::from_millis(300));
    let server = Arc::new(server);
    let ask = |op: &str, args: serde_json::Value| {
        let answer = server.handle_value(json!({"id": op, "op": op, "args": args}));
        assert_eq!(answer["ok"], true, "{answer}");
    };
    ask("import", json!({"project": "p", "dir": source}));
    ask("tree", json!({"project": "p"}));
    ask("search", json!({"project": "p", "query": "a"}));
    ask("start", json!({"project": "p", "task": "t", "agent": "x"}));
    ask("stats", json!({"project": "p"}));
    ask(
        "trunk_blobs",
        json!({"project": "p", "tx": 1, "hashes": []}),
    );
    assert_eq!(server.folder_caches_held(), 1);
    assert!(jig_server::other_caches_held().2 > 0);
    assert!(jig_store::manifest_cache_held() > 0);
    assert!(jig_server::search_cache_held() > 0);
    server.start();
    let deadline = Instant::now() + Duration::from_secs(10);
    while (jig_store::manifest_cache_held() > 0
        || jig_server::search_cache_held() > 0
        || server.folder_caches_held() > 0
        || jig_server::other_caches_held() != (0, 0, 0))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(jig_store::manifest_cache_held(), 0);
    assert_eq!(jig_server::search_cache_held(), 0);
    assert_eq!(server.folder_caches_held(), 0);
    assert_eq!(jig_server::other_caches_held(), (0, 0, 0));
    ask("stats", json!({"project": "p"}));
    ask("status", json!({"folder": "p-01", "agent": "x"}));
    ask("search", json!({"project": "p", "query": "a"}));
    ask("tree", json!({"project": "p"}));
    server.shutdown();
}
