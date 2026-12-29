//! A folder the server took for a request's own files does not stay busy after a crash; a folder
//! somebody took with `start` is never touched.

mod common;

use std::time::Duration;

use common::{Daemon, send_and_forget, synthetic_project, wait_until, write};
use serde_json::{Value, json};

fn cards(d: &Daemon) -> Vec<Value> {
    let dir = d.home.path().join("projects/demo/folders");
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
        .collect()
}

#[test]
fn a_restart_releases_the_folder_of_a_killed_inline_land_and_no_other() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"sleep 20\"\n")]);
    d.import("demo", project.path(), true);
    let (mine, path) = d.start("demo", "mine", "a1");
    write(&path, "draft.txt", "x\n");
    let tip = d.tip("demo");

    let stream = send_and_forget(
        &d.socket(),
        "slow",
        "land",
        json!({"project": "demo", "motive": "m", "agent": "a1",
            "files": [{"path": "new.txt", "content": "n\n"}]}),
    );
    let other = |d: &Daemon| {
        cards(d)
            .into_iter()
            .find(|c| c["id"] != mine.as_str() && c["id"] != "_batch" && c["state"] == "busy")
    };
    assert!(wait_until(Duration::from_secs(30), || other(&d).is_some()));
    // Long enough for the files to be written and `check` to be running.
    std::thread::sleep(Duration::from_secs(1));
    let held = other(&d).unwrap_or_else(|| {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line).unwrap();
        panic!("the land did not stay in flight: {line} {:?}", cards(&d))
    })["id"]
        .clone();
    d.crash_and_restart();
    // The server answers before it has opened every project.
    wait_until(Duration::from_secs(30), || {
        cards(&d)
            .iter()
            .any(|c| c["id"] == held && c["state"] == "free")
    });

    let all = cards(&d);
    let card = |id: &Value| all.iter().find(|c| c["id"] == *id).unwrap();
    assert_eq!(card(&held)["state"], "free", "{}", card(&held));
    let kept = card(&json!(mine));
    assert_eq!(kept["state"], "busy", "{kept}");
    assert_eq!(kept["task"], "mine");
    assert!(path.join("draft.txt").exists());
    assert_eq!(d.tip("demo"), tip);
}
