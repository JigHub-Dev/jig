//! D78: a trunk that already holds two names some disk takes for one (it entered before the rule)
//! stays readable everywhere, can be fixed by a normal `land`, and takes no third spelling.

mod common;

use common::{Daemon, synthetic_project};
use jig_store::{BackupOptions, RestoreOptions, Store};
use jig_types::{Entry, RelPath, TxId};
use serde_json::{Value, json};

const OLD: &str = "gross/ledger.txt";
const SECOND: &str = "gro\u{1e9e}/ledger.txt";

fn with_pair() -> Daemon {
    pair_in(&[(OLD, "one\n")])
}

/// A project whose `@2` holds both, written into the store the way an older server accepted it.
fn pair_in(files: &[(&str, &str)]) -> Daemon {
    let project = synthetic_project(files);
    let mut d = Daemon::launch();
    d.import("p", project.path(), false);
    d.stop();
    let store = Store::open(d.home.path(), "p").unwrap();
    let mut record = store.record(TxId(1)).unwrap();
    let before = store.manifest(TxId(1)).unwrap();
    let mut after = before.clone();
    let entry = Entry {
        hash: store.put_bytes(b"two\n").unwrap(),
        size: 4,
        ..*before.get(&RelPath::new(OLD).unwrap()).unwrap()
    };
    after.insert(RelPath::new(SECOND).unwrap(), entry);
    record.id = TxId(2);
    record.parent = TxId(1);
    record.kind = jig_types::TxKind::Land;
    record.manifest = store.put_manifest(&after).unwrap();
    record.changes = jig_core::diff(&before, &after);
    store.sync_blobs().unwrap();
    assert!(store.append(&record).is_err(), "it cannot enter today");
    store.append_unsynced(&record).unwrap();
    store.sync_log().unwrap();
    drop(store);
    d.restart();
    d
}

fn land(d: &Daemon, files: Value) -> Value {
    d.call(
        "land",
        json!({"project": "p", "agent": "a1", "motive": "m", "files": files}),
    )
}

/// Whether the disk the test runs on takes the two for one.
fn disk_merges(d: &Daemon) -> bool {
    let probe = d.home.path().join("gro\u{df}-probe");
    std::fs::write(&probe, "").unwrap();
    d.home.path().join("GROSS-probe").exists()
}

fn names_both(r: &Value) {
    assert_eq!(r["ok"], false, "{r}");
    let message = r["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("gross") && message.contains("gro\u{1e9e}"),
        "{message}"
    );
}

#[test]
fn an_old_pair_is_read_in_every_way_backed_up_and_restored() {
    let d = with_pair();
    d.ok("log", json!({"project": "p"}));
    d.ok("show", json!({"project": "p", "tx": 2}));
    d.ok("diff", json!({"project": "p", "tx": 2}));
    d.ok("tree", json!({"project": "p"}));
    for path in [OLD, SECOND] {
        d.ok("cat", json!({"project": "p", "path": path}));
        d.ok("why", json!({"project": "p", "path": path}));
        d.ok("blame", json!({"project": "p", "path": path}));
    }
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("tree");
    let export = d.call("export", json!({"project": "p", "dest": dest}));
    if disk_merges(&d) {
        names_both(&export);
        assert!(!dest.exists());
    } else {
        assert_eq!(export["ok"], true, "{export}");
        assert_eq!(std::fs::read_to_string(dest.join(OLD)).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dest.join(SECOND)).unwrap(), "two\n");
    }
    let report = jig_store::backup(
        d.home.path(),
        &out.path().join("backups"),
        &BackupOptions::default(),
    )
    .unwrap();
    let home = out.path().join("restored");
    jig_store::restore(&report.dir, &home, &RestoreOptions::default()).unwrap();
    let restored = Store::open(&home, "p").unwrap();
    assert_eq!(restored.manifest(TxId(2)).unwrap().len(), {
        let tree = restored.manifest(TxId(1)).unwrap();
        tree.len() + 1
    });
}

#[test]
fn a_third_spelling_is_refused_and_deleting_one_of_the_two_enters() {
    let d = with_pair();
    let third = land(&d, json!([{"path": "GROSS/x", "content": "three\n"}]));
    names_both_or_third(&third);
    assert_eq!(d.tip("p"), 2);
    // Another change is not held hostage by the pair.
    let other = land(&d, json!([{"path": "free.txt", "content": "f\n"}]));
    assert_eq!(other["result"]["landed"], true, "{other}");
    let fixed = land(&d, json!([{"path": SECOND, "delete": true}]));
    assert_eq!(fixed["result"]["landed"], true, "{fixed}");
    // The tree is an ordinary one again.
    let (_, folder) = d.start("p", "after", "a2");
    assert_eq!(std::fs::read_to_string(folder.join(OLD)).unwrap(), "one\n");
}

#[test]
fn with_a_check_to_run_the_change_that_removes_one_still_enters() {
    let d = pair_in(&[
        (OLD, "one\n"),
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
    ]);
    let other = land(&d, json!([{"path": "free.txt", "content": "f\n"}]));
    // The check runs over the whole tree on disk: where it merges the two, that is refused.
    if disk_merges(&d) {
        names_both(&other);
    } else {
        assert_eq!(other["result"]["landed"], true, "{other}");
    }
    let fixed = land(&d, json!([{"path": SECOND, "delete": true}]));
    assert_eq!(fixed["result"]["landed"], true, "{fixed}");
}

fn names_both_or_third(r: &Value) {
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(r["error"]["code"], "CaseCollision", "{r}");
}

#[test]
fn a_folder_gets_the_pair_only_where_the_disk_keeps_both() {
    let d = with_pair();
    let start = d.call("start", json!({"project": "p", "task": "t", "agent": "a1"}));
    if disk_merges(&d) {
        names_both(&start);
        return;
    }
    assert_eq!(start["ok"], true, "{start}");
    let folder = start["result"]["folder"].as_str().unwrap().to_string();
    let path = std::path::PathBuf::from(start["result"]["path"].as_str().unwrap());
    let args = json!({"folder": folder, "agent": "a1", "motive": "m"});
    std::fs::create_dir_all(path.join("Gross")).unwrap();
    std::fs::write(path.join("Gross/x"), "three\n").unwrap();
    names_both_or_third(&d.call("land", args.clone()));
    std::fs::remove_dir_all(path.join("Gross")).unwrap();
    // Renaming one of the two, the ordinary way.
    std::fs::rename(path.join("gro\u{1e9e}"), path.join("other")).unwrap();
    let r = d.ok("land", args);
    assert_eq!(r["landed"], true, "{r}");
}
