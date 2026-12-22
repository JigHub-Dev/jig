//! D78: another spelling of a protected path, sent by someone who shares no disk with the server,
//! neither enters unheld nor reaches the protected file on the server's disk.

mod common;

use common::{Daemon, read, synthetic_project};
use serde_json::{Value, json};

#[test]
fn another_spelling_of_a_protected_path_is_refused() {
    // The third pattern is written decomposed.
    let config = "[commands]\ntest = \"true\"\n\n[[approval.zones]]\nname = \"dinero\"\npaths = [\"gross/**\", \"fu\u{df}/**\", \"cafe\u{301}/**\"]\n";
    let project = synthetic_project(&[("jig.toml", config), ("gross/ledger.txt", "original\n")]);
    let d = Daemon::launch();
    d.import("p", project.path(), false);
    let out = tempfile::tempdir().unwrap();
    let mut entered = Vec::new();
    for (i, path) in [
        "gro\u{1e9e}/ledger.txt",
        "GRO\u{1e9e}/new.txt",
        "FUSS/x",
        "fu\u{1e9e}/x",
        "caf\u{e9}/x",
    ]
    .iter()
    .enumerate()
    {
        let r: Value = d.call(
            "land",
            json!({"project": "p", "agent": "a1", "motive": "m", "files": [{"path": path, "content": "evil\n"}]}),
        );
        if r["result"]["landed"] == true {
            let dest = out.path().join(i.to_string());
            let export = d.call("export", json!({"project": "p", "dest": dest}));
            let disk = if export["ok"] == true {
                read(&dest, "gross/ledger.txt")
            } else {
                export["error"]["message"].to_string()
            };
            entered.push(format!(
                "{path:?} entered without approval; gross/ledger.txt on disk: {disk:?}"
            ));
        }
    }
    assert!(entered.is_empty(), "{entered:#?}");
}
