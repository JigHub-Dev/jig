//! `diff`: ranges (`@A..@B`), renames, the full list with counts, `stat`/`all` (paged) and no photo per call.
//! Real `jigd`, real files.

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn setup(extra: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let project = synthetic_project(extra);
    d.import("demo", project.path(), true);
    (d, project)
}

fn lines(prefix: &str, count: usize) -> String {
    (0..count)
        .map(|n| format!("{prefix} línea {n}\n"))
        .collect()
}

fn file<'a>(diff: &'a Value, path: &str) -> &'a Value {
    diff["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .unwrap_or_else(|| panic!("{path} no está en {diff}"))
}

fn photos(d: &Daemon, folder: &str) -> usize {
    d.ok("photos", json!({"folder": folder}))["photos"]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn a_range_is_the_net_difference_between_two_trees() {
    let (d, _p) = setup(&[("a.txt", "uno\ndos\ntres\n"), ("gone.txt", "x\n")]);
    let (f, dir) = d.start("demo", "rangos", "a1");
    write(&dir, "a.txt", "UNO\ndos\ntres\n");
    let t2 = d.ok("land", json!({"folder": f, "motive": "uno"}))["tx"]
        .as_u64()
        .unwrap();
    write(&dir, "b.txt", "nuevo\n");
    let t3 = d.ok("land", json!({"folder": f, "motive": "dos"}))["tx"]
        .as_u64()
        .unwrap();
    write(&dir, "a.txt", "UNO\ndos\nTRES\n");
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    let t4 = d.ok("land", json!({"folder": f, "motive": "tres"}))["tx"]
        .as_u64()
        .unwrap();
    assert_eq!((t3, t4), (t2 + 1, t2 + 2));

    // From before the first change to the last: a.txt is ONE modification with both edits.
    let net = d.ok(
        "diff",
        json!({"project": "demo", "tx": format!("@{}..@{t4}", t2 - 1)}),
    );
    assert_eq!(net["label"]["kind"], "range");
    assert_eq!(net["matching"], 3, "{net}");
    let a = file(&net, "a.txt");
    assert_eq!(
        (a["added"].as_u64(), a["removed"].as_u64()),
        (Some(2), Some(2))
    );
    assert!(a["diff"].as_str().unwrap().contains("-tres\n+TRES\n"));
    assert_eq!(file(&net, "b.txt")["op"], "add");
    assert_eq!(file(&net, "gone.txt")["op"], "delete");

    // The open end is the tip; a middle range sees only what changed between its two trees.
    let open = d.ok("diff", json!({"project": "demo", "tx": format!("@{t2}..")}));
    assert_eq!(open["label"]["to"], t4);
    assert_eq!(open["matching"], 3);
    let middle = d.ok(
        "diff",
        json!({"project": "demo", "tx": format!("@{t2}..@{t3}")}),
    );
    assert_eq!(middle["matching"], 1);
    assert_eq!(middle["files"][0]["path"], "b.txt");
    let filtered = d.ok(
        "diff",
        json!({"project": "demo", "tx": format!("@{}..@{t4}", t2 - 1), "path": "a.txt"}),
    );
    assert_eq!(filtered["matching"], 1);
    // Same tree on both ends, and a state that does not exist.
    let same = d.ok(
        "diff",
        json!({"project": "demo", "tx": format!("@{t3}..@{t3}")}),
    );
    assert_eq!(same["matching"], 0);
    let e = d.err(
        "diff",
        json!({"project": "demo", "tx": format!("@{t2}..@999")}),
    );
    assert_eq!(e["code"], "NotFound", "{e}");
    // `@N` alone is still the change of N, not a range.
    let one = d.ok("diff", json!({"project": "demo", "tx": t3}));
    assert_eq!(one["label"]["kind"], "tx");
}

#[test]
fn an_exact_rename_is_paired_by_hash_in_the_draft_a_change_and_a_range() {
    let body = lines("contenido", 30);
    let (d, _p) = setup(&[("old/name.txt", &body), ("keep.txt", "k\n")]);
    let (f, dir) = d.start("demo", "renombre", "a1");
    std::fs::create_dir_all(dir.join("new")).unwrap();
    std::fs::rename(dir.join("old/name.txt"), dir.join("new/name.txt")).unwrap();
    // A kept-empty `old/` is itself an entry since empty directories are preserved: drop it so
    // this test is about the rename alone.
    std::fs::remove_dir(dir.join("old")).unwrap();

    let draft = d.ok("diff", json!({"folder": f}));
    assert_eq!(draft["matching"], 1, "{draft}");
    let r = &draft["files"][0];
    assert_eq!(r["op"], "rename");
    assert_eq!(
        (r["from"].as_str(), r["path"].as_str()),
        (Some("old/name.txt"), Some("new/name.txt"))
    );
    assert_eq!(r["similarity"], 100);
    assert!(r.get("diff").is_none() && r["added"] == 0 && r["removed"] == 0);

    let tx = d.ok("land", json!({"folder": f, "motive": "mover"}))["tx"]
        .as_u64()
        .unwrap();
    let by_tx = d.ok("diff", json!({"project": "demo", "tx": tx}));
    assert_eq!(by_tx["files"][0]["op"], "rename");
    let range = d.ok(
        "diff",
        json!({"project": "demo", "tx": format!("@{}..", tx - 1)}),
    );
    assert_eq!(range["files"][0]["similarity"], 100);
    // Filtering by the old path finds the rename too.
    let old = d.ok("diff", json!({"project": "demo", "tx": tx, "path": "old"}));
    assert_eq!(old["matching"], 1);
}

#[test]
fn a_rename_with_edits_is_paired_by_similarity_and_unrelated_files_are_not() {
    let body = lines("contenido", 20);
    let (d, _p) = setup(&[
        ("src/viejo.txt", &body),
        ("src/otro.txt", &lines("cosa distinta", 20)),
    ]);
    let (f, dir) = d.start("demo", "renombre editado", "a1");
    std::fs::remove_file(dir.join("src/viejo.txt")).unwrap();
    let edited = body
        .replace("contenido línea 3\n", "CAMBIADA\n")
        .replace("contenido línea 9\n", "OTRA\n");
    write(&dir, "src/nuevo.txt", &edited);
    // Deleted and unrelated new file: share nothing, so they stay a delete and an add.
    std::fs::remove_file(dir.join("src/otro.txt")).unwrap();
    write(&dir, "src/ajeno.txt", &lines("totalmente aparte", 20));

    let draft = d.ok("diff", json!({"folder": f}));
    let r = file(&draft, "src/nuevo.txt");
    assert_eq!(r["op"], "rename", "{draft}");
    assert_eq!(r["from"], "src/viejo.txt");
    let pct = r["similarity"].as_u64().unwrap();
    assert!((50..100).contains(&pct), "{pct}");
    assert_eq!(
        (r["added"].as_u64(), r["removed"].as_u64()),
        (Some(2), Some(2))
    );
    let text = r["diff"].as_str().unwrap();
    assert!(
        text.starts_with("--- a/src/viejo.txt\n+++ b/src/nuevo.txt\n")
            && text.contains("-contenido línea 3\n+CAMBIADA\n"),
        "{text}"
    );
    assert_eq!(file(&draft, "src/otro.txt")["op"], "delete");
    assert_eq!(file(&draft, "src/ajeno.txt")["op"], "add");
    assert_eq!(draft["matching"], 3);
    assert_eq!(draft["rename_limited"], false);
}

#[test]
fn every_file_is_listed_with_counts_whatever_the_text_cap_and_all_pages_it() {
    let (d, _p) = setup(&[]);
    let (f, dir) = d.start("demo", "muchos", "a1");
    let many = 14;
    for i in 0..many {
        write(
            &dir,
            &format!("big/f{i:02}.txt"),
            &lines(&format!("archivo {i}"), 4000),
        );
    }
    write(&dir, "small.txt", "hola\n");

    // Default: capped text, but all the files are there with their counts.
    let capped = d.ok("diff", json!({"folder": f}));
    assert_eq!(capped["matching"], many + 1);
    let files = capped["files"].as_array().unwrap();
    assert_eq!(files.len(), many + 1);
    assert!(
        files.iter().all(|x| x["added"].as_u64().is_some()),
        "{capped}"
    );
    let hidden = capped["hidden"].as_u64().unwrap();
    assert!(hidden >= 1);
    assert_eq!(
        files.iter().filter(|x| x.get("diff").is_none()).count() as u64,
        hidden
    );
    assert_eq!(capped["added"], 4000 * many as u64 + 1);

    // Stat: the same list, no text at all.
    let stat = d.ok("diff", json!({"folder": f, "stat": true}));
    assert_eq!(stat["files"].as_array().unwrap().len(), many + 1);
    assert!(
        stat["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x.get("diff").is_none())
    );
    assert_eq!(stat["hidden"], 0);
    assert_eq!(stat["added"], capped["added"]);

    // All: pages that together carry every diff, in order, without repeating any.
    let mut args = json!({"folder": f, "all": true, "from": 0});
    let (mut seen, mut pages) = (Vec::new(), 0);
    loop {
        let page = d.ok("diff", args.clone());
        pages += 1;
        args["snapshot"] = page["snapshot"].clone();
        for x in page["files"].as_array().unwrap() {
            assert!(x["diff"].as_str().is_some_and(|t| !t.is_empty()), "{x}");
            seen.push(x["path"].as_str().unwrap().to_string());
        }
        match page["next"].as_u64() {
            Some(next) => args["from"] = json!(next),
            None => break,
        }
    }
    assert!(pages >= 2, "{pages}");
    assert_eq!(seen.len(), many + 1);
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!(seen, sorted);
    sorted.dedup();
    assert_eq!(sorted.len(), many + 1);
}

#[test]
fn diff_of_a_draft_records_no_photo_and_undo_still_works() {
    let (d, _p) = setup(&[("doc.txt", "uno\n")]);
    let (f, dir) = d.start("demo", "sin fotos", "a1");
    let before = photos(&d, &f);
    write(&dir, "doc.txt", "dos\n");
    let first = d.ok("diff", json!({"folder": f}));
    let second = d.ok("diff", json!({"folder": f}));
    assert_eq!(first["matching"], 1);
    assert_eq!(first["snapshot"], second["snapshot"]);
    assert_eq!(photos(&d, &f), before);
    write(&dir, "doc.txt", "tres\n");
    write(&dir, "nuevo.txt", "n\n");
    let third = d.ok("diff", json!({"folder": f}));
    assert_eq!(third["matching"], 2);
    assert!(
        file(&third, "doc.txt")["diff"]
            .as_str()
            .unwrap()
            .contains("+tres")
    );
    assert_eq!(photos(&d, &f), before);
    // `status` still takes its photo, and `undo` goes back to it: nothing depends on `diff` having one.
    d.ok("status", json!({"folder": f}));
    let all = d.ok("photos", json!({"folder": f}));
    let last = all["photos"].as_array().unwrap().last().unwrap()["photo"].clone();
    assert_eq!(photos(&d, &f), before + 1);
    write(&dir, "doc.txt", "cuatro\n");
    d.ok("undo", json!({"folder": f, "photo": last}));
    assert_eq!(common::read(&dir, "doc.txt"), "tres\n");
}

fn draft_paths(d: &Daemon, folder: &str) -> Vec<(String, String)> {
    let out = d.ok("diff", json!({"folder": folder, "agent": "w"}));
    let mut v: Vec<(String, String)> = out["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["op"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    v.sort();
    v
}

fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(120));
}

#[test]
fn the_draft_diff_of_a_folder_the_server_remembers_still_shows_every_change() {
    let (mut d, _p) = setup(&[("a.txt", "uno\ndos\n"), ("b.txt", "bbbb\n")]);
    let (f, dir) = d.start("demo", "tibio", "w");
    for _ in 0..3 {
        assert!(draft_paths(&d, &f).is_empty());
        settle();
    }
    // Edited, then edited again with the same size and the same modification time.
    write(&dir, "b.txt", "cccc\n");
    assert_eq!(
        draft_paths(&d, &f),
        vec![("b.txt".to_string(), "modify".to_string())]
    );
    settle();
    assert_eq!(draft_paths(&d, &f).len(), 1);
    settle();
    let first = std::fs::metadata(dir.join("b.txt")).unwrap();
    write(&dir, "b.txt", "dddd\n");
    std::fs::File::options()
        .write(true)
        .open(dir.join("b.txt"))
        .unwrap()
        .set_modified(first.modified().unwrap())
        .unwrap();
    let again = d.ok("diff", json!({"folder": f, "agent": "w"}));
    assert!(
        again["files"][0]["diff"]
            .as_str()
            .unwrap()
            .contains("+dddd"),
        "{again}"
    );
    settle();
    // A created and a removed file.
    write(&dir, "new/c.txt", "nuevo\n");
    std::fs::remove_file(dir.join("a.txt")).unwrap();
    let names: Vec<String> = draft_paths(&d, &f).into_iter().map(|(p, _)| p).collect();
    assert_eq!(names, ["a.txt", "b.txt", "new/c.txt"]);
    settle();
    assert_eq!(draft_paths(&d, &f).len(), 3);
    settle();
    // A restart forgets what the server remembers, not what the folder holds.
    let before = draft_paths(&d, &f);
    d.restart();
    assert_eq!(draft_paths(&d, &f), before);
    settle();
    assert_eq!(draft_paths(&d, &f), before);
    // Releasing the folder frees its memory; the next agent that gets it sees a clean draft.
    d.ok(
        "release",
        json!({"folder": f, "agent": "w", "discard": true}),
    );
    let (f2, _) = d.start("demo", "otra", "w");
    assert!(draft_paths(&d, &f2).is_empty());
}
