//! F2-B: batch entry in the real server (docs/F2-CONTRATO.md §B.7). Real `jigd`, real files, real `check`.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use common::{Daemon, read, synthetic_project, warm_up, write};
use serde_json::{Value, json};

/// A project whose `check` counts its runs in `counter` and then runs `extra`.
fn project(counter: &Path, check_extra: &str, config: &str) -> tempfile::TempDir {
    let toml = format!(
        "[commands]\ncheck = \"echo run >> {}; {check_extra}\"\n{config}",
        counter.display()
    );
    synthetic_project(&[("jig.toml", &toml)])
}

fn runs(counter: &Path) -> usize {
    std::fs::read_to_string(counter).map_or(0, |t| t.lines().count())
}

/// Starts `n` folders, each with `files(i)` written, and lands them all at once.
fn land_together(
    d: &Arc<Daemon>,
    n: usize,
    files: impl Fn(usize) -> Vec<(String, String)>,
) -> Vec<(usize, String, Value)> {
    land_together_timed(d, n, files).0
}

/// Like [`land_together`], and also how long the landing took: from the moment every folder is
/// prepared (starting 30 folders is not what a batch time bound is about) until every land returned.
fn land_together_timed(
    d: &Arc<Daemon>,
    n: usize,
    files: impl Fn(usize) -> Vec<(String, String)>,
) -> (Vec<(usize, String, Value)>, Duration) {
    let folders: Vec<(String, PathBuf)> = (0..n)
        .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
        .collect();
    for (i, (_, path)) in folders.iter().enumerate() {
        for (rel, text) in files(i) {
            write(path, &rel, &text);
        }
    }
    let barrier = Arc::new(Barrier::new(n));
    let started = Instant::now();
    let handles: Vec<_> = folders
        .into_iter()
        .enumerate()
        .map(|(i, (folder, _))| {
            let (d, barrier) = (Arc::clone(d), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                let r = d.call(
                    "land",
                    json!({"folder": folder, "motive": format!("cambio {i}")}),
                );
                (i, folder, r)
            })
        })
        .collect();
    let results = handles.into_iter().map(|h| h.join().unwrap()).collect();
    (results, started.elapsed())
}

fn landed(results: &[(usize, String, Value)]) -> Vec<&(usize, String, Value)> {
    results.iter().filter(|(_, _, r)| r["ok"] == true).collect()
}

fn tx_of(r: &Value) -> u64 {
    r["result"]["tx"].as_u64().unwrap()
}

/// Every record from `@2` to the tip is the one before plus the file of the change it says, read back
/// from what the server keeps. Returns which changes are in, in the order they entered.
fn each_adds_its_own(d: &Daemon) -> Vec<usize> {
    let at = |tx: u64| {
        let dest = tempfile::tempdir().unwrap();
        let to = dest.path().join("t");
        d.ok("export", json!({"project": "demo", "tx": tx, "dest": to}));
        common::tree(&to)
    };
    let mut before = at(1);
    let mut order = Vec::new();
    for tx in 2..=d.tip("demo") {
        let shown = d.ok("show", json!({"project": "demo", "tx": tx}));
        let motive = shown["motive"].as_str().unwrap();
        let i: usize = motive.strip_prefix("cambio ").unwrap().parse().unwrap();
        before.push((
            format!("own/{i}.txt"),
            format!("contenido {i}").into_bytes(),
        ));
        before.sort();
        assert_eq!(at(tx), before, "@{tx}: {motive}");
        order.push(i);
    }
    order
}

#[test]
fn thirty_lands_at_once_enter_with_one_check_and_consecutive_numbers() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(&counter, "sleep 0.5", "[batch]\nwindow_ms = 1500\n");
    d.import("demo", p.path(), true);
    let n = 30;
    let (results, elapsed) = land_together_timed(&d, n, |i| {
        vec![(format!("own/{i}.txt"), format!("contenido {i}"))]
    });
    assert_eq!(landed(&results).len(), n, "{results:?}");
    assert_eq!(runs(&counter), 1, "one check for the whole batch");
    let mut txs: Vec<u64> = results.iter().map(|(_, _, r)| tx_of(r)).collect();
    txs.sort_unstable();
    assert_eq!(txs, (2..=1 + n as u64).collect::<Vec<_>>());
    for (_, _, r) in &results {
        let batch = &r["result"]["batch"];
        assert_eq!(
            (batch["size"].as_u64(), batch["checks"].as_u64()),
            (Some(30), Some(1))
        );
        assert_eq!(batch["culprit_search"], false);
        assert_eq!(batch["with"].as_array().unwrap().len(), 29);
    }
    // Two checks and the window, with room for starting 30 connections: nothing like 30 checks.
    assert!(
        elapsed < Duration::from_millis(2 * 500 + 1500 + 3000),
        "took {elapsed:?}"
    );
    // Every folder holds the trunk as of its own number, with nothing pending.
    for (i, folder, r) in &results {
        let status = d.ok("status", json!({"folder": folder}));
        assert_eq!(status["draft"]["total"], 0, "folder {i}: {status}");
        assert_eq!(status["base_tx"], r["result"]["tx"]);
    }
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    for i in 0..n {
        assert_eq!(
            read(&dest, &format!("own/{i}.txt")),
            format!("contenido {i}")
        );
    }
}

