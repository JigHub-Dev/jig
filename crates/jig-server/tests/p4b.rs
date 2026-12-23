//! Protocol for a web, second part (petition P4): the queue and the batches (P4.3), the runs of the
//! verifier by change (P4.5), the Git index (P4.7) and `blame` through renames (P4.2).

mod common;

use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::json;

fn land_one(
    d: &Daemon,
    agent: &str,
    edits: &[(&str, &str)],
    deletes: &[&str],
    motive: &str,
) -> u64 {
    let (folder, path) = d.start("demo", &format!("tarea de {agent}"), agent);
    for (rel, content) in edits {
        write(&path, rel, content);
    }
    for rel in deletes {
        std::fs::remove_file(path.join(rel)).unwrap();
    }
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": motive}),
    );
    d.ok("release", json!({"folder": folder, "agent": agent}));
    landed["tx"].as_u64().unwrap_or_else(|| panic!("{landed}"))
}

#[test]
fn the_queue_shows_nothing_idle_and_the_batch_that_entered_with_the_same_id_everywhere() {
    let d = Daemon::launch();
    d.import(
        "demo",
        synthetic_project(&[("a.txt", "uno\n")]).path(),
        false,
    );
    let idle = d.ok("queue", json!({"project": "demo"}));
    assert_eq!(idle["waiting"], json!([]));
    assert!(
        idle["running"].is_null() && idle["recent"] == json!([]),
        "{idle}"
    );
    let tx = land_one(&d, "a1", &[("a.txt", "uno\ndos\n")], &[], "dos");
    let q = d.ok("queue", json!({"project": "demo"}));
    let batch = &q["recent"][0];
    assert_eq!(batch["outcome"], "entered", "{q}");
    assert_eq!(batch["txs"], json!([tx]));
    assert_eq!(batch["members"][0]["agent"], "a1");
    assert_eq!(batch["members"][0]["tx"], tx);
    assert!(q["waiting"] == json!([]) && q["running"].is_null());
    // Q3: the same id in `show`, in `log` and in the event.
    let id = batch["batch_id"].as_u64().unwrap();
    let shown = d.ok("show", json!({"project": "demo", "tx": tx}));
    assert_eq!(shown["server_saw"]["batch_id"], id, "{shown}");
    let log = d.ok("log", json!({"project": "demo", "limit": 5}));
    assert_eq!(log["records"][0]["batch_id"], id);
    let events = d.ok(
        "events",
        json!({"project": "demo", "after": 0, "limit": 500}),
    );
    let entered = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "land_entered")
        .unwrap();
    assert_eq!(entered["batch_id"], id);
    // A rejected land is recorded with its outcome and the batch ids only grow.
    let other = land_one(&d, "a2", &[("b.txt", "b\n")], &[], "b");
    let q = d.ok("queue", json!({"project": "demo"}));
    assert_eq!(q["recent"][0]["txs"], json!([other]));
    assert!(q["recent"][0]["batch_id"].as_u64().unwrap() > id);
}

