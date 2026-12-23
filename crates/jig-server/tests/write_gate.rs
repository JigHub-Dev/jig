//! Every operation that can move or retire a trunk, refused at the one gate: by a freeze window and by
//! a token limited to another trunk.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::*;
use jig_types::Hash;
use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ana")
        .env("GIT_AUTHOR_EMAIL", "ana@example.com")
        .env("GIT_COMMITTER_NAME", "Ana")
        .env("GIT_COMMITTER_EMAIL", "ana@example.com")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A request as the network transport would hand it over, with the trunks of its token.
fn limited(d: &Daemon, op: &str, args: Value) -> Value {
    with_limit(d, op, args, "trunk_limit", json!({"demo": ["otro"]}))
}

/// The same with the `paths` of its token; `show`: the token may read the project.
fn within(d: &Daemon, paths: &[&str], show: bool, op: &str, args: Value) -> Value {
    with_limit(
        d,
        op,
        args,
        "path_limit",
        json!({"globs": paths, "show": show}),
    )
}

fn with_limit(d: &Daemon, op: &str, args: Value, name: &str, limit: Value) -> Value {
    let line = format!(
        "{}\n",
        json!({"id": unique_id(), "op": op, "args": args, name: limit})
    );
    let mut stream = UnixStream::connect(d.socket()).unwrap();
    stream.write_all(line.as_bytes()).unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap()
}

#[test]
fn every_way_into_a_trunk_is_refused_by_a_freeze_and_by_a_trunk_limit() {
    let d = Daemon::launch();
    let source = synthetic_project(&[
        ("a.txt", "a\n"),
        (
            "jig.toml",
            "[[approval.zones]]\nname = \"base\"\npaths = [\"zona/**\"]\n",
        ),
    ]);
    d.import("demo", source.path(), false);
    let inline = |path: &str| json!({"project": "demo", "motive": "m", "agent": "a1", "files": [{"path": path, "content": "x\n"}]});
    d.ok("land", inline("b.txt"));
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "from": "principal@2", "purpose": "compuerta"}),
    );
    let mut on_v1 = inline("v.txt");
    on_v1["trunk"] = json!("v1");
    d.ok("land", on_v1);
    let held = d.ok("land", inline("zona/z.txt"));
    let id = held["approval"].clone();
    assert_eq!(held["pending"], true, "{held}");

    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "c.txt", "c\n");

    // Both ends of a rename, and every edit and delete, count.
    let before = d.tip("demo");
    let (moving, at) = d.start("demo", "mover", "a2");
    std::fs::create_dir_all(at.join("new")).unwrap();
    std::fs::rename(at.join("a.txt"), at.join("new/a.txt")).unwrap();
    let args = json!({"folder": moving, "agent": "a2", "motive": "mover"});
    for (allowed, outside) in [("new/**", "a.txt"), ("a.txt", "new/a.txt")] {
        let reply = within(&d, &[allowed], true, "land", args.clone());
        assert_eq!(
            reply["error"]["details"]["paths"],
            json!([outside]),
            "{reply}"
        );
    }
    assert_eq!(d.tip("demo"), before, "nothing entered");
    let reply = within(&d, &["new/**", "a.txt"], true, "land", args);
    assert_eq!(reply["ok"], true, "{reply}");
    // A client of the Git mirror with one commit of its own, for push, pull and bundle.
    let mirror = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    let head = mirror["head_commit"].as_str().unwrap().to_string();
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("c");
    git(
        scratch.path(),
        &[
            "clone",
            "-q",
            mirror["path"].as_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    write(&repo, "g.txt", "g\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "mío"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let gitdir = repo.join(".git");
    let bundle = scratch.path().join("b");
    git(
        &repo,
        &[
            "bundle",
            "create",
            "-q",
            bundle.to_str().unwrap(),
            &format!("{head}..main"),
        ],
    );
    let bytes = std::fs::read(bundle).unwrap();
    let hash = Hash::of(&bytes).to_hex();
    // A refused upload leaves the server at once: it is sent again before each apply.
    let resend = |d: &Daemon, op: &str| {
        if op == "git_bundle_apply" {
            d.ok(
                "git_bundle_put",
                json!({"project": "demo", "hash": hash, "offset": 0, "data": STANDARD.encode(&bytes), "last": true}),
            );
        }
    };

    let ways: Vec<(&str, Value)> = vec![
        ("land", json!({"folder": folder, "motive": "carpeta"})),
        ("land", inline("d.txt")),
        (
            "graft",
            json!({"project": "demo", "source": "v1@2", "motive": "g"}),
        ),
        ("revert", json!({"project": "demo", "tx": 2, "motive": "r"})),
        ("approve", json!({"project": "demo", "id": id, "by": "ana"})),
        (
            "git_push",
            json!({"project": "demo", "gitdir": gitdir, "sha": sha, "base": head}),
        ),
        (
            "git_push",
            json!({"project": "demo", "gitdir": gitdir, "sha": sha, "pull": true}),
        ),
        ("git_bundle_apply", json!({"project": "demo", "hash": hash})),
        ("trunk_close", json!({"project": "demo", "name": "v1"})),
        (
            "project_delete",
            json!({"project": "demo", "confirm": "demo"}),
        ),
    ];

    let tip = d.tip("demo");
    // Each way that writes files, under a token whose `paths` hold none of them. The last two of the
    // list only retire a trunk.
    for (op, args) in &ways[..ways.len() - 2] {
        resend(&d, op);
        let reply = within(&d, &["nada/**"], true, op, args.clone());
        assert_eq!(reply["error"]["code"], "Forbidden", "{op}: {reply}");
        let details = &reply["error"]["details"];
        assert_eq!(details["reason"], "path_scope", "{op}: {reply}");
        assert!(details["count"].as_u64() >= Some(1), "{op}: {reply}");
        assert!(details["paths"].is_array(), "{op}: {reply}");
    }
    // A token that may not read the project is told how many, never which.
    let reply = within(&d, &["nada/**"], false, "revert", ways[3].1.clone());
    assert_eq!(reply["error"]["details"]["count"], 1, "{reply}");
    assert_eq!(reply["error"]["details"]["paths"], Value::Null, "{reply}");
    assert!(!reply.to_string().contains("b.txt"), "{reply}");
    // An empty list is a limit too: nothing enters.
    let reply = within(&d, &[], true, "land", inline("e.txt"));
    assert_eq!(reply["error"]["details"]["reason"], "path_scope", "{reply}");
    for (op, args) in &ways {
        resend(&d, op);
        let reply = limited(&d, op, args.clone());
        assert_eq!(reply["error"]["code"], "Forbidden", "{op}: {reply}");
        assert_eq!(
            reply["error"]["details"]["reason"], "trunk_scope",
            "{op}: {reply}"
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    d.ok(
        "freeze_set",
        json!({"project": "demo", "until_ms": now + 3_600_000}),
    );
    for (op, args) in &ways {
        resend(&d, op);
        let error = d.err(op, args.clone());
        assert_eq!(error["code"], "Forbidden", "{op}: {error}");
        assert_eq!(error["details"]["reason"], "frozen", "{op}: {error}");
    }
    assert_eq!(d.tip("demo"), tip);
    let pending = d.ok("approval", json!({"project": "demo", "id": id}));
    assert_eq!(pending["state"], "pending", "{pending}");
}