#[test]
fn one_broken_change_leaves_the_batch_and_the_others_enter_within_the_bound() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(
        &counter,
        "if [ -e broken.txt ]; then echo 'broken.txt is here' >&2; exit 3; fi; sleep 0.1",
        "[batch]\nwindow_ms = 1500\n",
    );
    d.import("demo", p.path(), true);
    let n = 30;
    let results = land_together(&d, n, |i| {
        let mut files = vec![(format!("own/{i}.txt"), format!("contenido {i}"))];
        if i == 17 {
            files.push(("broken.txt".into(), "x".into()));
        }
        files
    });
    let ok = landed(&results);
    assert_eq!(ok.len(), n - 1, "{results:?}");
    let culprit = results.iter().find(|(i, _, _)| *i == 17).unwrap();
    let e = &culprit.2["error"];
    assert_eq!(e["code"], "CheckFailed", "{e}");
    assert_eq!(e["details"]["reason"], "batch_culprit");
    assert_eq!(e["details"]["exit_code"], 3);
    assert!(
        e["details"]["output"]
            .as_str()
            .unwrap()
            .contains("broken.txt is here")
    );
    assert_eq!(e["details"]["batch"]["size"], 30);
    // At most 2·⌈log2 30⌉ + 2 runs of check, the first one included.
    assert!(runs(&counter) <= 2 * 5 + 2, "{} runs", runs(&counter));
    assert!(runs(&counter) > 1);
    let mut txs: Vec<u64> = ok.iter().map(|(_, _, r)| tx_of(r)).collect();
    txs.sort_unstable();
    assert_eq!(txs, (2..=n as u64).collect::<Vec<_>>());
    for (_, _, r) in ok {
        assert_eq!(r["result"]["batch"]["size"], 29);
        assert_eq!(r["result"]["batch"]["culprit_search"], true);
    }
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    assert!(!dest.join("broken.txt").exists());
    assert!(!dest.join("own/17.txt").exists());
    // The ones after it were joined again without it, and each is where its answer said.
    let order = each_adds_its_own(&d);
    for (i, _, r) in landed(&results) {
        assert_eq!(order[tx_of(r) as usize - 2], *i, "{r}");
        assert_eq!(r["result"]["batch"]["position"], tx_of(r) - 1, "{r}");
    }
    assert_eq!(read(&dest, "own/16.txt"), "contenido 16");
    // The culprit's folder still has its work and its trouble is its own.
    let status = d.ok("status", json!({"folder": culprit.1}));
    assert!(status["draft"]["total"].as_u64().unwrap() >= 2, "{status}");
}

#[test]
fn a_search_that_runs_out_of_runs_enters_only_what_a_green_run_covered() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(
        &counter,
        "if [ -e broken.txt ]; then exit 3; fi",
        "[batch]\nwindow_ms = 1500\nbisect_max_checks = 3\n",
    );
    d.import("demo", p.path(), true);
    let n = 20;
    let results = land_together(&d, n, |i| {
        let mut files = vec![(format!("own/{i}.txt"), format!("contenido {i}"))];
        if i == 3 {
            files.push(("broken.txt".into(), "x".into()));
        }
        files
    });
    assert!(runs(&counter) <= 3, "{} runs", runs(&counter));
    let entered = landed(&results);
    let refused: Vec<_> = results
        .iter()
        .filter(|(_, _, r)| r["ok"] == false)
        .collect();
    assert_eq!(entered.len() + refused.len(), n);
    assert!(!refused.is_empty());
    for (_, _, r) in &refused {
        // Either the culprit itself, or told to try again: never silently dropped.
        let code = r["error"]["code"].as_str().unwrap();
        assert!(code == "CheckFailed" || code == "Busy", "{r}");
    }
    // Whatever entered did so under a green run: the broken file is not in the trunk.
    assert_eq!(d.tip("demo"), 1 + entered.len() as u64);
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    assert!(!dest.join("broken.txt").exists());
    for (i, _, r) in &entered {
        assert_eq!(r["result"]["batch"]["size"], entered.len());
        assert_eq!(
            read(&dest, &format!("own/{i}.txt")),
            format!("contenido {i}")
        );
    }
}

