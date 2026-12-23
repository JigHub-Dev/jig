//! `SIGTERM`: what is being served finishes, nothing new is taken and `jigd` ends cleanly.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::{Daemon, send_and_forget, synthetic_project, write};
use serde_json::{Value, json};

fn terminate(d: &Daemon) {
    let status = Command::new("kill")
        .args(["-TERM", &d.pid().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_land_in_flight_finishes_new_work_is_refused_and_the_server_ends() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"sleep 3\"\n")]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "uno", "a1");
    write(&p, "new.txt", "x\n");
    let stream = send_and_forget(
        &d.socket(),
        "slow",
        "land",
        json!({"folder": f, "motive": "m"}),
    );
    std::thread::sleep(Duration::from_secs(1));
    terminate(&d);
    std::thread::sleep(Duration::from_millis(500));

    let refused = d.call("log", json!({"project": "demo"}));
    assert_eq!(refused["error"]["code"], "Unavailable", "{refused}");
    assert_eq!(refused["error"]["details"]["reason"], "shutting_down");
    // How long the client may have to wait for what is in flight (`[server] shutdown_grace_s`).
    assert_eq!(refused["error"]["details"]["grace_s"], 30, "{refused}");

    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line).unwrap();
    let landed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(landed["ok"], true, "{landed}");

    let started = Instant::now();
    let status = loop {
        if let Some(status) = d.exit_status() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "jigd sigue");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    assert!(!d.socket().exists());
}
