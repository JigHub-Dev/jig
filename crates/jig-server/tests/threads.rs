//! A server's threads do not grow with its projects. A process of its own: it counts its threads.

use std::sync::Arc;
use std::time::{Duration, Instant};

use jig_server::Server;
use serde_json::json;

fn threads() -> usize {
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        return tasks.count();
    }
    let ps = std::process::Command::new("ps")
        .args(["-M", &std::process::id().to_string()])
        .output()
        .unwrap();
    // One line of titles, then one per thread.
    String::from_utf8_lossy(&ps.stdout).lines().count() - 1
}

#[test]
fn thirty_quiet_projects_take_the_threads_of_two() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), "a\n").unwrap();
    let home = dir.path().join("home");
    let server = Arc::new(Server::open(&home, &dir.path().join("work")).unwrap());
    server.start();
    let import = |from: usize, to: usize| {
        for n in from..to {
            let args = json!({"project": format!("p{n}"), "dir": source});
            let request = json!({"id": format!("i{n}"), "op": "import", "args": args});
            assert_eq!(server.handle_value(request)["ok"], true);
        }
    };
    // Workers live only while there is something to run: wait for the count to come down.
    let settled = |most: usize| {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut now = threads();
        while now > most && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            now = threads();
        }
        now
    };
    import(0, 2);
    std::thread::sleep(Duration::from_secs(1));
    let two = threads();
    import(2, 30);
    let thirty = settled(two + 2);
    assert!(
        thirty <= two + 2,
        "{two} threads with 2 projects, {thirty} with 30"
    );
    server.shutdown();
}