#[test]
fn two_changes_to_the_same_lines_one_enters_and_the_other_names_it() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(&counter, "true", "[batch]\nwindow_ms = 1500\n");
    d.import("demo", p.path(), true);
    let base = "uno\ndos\ntres\ncuatro\ncinco\n";
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "doc.txt", base);
    write(&p2, "doc.txt", base);
    d.ok("land", json!({"folder": f1, "motive": "crea doc"}));
    d.ok("sync", json!({"folder": f2}));
    write(&p1, "doc.txt", &base.replace("tres", "TRES-A"));
    write(&p2, "doc.txt", &base.replace("tres", "TRES-B"));
    let barrier = Barrier::new(2);
    let results: Vec<(String, Value)> = std::thread::scope(|s| {
        let handles: Vec<_> = [(&f1, "cambio A"), (&f2, "cambio B")]
            .into_iter()
            .map(|(f, motive)| {
                let (d, barrier) = (&d, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    (
                        f.clone(),
                        d.call("land", json!({"folder": f, "motive": motive})),
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let winner = results
        .iter()
        .find(|(_, r)| r["ok"] == true)
        .expect("one enters");
    let loser = results
        .iter()
        .find(|(_, r)| r["ok"] == false)
        .expect("one is refused");
    let e = &loser.1["error"];
    assert_eq!(e["code"], "Conflict");
    // F7 §1: the clash waits until the member that blocked it is in the trunk, so the report names its number.
    assert_eq!(e["details"]["batch"], false);
    let c = &e["details"]["conflicts"][0];
    assert_eq!(c["path"], "doc.txt");
    assert_eq!(c["theirs_change"]["tx"], 3);
    let winner_agent = if winner.0 == f1 { "a1" } else { "a2" };
    assert_eq!(c["theirs_change"]["agent"], winner_agent);
    let winner_motive = if winner.0 == f1 {
        "cambio A"
    } else {
        "cambio B"
    };
    assert_eq!(c["theirs_change"]["motive"], winner_motive);
    assert_eq!(d.tip("demo"), 3);
    // Nothing was written into the refused folder.
    let (loser_dir, wanted) = if loser.0 == f1 {
        (&p1, "TRES-A")
    } else {
        (&p2, "TRES-B")
    };
    assert!(read(loser_dir, "doc.txt").contains(wanted));
}

#[test]
fn a_lone_land_does_not_wait_the_window_and_one_after_somebody_elses_does() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Daemon::launch();
    let p = project(
        &counter,
        "true",
        "[batch]\nwindow_ms = 4000\nmax_size = 32\n",
    );
    d.import("demo", p.path(), true);
    let (f, path) = d.start("demo", "solo", "a1");
    // One agent alone, land after land: none waits, and its own last one is not company. A window
    // that far above what a land takes leaves room for a slow machine.
    for attempt in 1..=3 {
        write(&path, "own.txt", &format!("solo {attempt}"));
        let r = d.ok("land", json!({"folder": f, "motive": "solo"}));
        assert_eq!(r["batch"]["size"], 1);
        assert_eq!(runs(&counter), attempt);
        let waited = r["batch"]["window_ms_waited"].as_u64().unwrap();
        assert!(waited < 2000, "{r}");
    }
    // Somebody else landed a moment ago: now it waits the whole window for them.
    warm_up(&d);
    write(&path, "own.txt", "tras otro");
    let r = d.ok("land", json!({"folder": f, "motive": "tras otro"}));
    assert!(
        r["batch"]["window_ms_waited"].as_u64().unwrap() >= 4000,
        "{r}"
    );
}

#[test]
fn somebody_elses_land_longer_ago_than_the_window_still_announces_company() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Daemon::launch();
    let p = project(&counter, "true", "[batch]\nwindow_ms = 100\n");
    d.import("demo", p.path(), true);
    let (f, path) = d.start("demo", "solo", "a1");
    write(&path, "own.txt", "1");
    warm_up(&d);
    // Past the window, within the horizon (20 windows).
    std::thread::sleep(Duration::from_millis(300));
    let r = d.ok("land", json!({"folder": f, "motive": "tras una pausa"}));
    assert!(
        r["batch"]["window_ms_waited"].as_u64().unwrap() >= 100,
        "{r}"
    );
}

#[test]
fn two_lands_almost_at_once_share_a_batch() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(&counter, "true", "[batch]\nwindow_ms = 1500\n");
    d.import("demo", p.path(), true);
    let results = land_together(&d, 2, |i| vec![(format!("own/{i}.txt"), "x".into())]);
    for (_, _, r) in &results {
        assert_eq!(r["result"]["batch"]["size"], 2, "{r}");
    }
    assert_eq!(runs(&counter), 1);
}

#[test]
fn lands_that_arrive_while_a_batch_runs_form_the_next_one_without_a_new_window() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(&counter, "sleep 1", "[batch]\nwindow_ms = 100\n");
    d.import("demo", p.path(), true);
    let folders: Vec<_> = (0..4)
        .map(|i| d.start("demo", &format!("t{i}"), &format!("a{i}")))
        .collect();
    for (i, (_, path)) in folders.iter().enumerate() {
        write(path, &format!("f{i}.txt"), "x");
    }
    let mut handles = Vec::new();
    for (i, (folder, _)) in folders.iter().enumerate() {
        let (d, folder) = (Arc::clone(&d), folder.clone());
        handles.push(std::thread::spawn(move || {
            if i > 0 {
                // Well after the first window closed, well before its check ends.
                std::thread::sleep(Duration::from_millis(500));
            }
            d.ok("land", json!({"folder": folder, "motive": format!("m{i}")}))
        }));
    }
    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results[0]["batch"]["size"], 1);
    for r in &results[1..] {
        assert_eq!(r["batch"]["size"], 3, "{r}");
    }
    assert_eq!(runs(&counter), 2);
    // The second batch started when the first one ended: it waited for it, not for a window.
    assert!(results[1]["batch"]["window_ms_waited"].as_u64().unwrap() >= 400);
}

