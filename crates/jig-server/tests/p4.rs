//! Protocol for a web (petition P4): who and which model wrote a change (P4.8), the event diary with
//! cursors (P4.1), `blame` of a whole file (P4.2) and `log` with a cursor and combinable filters (P4.4).

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn project() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\ndos\ntres\n"), ("b.txt", "x\n")]);
    d.import("p", p.path(), false);
    (d, p)
}

/// Starts a folder declaring `model` and `human`, edits `rel` and lands; returns the `@N`.
fn land_as(d: &Daemon, agent: &str, edits: &[(&str, &str)], motive: &str, who: Value) -> u64 {
    let mut args = json!({"project": "p", "task": format!("tarea de {agent}"), "agent": agent});
    for (k, v) in who.as_object().into_iter().flatten() {
        args[k] = v.clone();
    }
    let started = d.ok("start", args);
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
    for (rel, content) in edits {
        write(&path, rel, content);
    }
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": motive}),
    );
    d.ok("release", json!({"folder": folder, "agent": agent}));
    landed["tx"].as_u64().unwrap_or_else(|| panic!("{landed}"))
}

fn record(d: &Daemon, tx: u64) -> Value {
    d.ok("show", json!({"project": "p", "tx": tx}))
}

#[test]
fn the_declared_model_and_human_reach_the_record_the_card_and_the_log() {
    let (d, _p) = project();
    let tx = land_as(
        &d,
        "a1",
        &[("a.txt", "uno\ndos\ntres\ncuatro\n")],
        "añade",
        json!({"model": "modelo-x", "human": "Ana <ana@ejemplo.com>"}),
    );
    let shown = record(&d, tx);
    assert_eq!(shown["model"], "modelo-x", "{shown}");
    assert_eq!(shown["human"], "Ana <ana@ejemplo.com>", "{shown}");
    let log = d.ok("log", json!({"project": "p", "limit": 1}));
    assert_eq!(log["records"][0]["model"], "modelo-x");
    // A declared human is not an approval.
    assert!(
        shown["server_saw"]["approved_by"].is_null(),
        "a declared human must not stand for an approval: {shown}"
    );
    // Without the declaration nothing changes.
    let bare = land_as(&d, "a2", &[("b.txt", "x\ny\n")], "sin firma", json!({}));
    let shown = record(&d, bare);
    assert!(
        shown["model"].is_null() && shown["human"].is_null(),
        "{shown}"
    );
}

#[test]
fn what_land_declares_replaces_what_start_recorded_and_status_says_it_is_declared() {
    let (d, _p) = project();
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "t", "agent": "a1", "model": "viejo", "human": "h1"}),
    );
    let (folder, path) = (
        started["folder"].as_str().unwrap().to_string(),
        std::path::PathBuf::from(started["path"].as_str().unwrap()),
    );
    // The same start again, with another model, updates the card.
    d.ok(
        "start",
        json!({"project": "p", "task": "t", "agent": "a1", "model": "nuevo"}),
    );
    let status = d.ok("status", json!({"folder": folder, "agent": "a1"}));
    assert_eq!(status["model"], "nuevo", "{status}");
    assert_eq!(status["human"], "h1");
    assert_eq!(status["identity"]["human"], "declared");
    write(&path, "b.txt", "x\nz\n");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "m", "model": "ultimo", "human": "h2"}),
    );
    let shown = record(&d, landed["tx"].as_u64().unwrap());
    assert_eq!(
        (shown["model"].clone(), shown["human"].clone()),
        (json!("ultimo"), json!("h2"))
    );
    let folders = d.ok("folders", json!({"project": "p"}));
    let mine = folders["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["folder"] == folder.as_str())
        .unwrap();
    assert_eq!(mine["human"], "h2", "{mine}");
}

