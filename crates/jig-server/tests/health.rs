//! `health` (phase 1, operation): the server's own verdict, and a backup taken from a home a real `jigd` serves.

mod common;

use std::os::unix::fs::FileExt;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn problems(h: &Value) -> Vec<String> {
    h["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].as_str().unwrap().to_string())
        .collect()
}

/// What `status` should be when the test itself raised no problem: `ok`, or `warn` when the only warnings are about
/// the disk of the machine the test runs on (a full build machine is not a failure of `health`).
fn calm(h: &Value) -> &'static str {
    let host_only = problems(h).iter().all(|p| p.contains("disco"));
    if h["status"] == "warn" && host_only {
        "warn"
    } else {
        "ok"
    }
}

#[test]
fn health_describes_the_server_and_judges_the_backups() {
    let d = Daemon::launch();
    let project = synthetic_project(&[
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
        ("a.txt", "a\n"),
    ]);
    d.import("demo", project.path(), true);

    let h = d.ok("health", json!({}));
    assert_eq!(h["status"], calm(&h), "{h}");
    assert_eq!(h["projects"][0]["name"], "demo");
    assert_eq!(h["projects"][0]["tip"], 1);
    assert_eq!(h["projects"][0]["queue"]["waiting"], 0);
    assert_eq!(h["projects"][0]["verify"]["mode"], "manual");
    assert!(h["server"]["pid"].as_u64().unwrap() > 0);
    assert!(h["server"]["build"].as_str().unwrap().len() >= 8);
    assert!(h["store_bytes"].as_u64().unwrap() > 0);
    assert!(h["broken"].as_array().unwrap().is_empty());
    assert!(h["backups"].is_null(), "no backup check unless asked");

    // An empty destination is a warning.
    let dest = tempfile::tempdir().unwrap();
    let ask = json!({"backup_dir": dest.path()});
    let h = d.ok("health", ask.clone());
    assert_eq!(h["status"], "warn", "{h}");
    assert!(
        problems(&h).iter().any(|p| p.contains("no hay respaldos")),
        "{h}"
    );

    // A backup of the live home (the server keeps running and keeps landing), then it is fresh.
    let (folder, path) = d.start("demo", "cambio", "agente");
    write(&path, "b.txt", "b\n");
    d.ok(
        "land",
        json!({"folder": folder, "agent": "agente", "motive": "b"}),
    );
    let report = jig_store::backup(
        d.home.path(),
        dest.path(),
        &jig_store::BackupOptions::default(),
    )
    .unwrap();
    assert_eq!(report.manifest.projects[0].tip, 2);
    let h = d.ok("health", ask);
    assert_eq!(h["status"], calm(&h), "{h}");
    assert_eq!(h["backups"]["count"], 1);
    assert_eq!(h["backups"]["latest"]["projects"][0]["tip"], 2);
}

#[test]
fn a_project_that_did_not_open_makes_the_server_critical() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
        ("a.txt", "a\n"),
    ]);
    d.import("demo", project.path(), true);
    d.stop();
    let log = d.home.path().join("projects/demo/log/trunk.log");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&log)
        .unwrap()
        .write_all_at(&[0u8; 8], 0)
        .unwrap();
    d.restart();
    let h = d.ok("health", json!({}));
    assert_eq!(h["status"], "crit", "{h}");
    assert_eq!(h["broken"][0]["name"], "demo");
    assert!(problems(&h).iter().any(|p| p.contains("no abrió")), "{h}");
}