#[test]
fn ten_lands_at_once_all_appear_and_then_close_in_recent() {
    let d = std::sync::Arc::new(Daemon::launch_with(&[]));
    d.import("demo", synthetic_project(&[]).path(), false);
    let n = 10;
    let folders: Vec<(String, std::path::PathBuf)> = (0..n)
        .map(|i| d.start("demo", &format!("t{i}"), &format!("a{i}")))
        .collect();
    for (i, (_, p)) in folders.iter().enumerate() {
        write(p, &format!("f{i}.txt"), "x\n");
    }
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(n + 1));
    let handles: Vec<_> = folders
        .iter()
        .enumerate()
        .map(|(i, (folder, _))| {
            let (d, b, folder) = (d.clone(), barrier.clone(), folder.clone());
            std::thread::spawn(move || {
                b.wait();
                d.ok(
                    "land",
                    json!({"folder": folder, "agent": format!("a{i}"), "motive": "m"}),
                )["tx"]
                    .as_u64()
                    .unwrap()
            })
        })
        .collect();
    barrier.wait();
    // While they enter, the queue is readable and never blocks them.
    let mut seen = 0;
    wait_until(Duration::from_secs(20), || {
        let q = d.ok("queue", json!({"project": "demo"}));
        seen = seen.max(
            q["waiting"].as_array().unwrap().len()
                + q["running"]["members"].as_array().map_or(0, Vec::len),
        );
        q["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["txs"].as_array().unwrap().len())
            .sum::<usize>()
            == n
    });
    let mut txs: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    txs.sort();
    let q = d.ok("queue", json!({"project": "demo"}));
    let mut recent: Vec<u64> = q["recent"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|b| {
            b["txs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_u64().unwrap())
        })
        .collect();
    recent.sort();
    assert_eq!(recent, txs, "{q}");
    assert!(seen >= 1);
}

#[test]
fn the_index_of_the_git_mirror_never_invents_a_commit_and_matches_git() {
    if !std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("AVISO: git no está instalado; se salta la prueba del índice");
        return;
    }
    let d = Daemon::launch();
    d.import(
        "demo",
        synthetic_project(&[("a.txt", "uno\n")]).path(),
        false,
    );
    // Before any export nothing is exported and nothing is exported by asking.
    let none = d.ok("git_mirror", json!({"project": "demo"}));
    assert!(
        none["head_commit"].is_null() && none["path"].is_null(),
        "{none}"
    );
    assert_eq!(
        (none["exported_up_to"].clone(), none["lag"].clone()),
        (json!(0), json!(1))
    );
    assert!(
        !d.home.path().join("projects/demo/git-mirror").exists(),
        "leer no exporta"
    );
    let idx = d.ok("git_index", json!({"project": "demo"}));
    assert_eq!(
        idx["entries"],
        json!([{"tx": 1, "commit": null, "exported": false, "origin_commit": null}])
    );
    let t2 = land_one(&d, "a1", &[("a.txt", "uno\ndos\n")], &[], "dos");
    let synced = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    assert_eq!(
        (synced["exported_up_to"].clone(), synced["lag"].clone()),
        (json!(t2), json!(0))
    );
    let path = synced["path"].as_str().unwrap().to_string();
    let git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&path)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // G1/G4: every entry is the commit git says, and log/show carry it.
    let idx = d.ok("git_index", json!({"project": "demo", "from": 1, "to": t2}));
    for e in idx["entries"].as_array().unwrap() {
        let tx = e["tx"].as_u64().unwrap();
        assert_eq!(
            e["commit"].as_str().unwrap(),
            git(&["rev-parse", &format!("main~{}", t2 - tx)]),
            "{e}"
        );
        assert_eq!(e["exported"], true);
    }
    let log = d.ok("log", json!({"project": "demo", "limit": 10}));
    for r in log["records"].as_array().unwrap() {
        assert_eq!(r["git_exported"], true);
        assert_eq!(
            r["git_commit"].as_str().unwrap(),
            git(&[
                "rev-parse",
                &format!("main~{}", t2 - r["tx"].as_u64().unwrap())
            ])
        );
    }
    // G2: a new change is in the trunk but not in the mirror until the next export.
    let t3 = land_one(&d, "a1", &[("a.txt", "uno\ndos\ntres\n")], &[], "tres");
    let m = d.ok("git_mirror", json!({"project": "demo"}));
    assert_eq!(
        (
            m["exported_up_to"].clone(),
            m["lag"].clone(),
            m["tip"].clone()
        ),
        (json!(t2), json!(1), json!(t3))
    );
    let shown = d.ok("show", json!({"project": "demo", "tx": t3}));
    assert_eq!(shown["git_exported"], false, "{shown}");
    assert!(shown["git_commit"].is_null());
    let idx = d.ok("git_index", json!({"project": "demo", "from": t3}));
    assert_eq!(idx["entries"][0]["exported"], false);
    // G3: a mirror rebuilt from scratch gives the same commits.
    let before = git(&["rev-list", "--first-parent", "main"]);
    std::fs::remove_dir_all(&path).unwrap();
    let again = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    assert_eq!(again["exported_up_to"], t3);
    let rebuilt = std::process::Command::new("git")
        .arg("-C")
        .arg(&path)
        .args(["rev-list", "--first-parent", "main"])
        .output()
        .unwrap();
    let rebuilt = String::from_utf8_lossy(&rebuilt.stdout).trim().to_string();
    assert!(rebuilt.ends_with(&before.lines().last().unwrap().to_string()));
    assert_eq!(
        rebuilt.lines().skip(1).collect::<Vec<_>>(),
        before.lines().collect::<Vec<_>>()
    );
}

