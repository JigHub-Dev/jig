//! Big projects: `tree` in pages (`limit`, `after`) and `diff` with `stat` and `limit`. Real `jigd`,
//! real files.

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn setup(extra: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let project = synthetic_project(extra);
    d.import("demo", project.path(), true);
    (d, project)
}

/// Name order differs from path order (`a.txt` sorts after `a`, before `a/x`), and `@types` looks
/// like a marker reference.
const FILES: [(&str, &str); 6] = [
    ("big/@types/x.ts", "x\n"),
    ("big/a.txt", "a\n"),
    ("big/a/x", "x\n"),
    ("big/a/y", "yy\n"),
    ("big/b", "b\n"),
    ("big/c", "c\n"),
];

#[test]
fn tree_pages_cover_the_folder_once_and_say_the_total() {
    let (d, _p) = setup(&FILES);
    let whole = d.ok("tree", json!({"project": "demo", "path": "big"}));
    assert!(
        whole.get("total").is_none() && whole.get("next").is_none(),
        "{whole}"
    );
    let all = whole["entries"].as_array().unwrap();
    assert_eq!(all.len(), 5, "{whole}");

    for limit in [1, 2, 5, 6] {
        let mut seen: Vec<Value> = Vec::new();
        let mut after = Value::Null;
        loop {
            let page = d.ok(
                "tree",
                json!({"project": "demo", "path": "big", "limit": limit, "after": after}),
            );
            assert_eq!(page["total"], 5, "{page}");
            let entries = page["entries"].as_array().unwrap();
            assert!(entries.len() <= limit, "{page}");
            seen.extend(entries.iter().cloned());
            after = page["next"].clone();
            if after.is_null() {
                break;
            }
            assert_eq!(after, entries.last().unwrap()["name"]);
        }
        assert_eq!(&seen, all, "limit {limit}");
    }

    // `after` need not exist, and alone returns the rest.
    let rest = d.ok(
        "tree",
        json!({"project": "demo", "path": "big", "after": "aa"}),
    );
    assert_eq!(rest["entries"], json!(all[3..]), "{rest}");
    assert_eq!((&rest["total"], &rest["next"]), (&json!(5), &Value::Null));
}

#[test]
fn tree_refuses_a_bad_limit_or_after() {
    let (d, _p) = setup(&FILES);
    for bad in [
        json!({"project": "demo", "limit": 0}),
        json!({"project": "demo", "limit": 10_001}),
        json!({"project": "demo", "limit": "2"}),
        json!({"project": "demo", "after": ""}),
        json!({"project": "demo", "after": "a/x"}),
        json!({"project": "demo", "after": ".."}),
    ] {
        let e = d.err("tree", bad.clone());
        assert_eq!(e["code"], "InvalidArgument", "{bad}: {e}");
    }
}

#[test]
fn a_stat_with_limit_keeps_the_totals_of_the_whole_range() {
    let (d, _p) = setup(&[]);
    let (f, dir) = d.start("demo", "stat", "a1");
    for name in ["n1.txt", "n2.txt", "n3.txt"] {
        write(&dir, name, "uno\ndos\n");
    }
    let tx = d.ok("land", json!({"folder": f, "motive": "tres archivos"}))["tx"]
        .as_u64()
        .unwrap();
    let range = format!("@{}..@{tx}", tx - 1);
    let whole = d.ok(
        "diff",
        json!({"project": "demo", "tx": range, "stat": true}),
    );
    assert!(
        whole.get("files_total").is_none() && whole.get("truncated").is_none(),
        "{whole}"
    );
    for (limit, rows, cut) in [(1, 1, true), (2, 2, true), (3, 3, false), (9, 3, false)] {
        let part = d.ok(
            "diff",
            json!({"project": "demo", "tx": range, "stat": true, "limit": limit}),
        );
        for key in ["matching", "added", "removed"] {
            assert_eq!(part[key], whole[key], "{key}: {part}");
        }
        assert_eq!(part["files"].as_array().unwrap().len(), rows, "{part}");
        assert_eq!(part["files"][0], whole["files"][0]);
        assert_eq!(part["shown"], rows);
        assert_eq!(part["files_total"], 3);
        assert_eq!(part["truncated"], cut);
    }
    for bad in [
        json!({"project": "demo", "tx": range, "limit": 1}),
        json!({"project": "demo", "tx": range, "stat": true, "all": true, "limit": 1}),
        json!({"project": "demo", "tx": range, "stat": true, "limit": 0}),
    ] {
        let e = d.err("diff", bad.clone());
        assert_eq!(e["code"], "InvalidArgument", "{bad}: {e}");
    }
}

#[test]
fn ping_names_both_capabilities() {
    let d = Daemon::launch();
    let pong = d.ok("ping", json!({}));
    let capabilities = pong["capabilities"].as_array().unwrap();
    for name in ["tree_pages", "diff_stat_limit"] {
        assert!(capabilities.contains(&json!(name)), "{pong}");
    }
}
