//! Two folders of one machine that add the same name are both told before either lands, in one line
//! and without being stopped.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

const FILE: &str = "internal/authz/juntar.go";
const BASE: &str = "package authz\n\ntype Authorizer struct{}\n\nfunc (a *Authorizer) One() {\n}\n\nfunc (a *Authorizer) Two() {\n}\n";
const METHOD: &str = "func (a *Authorizer) Adelantar() {}\n";
const NAME: &str = "Authorizer.Adelantar";

/// Appends the method.
fn at_the_end(folder: &Path) {
    write(folder, FILE, &format!("{BASE}\n{METHOD}"));
}

/// Puts the method before the first one.
fn in_the_middle(folder: &Path) {
    let text = BASE.replace(
        "func (a *Authorizer) One",
        &format!("{METHOD}\nfunc (a *Authorizer) One"),
    );
    write(folder, FILE, &text);
}

struct Two {
    d: Daemon,
    _project: tempfile::TempDir,
    a: (String, PathBuf),
    b: (String, PathBuf),
}

fn two(config: &str) -> Two {
    let project = synthetic_project(&[("jig.toml", config), (FILE, BASE)]);
    let d = Daemon::launch();
    d.import("p", project.path(), false);
    let a = d.start("p", "first task", "agent-a");
    let b = d.start("p", "second task", "agent-b");
    Two {
        d,
        _project: project,
        a,
        b,
    }
}

const PLAIN: &str = "[commands]\ntest = \"true\"\n";

/// The notices of `status` that are about a repeated name.
fn told(d: &Daemon, folder: &str) -> Vec<String> {
    let status = d.ok("status", json!({"folder": folder}));
    status["notices"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|n| n.contains(NAME))
        .map(str::to_string)
        .collect()
}

fn draft_warnings(response: &Value) -> Vec<Value> {
    response["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["code"] == "repeated_name_draft")
        .cloned()
        .collect()
}

#[test]
fn both_folders_are_told_and_the_land_still_enters() {
    let t = two(PLAIN);
    at_the_end(&t.a.1);
    in_the_middle(&t.b.1);
    // A folder is known by what its `status`, or an automatic photo, saw of it.
    told(&t.d, &t.b.0);
    let to_a = told(&t.d, &t.a.0);
    assert_eq!(to_a.len(), 1, "{to_a:?}");
    assert!(
        to_a[0].contains(&t.b.0) && to_a[0].contains("agent-b"),
        "{to_a:?}"
    );
    assert!(!to_a[0].contains('\n'), "{to_a:?}");
    let to_b = told(&t.d, &t.b.0);
    assert!(to_b.len() == 1 && to_b[0].contains(&t.a.0), "{to_b:?}");
    // Who only looks is not told.
    let looked = t.d.ok("status", json!({"folder": t.a.0, "no_photo": true}));
    assert!(!looked["notices"].to_string().contains(NAME), "{looked}");

    let landed = t.d.ok(
        "land",
        json!({"folder": t.a.0, "motive": "adds the method"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");
    let warnings = draft_warnings(&landed);
    assert_eq!(warnings.len(), 1, "{landed}");
    assert_eq!(warnings[0]["path"], FILE, "{landed}");
    assert!(
        warnings[0]["message"].as_str().unwrap().contains(&t.b.0),
        "{landed}"
    );

    // The second one brings the trunk in: it now holds the method twice, and is told before landing.
    t.d.ok("sync", json!({"folder": t.b.0}));
    let after = told(&t.d, &t.b.0);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(
        after[0].contains("declarado") || after[0].contains("declared"),
        "{after:?}"
    );
    assert!(!after[0].contains(&t.a.0), "{after:?}");
}

#[test]
fn the_project_can_switch_it_off() {
    let t = two(&format!("{PLAIN}\n[names]\nrepeated = false\n"));
    at_the_end(&t.a.1);
    in_the_middle(&t.b.1);
    told(&t.d, &t.b.0);
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);
    let landed = t.d.ok("land", json!({"folder": t.a.0, "motive": "m"}));
    assert_eq!(draft_warnings(&landed), [Value::Null; 0], "{landed}");
}

#[test]
fn a_draft_that_cannot_enter_as_it_is_is_not_told_about() {
    let t = two(PLAIN);
    at_the_end(&t.a.1);
    in_the_middle(&t.b.1);
    told(&t.d, &t.b.0);
    assert_eq!(told(&t.d, &t.a.0).len(), 1);

    // It declares the name twice by itself: half way through something.
    write(&t.b.1, FILE, &format!("{BASE}\n{METHOD}\n{METHOD}"));
    told(&t.d, &t.b.0);
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);

    // It clashes with what the trunk took since.
    in_the_middle(&t.b.1);
    let mine = std::fs::read_to_string(t.b.1.join(FILE)).unwrap();
    write(&t.b.1, FILE, &mine.replace("Two() {\n", "Two() { // b\n"));
    told(&t.d, &t.b.0);
    assert_eq!(told(&t.d, &t.a.0).len(), 1);
    let theirs = BASE.replace("Two() {\n", "Two() { // trunk\n");
    t.d.ok(
        "land",
        json!({"project": "p", "agent": "other", "motive": "m", "files": [{"path": FILE, "content": theirs}]}),
    );
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);
}

#[test]
fn a_folder_given_back_or_quiet_for_hours_is_not_at_work() {
    let t = two(PLAIN);
    at_the_end(&t.a.1);
    in_the_middle(&t.b.1);
    told(&t.d, &t.b.0);
    assert_eq!(told(&t.d, &t.a.0).len(), 1);

    let card = find(t.d.home.path(), &format!("{}.json", t.b.0)).expect("the card of the folder");
    let kept = std::fs::read_to_string(&card).unwrap();
    let mut old: Value = serde_json::from_str(&kept).unwrap();
    for photo in old["photos"].as_array_mut().unwrap() {
        let time = photo["time"].as_u64().unwrap();
        photo["time"] = json!(time - 3 * 60 * 60 * 1000);
    }
    std::fs::write(&card, old.to_string()).unwrap();
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);
    std::fs::write(&card, kept).unwrap();
    assert_eq!(told(&t.d, &t.a.0).len(), 1);

    t.d.ok(
        "release",
        json!({"folder": t.b.0, "agent": "agent-b", "discard": true}),
    );
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);
}