fn types(page: &Value) -> Vec<String> {
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn events_tell_the_life_of_a_land_in_order_and_without_gaps() {
    let (d, _p) = project();
    let start = d.ok("events", json!({"project": "p"}));
    assert_eq!(start["events"].as_array().unwrap().len(), 0);
    let cursor = start["cursor"].as_u64().unwrap();
    let tx = land_as(&d, "a1", &[("b.txt", "x\nw\n")], "evento", json!({}));
    let page = d.ok("events", json!({"project": "p", "after": cursor}));
    let list = types(&page);
    let pos = |t: &str| {
        list.iter()
            .position(|x| x == t)
            .unwrap_or_else(|| panic!("{t} in {list:?}"))
    };
    assert!(pos("folder_started") < pos("land_queued"), "{list:?}");
    assert!(pos("land_queued") < pos("land_batch_started"), "{list:?}");
    assert!(pos("land_batch_started") < pos("land_entered"), "{list:?}");
    assert!(pos("land_entered") < pos("folder_released"), "{list:?}");
    let entered = page["events"][pos("land_entered")].clone();
    assert_eq!(entered["tx"], tx);
    assert_eq!(entered["agent"], "a1");
    let seqs: Vec<u64> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(
        seqs,
        (cursor + 1..=cursor + seqs.len() as u64).collect::<Vec<_>>()
    );
    assert_eq!(page["cursor"], *seqs.last().unwrap());
}

#[test]
fn a_refused_land_and_a_conflict_are_events() {
    let (d, _p) = project();
    let a = d.ok(
        "start",
        json!({"project": "p", "task": "ta", "agent": "a1"}),
    );
    let b = d.ok(
        "start",
        json!({"project": "p", "task": "tb", "agent": "a2"}),
    );
    let cursor = d.ok("events", json!({"project": "p"}))["cursor"]
        .as_u64()
        .unwrap();
    for (s, content) in [(&a, "uno\nA\ntres\n"), (&b, "uno\nB\ntres\n")] {
        write(
            std::path::Path::new(s["path"].as_str().unwrap()),
            "a.txt",
            content,
        );
    }
    d.ok(
        "land",
        json!({"folder": a["folder"], "agent": "a1", "motive": "A"}),
    );
    let refused = d.call(
        "land",
        json!({"folder": b["folder"], "agent": "a2", "motive": "B"}),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    let page = d.ok("events", json!({"project": "p", "after": cursor}));
    let list = types(&page);
    assert!(list.contains(&"land_rejected".to_string()), "{list:?}");
    assert!(list.contains(&"conflict".to_string()), "{list:?}");
    let conflict = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "conflict")
        .unwrap();
    assert_eq!(conflict["paths"][0], "a.txt");
}

#[test]
fn the_cursor_survives_a_kill_and_an_old_or_future_cursor_is_gone() {
    let (mut d, _p) = project();
    land_as(&d, "a1", &[("b.txt", "x\n1\n")], "uno", json!({}));
    let before = d.ok("events", json!({"project": "p", "after": 0}));
    let head = before["head"].as_u64().unwrap();
    assert!(head >= 4, "{before}");
    d.crash_and_restart();
    let after = d.ok("events", json!({"project": "p", "after": 0}));
    assert_eq!(
        after["events"], before["events"],
        "no event lost or repeated"
    );
    land_as(&d, "a2", &[("b.txt", "x\n1\n2\n")], "dos", json!({}));
    let next = d.ok("events", json!({"project": "p", "after": head}));
    assert_eq!(next["events"][0]["seq"], head + 1, "{next}");
    let gone = d.err("events", json!({"project": "p", "after": 100_000}));
    assert_eq!(gone["code"], "Gone", "{gone}");
    assert!(gone["details"]["resync_from"]["seq"].is_u64());
}

#[test]
fn a_waiting_read_returns_as_soon_as_something_happens_and_empty_when_time_is_up() {
    let (d, _p) = project();
    let cursor = d.ok("events", json!({"project": "p"}))["cursor"]
        .as_u64()
        .unwrap();
    let started = std::time::Instant::now();
    let quiet = d.ok(
        "events",
        json!({"project": "p", "after": cursor, "wait_ms": 200}),
    );
    assert!(quiet["events"].as_array().unwrap().is_empty());
    assert!(started.elapsed() >= std::time::Duration::from_millis(190));
    let socket = d.socket();
    let waiter = std::thread::spawn(move || {
        use std::io::{BufRead, Write};
        let mut s = std::os::unix::net::UnixStream::connect(socket).unwrap();
        let line = format!(
            "{}\n",
            json!({"id": "w1", "op": "events", "args": {"project": "p", "after": cursor, "wait_ms": 10_000}})
        );
        s.write_all(line.as_bytes()).unwrap();
        let t = std::time::Instant::now();
        let mut reply = String::new();
        std::io::BufReader::new(s).read_line(&mut reply).unwrap();
        (serde_json::from_str::<Value>(&reply).unwrap(), t.elapsed())
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    let happened = std::time::Instant::now();
    d.ok(
        "start",
        json!({"project": "p", "task": "despierta", "agent": "a9"}),
    );
    let (reply, _) = waiter.join().unwrap();
    assert!(
        happened.elapsed() < std::time::Duration::from_millis(1500),
        "the waiting read answered late"
    );
    // The folder is created and photographed: whichever comes first wakes the waiting read.
    assert_eq!(reply["result"]["events"][0]["seq"], cursor + 1, "{reply}");
}

#[test]
fn many_lines_blame_to_the_change_that_wrote_each_one_like_why() {
    let (d, _p) = project();
    let t1 = land_as(
        &d,
        "a1",
        &[("a.txt", "uno\ndos\ntres\ncuatro\ncinco\n")],
        "alarga",
        json!({"model": "m1"}),
    );
    let t2 = land_as(
        &d,
        "a2",
        &[("a.txt", "uno\nDOS\ntres\ncuatro\ncinco\nseis\n")],
        "cambia dos y añade seis",
        json!({"model": "m2", "human": "Ana"}),
    );
    let blame = d.ok("blame", json!({"project": "p", "path": "a.txt"}));
    assert_eq!(blame["lines"], 6, "{blame}");
    let ranges = blame["ranges"].as_array().unwrap();
    // Contiguous, no overlaps, no holes.
    let mut next = 1;
    for r in ranges {
        assert_eq!(r["from"], next, "{blame}");
        next = r["to"].as_u64().unwrap() + 1;
    }
    assert_eq!(next, 7);
    let owner_of = |line: u64| -> Value {
        ranges
            .iter()
            .find(|r| r["from"].as_u64().unwrap() <= line && line <= r["to"].as_u64().unwrap())
            .unwrap()
            .clone()
    };
    for line in 1..=6u64 {
        let why = d.ok(
            "why",
            json!({"project": "p", "path": "a.txt", "line": line}),
        );
        assert_eq!(
            why["line"]["tx"],
            owner_of(line)["tx"],
            "line {line}: {blame}"
        );
    }
    assert_eq!(owner_of(2)["tx"], t2);
    assert_eq!(owner_of(2)["agent"], "a2");
    assert_eq!(owner_of(2)["human"], "Ana");
    assert_eq!(owner_of(2)["model"], "m2");
    assert_eq!(owner_of(2)["motive"], "cambia dos y añade seis");
    assert_eq!(owner_of(4)["tx"], t1);
    // A file untouched since it was added is one range.
    let single = d.ok("blame", json!({"project": "p", "path": "b.txt"}));
    assert_eq!(single["ranges"].as_array().unwrap().len(), 1, "{single}");
    assert_eq!(single["ranges"][0]["tx"], 1);
    // An old `tx` blames the tree of that `tx`.
    let old = d.ok("blame", json!({"project": "p", "path": "a.txt", "tx": t1}));
    assert_eq!(old["lines"], 5);
    assert!(
        old["ranges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["tx"] == t1 || r["tx"] == 1)
    );
    // Same answer the second time (cached) and an unknown path is NotFound.
    assert_eq!(
        d.ok("blame", json!({"project": "p", "path": "a.txt"})),
        blame
    );
    assert_eq!(
        d.err("blame", json!({"project": "p", "path": "no.txt"}))["code"],
        "NotFound"
    );
}

#[test]
fn a_binary_file_and_a_file_over_the_limit_are_unsupported() {
    let d = Daemon::launch();
    let big = "linea\n".repeat(400_000);
    let p = synthetic_project(&[("grande.txt", big.as_str())]);
    std::fs::write(p.path().join("raro.bin"), [0u8, 1, 2, 3, 0, 255]).unwrap();
    d.import("p", p.path(), false);
    let binary = d.err("blame", json!({"project": "p", "path": "raro.bin"}));
    assert_eq!(binary["code"], "Unsupported", "{binary}");
    assert_eq!(binary["details"]["reason"], "binary");
    let too_big = d.err("blame", json!({"project": "p", "path": "grande.txt"}));
    assert_eq!(too_big["code"], "Unsupported", "{too_big}");
    assert_eq!(too_big["details"]["reason"], "too_big");
}

fn txs(page: &Value) -> Vec<u64> {
    page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["tx"].as_u64().unwrap())
        .collect()
}

#[test]
fn log_pages_back_with_a_cursor_and_filters_combine() {
    let (d, _p) = project();
    for i in 0..9u32 {
        let agent = if i % 2 == 0 { "par" } else { "impar" };
        let file = if i % 3 == 0 { "a.txt" } else { "b.txt" };
        let content = format!("{}\ncambio {i}\n", "x".repeat(i as usize + 1));
        land_as(
            &d,
            agent,
            &[(file, content.as_str())],
            &format!("motivo {i}"),
            json!({}),
        );
    }
    let tip = d.tip("p");
    let all = d.ok("log", json!({"project": "p", "limit": 1000}));
    let all_records: Vec<Value> = all["records"].as_array().unwrap().clone();
    assert_eq!(all_records.len() as u64, tip);

    // L1: pages back without repeating or skipping.
    let first = d.ok(
        "log",
        json!({"project": "p", "before": tip + 1, "limit": 4}),
    );
    assert_eq!(txs(&first), vec![tip, tip - 1, tip - 2, tip - 3]);
    assert_eq!(first["next_before"], tip - 3);
    let second = d.ok(
        "log",
        json!({"project": "p", "before": first["next_before"], "limit": 4}),
    );
    assert_eq!(txs(&second), vec![tip - 4, tip - 5, tip - 6, tip - 7]);
    let last = d.ok(
        "log",
        json!({"project": "p", "before": second["next_before"], "limit": 100}),
    );
    assert!(
        last["next_before"].is_null() && last["more"] == false,
        "{last}"
    );
    assert_eq!(
        [txs(&first), txs(&second), txs(&last)].concat(),
        all_records
            .iter()
            .map(|r| r["tx"].as_u64().unwrap())
            .collect::<Vec<_>>()
    );

    // L2: path + agent + range together are the intersection.
    let combined = d.ok(
        "log",
        json!({"project": "p", "path": "a.txt", "agent": "par", "from": 2, "to": tip - 1, "limit": 100}),
    );
    let naive: Vec<u64> = all_records
        .iter()
        .filter(|r| {
            let tx = r["tx"].as_u64().unwrap();
            r["agent"] == "par" && (2..tip).contains(&tx)
        })
        .filter(|r| {
            let shown = d.ok("show", json!({"project": "p", "tx": r["tx"]}));
            shown["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["path"] == "a.txt")
        })
        .map(|r| r["tx"].as_u64().unwrap())
        .collect();
    assert!(!naive.is_empty());
    assert_eq!(txs(&combined), naive);

    // L3: the new filters, alone and combined; ascending order; count.
    let by_text = d.ok(
        "log",
        json!({"project": "p", "text": "MOTIVO 3", "limit": 100}),
    );
    assert_eq!(by_text["records"].as_array().unwrap().len(), 1, "{by_text}");
    let by_task = d.ok(
        "log",
        json!({"project": "p", "task": "tarea de impar", "limit": 100}),
    );
    assert!(
        txs(&by_task).len() >= 4
            && by_task["records"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["agent"] == "impar")
    );
    let imports = d.ok("log", json!({"project": "p", "kind": "import"}));
    assert_eq!(txs(&imports), vec![1]);
    let reverts = d.ok("log", json!({"project": "p", "kind": "revert"}));
    assert!(txs(&reverts).is_empty());
    let asc = d.ok(
        "log",
        json!({"project": "p", "order": "asc", "limit": 3, "after": 1}),
    );
    assert_eq!(txs(&asc), vec![2, 3, 4]);
    assert_eq!(asc["next_after"], 4);
    let counted = d.ok(
        "log",
        json!({"project": "p", "agent": "par", "count": true, "limit": 1}),
    );
    assert_eq!(counted["total_matching"], 5, "{counted}");
    assert_eq!(counted["more"], true);

    // L5: without the new arguments the answer keeps its old shape.
    let plain = d.ok("log", json!({"project": "p", "limit": 3}));
    assert!(
        plain.get("next_before").is_none() && plain.get("more").is_none(),
        "{plain}"
    );
    let bad = d.err("log", json!({"project": "p", "order": "sideways"}));
    assert_eq!(bad["code"], "InvalidArgument");
}

#[test]
fn tree_lists_a_folder_with_the_change_that_touched_each_entry_last() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("src/a.txt", "a\n"),
        ("src/deep/b.txt", "b\n"),
        ("top.txt", "t\n"),
    ]);
    d.import("p", p.path(), false);
    let t2 = land_as(
        &d,
        "a1",
        &[("src/deep/b.txt", "b\nbb\n")],
        "toca lo hondo",
        json!({}),
    );
    let root = d.ok("tree", json!({"project": "p"}));
    let by_name = |v: &Value, n: &str| {
        v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == n)
            .cloned()
            .unwrap_or_else(|| panic!("{n} in {v}"))
    };
    assert_eq!(by_name(&root, "src")["kind"], "dir");
    assert_eq!(by_name(&root, "src")["last_tx"], t2);
    assert_eq!(by_name(&root, "top.txt")["kind"], "file");
    assert_eq!(by_name(&root, "top.txt")["last_tx"], 1);
    assert_eq!(by_name(&root, "top.txt")["size"], 2);
    let src = d.ok("tree", json!({"project": "p", "path": "src"}));
    assert_eq!(by_name(&src, "a.txt")["last_tx"], 1);
    assert_eq!(by_name(&src, "deep")["last_tx"], t2);
    assert!(by_name(&src, "a.txt")["hash"].is_string());
    // An older tree.
    let old = d.ok("tree", json!({"project": "p", "path": "src", "tx": 1}));
    assert_eq!(by_name(&old, "deep")["last_tx"], 1);
    assert_eq!(
        d.err("tree", json!({"project": "p", "path": "nada"}))["code"],
        "NotFound"
    );
    assert_eq!(
        d.err("tree", json!({"project": "p", "path": "top.txt"}))["code"],
        "InvalidArgument"
    );
}