#[test]
fn other_agents_are_not_blocked_while_a_batch_compiles() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(&counter, "sleep 3", "[batch]\nwindow_ms = 0\n");
    d.import("demo", p.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "one.txt", "1");
    write(&p2, "two.txt", "2");
    let lander = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || d.ok("land", json!({"folder": f1, "motive": "largo"})))
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while runs(&counter) == 0 {
        assert!(Instant::now() < deadline, "the check should be running");
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    d.ok("status", json!({"folder": f2}));
    d.ok("sync", json!({"folder": f2}));
    d.ok("photo", json!({"folder": f2}));
    let (_, third) = d.start("demo", "tres", "a3");
    assert!(third.is_dir());
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "status, sync, photo and start waited {:?} for a batch",
        started.elapsed()
    );
    lander.join().unwrap();
}

#[test]
fn a_zone_command_runs_before_entering_only_for_changes_that_touch_it() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let zone_log = counts.path().join("zone");
    let config = format!(
        "[batch]\nwindow_ms = 0\n[[zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\ncommand = \"echo zone >> {}; test ! -e money/bad.txt\"\n",
        zone_log.display()
    );
    let d = Daemon::launch();
    let p = project(&counter, "true", &config);
    d.import("demo", p.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    let (f3, p3) = d.start("demo", "tres", "a3");
    write(&p1, "other/a.txt", "a");
    d.ok("land", json!({"folder": f1, "motive": "fuera de la zona"}));
    assert_eq!(
        runs(&zone_log),
        0,
        "a change outside the zone does not run it"
    );
    write(&p2, "money/ok.txt", "1");
    let r = d.ok("land", json!({"folder": f2, "motive": "dentro de la zona"}));
    assert_eq!(r["landed"], true);
    assert_eq!(runs(&zone_log), 1);
    write(&p3, "money/bad.txt", "2");
    let e = d.err("land", json!({"folder": f3, "motive": "rompe la zona"}));
    assert_eq!(e["code"], "CheckFailed", "{e}");
    assert_eq!(e["details"]["zone"], "dinero");
    assert_eq!(
        e["details"]["reason"].as_str().unwrap_or("zone_failed"),
        "zone_failed"
    );
    assert_eq!(runs(&zone_log), 2);
    assert_eq!(d.tip("demo"), 3);
}

#[test]
fn a_batch_overlap_is_reported_to_both_agents() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(
        &counter,
        "true",
        "[batch]\nwindow_ms = 1500\n[[zones]]\nname = \"web\"\npaths = [\"src/**\"]\n",
    );
    d.import("demo", p.path(), true);
    let results = land_together(&d, 3, |i| match i {
        0 => vec![(
            "src/mod0/file0.rs".into(),
            "// module 0 file 0\nfn f0() {}\n// uno\n".into(),
        )],
        1 => vec![(
            "src/mod0/file0.rs".into(),
            "// primero\n// module 0 file 0\nfn f0() {}\n".into(),
        )],
        _ => vec![("docs/x.md".into(), "x".into())],
    });
    assert_eq!(landed(&results).len(), 3, "{results:?}");
    let by = |i: usize| &results.iter().find(|(k, _, _)| *k == i).unwrap().2["result"]["batch"];
    let overlaps = by(0)["overlaps"].as_array().unwrap().clone();
    assert_eq!(overlaps.len(), 1, "{overlaps:?}");
    assert_eq!(overlaps[0]["paths"], json!(["src/mod0/file0.rs"]));
    assert_eq!(overlaps[0]["zones"], json!(["web"]));
    assert_eq!(overlaps[0]["folder"], results[1].1.as_str());
    assert_eq!(by(2)["overlaps"], json!([]));
}

