//! Review of F2-B in the real server (`docs/f2/R-correcciones.md`): the gate runs on exactly the tree
//! that enters (RA2), the batch folder is cleaned between runs (RA8), commands do not see the trunk's
//! home (RA7), regeneration is reported where it happened (RA9) and renumbering inside a batch (RA1).

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Daemon, read, synthetic_project, warm_up, write};
use serde_json::{Value, json};

fn project(check: &str, config: &str, extra: &[(&str, &str)]) -> tempfile::TempDir {
    let toml = format!("[commands]\ncheck = \"{check}\"\n{config}");
    let mut files: Vec<(&str, &str)> = vec![("jig.toml", &toml)];
    files.extend_from_slice(extra);
    synthetic_project(&files)
}

fn trunk_text(d: &Daemon, path: &str, tx: Option<u64>) -> String {
    let mut args = json!({"project": "demo", "path": path});
    if let Some(tx) = tx {
        args["tx"] = json!(tx);
    }
    let cat = d.ok("cat", args);
    std::fs::read_to_string(cat["blob"].as_str().unwrap()).unwrap()
}

fn trunk_paths(d: &Daemon, prefix: &str) -> Vec<String> {
    let export = tempfile::tempdir().unwrap();
    let dest = export.path().join("out");
    d.ok(
        "export",
        json!({"project": "demo", "dest": dest.to_string_lossy()}),
    );
    let mut out: Vec<String> = common::tree(&dest)
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| p.starts_with(prefix))
        .collect();
    out.sort();
    out
}