#[test]
fn cat_can_return_the_content_inline_by_ranges_and_binary_as_base64() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("t.txt", "hola mundo\n")]);
    std::fs::write(p.path().join("b.bin"), [0u8, 255, 254, 1]).unwrap();
    d.import("p", p.path(), false);
    let all = d.ok(
        "cat",
        json!({"project": "p", "path": "t.txt", "inline": true}),
    );
    assert_eq!(
        (all["content"].clone(), all["eof"].clone()),
        (json!("hola mundo\n"), json!(true))
    );
    let part = d.ok(
        "cat",
        json!({"project": "p", "path": "t.txt", "offset": 5, "length": 3}),
    );
    assert_eq!(part["content"], "mun");
    assert_eq!(
        (
            part["offset"].clone(),
            part["length"].clone(),
            part["eof"].clone()
        ),
        (json!(5), json!(3), json!(false))
    );
    let bin = d.ok(
        "cat",
        json!({"project": "p", "path": "b.bin", "inline": true}),
    );
    assert_eq!(bin["encoding"], "base64");
    assert_eq!(bin["content_base64"], "AP/+AQ==");
    // Without the new arguments the answer is the old one.
    assert!(
        d.ok("cat", json!({"project": "p", "path": "t.txt"}))
            .get("content")
            .is_none()
    );
}

#[test]
fn diff_all_carries_the_totals() {
    let (d, _p) = project();
    let tx = land_as(
        &d,
        "a1",
        &[("a.txt", "uno\nDOS\ntres\ncuatro\n"), ("b.txt", "y\n")],
        "dos archivos",
        json!({}),
    );
    let plain = d.ok("diff", json!({"project": "p", "tx": tx}));
    let all = d.ok("diff", json!({"project": "p", "tx": tx, "all": true}));
    assert_eq!(all["added"], plain["added"], "{all}");
    assert_eq!(all["removed"], plain["removed"]);
    assert!(plain["added"].as_u64().unwrap() > 0);
    // `from` is a page index: the second page still carries the whole change's totals.
    let late = d.ok(
        "diff",
        json!({"project": "p", "tx": tx, "all": true, "from": 1}),
    );
    assert_eq!(late["added"], plain["added"]);
    let range = d.ok("diff", json!({"project": "p", "tx": format!("@1..@{tx}")}));
    assert_eq!(range["added"], plain["added"]);
}
