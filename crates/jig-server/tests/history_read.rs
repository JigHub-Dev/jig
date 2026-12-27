//! What reading a whole history costs the server: `cat` with `no_copy` writes no file in
//! `blobs/.cat/`, and without it the answer is the one an older client expects.

mod common;

use std::path::PathBuf;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

/// Files under a `.cat` directory of the home.
fn copies(d: &Daemon) -> usize {
    fn count(dir: &std::path::Path, in_cat: bool) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.path().is_dir() {
                true => count(&e.path(), in_cat || e.file_name() == ".cat"),
                false => usize::from(in_cat),
            })
            .sum()
    }
    count(d.home.path(), false)
}

/// A project whose contents are all in a pack.
fn packed(extra: &[(&str, &str)]) -> Daemon {
    let d = Daemon::launch();
    let p = synthetic_project(extra);
    d.import("demo", p.path(), false);
    d.ok(
        "gc",
        json!({"project": "demo", "repack": true, "grace_s": 0}),
    );
    d
}

fn cat(d: &Daemon, path: &str, more: Value) -> Value {
    let mut args = json!({"project": "demo", "tx": 1, "path": path});
    for (key, value) in more.as_object().unwrap() {
        args[key] = value.clone();
    }
    d.ok("cat", args)
}

#[test]
fn a_cat_with_no_copy_writes_none_and_without_it_answers_as_before() {
    let d = packed(&[("a.txt", "empaquetado\n")]);
    for _ in 0..3 {
        let lean = cat(&d, "a.txt", json!({"no_copy": true}));
        assert_eq!(lean["content"], "empaquetado\n", "{lean}");
        assert_eq!(lean["eof"], true, "{lean}");
        assert!(lean.get("blob").is_none(), "{lean}");
    }
    assert_eq!(copies(&d), 0);

    // What an older client asks: the file, and no content it did not ask for.
    let old = cat(&d, "a.txt", json!({}));
    let blob = PathBuf::from(old["blob"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(blob).unwrap(), "empaquetado\n");
    assert!(old.get("content").is_none(), "{old}");
    assert_eq!(copies(&d), 1);
}

#[test]
fn a_loose_content_is_named_even_with_no_copy() {
    let d = Daemon::launch();
    let p = synthetic_project(&[]);
    write(p.path(), "a.txt", "suelto\n");
    d.import("demo", p.path(), false);
    let said = cat(&d, "a.txt", json!({"no_copy": true}));
    let blob = PathBuf::from(said["blob"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(blob).unwrap(), "suelto\n");
    assert_eq!(copies(&d), 0);
}

#[test]
fn a_batch_answers_what_cat_and_show_answer_and_writes_no_copy() {
    let d = packed(&[("a.txt", "uno\n"), ("b.txt", "dos\n")]);
    let asked = json!({"project": "demo", "contents": [[1, "a.txt"], [1, "b.txt"]], "shows": [1]});
    let said = d.ok("read_batch", asked);
    assert_eq!(said["contents"][0]["data"], "dW5vCg==", "{said}");
    assert_eq!(said["contents"][1]["data"], "ZG9zCg==", "{said}");
    assert_eq!(copies(&d), 0);
    let mut shown = d.ok("show", json!({"project": "demo", "tx": 1}));
    // What every answer gets on the way out, and no ficha reads.
    for added in ["markers", "git_exported", "trunk"] {
        assert!(
            shown.as_object_mut().unwrap().remove(added).is_some(),
            "{added}"
        );
    }
    assert_eq!(said["shows"], json!([shown]));
}

#[test]
fn a_batch_takes_a_prefix_of_each_list() {
    let big = "x".repeat(3 * 1024 * 1024);
    let huge = "y".repeat(5 * 1024 * 1024);
    let d = packed(&[
        ("1.txt", &big),
        ("2.txt", &big),
        ("3.txt", &big),
        ("huge.txt", &huge),
    ]);
    let said = d.ok(
        "read_batch",
        json!({"project": "demo", "contents": [[1, "huge.txt"], [1, "1.txt"], [1, "2.txt"], [1, "3.txt"]]}),
    );
    let contents = said["contents"].as_array().unwrap();
    assert_eq!(contents[0], json!({"big": true}));
    // 3 MiB and 3 MiB fill the answer; the third goes in another one.
    assert_eq!(contents.len(), 3);
    let many: Vec<u64> = vec![1; 300];
    let said = d.ok("read_batch", json!({"project": "demo", "shows": many}));
    assert_eq!(said["shows"].as_array().unwrap().len(), 256);
    let over = d.call(
        "read_batch",
        json!({"project": "demo", "shows": [1], "over_network": true}),
    );
    assert_eq!(over["error"]["code"], "Unsupported", "{over}");
}