/// Starts one folder per entry (with its files written), then lands them with `gap` between the
/// arrivals so the order of the batch is the order of the list. Returns the responses in that order.
fn land_staggered(d: &Arc<Daemon>, gap: Duration, changes: Vec<Vec<(&str, &str)>>) -> Vec<Value> {
    let folders: Vec<(String, PathBuf)> = (0..changes.len())
        .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
        .collect();
    for (files, (_, path)) in changes.iter().zip(&folders) {
        for (rel, text) in files {
            write(path, rel, text);
        }
    }
    // The first to arrive waits for the rest.
    warm_up(d);
    let handles: Vec<_> = folders
        .into_iter()
        .enumerate()
        .map(|(i, (folder, _))| {
            let d = Arc::clone(d);
            std::thread::spawn(move || {
                std::thread::sleep(gap * i as u32);
                d.call(
                    "land",
                    json!({"folder": folder, "motive": format!("cambio {i}")}),
                )
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

/// Like [`land_staggered`], but the batch is formed without counting on times: a first `land` is
/// held in its `check` (which waits while `gate` exists) until all of `changes` are queued, one
/// after another, so they enter together as the next batch, in the order of the list.
fn land_together(d: &Arc<Daemon>, gate: &Path, changes: Vec<Vec<(&str, &str)>>) -> Vec<Value> {
    let folders: Vec<(String, PathBuf)> = (0..changes.len())
        .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
        .collect();
    for (files, (_, path)) in changes.iter().zip(&folders) {
        for (rel, text) in files {
            write(path, rel, text);
        }
    }
    let until = |what: &str, met: &dyn Fn(&Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let queue = d.ok("queue", json!({"project": "demo"}));
            if met(&queue) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {queue}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let waiting = |queue: &Value| queue["waiting"].as_array().unwrap().len();
    std::fs::write(gate, "").unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| warm_up(d));
        until("the first land never ran", &|q| {
            !q["running"].is_null() && waiting(q) == 0
        });
        let handles: Vec<_> = folders
            .into_iter()
            .enumerate()
            .map(|(i, (folder, _))| {
                let handle = scope.spawn(move || {
                    d.call(
                        "land",
                        json!({"folder": folder, "motive": format!("cambio {i}")}),
                    )
                });
                until("a land never reached the queue", &|q| waiting(q) == i + 1);
                handle
            })
            .collect();
        std::fs::remove_file(gate).unwrap();
        first.join().unwrap();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

#[test]
fn ra2_a_tree_the_folders_ignore_rules_would_hide_does_not_enter() {
    let d = Arc::new(Daemon::launch());
    let p = project("true", "[batch]\nwindow_ms = 800\n", &[]);
    d.import("demo", p.path(), true);
    let before = d.tip("demo");
    // One adds `hidden.txt`, the other makes the project's ignore rules cover it: the merged tree
    // holds a file the batch folder cannot see after writing it, so the check would run on another tree.
    let results = land_staggered(
        &d,
        Duration::from_millis(100),
        vec![
            vec![("hidden.txt", "oculto\n")],
            vec![(".gitignore", ".env\ntarget/\nhidden.txt\n")],
        ],
    );
    for r in &results {
        assert_eq!(r["ok"], false, "{r}");
        assert_eq!(
            r["error"]["details"]["reason"], "batch_tree_mismatch",
            "{r}"
        );
        assert_eq!(r["error"]["details"]["paths"], json!(["hidden.txt"]));
    }
    assert_eq!(d.tip("demo"), before + 1, "nothing but the warm-up entered");
}

#[test]
fn ra8_what_a_run_leaves_untracked_is_gone_for_the_next_but_the_caches_stay() {
    let d = Arc::new(Daemon::launch());
    // The check refuses to run when the previous run's `.env` (ignored by the project) is still
    // there, and keeps counting in `target/` (excluded from the template) and in `cache/` (kept by
    // `[batch] keep`).
    let check = "if [ -e .env ]; then echo poisoned; exit 1; fi; echo x > .env; mkdir -p target cache; echo c >> target/log; echo c >> cache/log";
    let p = project(
        check,
        "[folders]\ntemplate_exclude = [\"target\"]\n[batch]\nwindow_ms = 0\nkeep = [\"cache\"]\n",
        &[],
    );
    d.import("demo", p.path(), true);
    for i in 0..3 {
        let (folder, path) = d.start("demo", &format!("tarea {i}"), &format!("agente{i}"));
        write(&path, &format!("own/{i}.txt"), "x\n");
        let r = d.call(
            "land",
            json!({"folder": folder, "motive": format!("cambio {i}")}),
        );
        assert_eq!(r["ok"], true, "land {i}: {r}");
    }
    let batch = d.work.path().join("demo/.batch");
    assert_eq!(
        read(&batch, "target/log").lines().count(),
        3,
        "the build cache stays warm"
    );
    assert_eq!(
        read(&batch, "cache/log").lines().count(),
        3,
        "[batch] keep stays"
    );
}

#[test]
fn ra7_commands_do_not_see_the_trunks_home_and_may_get_a_home_of_their_own() {
    let d = Arc::new(Daemon::launch());
    let check = "if [ -n \\\"${JIG_HOME+x}\\\" ]; then echo leaked; exit 1; fi; echo \\\"$HOME\\\" > seen-home.txt";
    let p = project(check, "[batch]\nwindow_ms = 0\n", &[]);
    d.import("demo", p.path(), true);
    let (folder, path) = d.start("demo", "uno", "a1");
    write(&path, "own/1.txt", "x\n");
    let r = d.call("land", json!({"folder": folder, "motive": "uno"}));
    assert_eq!(r["ok"], true, "JIG_HOME must not reach the check: {r}");
    let batch = d.work.path().join("demo/.batch");
    let seen = read(&batch, "seen-home.txt");
    assert!(!seen.trim().ends_with(".batch/.jig/home"), "{seen}");

    let d2 = Arc::new(Daemon::launch());
    let p2 = project(check, "isolated_home = true\n[batch]\nwindow_ms = 0\n", &[]);
    d2.import("demo", p2.path(), true);
    let (folder, path) = d2.start("demo", "uno", "a1");
    write(&path, "own/1.txt", "x\n");
    let r = d2.call("land", json!({"folder": folder, "motive": "uno"}));
    assert_eq!(r["ok"], true, "{r}");
    let seen = read(&d2.work.path().join("demo/.batch"), "seen-home.txt");
    assert!(seen.trim().ends_with(".batch/.jig/home"), "{seen}");
}

const LOCK_RULE: &str = "[[merge.rules]]\npaths = [\"lock.txt\"]\nrule = \"regenerate\"\ncommand = \"cat in/*.txt | sort > lock.txt\"\n";

#[test]
fn ra9_only_the_last_member_of_a_batch_is_told_it_was_regenerated() {
    let d = Arc::new(Daemon::launch());
    let outside = tempfile::tempdir().unwrap();
    let gate = outside.path().join("gate");
    let p = project(
        &format!("while [ -e '{}' ]; do sleep 0.05; done", gate.display()),
        &format!("[batch]\nwindow_ms = 0\n{LOCK_RULE}"),
        &[("lock.txt", "base\n"), ("in/0.txt", "zero\n")],
    );
    d.import("demo", p.path(), true);
    // A and B change `lock.txt` differently (B asks for regeneration, A just enters), C and D are
    // unrelated and arrive after B: B is not the last member.
    let results = land_together(
        &d,
        &gate,
        vec![
            vec![("lock.txt", "lockA\n"), ("in/1.txt", "uno\n")],
            vec![("lock.txt", "lockB\n"), ("in/2.txt", "dos\n")],
            vec![("own/c.txt", "c\n")],
            vec![("own/d.txt", "d\n")],
        ],
    );
    for r in &results {
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["result"]["batch"]["size"], 4, "{r}");
    }
    let (a, b, c, last) = (
        &results[0]["result"],
        &results[1]["result"],
        &results[2]["result"],
        &results[3]["result"],
    );
    let tx = |r: &Value| r["tx"].as_u64().unwrap();
    assert_eq!(tx(b), tx(a) + 1);
    assert_eq!(
        b["regenerated"],
        json!([]),
        "B did not regenerate anything itself"
    );
    assert_eq!(b["regenerate_pending"], json!(["lock.txt"]));
    assert_eq!(b["regenerated_in"], json!(tx(last)));
    assert_eq!(c["regenerated"], json!([]));
    assert_eq!(c["regenerate_pending"], json!([]));
    assert_eq!(last["regenerated"], json!(["lock.txt"]));
    assert_eq!(last["regenerate_pending"], json!([]));
    // What the trunk holds says the same: @B has the trunk's version (A's), the end has the output.
    assert_eq!(trunk_text(&d, "lock.txt", Some(tx(b))), "lockA\n");
    assert_eq!(trunk_text(&d, "lock.txt", None), "dos\nuno\nzero\n");
}

#[test]
fn ra1_a_folder_with_two_new_migrations_keeps_their_order_in_a_batch() {
    let d = Arc::new(Daemon::launch());
    let p = project(
        "true",
        "[batch]\nwindow_ms = 1500\n",
        &[("db/migrations/0001_init.sql", "create\n")],
    );
    d.import("demo", p.path(), true);
    let results = land_staggered(
        &d,
        Duration::from_millis(150),
        vec![
            vec![("db/migrations/0002_x.sql", "x\n")],
            vec![
                ("db/migrations/0002_p.sql", "create p\n"),
                ("db/migrations/0003_q.sql", "alter p\n"),
            ],
        ],
    );
    for r in &results {
        assert_eq!(r["ok"], true, "{r}");
    }
    let renamed = results[1]["result"]["renumbered"].as_array().unwrap();
    assert_eq!(renamed.len(), 2, "{renamed:?}");
    assert_eq!(
        trunk_paths(&d, "db/migrations/"),
        [
            "db/migrations/0001_init.sql",
            "db/migrations/0002_x.sql",
            "db/migrations/0003_p.sql",
            "db/migrations/0004_q.sql"
        ]
    );
    assert_eq!(
        trunk_text(&d, "db/migrations/0004_q.sql", None),
        "alter p\n"
    );
}