#[test]
fn an_identical_change_in_the_same_batch_is_told_it_is_already_in() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Arc::new(Daemon::launch());
    let p = project(&counter, "true", "[batch]\nwindow_ms = 1500\n");
    d.import("demo", p.path(), true);
    let results = land_together(&d, 2, |_| vec![("same.txt".into(), "igual".into())]);
    assert_eq!(landed(&results).len(), 2, "{results:?}");
    let new: Vec<_> = results
        .iter()
        .filter(|(_, _, r)| r["result"]["landed"] == true)
        .collect();
    let old: Vec<_> = results
        .iter()
        .filter(|(_, _, r)| r["result"]["landed"] == false)
        .collect();
    assert_eq!((new.len(), old.len()), (1, 1), "{results:?}");
    assert_eq!(old[0].2["result"]["already_in_trunk"], true);
    assert_eq!(old[0].2["result"]["tx"], new[0].2["result"]["tx"]);
    assert_eq!(d.tip("demo"), 2);
}

#[test]
fn a_repeated_request_id_returns_the_same_entry_once() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let d = Daemon::launch();
    let p = project(&counter, "true", "[batch]\nwindow_ms = 0\n");
    d.import("demo", p.path(), true);
    let (f, path) = d.start("demo", "uno", "a1");
    write(&path, "a.txt", "a");
    let args = json!({"folder": f, "motive": "una vez"});
    let first = d.call_with_id("req-once", "land", args.clone());
    let again = d.call_with_id("req-once", "land", args);
    assert_eq!(first["ok"], true);
    assert_eq!(first["result"]["tx"], again["result"]["tx"]);
    assert_eq!(d.tip("demo"), 2);
    assert_eq!(runs(&counter), 1);
}

/// What landing the same changes one at a time in the batch's own order gives.
#[test]
fn a_batch_equals_landing_the_same_changes_one_at_a_time() {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let registry = "export const all = [\n  one,\n];\n";
    let doc: String = (1..=12).map(|i| format!("l{i}\n")).collect();
    let toml = format!(
        "[commands]\ncheck = \"echo run >> {}\"\n[batch]\nwindow_ms = 1500\n[[merge.rules]]\npaths = [\"registry.ts\"]\nrule = \"union\"\n",
        counter.display()
    );
    let make = || {
        synthetic_project(&[
            ("jig.toml", &toml),
            ("registry.ts", registry),
            ("doc.txt", &doc),
        ])
    };
    let edit = |i: usize| -> Vec<(String, String)> {
        vec![
            (format!("own/{i}.txt"), format!("mío {i}")),
            (
                "registry.ts".into(),
                registry.replace("  one,\n", &format!("  one,\n  item{i},\n")),
            ),
            (
                "doc.txt".into(),
                doc.replace(&format!("l{}\n", 2 * i + 1), &format!("EDIT{i}\n")),
            ),
        ]
    };
    let batched = Arc::new(Daemon::launch());
    let project_a = make();
    batched.import("demo", project_a.path(), true);
    let results = land_together(&batched, 5, edit);
    assert_eq!(landed(&results).len(), 5, "{results:?}");
    let mut order: Vec<(u64, usize)> = results.iter().map(|(i, _, r)| (tx_of(r), *i)).collect();
    order.sort_unstable();
    let order: Vec<usize> = order.into_iter().map(|(_, i)| i).collect();
    let single = Daemon::launch();
    let project_b = make();
    single.import("demo", project_b.path(), true);
    // Every folder starts from the same trunk, as the batch's folders did, then they land in order.
    let started: Vec<(usize, String)> = (0..5)
        .map(|i| {
            let (f, path) = single.start("demo", &format!("tarea {i}"), &format!("agente{i}"));
            for (rel, text) in edit(i) {
                write(&path, &rel, &text);
            }
            (i, f)
        })
        .collect();
    for i in &order {
        let (_, f) = started.iter().find(|(k, _)| k == i).unwrap();
        single.ok(
            "land",
            json!({"folder": f, "motive": format!("cambio {i}")}),
        );
    }
    let (a, b) = (batched.work.path().join("a"), single.work.path().join("b"));
    batched.ok("export", json!({"project": "demo", "dest": a}));
    single.ok("export", json!({"project": "demo", "dest": b}));
    assert_eq!(common::tree(&a), common::tree(&b));
    for tx in 2..=6 {
        let (x, y) = (
            batched.ok("show", json!({"project": "demo", "tx": tx})),
            single.ok("show", json!({"project": "demo", "tx": tx})),
        );
        assert_eq!(x["changes"], y["changes"], "@{tx}");
        assert_eq!(x["motive"], y["motive"], "@{tx}");
    }
}

