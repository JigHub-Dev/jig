//! `stats` (reversion rate by agent and model) and `cuts` (the stumbles of agents), against a real `jigd`.

mod common;

use std::time::Duration;

use common::{Daemon, read, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(60);

/// A project whose battery fails for every `src/*.txt` that contains BREAK.
fn project() -> tempfile::TempDir {
    let script = r#"fail=0
for f in src/*.txt; do
  [ -f "$f" ] || continue
  if grep -q BREAK "$f"; then echo "test $(basename "$f" .txt)::broken ... FAILED"; fail=1; fi
done
exit $fail
"#;
    synthetic_project(&[
        (
            "jig.toml",
            "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\npoll_ms = 50\nmode = \"manual\"\n",
        ),
        ("tests.sh", script),
        ("src/seed.txt", "ok\n"),
    ])
}

/// One change by `agent` with `model`: returns its `@N`.
fn land(d: &Daemon, agent: &str, model: &str, file: &str, text: &str) -> u64 {
    let r = d.ok(
        "start",
        json!({"project": "demo", "task": format!("tarea de {agent}"), "agent": agent, "model": model}),
    );
    let (folder, path) = (
        r["folder"].as_str().unwrap().to_string(),
        std::path::PathBuf::from(r["path"].as_str().unwrap()),
    );
    write(&path, file, text);
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "model": model, "motive": format!("cambio de {agent}")}),
    );
    d.ok("release", json!({"folder": folder, "agent": agent}));
    landed["tx"].as_u64().unwrap()
}

fn group<'a>(stats: &'a Value, dim: &str, key: &str) -> &'a Value {
    stats["tables"][dim]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["key"] == key)
        .unwrap_or_else(|| panic!("no group {key} in {dim}: {stats}"))
}

#[test]
fn stats_counts_what_entered_what_was_reverted_and_what_came_back() {
    let d = Daemon::launch();
    let p = project();
    d.import("demo", p.path(), true);
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(wait_until(LONG, || d
        .ok("verify_status", json!({"project": "demo"}))["green"]["tx"]
        == 1));

    let a1 = land(&d, "a1", "m1", "src/c1.txt", "fine\n");
    land(&d, "s1/sub", "m2", "src/c2.txt", "fine\n");
    let broken = land(&d, "a2", "m2", "src/c3.txt", "BREAK\n");
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(
        wait_until(
            LONG,
            || d.ok("verify_status", json!({"project": "demo"}))["stats"]["reverts"] == 1
        ),
        "the breaking change is reverted"
    );

    let s = d.ok("stats", json!({"project": "demo"}));
    assert_eq!(s["totals"]["entered"], 3, "{s}");
    assert_eq!(s["totals"]["reverted"], 1, "{s}");
    assert_eq!(s["totals"]["rate"], 0.3333, "{s}");
    assert_eq!(s["by"], json!(["agent", "model"]));
    // By agent: the sub-agent counts under its session.
    assert_eq!(group(&s, "agent", "a1")["entered"], 1);
    assert_eq!(group(&s, "agent", "s1")["entered"], 1);
    let a2 = group(&s, "agent", "a2");
    assert_eq!(
        (
            a2["entered"].clone(),
            a2["reverted"].clone(),
            a2["rate"].clone()
        ),
        (json!(1), json!(1), json!(1.0)),
        "{s}"
    );
    // By model.
    let m2 = group(&s, "model", "m2");
    assert_eq!(
        (
            m2["entered"].clone(),
            m2["reverted"].clone(),
            m2["rate"].clone()
        ),
        (json!(2), json!(1), json!(0.5)),
        "{s}"
    );
    assert_eq!(group(&s, "model", "m1")["reverted"], 0);
    // All of it happened inside the recent window.
    assert_eq!(s["window"]["mode"], "time");
    assert_eq!(a2["recent"]["entered"], 1);
    assert_eq!(a2["previous"]["entered"], 0);
    assert_eq!(a2["trend"]["direction"], "insufficient");
    // The whole path with `detail`.
    let detailed = d.ok(
        "stats",
        json!({"project": "demo", "by": "agent", "detail": true}),
    );
    assert_eq!(
        group(&detailed, "agent", "s1/sub")["entered"],
        1,
        "{detailed}"
    );
    assert!(detailed["tables"].get("model").is_none());
    // Filters.
    let only = d.ok("stats", json!({"project": "demo", "agent": "a2"}));
    assert_eq!(only["totals"]["entered"], 1, "{only}");
    let range = d.ok("stats", json!({"project": "demo", "from": a1, "to": a1}));
    assert_eq!(range["totals"]["entered"], 1, "{range}");
    let later = d.ok(
        "stats",
        json!({"project": "demo", "since": format!("@{broken}")}),
    );
    assert_eq!(later["totals"]["entered"], 1, "{later}");
    // Blocks of changes instead of windows of time.
    let blocks = d.ok(
        "stats",
        json!({"project": "demo", "by": "agent", "every": 2}),
    );
    assert_eq!(blocks["window"]["mode"], "every");
    assert_eq!(
        blocks["window"]["blocks"].as_array().unwrap().len(),
        2,
        "{blocks}"
    );
    assert_eq!(
        group(&blocks, "agent", "a2")["series"][0]["entered"],
        1,
        "{blocks}"
    );
    // Arguments that make no sense are refused.
    assert_eq!(
        d.err("stats", json!({"project": "demo", "by": "color"}))["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err("stats", json!({"project": "demo", "every": 0}))["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err("stats", json!({"project": "demo", "recent": "ayer"}))["code"],
        "InvalidArgument"
    );

    // An incident the verifier blamed on a change is counted for its author (the line it writes when it opens one).
    let dir = d.home.path().join("projects").join("demo").join("verify");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("culprits.jsonl"),
        format!("{}\n", json!({"incident": 1, "tx": a1, "ms": 1})),
    )
    .unwrap();
    let blamed = d.ok("stats", json!({"project": "demo"}));
    assert_eq!(group(&blamed, "agent", "a1")["incidents"], 1, "{blamed}");
    assert_eq!(blamed["totals"]["incidents"], 1);

    // A reverted change that comes back through `reapply` is counted as reapplied.
    let again = d.ok(
        "reapply",
        json!({"project": "demo", "tx": broken, "agent": "a2"}),
    );
    let (folder, path) = (
        again["folder"].as_str().unwrap().to_string(),
        std::path::PathBuf::from(again["path"].as_str().unwrap()),
    );
    assert_eq!(read(&path, "src/c3.txt"), "BREAK\n");
    write(&path, "src/c3.txt", "fixed\n");
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "arreglado"}),
    );
    let after = d.ok("stats", json!({"project": "demo"}));
    let a2 = group(&after, "agent", "a2");
    assert_eq!(
        (
            a2["entered"].clone(),
            a2["reverted"].clone(),
            a2["reapplied"].clone()
        ),
        (json!(2), json!(1), json!(1)),
        "{after}"
    );
    assert_eq!(after["totals"]["reapplied"], 1);
}

#[test]
fn stats_of_a_project_with_nothing_entered_is_empty_not_an_error() {
    let d = Daemon::launch();
    let p = project();
    d.import("demo", p.path(), true);
    let s = d.ok("stats", json!({"project": "demo"}));
    assert_eq!(s["totals"]["entered"], 0);
    assert_eq!(s["totals"]["rate"], Value::Null);
    assert_eq!(s["tables"]["agent"]["groups"], json!([]));
}

fn cut<'a>(list: &'a Value, op: &str, code: &str) -> &'a Value {
    list["cuts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["op"] == op && c["code"] == code)
        .unwrap_or_else(|| panic!("no cut {code} {op}: {list}"))
}

#[test]
fn cuts_group_the_errors_clients_got_and_the_ones_they_report() {
    let d = Daemon::launch();
    let p = project();
    d.import("demo", p.path(), true);
    // The same stumble with other numbers is one group; another stumble is another.
    for n in [9001, 9002, 9003] {
        let e = d.err(
            "show",
            json!({"project": "demo", "tx": n, "agent": "s1/sub"}),
        );
        assert_eq!(e["code"], "NotFound");
    }
    // What a client saw and the server did not: grouped like the rest, secrets and paths out.
    let report = d.ok(
        "cuts_report",
        json!({"events": [
            {"op": "land", "code": "Unavailable", "message": "jigd no responde en /tmp/a1/jigd.sock (No such file) token=hunter2hunter2hunter2", "agent": "a1", "project": "demo", "version": "0.1.0", "build": "cliente-1"},
            {"op": "land", "code": "Unavailable", "message": "jigd no responde en /tmp/b2/jigd.sock (No such file) token=otro", "agent": "a2", "project": "demo", "version": "0.1.0", "build": "cliente-1"},
            {"code": "Unavailable", "message": "sin operación"},
        ]}),
    );
    assert_eq!(
        report["accepted"], 2,
        "the event without an operation is left out"
    );

    let all = d.ok("cuts", json!({"state": "all"}));
    let shown = cut(&all, "show", "NotFound");
    assert_eq!(shown["count"], 3, "{all}");
    assert_eq!(shown["agents"][0]["agent"], "s1/sub");
    assert_eq!(shown["state"], "abierto");
    let down = cut(&all, "land", "Unavailable");
    assert_eq!(down["count"], 2, "{all}");
    assert_eq!(down["examples"][0]["source"], "client");
    let text = all.to_string();
    assert!(
        !text.contains("hunter2") && !text.contains("=otro"),
        "{text}"
    );
    assert!(
        !down["message"].as_str().unwrap().contains("/tmp"),
        "{down}"
    );
    // Ordered by count (the default) and by time.
    assert_eq!(all["cuts"][0]["op"], "show");
    assert_eq!(d.ok("cuts", json!({"order": "recent"}))["order"], "recent");
    assert_eq!(
        d.err("cuts", json!({"state": "otro"}))["code"],
        "InvalidArgument"
    );
    // The file is written, bounded, and holds no secret either.
    let file = std::fs::read_to_string(d.home.path().join("cuts").join("cuts.json")).unwrap();
    assert!(
        file.contains("NotFound") && !file.contains("hunter2"),
        "{file}"
    );
    // `health` counts the open ones.
    assert!(
        d.ok("health", json!({}))["server"]["open_cuts"]
            .as_u64()
            .unwrap()
            >= 2
    );

    // Marking one resolved takes it off the open list; the fix must exist.
    let id = shown["id"].as_str().unwrap().to_string();
    let missing = d.err(
        "cuts_resolve",
        json!({"id": id, "tx": 9999, "project": "demo"}),
    );
    assert_eq!(missing["code"], "NotFound", "{missing}");
    let resolved = d.ok(
        "cuts_resolve",
        json!({"id": id, "tx": 1, "project": "demo", "note": "arreglado", "agent": "metricas"}),
    );
    assert_eq!(resolved["state"], "resuelto");
    assert_eq!(resolved["resolved"]["tx"], 1);
    let open = d.ok("cuts", json!({}));
    assert!(
        open["cuts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["id"] != id.as_str()),
        "{open}"
    );
    assert_eq!(d.ok("cuts", json!({"state": "resolved"}))["total"], 1);
    // The same error from the same build does not reopen it (the fix may not be deployed yet)…
    d.err("show", json!({"project": "demo", "tx": 9004}));
    assert_eq!(
        d.ok("cuts", json!({"id": &id[..6]}))["cuts"][0]["state"],
        "resuelto"
    );
    // …but a build that was not there when it was marked and still fails does.
    let message = shown["examples"].as_array().unwrap().last().unwrap()["message"].clone();
    d.ok(
        "cuts_report",
        json!({"events": [{"op": "show", "code": "NotFound", "message": message, "build": "binario-nuevo"}]}),
    );
    let reopened = d.ok("cuts", json!({"id": id}));
    assert_eq!(reopened["cuts"][0]["state"], "reabierto", "{reopened}");
    assert_eq!(reopened["cuts"][0]["failed_fix"], 1);
    // By hand, too.
    d.ok(
        "cuts_resolve",
        json!({"id": id, "tx": 1, "project": "demo"}),
    );
    assert_eq!(
        d.ok("cuts_resolve", json!({"id": id, "reopen": true}))["reopened"],
        2
    );
    assert_eq!(
        d.err("cuts", json!({"id": "zz"}))["code"],
        "InvalidArgument"
    );
    assert_eq!(d.err("cuts", json!({"id": "00000000"}))["code"], "NotFound");
}