#[test]
fn a_sub_agent_holds_its_parents_draft_and_is_not_told_about_it() {
    let t = two(PLAIN);
    at_the_end(&t.a.1);
    let child = t.d.ok(
        "child",
        json!({"action": "start", "folder": t.a.0, "agent": "agent-a", "agent_path": "agent-a/1",
            "agent_parent": "agent-a", "session": "3f9a2c", "subtask": "part"}),
    );
    let folder = PathBuf::from(child["path"].as_str().unwrap());
    let child = child["folder"].as_str().unwrap().to_string();
    // It moves the method to a file of its own: the two drafts now hold it at two places.
    write(&folder, FILE, BASE);
    write(
        &folder,
        "internal/authz/otro.go",
        &format!("package authz\n\n{METHOD}"),
    );
    told(&t.d, &child);
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);
    assert_eq!(told(&t.d, &child), [""; 0]);
    // A folder that is neither is told of both.
    in_the_middle(&t.b.1);
    let to_b = told(&t.d, &t.b.0);
    assert!(to_b.len() == 1 && to_b[0].contains(&t.a.0), "{to_b:?}");
}

#[test]
fn a_folder_that_ran_no_command_is_known_by_its_automatic_photo() {
    let t = two(PLAIN);
    at_the_end(&t.a.1);
    in_the_middle(&t.b.1);
    let asked = Instant::now();
    let to_b = loop {
        let to_b = told(&t.d, &t.b.0);
        if !to_b.is_empty() || asked.elapsed() > Duration::from_secs(40) {
            break to_b;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(to_b.len() == 1 && to_b[0].contains(&t.a.0), "{to_b:?}");
}

#[test]
fn folders_of_two_responsible_accounts_are_not_compared() {
    let t = two(PLAIN);
    let start = |task: &str, who: &str| {
        let r = t.d.ok(
            "start",
            json!({"project": "p", "task": task, "agent": task, "responsible": who}),
        );
        let folder = r["folder"].as_str().unwrap().to_string();
        (folder, PathBuf::from(r["path"].as_str().unwrap()))
    };
    let (ana, bo) = (start("third", "ana"), start("fourth", "bo"));
    // Without one, as `a` and `b`, is not the same as with one.
    at_the_end(&t.a.1);
    in_the_middle(&ana.1);
    told(&t.d, &t.a.0);
    told(&t.d, &ana.0);
    at_the_end(&bo.1);
    assert_eq!(told(&t.d, &bo.0), [""; 0]);
    assert_eq!(told(&t.d, &ana.0), [""; 0]);
    assert_eq!(told(&t.d, &t.a.0), [""; 0]);
    let same = start("fifth", "ana");
    at_the_end(&same.1);
    let to_same = told(&t.d, &same.0);
    assert!(
        to_same.len() == 1 && to_same[0].contains(&ana.0) && !to_same[0].contains(&bo.0),
        "{to_same:?}"
    );
}

fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        // The process keeps another `<folder>.json`, so only the one among the cards.
        if entry.file_name() == name && dir.ends_with("folders") {
            return Some(path);
        }
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && let Some(found) = find(&path, name)
        {
            return Some(found);
        }
    }
    None
}