/// Waits until the `land` of `folder` is in the queue, so that the next one is behind it.
fn wait_queued(d: &Daemon, folder: &str) {
    assert!(
        common::wait_until(Duration::from_secs(60), || {
            d.ok("queue", json!({"project": "demo"}))["waiting"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["folder"] == folder)
        }),
        "{folder} never waited in the queue"
    );
}

/// A server that dies before the records of a batch are written, and halfway through writing them:
/// none of them was answered, none is in the trunk, and each enters once when it is asked again.
#[test]
fn a_batch_cut_before_its_flush_answers_nobody_and_enters_each_change_once() {
    for (point, entered) in [("land_before_append", 0), ("group_between", 0)] {
        let mut d = Daemon::launch();
        // The window is only waited when the batch runs something; it closes when all six are in.
        let toml = "[commands]\ncheck = \"true\"\n[batch]\nwindow_ms = 5000\nmax_size = 6\n";
        let p = synthetic_project(&[("jig.toml", toml)]);
        d.import("demo", p.path(), true);
        let n = 6;
        let folders: Vec<(String, PathBuf)> = (0..n)
            .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
            .collect();
        for (i, (_, path)) in folders.iter().enumerate() {
            write(path, &format!("own/{i}.txt"), &format!("contenido {i}"));
        }
        let args = |i: usize| json!({"folder": folders[i].0, "motive": format!("cambio {i}")});
        let (bystander, _) = d.start("demo", "nada", "otro-agente");
        d.stop();
        d.set_env("JIG_FAULT", point);
        d.restart();
        // Somebody else's land, one that writes no record: the first of the six waits for the rest.
        let r = d.ok("land", json!({"folder": bystander, "motive": "nada"}));
        assert_eq!(r["nothing_to_land"], true, "{r}");
        let asking: Vec<_> = (0..n)
            .map(|i| common::send_and_forget(&d.socket(), &format!("req-{i}"), "land", args(i)))
            .collect();
        assert!(
            common::wait_until(Duration::from_secs(60), || d.has_exited()),
            "{point} was never reached"
        );
        for mut stream in asking {
            let mut said = String::new();
            let _ = std::io::Read::read_to_string(&mut stream, &mut said);
            assert!(!said.contains(r#""ok":true"#), "{point}: {said}");
        }
        d.clear_env();
        d.restart();
        let first = each_adds_its_own(&d);
        assert_eq!(first.len(), entered, "{point}");

        // Asked again all at once, as they were: one by one, each would wait the window.
        let replies: Vec<Value> = std::thread::scope(|s| {
            let asked: Vec<_> = (0..n)
                .map(|i| {
                    let (d, args) = (&d, &args);
                    s.spawn(move || d.call_with_id(&format!("req-{i}"), "land", args(i)))
                })
                .collect();
            asked.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (i, r) in replies.iter().enumerate() {
            assert_eq!(r["ok"], true, "{point}: {r}");
            if let Some(at) = first.iter().position(|k| *k == i) {
                assert_eq!(tx_of(r), at as u64 + 2, "{point}: {r}");
            }
        }
        let mut order = each_adds_its_own(&d);
        assert_eq!(order[..entered], first[..], "{point}");
        order.sort_unstable();
        assert_eq!(order, (0..n).collect::<Vec<_>>(), "{point}: once each");
    }
}

/// A server killed at any moment of a batch loses nothing and leaves nothing half done: what was
/// answered is in the trunk, the rest is asked again with the same request id and enters once.
#[test]
fn kill_nine_in_the_middle_of_a_batch_loses_nothing_and_duplicates_nothing() {
    kill_nine_rounds(8);
}

/// The contract's number (§B.7 point 5): thirty kills, about a minute and a half.
#[test]
#[ignore = "30 kills of the server, 90 s"]
fn kill_nine_thirty_times_in_the_middle_of_a_batch() {
    kill_nine_rounds(30);
}

fn kill_nine_rounds(rounds: usize) {
    let counts = tempfile::tempdir().unwrap();
    let counter = counts.path().join("checks");
    let mut d = Daemon::launch();
    let p = project(&counter, "sleep 0.25", "[batch]\nwindow_ms = 100\n");
    d.import("demo", p.path(), true);
    let n = 6;
    let folders: Vec<(String, PathBuf)> = (0..n)
        .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
        .collect();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound
    };
    let mut expected_tip = 1u64;
    for round in 0..rounds {
        for (i, (_, path)) in folders.iter().enumerate() {
            write(path, &format!("r{round}/f{i}.txt"), &format!("{round}-{i}"));
        }
        let socket = d.socket();
        let handles: Vec<_> = folders
            .iter()
            .enumerate()
            .map(|(i, (folder, _))| {
                let (socket, folder) = (socket.clone(), folder.clone());
                std::thread::spawn(move || {
                    use std::io::{BufRead, BufReader, Write};
                    let line = format!(
                        "{}\n",
                        json!({"id": format!("req-{round}-{i}"), "op": "land",
                               "args": {"folder": folder, "motive": format!("r{round} f{i}")}})
                    );
                    let mut stream = jig_fs::os::UnixStream::connect(&socket).ok()?;
                    stream.write_all(line.as_bytes()).ok()?;
                    let mut reply = String::new();
                    BufReader::new(stream).read_line(&mut reply).ok()?;
                    serde_json::from_str::<Value>(&reply).ok()
                })
            })
            .collect();
        // Anywhere from the window to the end of the check and the commit.
        std::thread::sleep(Duration::from_millis(30 + next(520)));
        d.crash_and_restart();
        let answered: Vec<Option<Value>> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        // What a client was told is true.
        for (i, answer) in answered.iter().enumerate() {
            if let Some(a) = answer.as_ref().filter(|a| a["ok"] == true) {
                let tx = a["result"]["tx"].as_u64().unwrap();
                let shown = d.ok("show", json!({"project": "demo", "tx": tx}));
                assert_eq!(shown["motive"], format!("r{round} f{i}"), "round {round}");
            }
        }
        // Whatever is missing is asked again, with the same ids, and enters once.
        for (i, (folder, _)) in folders.iter().enumerate() {
            let r = d.call_with_id(
                &format!("req-{round}-{i}"),
                "land",
                json!({"folder": folder, "motive": format!("r{round} f{i}")}),
            );
            assert_eq!(r["ok"], true, "round {round} folder {i}: {r}");
        }
        expected_tip += n as u64;
        assert_eq!(
            d.tip("demo"),
            expected_tip,
            "round {round}: lost or duplicated"
        );
        let log = d.ok("log", json!({"project": "demo", "limit": n}));
        let motives: Vec<String> = log["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["motive"].as_str().unwrap().to_string())
            .collect();
        for i in 0..n {
            assert_eq!(
                motives
                    .iter()
                    .filter(|m| **m == format!("r{round} f{i}"))
                    .count(),
                1,
                "round {round}: {motives:?}"
            );
        }
        // Every folder is consistent with the trunk and has nothing left to land.
        for (folder, _) in &folders {
            let status = d.ok("status", json!({"folder": folder}));
            assert_eq!(
                status["draft"]["total"], 0,
                "round {round} {folder}: {status}"
            );
        }
    }
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    for round in 0..rounds {
        for i in 0..n {
            assert_eq!(
                read(&dest, &format!("r{round}/f{i}.txt")),
                format!("{round}-{i}")
            );
        }
    }
}

/// F7 §1: a change that clashed with a batch member the gate then removed is not told about a clash
/// that no longer exists: it joins again against the real trunk and enters.
#[test]
fn a_clash_with_a_member_the_gate_removes_is_not_returned_to_the_author() {
    let d = Arc::new(Daemon::launch());
    let toml = "[commands]\ncheck = \"if [ -e broken.txt ]; then echo 'broken.txt is here' >&2; exit 3; fi; sleep 0.1\"\n[batch]\nwindow_ms = 5000\nmax_size = 2\n";
    let p = synthetic_project(&[("jig.toml", toml), ("shared.txt", "uno\ndos\ntres\n")]);
    d.import("demo", p.path(), true);
    let a = d.start("demo", "rompe", "agente-a");
    let b = d.start("demo", "choca con a", "agente-b");
    write(&a.1, "shared.txt", "uno\nA\ntres\n");
    write(&a.1, "broken.txt", "x");
    write(&b.1, "shared.txt", "uno\nB\ntres\n");
    warm_up(&d);
    let (da, fa) = (Arc::clone(&d), a.0.clone());
    let first = std::thread::spawn(move || da.call("land", json!({"folder": fa, "motive": "A"})));
    wait_queued(&d, &a.0);
    let second = d.call("land", json!({"folder": b.0, "motive": "B"}));
    let first = first.join().unwrap();
    assert_eq!(first["error"]["code"], "CheckFailed", "{first}");
    assert_eq!(second["ok"], true, "B must enter once A is out: {second}");
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    assert_eq!(read(&dest, "shared.txt"), "uno\nB\ntres\n");
    assert!(!dest.join("broken.txt").exists());
}

/// F7 §1: when the member that blocked a change does enter, the clash is real and is still reported,
/// now against the member's number in the trunk.
#[test]
fn a_clash_with_a_member_that_enters_is_still_a_conflict() {
    let d = Arc::new(Daemon::launch());
    let toml = "[commands]\ncheck = \"sleep 0.1\"\n[batch]\nwindow_ms = 5000\nmax_size = 2\n";
    let p = synthetic_project(&[("jig.toml", toml), ("shared.txt", "uno\ndos\ntres\n")]);
    d.import("demo", p.path(), true);
    let a = d.start("demo", "primero", "agente-a");
    let b = d.start("demo", "choca", "agente-b");
    write(&a.1, "shared.txt", "uno\nA\ntres\n");
    write(&b.1, "shared.txt", "uno\nB\ntres\n");
    warm_up(&d);
    let (da, fa) = (Arc::clone(&d), a.0.clone());
    let first = std::thread::spawn(move || da.call("land", json!({"folder": fa, "motive": "A"})));
    wait_queued(&d, &a.0);
    let second = d.call("land", json!({"folder": b.0, "motive": "B"}));
    assert_eq!(first.join().unwrap()["ok"], true);
    assert_eq!(second["error"]["code"], "Conflict", "{second}");
    let theirs = &second["error"]["details"]["conflicts"][0]["theirs_change"];
    assert_eq!(theirs["tx"], 3, "{second}");
}

/// F7 §2.3 and §2.4: a `land` with nothing of its own says so; the response of a batch names the
/// others briefly (first line of the motive), not their whole messages.
#[test]
fn an_empty_land_says_nothing_to_land_and_a_batch_response_is_compact() {
    let d = Arc::new(Daemon::launch());
    let p = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"sleep 0.1\"\n[batch]\nwindow_ms = 800\n",
    )]);
    d.import("demo", p.path(), true);
    let long = format!(
        "primera linea\n\n{}",
        "texto largo de un mensaje de PR ".repeat(12)
    );
    let folders: Vec<(String, PathBuf)> = (0..2)
        .map(|i| d.start("demo", &format!("t{i}"), &format!("agente{i}")))
        .collect();
    write(&folders[0].1, "a.txt", "a");
    write(&folders[1].1, "b.txt", "b");
    let handles: Vec<_> = folders
        .iter()
        .map(|(f, _)| {
            let (d, f, long) = (Arc::clone(&d), f.clone(), long.clone());
            std::thread::spawn(move || d.call("land", json!({"folder": f, "motive": long})))
        })
        .collect();
    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for r in &results {
        assert_eq!(r["ok"], true, "{r}");
        let with = &r["result"]["batch"]["with"][0]["motive"];
        assert_eq!(with, "primera linea", "{r}");
        assert!(
            r.to_string().len() < 6000,
            "response too big: {}",
            r.to_string().len()
        );
    }
    // Nothing more to enter in the first folder: the answer says so and the trunk does not move.
    let tip = d.tip("demo");
    let empty = d.call(
        "land",
        json!({"folder": folders[0].0, "motive": "otra vez"}),
    );
    assert_eq!(empty["ok"], true);
    assert_eq!(empty["result"]["landed"], false);
    assert_eq!(empty["result"]["nothing_to_land"], true, "{empty}");
    assert!(empty["result"]["base_moved"].is_boolean(), "{empty}");
    assert_ne!(empty["result"]["base_tx_before"], json!(null));
    assert_eq!(d.tip("demo"), tip);
}

/// A `land` with nothing of its own that shares a batch with a change the gate removes is answered
/// as what it is, not with `Busy`.
#[test]
fn an_empty_land_beside_a_culprit_is_not_told_to_retry() {
    let d = Arc::new(Daemon::launch());
    let toml = "[commands]\ncheck = \"if [ -e broken.txt ]; then exit 3; fi\"\n[batch]\nwindow_ms = 5000\nmax_size = 2\n";
    let p = synthetic_project(&[("jig.toml", toml)]);
    d.import("demo", p.path(), true);
    let a = d.start("demo", "rompe", "agente-a");
    let b = d.start("demo", "nada", "agente-b");
    write(&a.1, "broken.txt", "x");
    warm_up(&d);
    let (da, fa) = (Arc::clone(&d), a.0.clone());
    let first = std::thread::spawn(move || da.call("land", json!({"folder": fa, "motive": "A"})));
    wait_queued(&d, &a.0);
    let second = d.call("land", json!({"folder": b.0, "motive": "B"}));
    assert_eq!(first.join().unwrap()["error"]["code"], "CheckFailed");
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["result"]["nothing_to_land"], true, "{second}");
}