#[test]
fn blame_follows_a_rename_to_the_original_change_when_asked() {
    let d = Daemon::launch();
    let body = "uno\ndos\ntres\ncuatro\ncinco\nseis\n";
    d.import(
        "demo",
        synthetic_project(&[("old/name.txt", body)]).path(),
        false,
    );
    let t2 = land_one(
        &d,
        "a1",
        &[("old/name.txt", "uno\nDOS\ntres\ncuatro\ncinco\nseis\n")],
        &[],
        "dos cambia",
    );
    // Rename with one more edited line: 5 of 6 lines are the same (>= 50 %).
    let t3 = land_one(
        &d,
        "a2",
        &[("new/name.txt", "uno\nDOS\ntres\ncuatro\ncinco\nSEIS\n")],
        &["old/name.txt"],
        "renombra",
    );
    let plain = d.ok("blame", json!({"project": "demo", "path": "new/name.txt"}));
    assert_eq!(plain["ranges"].as_array().unwrap().len(), 1, "{plain}");
    assert_eq!(plain["ranges"][0]["tx"], t3);
    assert_eq!(plain["follow_renames"], false);
    let followed = d.ok(
        "blame",
        json!({"project": "demo", "path": "new/name.txt", "follow_renames": true}),
    );
    assert_eq!(followed["follow_renames"], true);
    assert_eq!(followed["renamed_from"], json!(["old/name.txt"]));
    let by_line: Vec<(u64, u64, u64)> = followed["ranges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["from"].as_u64().unwrap(),
                r["to"].as_u64().unwrap(),
                r["tx"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        by_line,
        vec![(1, 1, 1), (2, 2, t2), (3, 5, 1), (6, 6, t3)],
        "{followed}"
    );
    // The same file asked through `tx` of an earlier change is the tree of that change.
    let old = d.ok(
        "blame",
        json!({"project": "demo", "path": "old/name.txt", "tx": t2, "follow_renames": true}),
    );
    assert_eq!(old["renamed_from"], json!([]));
}

/// A project whose battery is a script that fails for `src/*.txt` files holding BREAK, with a cargo-like
/// failure line that names the test.
fn verified_project() -> tempfile::TempDir {
    let script = r#"files="src/*.txt"
fail=0
for f in $files; do
  [ -f "$f" ] || continue
  if grep -q BREAK "$f"; then echo "test $(basename "$f" .txt)::broken ... FAILED"; echo "  --> $f:3:1"; fail=1; fi
done
exit $fail
"#;
    let toml = "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"cargo\"\n";
    synthetic_project(&[
        ("jig.toml", toml),
        ("tests.sh", script),
        ("src/seed.txt", "ok\n"),
    ])
}

#[test]
fn each_change_knows_the_run_that_covered_it_and_a_reverted_one_the_test_that_broke_it() {
    let d = Daemon::launch();
    d.import("demo", verified_project().path(), true);
    let wait_green = |d: &Daemon, tx: u64| {
        assert!(
            wait_until(Duration::from_secs(60), || {
                let s = d.ok("verify_status", json!({"project": "demo"}));
                s["green"]["tx"] == tx && s["running"].is_null()
            }),
            "green @{tx}"
        );
    };
    d.ok("verify_now", json!({"project": "demo"}));
    wait_green(&d, 1);
    let a = land_one(&d, "a1", &[("src/a.txt", "fine\n")], &[], "a");
    let b = land_one(&d, "a2", &[("src/b.txt", "fine\n")], &[], "b");
    // Before the next run these are after the green (T2), and reading changes nothing (T5).
    let state_before = d.ok("verify_status", json!({"project": "demo"}));
    let t = d.ok("tests", json!({"project": "demo", "tx": a}));
    assert_eq!(t["position"], "after_green", "{t}");
    assert_eq!(
        d.ok("verify_status", json!({"project": "demo"}))["green"],
        state_before["green"]
    );
    d.ok("verify_now", json!({"project": "demo"}));
    wait_green(&d, b);
    // T1: the run that covered each change has it in its range.
    for tx in [a, b] {
        let t = d.ok("tests", json!({"project": "demo", "tx": tx}));
        assert_eq!(t["position"], "before_green", "{t}");
        let cover = &t["covered_by"];
        assert!(
            cover["covers"]["from"].as_u64().unwrap() <= tx
                && tx <= cover["covers"]["to"].as_u64().unwrap(),
            "{t}"
        );
        assert_eq!(cover["ok"], true);
    }
    // A broken change is found, reverted, and `tests` points at the test with file and line.
    let bad = land_one(&d, "a3", &[("src/bad.txt", "BREAK\n")], &[], "rompe");
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(wait_until(Duration::from_secs(60), || {
        let s = d.ok("verify_status", json!({"project": "demo"}));
        s["reverts"].as_array().is_some_and(|r| !r.is_empty()) && s["running"].is_null()
    }));
    let t = d.ok(
        "tests",
        json!({"project": "demo", "tx": bad, "detail": true}),
    );
    assert_eq!(t["position"], "reverted", "{t}");
    assert!(t["reverted_by"].as_u64().unwrap() > bad);
    let f = &t["failures"][0];
    assert!(f["test"].as_str().unwrap().contains("broken"), "{t}");
    assert_eq!(t["detail"], "unavailable");
    // T4: the history pages with a cursor and knows what kind of run each was.
    let page = d.ok("runs", json!({"project": "demo", "limit": 2}));
    assert_eq!(page["runs"].as_array().unwrap().len(), 2, "{page}");
    let next = page["next_before"].as_u64().unwrap();
    let rest = d.ok(
        "runs",
        json!({"project": "demo", "before": next, "limit": 50}),
    );
    assert!(
        rest["runs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["run_id"].as_u64().unwrap() < next)
    );
    let all: Vec<&str> = page["runs"]
        .as_array()
        .unwrap()
        .iter()
        .chain(rest["runs"].as_array().unwrap())
        .filter_map(|r| r["scope"].as_str())
        .collect();
    assert!(
        all.iter()
            .any(|s| matches!(*s, "full" | "affected" | "narrow")),
        "{all:?}"
    );
    let failed = page["runs"]
        .as_array()
        .unwrap()
        .iter()
        .chain(rest["runs"].as_array().unwrap())
        .find(|r| r["ok"] == false);
    assert!(
        failed.is_some_and(|r| r["counts"]["fail"].as_u64().unwrap() >= 1),
        "{page}"
    );
}
