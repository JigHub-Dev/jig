//! F2-A: content merge in the real server (docs/F2-CONTRATO.md §A.9 point 4). Real `jigd`, real files.

mod common;

use common::{Daemon, read, synthetic_project, write};
use serde_json::{Value, json};

const NINE: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n";

fn trunk_text(d: &Daemon, path: &str) -> String {
    let cat = d.ok("cat", json!({"project": "demo", "path": path}));
    std::fs::read_to_string(cat["blob"].as_str().unwrap()).unwrap()
}

fn conflicts(e: &Value) -> Vec<Value> {
    e["details"]["conflicts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn setup(extra: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let project = synthetic_project(extra);
    d.import("demo", project.path(), true);
    (d, project)
}

#[test]
fn different_lines_of_one_file_both_land_and_the_folder_gets_the_join() {
    let (d, _p) = setup(&[("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "doc.txt", &NINE.replace("l2", "ONE"));
    write(&p2, "doc.txt", &NINE.replace("l8", "TWO"));
    let first = d.ok("land", json!({"folder": f1, "motive": "primero"}));
    let second = d.ok("land", json!({"folder": f2, "motive": "segundo"}));
    assert_eq!(second["landed"], true);
    assert_eq!(second["joined"][0]["path"], "doc.txt");
    assert_eq!(second["joined"][0]["rule"], "lines");
    let expected = NINE.replace("l2", "ONE").replace("l8", "TWO");
    assert_eq!(trunk_text(&d, "doc.txt"), expected);
    // The second folder now holds trunk plus its change, and nothing else is pending.
    assert_eq!(read(&p2, "doc.txt"), expected);
    assert_eq!(d.ok("status", json!({"folder": f2}))["draft"]["total"], 0);
    assert_eq!(
        second["tx"].as_u64().unwrap(),
        first["tx"].as_u64().unwrap() + 1
    );
}

#[test]
fn same_lines_conflict_with_an_exact_report_and_the_trunk_does_not_change() {
    let (d, _p) = setup(&[("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "doc.txt", &NINE.replace("l5", "FIVE-A"));
    write(&p2, "doc.txt", &NINE.replace("l5", "FIVE-B"));
    let a = d.ok(
        "land",
        json!({"folder": f1, "motive": "cambia la cinco a A"}),
    );
    let tip = d.tip("demo");
    let e = d.err(
        "land",
        json!({"folder": f2, "motive": "cambia la cinco a B"}),
    );
    assert_eq!(e["code"], "Conflict");
    assert_eq!(d.tip("demo"), tip);
    let c = &conflicts(&e)[0];
    assert_eq!(c["path"], "doc.txt");
    assert_eq!(c["rule"], "lines");
    assert_eq!(c["hunks"][0]["base"], json!({"start": 5, "count": 1}));
    assert_eq!(c["hunks"][0]["mine"]["lines"], json!(["FIVE-B"]));
    assert_eq!(c["hunks"][0]["theirs"]["lines"], json!(["FIVE-A"]));
    assert_eq!(c["theirs_change"]["tx"], a["tx"]);
    assert_eq!(c["theirs_change"]["motive"], "cambia la cinco a A");
    assert_eq!(c["theirs_change"]["agent"], "a1");
    // The clashing file carries the marks, with the folder's own version inside.
    let marked = "<<<<<<< mine\nFIVE-B\n||||||| base\nl5\n=======\nFIVE-A\n>>>>>>> theirs";
    assert_eq!(read(&p2, "doc.txt"), NINE.replace("l5", marked));
}

#[test]
fn messages_json_joins_by_key_and_a_clashing_key_is_named() {
    let base = "{\n  \"title\": \"T\",\n  \"nav\": {\n    \"home\": \"H\"\n  }\n}\n";
    let (d, _p) = setup(&[("web/messages/en/home.json", base)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(
        &p1,
        "web/messages/en/home.json",
        &base.replace("\"home\": \"H\"", "\"home\": \"H\",\n    \"a\": \"A\""),
    );
    write(
        &p2,
        "web/messages/en/home.json",
        &base.replace("\"home\": \"H\"", "\"home\": \"H\",\n    \"b\": \"B\""),
    );
    d.ok("land", json!({"folder": f1, "motive": "clave a"}));
    let second = d.ok("land", json!({"folder": f2, "motive": "clave b"}));
    assert_eq!(second["joined"][0]["rule"], "keys");
    assert_eq!(
        trunk_text(&d, "web/messages/en/home.json"),
        "{\n  \"title\": \"T\",\n  \"nav\": {\n    \"home\": \"H\",\n    \"a\": \"A\",\n    \"b\": \"B\"\n  }\n}\n"
    );
    // Now both change `title` differently.
    let (f3, p3) = d.start("demo", "tres", "a3");
    let (f4, p4) = d.start("demo", "cuatro", "a4");
    let text = trunk_text(&d, "web/messages/en/home.json");
    write(
        &p3,
        "web/messages/en/home.json",
        &text.replace("\"T\"", "\"Uno\""),
    );
    write(
        &p4,
        "web/messages/en/home.json",
        &text.replace("\"T\"", "\"Dos\""),
    );
    d.ok("land", json!({"folder": f3, "motive": "titulo uno"}));
    let e = d.err("land", json!({"folder": f4, "motive": "titulo dos"}));
    let c = &conflicts(&e)[0];
    assert_eq!(
        (c["rule"].as_str(), c["keys"].clone()),
        (Some("keys"), json!(["title"]))
    );
    assert_eq!(c["theirs_change"]["motive"], "titulo uno");
}

#[test]
fn ignore_files_join_as_sets_when_both_append() {
    let (d, _p) = setup(&[]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    let ignore = read(&p1, ".gitignore");
    write(&p1, ".gitignore", &format!("{ignore}dist/\n"));
    write(&p2, ".gitignore", &format!("{ignore}coverage/\n"));
    d.ok("land", json!({"folder": f1, "motive": "ignora dist"}));
    let second = d.ok("land", json!({"folder": f2, "motive": "ignora coverage"}));
    assert_eq!(second["joined"][0]["rule"], "set-lines");
    assert_eq!(
        trunk_text(&d, ".gitignore"),
        format!("{ignore}coverage/\ndist/\n") /* same-point additions are ordered by bytes */
    );
}

const UNION_TOML: &str = "[[merge.rules]]\npaths = [\"registry.ts\"]\nrule = \"union\"\n";
const REGISTRY: &str = "export const all = [\n  one,\n  two,\n];\n";

#[test]
fn union_keeps_both_appended_entries_only_where_configured() {
    let (d, _p) = setup(&[
        ("jig.toml", UNION_TOML),
        ("registry.ts", REGISTRY),
        ("plain.ts", REGISTRY),
    ]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    for (dir, name) in [(&p1, "alpha"), (&p2, "beta")] {
        for file in ["registry.ts", "plain.ts"] {
            write(
                dir,
                file,
                &REGISTRY.replace("  two,\n", &format!("  two,\n  {name},\n")),
            );
        }
    }
    // The same two edits clash on the file without the rule...
    d.ok("land", json!({"folder": f1, "motive": "alpha"}));
    let e = d.err("land", json!({"folder": f2, "motive": "beta"}));
    let clashes = conflicts(&e);
    let paths: Vec<&str> = clashes
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["plain.ts"], "{e}");
    // ...and join on the file with it: trunk's entry first, then the folder's.
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "plain.ts", "take": "theirs"}),
    );
    let second = d.ok("land", json!({"folder": f2, "motive": "beta"}));
    assert!(
        second["joined"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["path"] == "registry.ts" && j["rule"] == "union"),
        "{second}"
    );
    assert_eq!(
        trunk_text(&d, "registry.ts"),
        "export const all = [\n  one,\n  two,\n  alpha,\n  beta,\n];\n"
    );
}

const REGEN_TOML: &str = "[[merge.rules]]\npaths = [\"lock.txt\"]\nrule = \"regenerate\"\ncommand = \"echo run >> .jig/regen.count; sort inputs.txt > lock.txt\"\n";

#[test]
fn regenerate_runs_the_project_command_once_and_its_result_enters() {
    let (d, _p) = setup(&[
        ("jig.toml", REGEN_TOML),
        ("inputs.txt", "b\nd\nf\nh\nj\nl\n"),
        ("lock.txt", "b\nd\nf\nh\nj\nl\n"),
    ]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "inputs.txt", "a\nb\nd\nf\nh\nj\nl\n");
    write(&p1, "lock.txt", "a\nb\nd\nf\nh\nj\nl\n");
    write(&p2, "inputs.txt", "b\nd\nf\nh\nj\nl\nz\n");
    write(&p2, "lock.txt", "b\nd\nf\nh\nj\nl\nz\n");
    d.ok("land", json!({"folder": f1, "motive": "agrega a"}));
    let second = d.ok("land", json!({"folder": f2, "motive": "agrega z"}));
    assert_eq!(second["regenerated"], json!(["lock.txt"]));
    assert_eq!(trunk_text(&d, "inputs.txt"), "a\nb\nd\nf\nh\nj\nl\nz\n");
    assert_eq!(trunk_text(&d, "lock.txt"), "a\nb\nd\nf\nh\nj\nl\nz\n");
    // The command ran once, in the batch folder, not in the agent's.
    let batch_folder = d.work.path().join("demo/.batch");
    assert_eq!(read(&batch_folder, ".jig/regen.count").lines().count(), 1);
    assert_eq!(d.ok("status", json!({"folder": f2}))["draft"]["total"], 0);
}

const HASHED_TOML: &str = "[[merge.rules]]\npaths = [\"gen/**\"]\nrule = \"regenerate\"\ncommand = '''h=$(cat src/*.txt | cksum | cut -d' ' -f1); rm -f gen/app-*.css; cat src/*.txt > gen/app-$h.css; echo app-$h.css > gen/manifest.txt; echo stray > stray.txt'''\n";

/// J7: the command creates a file under a new name, deletes the old ones and rewrites the manifest.
/// All of it enters, not only the path that clashed; what it writes outside the rule does not.
#[test]
fn regeneration_takes_the_new_and_deleted_files_of_the_rules_paths() {
    let (d, _p) = setup(&[
        ("jig.toml", HASHED_TOML),
        ("src/a.txt", "a\n"),
        ("src/b.txt", "b\n"),
        ("gen/app-base.css", "a\nb\n"),
        ("gen/manifest.txt", "app-base.css\n"),
    ]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    for (path, src, name, css) in [
        (&p1, "src/a.txt", "app-one.css", "A\nb\n"),
        (&p2, "src/b.txt", "app-two.css", "a\nB\n"),
    ] {
        write(path, src, if src == "src/a.txt" { "A\n" } else { "B\n" });
        std::fs::remove_file(path.join("gen/app-base.css")).unwrap();
        write(path, &format!("gen/{name}"), css);
        write(path, "gen/manifest.txt", &format!("{name}\n"));
    }
    d.ok("land", json!({"folder": f1, "motive": "cambia a"}));
    let second = d.ok("land", json!({"folder": f2, "motive": "cambia b"}));
    let built = trunk_text(&d, "gen/manifest.txt").trim().to_string();
    assert!(
        !["app-base.css", "app-one.css", "app-two.css"].contains(&built.as_str()),
        "{built}"
    );
    assert_eq!(trunk_text(&d, &format!("gen/{built}")), "A\nB\n");
    let listing = d.ok("tree", json!({"project": "demo", "path": "gen"}));
    let mut names: Vec<&str> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, [built.as_str(), "manifest.txt"]);
    assert_eq!(
        d.err("cat", json!({"project": "demo", "path": "stray.txt"}))["code"],
        "NotFound"
    );
    let mut regenerated = vec![
        format!("gen/{built}"),
        "gen/app-one.css".to_string(),
        "gen/app-two.css".to_string(),
        "gen/manifest.txt".to_string(),
    ];
    regenerated.sort();
    assert_eq!(second["regenerated"], json!(regenerated));
    // The second folder holds what entered.
    assert_eq!(read(&p2, "gen/manifest.txt").trim(), built);
    assert!(p2.join("gen").join(&built).exists());
    assert!(!p2.join("gen/app-one.css").exists());
    assert!(!p2.join("gen/app-two.css").exists());
    assert_eq!(d.ok("status", json!({"folder": f2}))["draft"]["total"], 0);
}

#[test]
fn a_failing_regeneration_rejects_the_land_and_leaves_the_trunk_alone() {
    let toml = "[[merge.rules]]\npaths = [\"lock.txt\"]\nrule = \"regenerate\"\ncommand = \"echo boom >&2; exit 7\"\n";
    let (d, _p) = setup(&[("jig.toml", toml), ("lock.txt", "1\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "lock.txt", "2\n");
    write(&p2, "lock.txt", "3\n");
    d.ok("land", json!({"folder": f1, "motive": "dos"}));
    let tip = d.tip("demo");
    let e = d.err("land", json!({"folder": f2, "motive": "tres"}));
    assert_eq!(e["code"], "CheckFailed");
    assert_eq!(e["details"]["reason"], "regenerate_failed");
    assert_eq!(e["details"]["exit_code"], 7);
    assert!(e["details"]["output"].as_str().unwrap().contains("boom"));
    assert_eq!(d.tip("demo"), tip);
}

#[test]
fn regenerate_without_a_command_is_a_plain_conflict_naming_the_rule() {
    let (d, _p) = setup(&[("pnpm-lock.yaml", "v: 1\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "pnpm-lock.yaml", "v: 2\n");
    write(&p2, "pnpm-lock.yaml", "v: 3\n");
    d.ok("land", json!({"folder": f1, "motive": "sube"}));
    let e = d.err("land", json!({"folder": f2, "motive": "sube otro"}));
    let c = &conflicts(&e)[0];
    assert_eq!(c["rule"], "regenerate");
    assert!(c["note"].as_str().unwrap().contains("comando"));
}

#[test]
fn sync_joins_cleanly_and_marks_only_the_stretch_that_clashes() {
    let (d, _p) = setup(&[("doc.txt", NINE), ("other.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "doc.txt", &NINE.replace("l2", "ONE"));
    write(&p1, "other.txt", &NINE.replace("l5", "FIVE-A"));
    d.ok("land", json!({"folder": f1, "motive": "dos archivos"}));
    write(&p2, "doc.txt", &NINE.replace("l8", "TWO"));
    write(&p2, "other.txt", &NINE.replace("l5", "FIVE-B"));
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["joined"][0]["path"], "doc.txt");
    assert_eq!(
        read(&p2, "doc.txt"),
        NINE.replace("l2", "ONE").replace("l8", "TWO")
    );
    let c = &synced["conflicts"].as_array().unwrap()[0];
    assert_eq!(c["path"], "other.txt");
    assert_eq!(c["hunks"][0]["theirs"]["lines"], json!(["FIVE-A"]));
    assert_eq!(c["marks"], "marked");
    assert_eq!(
        read(&p2, "other.txt"),
        "l1\nl2\nl3\nl4\n<<<<<<< mine\nFIVE-B\n||||||| base\nl5\n=======\nFIVE-A\n>>>>>>> theirs\nl6\nl7\nl8\nl9\n"
    );
    // The status shows the same single conflict, and resolving it lets the rest land.
    let status = d.ok("status", json!({"folder": f2}));
    assert_eq!(status["conflicts"].as_array().unwrap().len(), 1);
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "other.txt", "take": "theirs"}),
    );
    d.ok("land", json!({"folder": f2, "motive": "lo mío en doc"}));
    assert_eq!(
        trunk_text(&d, "doc.txt"),
        NINE.replace("l2", "ONE").replace("l8", "TWO")
    );
}

#[test]
fn duplicate_migration_numbers_renumber_the_folders_file() {
    let (d, _p) = setup(&[("db/migrations/0001_init.sql", "create table t();\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(
        &p1,
        "db/migrations/0002_users.sql",
        "create table users();\n",
    );
    write(&p2, "db/migrations/0002_lots.sql", "create table lots();\n");
    d.ok("land", json!({"folder": f1, "motive": "usuarios"}));
    let second = d.ok("land", json!({"folder": f2, "motive": "lotes"}));
    assert_eq!(
        second["renumbered"],
        json!([{"from": "db/migrations/0002_lots.sql", "to": "db/migrations/0003_lots.sql"}])
    );
    assert_eq!(
        trunk_text(&d, "db/migrations/0003_lots.sql"),
        "create table lots();\n"
    );
    assert_eq!(
        trunk_text(&d, "db/migrations/0002_users.sql"),
        "create table users();\n"
    );
    assert!(!p2.join("db/migrations/0002_lots.sql").exists());
    assert_eq!(
        read(&p2, "db/migrations/0003_lots.sql"),
        "create table lots();\n"
    );
    assert_eq!(d.ok("status", json!({"folder": f2}))["draft"]["total"], 0);
}

#[test]
fn an_invalid_merge_configuration_never_enters_the_trunk() {
    let (d, _p) = setup(&[("jig.toml", "[commands]\ncheck = \"true\"\n")]);
    for bad in [
        "[[merge.rules]]\npaths = [\"a\"]\nrule = \"bogus\"\n",
        "[[merge.rules]]\npaths = []\nrule = \"lines\"\n",
        "[[merge.rules]]\npaths = [\"a\"]\nrule = \"keys\"\ncommand = \"x\"\n",
        "[[merge.sequence]]\npaths = [\"a\"]\non_duplicate = \"maybe\"\n",
        "[merge]\nmax_bytes = 10\n",
    ] {
        let (f, p) = d.start("demo", "cfg", "a1");
        write(
            &p,
            "jig.toml",
            &format!("[commands]\ncheck = \"true\"\n{bad}"),
        );
        let e = d.err("land", json!({"folder": f, "motive": "mala config"}));
        assert_eq!(e["code"], "InvalidArgument", "{bad}: {e}");
        d.ok("release", json!({"folder": f, "discard": true}));
    }
}

#[test]
fn binary_files_and_oversized_files_are_still_file_conflicts() {
    let toml = "[merge]\nmax_bytes = 2048\n";
    let big = "x\n".repeat(2000);
    let (d, _p) = setup(&[("jig.toml", toml), ("big.txt", &big)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "big.txt", &format!("first\n{big}"));
    write(&p2, "big.txt", &format!("{big}last\n"));
    d.ok("land", json!({"folder": f1, "motive": "arriba"}));
    let e = d.err("land", json!({"folder": f2, "motive": "abajo"}));
    assert_eq!(conflicts(&e)[0]["rule"], "file");
    assert!(conflicts(&e)[0]["hunks"].as_array().unwrap().is_empty());
}

#[test]
fn sync_regenerates_a_generated_file_and_leaves_it_as_the_folders_draft() {
    let (d, _p) = setup(&[
        ("jig.toml", REGEN_TOML),
        ("inputs.txt", "b\nd\nf\nh\nj\nl\n"),
        ("lock.txt", "b\nd\nf\nh\nj\nl\n"),
    ]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "inputs.txt", "a\nb\nd\nf\nh\nj\nl\n");
    write(&p1, "lock.txt", "a\nb\nd\nf\nh\nj\nl\n");
    d.ok("land", json!({"folder": f1, "motive": "agrega a"}));
    write(&p2, "inputs.txt", "b\nd\nf\nh\nj\nl\nz\n");
    write(&p2, "lock.txt", "b\nd\nf\nh\nj\nl\nz\n");
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["regenerated"], json!(["lock.txt"]));
    assert_eq!(read(&p2, "lock.txt"), "a\nb\nd\nf\nh\nj\nl\nz\n");
    assert!(synced["conflicts"].as_array().unwrap().is_empty());
    let landed = d.ok("land", json!({"folder": f2, "motive": "agrega z"}));
    assert_eq!(landed["landed"], true);
    assert_eq!(trunk_text(&d, "lock.txt"), "a\nb\nd\nf\nh\nj\nl\nz\n");
}

#[test]
fn a_sequence_with_on_duplicate_reject_conflicts_instead_of_renaming() {
    let toml = "[[merge.sequence]]\npaths = [\"db/*.sql\"]\non_duplicate = \"reject\"\n";
    let (d, _p) = setup(&[("jig.toml", toml), ("db/0001_init.sql", "x\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "db/0002_a.sql", "a\n");
    write(&p2, "db/0002_b.sql", "b\n");
    d.ok("land", json!({"folder": f1, "motive": "a"}));
    let e = d.err("land", json!({"folder": f2, "motive": "b"}));
    assert_eq!(e["code"], "Conflict");
    let c = &conflicts(&e)[0];
    assert_eq!(
        (c["path"].as_str(), c["kind"].as_str()),
        (Some("db/0002_b.sql"), Some("sequence_duplicate"))
    );
    assert!(p2.join("db/0002_b.sql").exists());
}

/// Two folders edit three places of one file: one change joins, one clashes. Returns the second
/// folder after its `sync`, which marked the clash and merged the rest.
fn marked_folder() -> (Daemon, tempfile::TempDir, String, std::path::PathBuf) {
    let (d, p) = setup(&[("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(
        &p1,
        "doc.txt",
        &NINE.replace("l2", "ONE").replace("l5", "FIVE-A"),
    );
    write(
        &p2,
        "doc.txt",
        &NINE.replace("l5", "FIVE-B").replace("l8", "TWO"),
    );
    d.ok("land", json!({"folder": f1, "motive": "uno"}));
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "marked", "{synced}");
    (d, p, f2, p2)
}

#[test]
fn a_synced_conflict_keeps_the_rest_joined_and_a_second_sync_does_not_mark_the_marks() {
    let (d, _p, f2, p2) = marked_folder();
    let marked = read(&p2, "doc.txt");
    // What the trunk changed without clashing (l2) is in; what only we changed (l8) is kept.
    assert!(
        marked.starts_with("l1\nONE\nl3\nl4\n<<<<<<< mine\nFIVE-B\n"),
        "{marked}"
    );
    assert!(
        marked.ends_with(">>>>>>> theirs\nl6\nl7\nTWO\nl9\n"),
        "{marked}"
    );
    assert_eq!(marked.matches("<<<<<<<").count(), 1);
    let again = d.ok("sync", json!({"folder": f2}));
    assert_eq!(again["conflicts"][0]["marks"], "marked");
    assert_eq!(
        read(&p2, "doc.txt"),
        marked,
        "a second sync leaves the marks as they were"
    );
    let status = d.ok("status", json!({"folder": f2}));
    assert_eq!(status["conflicts"][0]["marks"], "marked");
}

#[test]
fn resolve_without_a_side_needs_the_marks_gone_and_lands_the_edited_file() {
    let (d, _p, f2, p2) = marked_folder();
    let refused = d.err(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    assert_eq!(refused["details"]["reason"], "marks_left", "{refused}");
    write(
        &p2,
        "doc.txt",
        &NINE
            .replace("l2", "ONE")
            .replace("l5", "FIVE-AB")
            .replace("l8", "TWO"),
    );
    let done = d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    assert_eq!(done["take"], "edited");
    assert_eq!(done["discarded"], Value::Null);
    assert_eq!(done["conflicts"].as_array().unwrap().len(), 0);
    let landed = d.ok("land", json!({"folder": f2, "motive": "uno y dos"}));
    assert_eq!(landed["landed"], true);
    assert_eq!(
        trunk_text(&d, "doc.txt"),
        NINE.replace("l2", "ONE")
            .replace("l5", "FIVE-AB")
            .replace("l8", "TWO")
    );
}

/// F9 §5: an agent that removed `<<<<<<< mine`, `=======` and `>>>>>>> theirs` but left the
/// `||||||| base` line (and the base text) is told the file is not finished.
#[test]
fn resolve_is_refused_while_a_lone_base_mark_is_left() {
    let (d, _p, f2, p2) = marked_folder();
    let marked = read(&p2, "doc.txt");
    let half: String = marked
        .lines()
        .filter(|l| !matches!(*l, "<<<<<<< mine" | "=======" | ">>>>>>> theirs"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(half.contains("||||||| base\n"), "{half}");
    write(&p2, "doc.txt", &half);
    let refused = d.err(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    assert_eq!(refused["details"]["reason"], "marks_left", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap_or("")
            .contains("||||||| base"),
        "{refused}"
    );
    write(
        &p2,
        "doc.txt",
        &half.replace("||||||| base\n", "").replace("l5\n", ""),
    );
    let done = d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    assert_eq!(done["conflicts"].as_array().unwrap().len(), 0, "{done}");
}

#[test]
fn resolve_a_side_says_how_much_it_throws_away() {
    let (d, _p, f2, p2) = marked_folder();
    let theirs = d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "theirs"}),
    );
    // Our work in the file was two stretches (l5 and l8, one line each).
    assert_eq!(
        theirs["discarded"],
        json!({"side": "mine", "hunks": 2, "added": 2, "removed": 2}),
        "{theirs}"
    );
    assert_eq!(
        read(&p2, "doc.txt"),
        NINE.replace("l2", "ONE").replace("l5", "FIVE-A")
    );

    let (d, _p, f2, p2) = marked_folder();
    let mine = d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "mine"}),
    );
    // The trunk changed two stretches (l2 and l5); l2 already joined our file, so only l5 is dropped.
    assert_eq!(
        mine["discarded"],
        json!({"side": "theirs", "hunks": 1, "added": 1, "removed": 1}),
        "{mine}"
    );
    assert_eq!(
        read(&p2, "doc.txt"),
        NINE.replace("l2", "ONE")
            .replace("l5", "FIVE-B")
            .replace("l8", "TWO")
    );
}

#[test]
fn resolve_without_a_side_is_refused_for_a_conflict_jig_did_not_mark() {
    let (d, _p) = setup(&[("pnpm-lock.yaml", "v: 1\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "pnpm-lock.yaml", "v: 2\n");
    write(&p2, "pnpm-lock.yaml", "v: 3\n");
    d.ok("land", json!({"folder": f1, "motive": "sube"}));
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "none");
    assert_eq!(read(&p2, "pnpm-lock.yaml"), "v: 3\n");
    let e = d.err(
        "resolve",
        json!({"folder": f2, "path": "pnpm-lock.yaml", "take": "edited"}),
    );
    assert_eq!(e["details"]["reason"], "not_marked", "{e}");
}

#[test]
fn a_notes_file_inside_the_folder_stays_out_of_the_change_and_is_removed() {
    let (d, _p) = setup(&[("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    write(&p1, "doc.txt", &NINE.replace("l2", "ONE"));
    write(&p1, "nota.md", "por qué\n");
    let landed = d.ok(
        "land",
        json!({"folder": f1, "motive": "con nota", "notes": "por qué\n", "notes_file": "nota.md"}),
    );
    assert_eq!(landed["changes"]["total"], 1, "{landed}");
    assert_eq!(
        landed["notes_file"],
        json!({"path": "nota.md", "removed": true})
    );
    assert!(!p1.join("nota.md").exists());
    let status = d.ok("status", json!({"folder": f1}));
    assert_eq!(status["draft"]["total"], 0, "{status}");
    let shown = d.ok("show", json!({"project": "demo"}));
    assert!(
        shown["agent_says"]["notes"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("por qué")),
        "{shown}"
    );
}

#[test]
fn a_notes_file_the_trunk_already_has_is_a_real_change() {
    let (d, _p) = setup(&[("nota.md", "vieja\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    write(&p1, "nota.md", "nueva\n");
    let landed = d.ok(
        "land",
        json!({"folder": f1, "motive": "nota real", "notes": "x", "notes_file": "nota.md"}),
    );
    assert_eq!(landed["changes"]["total"], 1);
    assert!(landed.get("notes_file").is_none_or(Value::is_null));
    assert_eq!(trunk_text(&d, "nota.md"), "nueva\n");
}

#[test]
fn two_folders_with_a_scratch_notes_file_are_not_overlapping() {
    let (d, _p) = setup(&[("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "nota.md", "uno\n");
    write(&p2, "nota.md", "dos\n");
    d.ok("photo", json!({"folder": f1}));
    let status = d.ok("status", json!({"folder": f2}));
    assert_eq!(status["overlaps"].as_array().unwrap().len(), 0, "{status}");
    write(&p1, "doc.txt", &NINE.replace("l2", "ONE"));
    write(&p2, "doc.txt", &NINE.replace("l8", "TWO"));
    d.ok("photo", json!({"folder": f1}));
    let status = d.ok("status", json!({"folder": f2}));
    assert_eq!(
        status["overlaps"].as_array().unwrap().len(),
        1,
        "real work still overlaps: {status}"
    );
}

#[test]
fn a_started_folder_is_at_the_tip_and_diff_shows_the_draft_and_a_change() {
    let (d, _p) = setup(&[("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    write(&p1, "doc.txt", &NINE.replace("l5", "FIVE"));
    write(&p1, "new.txt", "hola\n");
    let draft = d.ok("diff", json!({"folder": f1}));
    assert_eq!(draft["matching"], 2);
    let only = d.ok("diff", json!({"folder": f1, "path": "doc.txt"}));
    assert_eq!(only["matching"], 1);
    assert!(
        only["files"][0]["diff"]
            .as_str()
            .unwrap()
            .contains("-l5\n+FIVE\n"),
        "{only}"
    );
    let landed = d.ok("land", json!({"folder": f1, "motive": "cambio"}));
    let tx = landed["tx"].as_u64().unwrap();
    let diff = d.ok("diff", json!({"project": "demo", "tx": tx}));
    assert_eq!(diff["matching"], 2);
    let text: String = diff["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["diff"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        text.contains("--- /dev/null\n+++ b/new.txt") && text.contains("+FIVE"),
        "{text}"
    );
    let (_f2, _p2) = d.start("demo", "dos", "a2");
    assert_eq!(
        d.ok("status", json!({"folder": _f2}))["base_tx"],
        json!(d.tip("demo"))
    );
}

#[test]
fn a_big_diff_is_cut_at_the_cap_and_says_so() {
    let (d, _p) = setup(&[]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    for i in 0..6 {
        let body: String = (0..4000)
            .map(|n| format!("línea {i} número {n}\n"))
            .collect();
        write(&p1, &format!("big{i}.txt"), &body);
    }
    let diff = d.ok("diff", json!({"folder": f1}));
    assert_eq!(diff["matching"], 6);
    assert!(diff["hidden"].as_u64().unwrap() >= 1, "{}", diff["hidden"]);
    assert_eq!(
        diff["shown"].as_u64().unwrap() + diff["hidden"].as_u64().unwrap(),
        6
    );
}

#[test]
fn marks_go_stale_when_the_trunk_changes_the_file_again_and_sync_marks_again() {
    let (d, _p, f2, p2) = marked_folder();
    let (f3, p3) = d.start("demo", "tres", "a3");
    write(
        &p3,
        "doc.txt",
        &NINE
            .replace("l2", "ONE")
            .replace("l5", "FIVE-A")
            .replace("l9", "NINE"),
    );
    d.ok("land", json!({"folder": f3, "motive": "tres"}));
    // The agent fixed the marked stretch by hand, but the file in the trunk moved on meanwhile.
    write(
        &p2,
        "doc.txt",
        &NINE
            .replace("l2", "ONE")
            .replace("l5", "FIVE-AB")
            .replace("l8", "TWO"),
    );
    let stale = d.err(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    assert_eq!(stale["details"]["reason"], "stale_marks", "{stale}");
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "marked", "{synced}");
    let text = read(&p2, "doc.txt");
    assert!(
        text.contains("NINE") && text.contains("FIVE-AB") && text.contains("<<<<<<< mine"),
        "{text}"
    );
}

/// G1: a file that arrives from the trunk and that only the draft's rules ignore is written and stays
/// versioned, as in Git: no `land` deletes it unasked, and deleting it does.
#[test]
fn sync_registers_a_new_trunk_file_the_draft_ignores() {
    let (d, _p) = setup(&[("gen/uno.txt", "1\n")]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    std::fs::remove_file(p1.join("gen/uno.txt")).unwrap();
    write(&p1, ".gitignore", "gen/\n");
    write(&p2, "gen/dos.txt", "2\n");
    d.ok("land", json!({"folder": f2, "motive": "otro generado"}));
    let first = d.ok("sync", json!({"folder": f1}));
    assert_eq!(first["ignored_tracked"], json!(["gen/dos.txt"]), "{first}");
    assert_eq!(read(&p1, "gen/dos.txt"), "2\n");
    let status = d.ok("status", json!({"folder": f1}));
    assert!(
        !status["draft"].to_string().contains("gen/dos.txt"),
        "{status}"
    );
    let again = d.ok("sync", json!({"folder": f1}));
    assert_eq!(again["entered"]["total"], 0, "{again}");
    d.ok("land", json!({"folder": f1, "motive": "ignora gen"}));
    d.ok("cat", json!({"project": "demo", "path": "gen/dos.txt"}));
    std::fs::remove_file(p1.join("gen/dos.txt")).unwrap();
    d.ok("land", json!({"folder": f1, "motive": "saca lo generado"}));
    let gone = d.err("cat", json!({"project": "demo", "path": "gen/dos.txt"}));
    assert_eq!(gone["code"], "NotFound");
}

/// G2: a draft that removes a `regenerate` rule together with its script syncs without running it.
#[test]
fn a_draft_that_removes_a_regenerate_rule_does_not_run_its_command() {
    let toml = "[[merge.rules]]\npaths = [\"lock.txt\"]\nrule = \"regenerate\"\ncommand = \"sh regen.sh\"\n";
    let (d, _p) = setup(&[
        ("jig.toml", toml),
        ("regen.sh", "echo nuevo > lock.txt\n"),
        ("lock.txt", "a\n"),
    ]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    std::fs::remove_file(p1.join("regen.sh")).unwrap();
    std::fs::remove_file(p1.join("lock.txt")).unwrap();
    write(&p1, "jig.toml", "");
    write(&p2, "lock.txt", "b\n");
    d.ok(
        "land",
        json!({"folder": f2, "motive": "cambia el generado"}),
    );
    let synced = d.ok("sync", json!({"folder": f1}));
    assert_eq!(synced["regenerated"], json!([]), "{synced}");
    assert_eq!(synced["conflicts"][0]["path"], "lock.txt", "{synced}");
}

const LONG: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nl12\n";

/// Two folders clash on `l5`; the second one synced (marks in place) and then closed them by hand.
fn resolved_by_hand() -> (
    Daemon,
    tempfile::TempDir,
    String,
    std::path::PathBuf,
    String,
) {
    let (d, p) = setup(&[("doc.txt", LONG)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "doc.txt", &LONG.replace("l5\n", "FIVE-A\n"));
    write(&p2, "doc.txt", &LONG.replace("l5\n", "FIVE-B\n"));
    d.ok("land", json!({"folder": f1, "motive": "uno"}));
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "marked", "{synced}");
    let resolved = LONG.replace("l5\n", "FIVE-AB\n");
    write(&p2, "doc.txt", &resolved);
    (d, p, f2, p2, resolved)
}

/// Another agent changes the trunk's `doc.txt`.
fn trunk_edits(d: &Daemon, from: &str, to: &str) {
    let (f, p) = d.start("demo", "otro", "a3");
    let text = read(&p, "doc.txt");
    write(&p, "doc.txt", &text.replace(from, to));
    d.ok("land", json!({"folder": f, "motive": "otro"}));
}

#[test]
fn resolve_takes_in_a_later_trunk_change_away_from_the_resolution() {
    let (d, _p, f2, p2, resolved) = resolved_by_hand();
    trunk_edits(&d, "l11\n", "ELEVEN\n");
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    let both = resolved.replace("l11\n", "ELEVEN\n");
    assert_eq!(read(&p2, "doc.txt"), both);
    d.ok("land", json!({"folder": f2, "motive": "dos"}));
    assert_eq!(trunk_text(&d, "doc.txt"), both);
}

#[test]
fn sync_takes_in_a_later_trunk_change_without_marking_the_resolution_again() {
    let (d, _p, f2, p2, resolved) = resolved_by_hand();
    trunk_edits(&d, "l11\n", "ELEVEN\n");
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "edited", "{synced}");
    assert_eq!(read(&p2, "doc.txt"), resolved.replace("l11\n", "ELEVEN\n"));
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    d.ok("land", json!({"folder": f2, "motive": "dos"}));
    assert_eq!(
        trunk_text(&d, "doc.txt"),
        resolved.replace("l11\n", "ELEVEN\n")
    );
}

#[test]
fn a_later_trunk_change_over_the_resolved_lines_asks_again() {
    let (d, _p, f2, p2, resolved) = resolved_by_hand();
    trunk_edits(&d, "FIVE-A\n", "FIVE-C\n");
    let e = d.err(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    assert_eq!(e["details"]["reason"], "stale_marks", "{e}");
    assert_eq!(read(&p2, "doc.txt"), resolved);
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "marked", "{synced}");
}

#[test]
fn land_after_resolve_needs_no_new_resolve_unless_the_lines_overlap() {
    let (d, _p, f2, _p2, resolved) = resolved_by_hand();
    let resolve = json!({"folder": f2, "path": "doc.txt", "take": "edited"});
    d.ok("resolve", resolve);
    trunk_edits(&d, "l11\n", "ELEVEN\n");
    d.ok("land", json!({"folder": f2, "motive": "dos"}));
    assert_eq!(
        trunk_text(&d, "doc.txt"),
        resolved.replace("l11\n", "ELEVEN\n")
    );

    let (d, _p, f2, _p2, _) = resolved_by_hand();
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "doc.txt", "take": "edited"}),
    );
    trunk_edits(&d, "FIVE-A\n", "FIVE-C\n");
    let e = d.err("land", json!({"folder": f2, "motive": "dos"}));
    assert_eq!(e["code"], "Conflict", "{e}");
}

const APPEND_TOML: &str = "[[merge.rules]]\npaths = [\"LOG.md\", \"**/*.tsv\"]\nrule = \"union\"\n";
const LOG: &str = "# log\n- zero\n";

fn two_folders_on_log(mine: &str) -> (Daemon, tempfile::TempDir, String, std::path::PathBuf) {
    let (d, p) = setup(&[
        ("jig.toml", APPEND_TOML),
        ("LOG.md", LOG),
        ("NOTES.md", LOG),
    ]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    for file in ["LOG.md", "NOTES.md"] {
        write(&p1, file, &format!("{LOG}- one\n"));
        write(&p2, file, mine);
    }
    d.ok("land", json!({"folder": f1, "motive": "one"}));
    (d, p, f2, p2)
}

#[test]
fn a_clash_of_two_appends_suggests_the_union_rule_and_no_other_clash_does() {
    let (d, _p) = setup(&[("log.md", NINE), ("doc.txt", NINE)]);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    let (f3, p3) = d.start("demo", "tres", "a3");
    write(&p1, "log.md", &format!("{NINE}from one\n"));
    write(&p1, "doc.txt", &NINE.replace("l5", "ONE"));
    write(&p2, "log.md", &format!("{NINE}from two\n"));
    write(&p3, "doc.txt", &NINE.replace("l5", "THREE"));
    d.ok("land", json!({"folder": f1, "motive": "primero"}));
    let appended = d.err("land", json!({"folder": f2, "motive": "segundo"}));
    let message = appended["message"].as_str().unwrap();
    let hint = message.split_once('\n').unwrap().1;
    assert!(!hint.contains('\n'), "{message}");
    assert!(
        hint.contains(r#"[[merge.rules]] · paths = ["log.md"] · rule = "union""#),
        "{message}"
    );
    let edited = d.err("land", json!({"folder": f3, "motive": "tercero"}));
    assert!(
        !edited["message"].as_str().unwrap().contains('\n'),
        "{edited}"
    );
}

#[test]
fn union_appends_at_the_end_enter_in_order_only_on_declared_files() {
    let (d, _p, f2, _p2) = two_folders_on_log(&format!("{LOG}- two\n"));
    let e = d.err("land", json!({"folder": f2, "motive": "two"}));
    let clashes = conflicts(&e);
    assert_eq!(clashes.len(), 1, "{e}");
    assert_eq!(clashes[0]["path"], "NOTES.md");
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "NOTES.md", "take": "theirs"}),
    );
    d.ok("land", json!({"folder": f2, "motive": "two"}));
    assert_eq!(trunk_text(&d, "LOG.md"), format!("{LOG}- one\n- two\n"));
}

#[test]
fn union_append_against_an_edited_line_clashes_and_is_marked() {
    let (d, _p, f2, p2) = two_folders_on_log("# log\n- ZERO\n");
    let e = d.err("land", json!({"folder": f2, "motive": "two"}));
    assert_eq!(conflicts(&e)[0]["path"], "LOG.md", "{e}");
    assert_eq!(conflicts(&e)[0]["rule"], "union", "{e}");
    let synced = d.ok("sync", json!({"folder": f2}));
    assert_eq!(synced["conflicts"][0]["marks"], "marked", "{synced}");
    assert!(read(&p2, "LOG.md").contains("<<<<<<< mine"));
}

fn rename(root: &std::path::Path, from: &str, to: &str) {
    std::fs::create_dir_all(root.join(to).parent().unwrap()).unwrap();
    std::fs::rename(root.join(from), root.join(to)).unwrap();
}

fn in_trunk(d: &Daemon, path: &str) -> bool {
    d.call("cat", json!({"project": "demo", "path": path}))["ok"] == true
}

fn land(d: &Daemon, folder: &str) -> Value {
    d.ok("land", json!({"folder": folder, "motive": "m"}))
}

/// Two folders over `files`; `first` is landed.
fn after_the_first(
    files: &[(&str, &str)],
    first: impl FnOnce(&std::path::Path),
) -> (Daemon, tempfile::TempDir, String, std::path::PathBuf) {
    let (d, project) = setup(files);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    first(&p1);
    land(&d, &f1);
    (d, project, f2, p2)
}

fn resolve(d: &Daemon, folder: &str, path: &str, take: &str) -> Value {
    let done = d.ok(
        "resolve",
        json!({"folder": folder, "path": path, "take": take}),
    );
    assert_eq!(done["conflicts"], json!([]), "{done}");
    done["discarded"].clone()
}

/// The only conflict of a refused land, with its note.
fn refused(d: &Daemon, folder: &str, path: &str, kind: &str) -> String {
    let e = d.err("land", json!({"folder": folder, "motive": "m"}));
    let all = conflicts(&e);
    assert_eq!(all.len(), 1, "{e}");
    assert_eq!(
        (&all[0]["path"], &all[0]["kind"]),
        (&json!(path), &json!(kind)),
        "{e}"
    );
    assert!(all[0]["theirs_change"]["tx"].is_u64(), "{e}");
    let note = all[0]["note"].as_str().unwrap().to_string();
    let lines: Vec<&str> = note.lines().collect();
    assert_eq!(lines.len(), 2, "{note}");
    assert!(
        lines[1].starts_with(&format!("jig resolve {path} --theirs")),
        "{note}"
    );
    note
}

#[test]
fn an_edit_of_a_file_another_renamed_lands_on_the_new_name() {
    let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| rename(p, "a.txt", "b.txt"));
    write(&p2, "a.txt", &NINE.replace("l5", "TWO"));
    land(&d, &f2);
    assert!(!in_trunk(&d, "a.txt"));
    assert_eq!(trunk_text(&d, "b.txt"), NINE.replace("l5", "TWO"));
    assert_eq!(read(&p2, "b.txt"), NINE.replace("l5", "TWO"));
    assert!(!p2.join("a.txt").exists());
}

#[test]
fn a_rename_of_a_file_another_edited_takes_the_edit() {
    let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| {
        write(p, "a.txt", &NINE.replace("l5", "ONE"))
    });
    rename(&p2, "a.txt", "b.txt");
    land(&d, &f2);
    assert!(!in_trunk(&d, "a.txt"));
    assert_eq!(trunk_text(&d, "b.txt"), NINE.replace("l5", "ONE"));
}

#[test]
fn sync_moves_the_edit_and_clashing_lines_are_resolved_at_the_new_name() {
    let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| rename(p, "a.txt", "b.txt"));
    write(&p2, "a.txt", &NINE.replace("l5", "TWO"));
    let s = d.ok("sync", json!({"folder": f2}));
    assert_eq!(s["conflicts"], json!([]), "{s}");
    assert_eq!(read(&p2, "b.txt"), NINE.replace("l5", "TWO"));
    assert!(!p2.join("a.txt").exists());

    // Renamed again and edited meanwhile by somebody else: the lines clash at the new name.
    let (f3, p3) = d.start("demo", "tres", "a3");
    rename(&p3, "b.txt", "c.txt");
    land(&d, &f3);
    let (f4, p4) = d.start("demo", "cuatro", "a4");
    write(&p4, "c.txt", &NINE.replace("l5", "FOUR"));
    land(&d, &f4);
    let e = d.err("land", json!({"folder": f2, "motive": "m"}));
    assert_eq!(conflicts(&e)[0]["path"], "c.txt", "{e}");
    resolve(&d, &f2, "c.txt", "mine");
    land(&d, &f2);
    assert_eq!(trunk_text(&d, "c.txt"), NINE.replace("l5", "TWO"));
    assert!(!in_trunk(&d, "a.txt") && !in_trunk(&d, "b.txt"));
}

#[test]
fn two_renames_of_one_file_clash_and_resolve_to_one_name() {
    for take in ["theirs", "mine"] {
        let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| rename(p, "a.txt", "c.txt"));
        rename(&p2, "a.txt", "b.txt");
        let note = refused(&d, &f2, "b.txt", "modify_modify");
        assert!(note.contains("a.txt") && note.contains("c.txt"), "{note}");
        // A sync leaves it open and brings no second copy.
        let s = d.ok("sync", json!({"folder": f2}));
        assert_eq!(conflicts(&json!({"details": s}))[0]["path"], "b.txt", "{s}");
        assert!(!p2.join("c.txt").exists() && !p2.join("a.txt").exists());
        refused(&d, &f2, "b.txt", "modify_modify");
        // The same shape as before names were followed: clients decode it into a structure.
        let side = if take == "mine" { "theirs" } else { "mine" };
        assert_eq!(
            resolve(&d, &f2, "b.txt", take),
            json!({"side": side, "hunks": null})
        );
        land(&d, &f2);
        let (kept, gone) = if take == "mine" {
            ("b.txt", "c.txt")
        } else {
            ("c.txt", "b.txt")
        };
        assert_eq!(trunk_text(&d, kept), NINE);
        assert!(!in_trunk(&d, gone) && !in_trunk(&d, "a.txt"), "{take}");
    }
}

#[test]
fn delete_against_rename_and_rename_against_delete_clash() {
    for take in ["theirs", "mine"] {
        let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| rename(p, "a.txt", "c.txt"));
        std::fs::remove_file(p2.join("a.txt")).unwrap();
        refused(&d, &f2, "a.txt", "delete_modify");
        resolve(&d, &f2, "a.txt", take);
        land(&d, &f2);
        assert_eq!(in_trunk(&d, "c.txt"), take == "theirs", "{take}");
        assert!(!in_trunk(&d, "a.txt"));

        let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| {
            std::fs::remove_file(p.join("a.txt")).unwrap()
        });
        rename(&p2, "a.txt", "b.txt");
        refused(&d, &f2, "b.txt", "modify_delete");
        resolve(&d, &f2, "b.txt", take);
        land(&d, &f2);
        assert_eq!(in_trunk(&d, "b.txt"), take == "mine", "{take}");
    }
}

#[test]
fn a_moved_folder_takes_edits_along_and_asks_about_new_files() {
    let files = [("d/x.txt", NINE), ("d/y.txt", "why\n")];
    for take in ["theirs", "mine"] {
        let (d, _p, f2, p2) = after_the_first(&files, |p| rename(p, "d", "e"));
        write(&p2, "d/x.txt", &NINE.replace("l5", "TWO"));
        write(&p2, "d/n.txt", "new\n");
        let note = refused(&d, &f2, "d/n.txt", "modify_delete");
        assert!(note.contains("d/") && note.contains("e/"), "{note}");
        resolve(&d, &f2, "d/n.txt", take);
        land(&d, &f2);
        let (kept, gone) = if take == "mine" {
            ("d/n.txt", "e/n.txt")
        } else {
            ("e/n.txt", "d/n.txt")
        };
        assert_eq!(trunk_text(&d, kept), "new\n");
        assert_eq!(trunk_text(&d, "e/x.txt"), NINE.replace("l5", "TWO"));
        assert!(!in_trunk(&d, gone) && !in_trunk(&d, "d/x.txt"), "{take}");
    }
}

#[test]
fn a_case_only_rename_takes_the_edit_and_two_of_them_clash() {
    let (d, _p, f2, p2) =
        after_the_first(&[("Name.txt", NINE)], |p| rename(p, "Name.txt", "name.txt"));
    write(&p2, "Name.txt", &NINE.replace("l5", "TWO"));
    land(&d, &f2);
    assert_eq!(trunk_text(&d, "name.txt"), NINE.replace("l5", "TWO"));
    assert!(!in_trunk(&d, "Name.txt"));
    assert_eq!(read(&p2, "name.txt"), NINE.replace("l5", "TWO"));

    let (d, _p, f2, p2) =
        after_the_first(&[("Name.txt", NINE)], |p| rename(p, "Name.txt", "name.txt"));
    rename(&p2, "Name.txt", "NAME.txt");
    refused(&d, &f2, "NAME.txt", "modify_modify");
    resolve(&d, &f2, "NAME.txt", "theirs");
    assert_eq!(read(&p2, "name.txt"), NINE);
}

#[test]
fn a_renamed_and_changed_file_is_not_guessed() {
    let (d, _p, f2, p2) = after_the_first(&[("a.txt", NINE)], |p| {
        rename(p, "a.txt", "c.txt");
        write(p, "c.txt", &NINE.replace("l1", "ONE"));
    });
    write(&p2, "a.txt", &NINE.replace("l9", "TWO"));
    let e = d.err("land", json!({"folder": f2, "motive": "m"}));
    assert_eq!(conflicts(&e)[0]["kind"], "modify_delete", "{e}");
}

#[test]
fn ping_says_the_server_follows_renames() {
    let (d, _p) = setup(&[]);
    let ping = d.ok("ping", json!({}));
    let capabilities = ping["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("follow_renames")), "{ping}");
}
