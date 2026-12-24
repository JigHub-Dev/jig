//! A server that never has a quiet spell still lets go of what is not used. A process of its own:
//! the caches are shared by all servers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use jig_server::Server;
use serde_json::json;

#[test]
fn a_project_nobody_reads_leaves_memory_while_another_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::open(&dir.path().join("home"), &dir.path().join("work"))
        .unwrap()
        .with_idle_release(Duration::from_millis(200));
    let server = Arc::new(server);
    let ask = |op: &str, args: serde_json::Value| {
        let answer = server.handle_value(json!({"id": op, "op": op, "args": args}));
        assert_eq!(answer["ok"], true, "{op}: {answer}");
    };
    for (project, files) in [("used", 3), ("left", 200)] {
        let source = dir.path().join(project);
        std::fs::create_dir_all(&source).unwrap();
        for n in 0..files {
            std::fs::write(source.join(format!("{n}.txt")), format!("{n}\n")).unwrap();
        }
        ask("import", json!({"project": project, "dir": source}));
    }
    ask("tree", json!({"project": "used"}));
    ask("tree", json!({"project": "left"}));
    ask("search", json!({"project": "left", "query": "1"}));
    let both = jig_store::manifest_cache_held();
    assert!(jig_server::search_cache_held() > 0);

    server.start();
    let started = Instant::now();
    // What the web asks of every project all day must not count as using it.
    let polled = [
        "trunks",
        "approvals",
        "queue",
        "folders",
        "board",
        "notices",
        "usage",
        "concerns",
        "verify_status",
        "projects",
    ];
    let mut held = both;
    while (held * 10 > both || jig_server::search_cache_held() > 0)
        && started.elapsed() < Duration::from_secs(10)
    {
        ask("tree", json!({"project": "used"}));
        for op in polled {
            ask(op, json!({"project": "left"}));
        }
        std::thread::sleep(Duration::from_millis(20));
        held = jig_store::manifest_cache_held();
    }
    assert!(held * 10 <= both, "held {held} of {both}");
    assert!(held > 0, "the project in use lost its tree");
    assert_eq!(jig_server::search_cache_held(), 0);
    ask("tree", json!({"project": "left"}));
    ask("search", json!({"project": "left", "query": "1"}));
    server.shutdown();
}
