//! What `push_apply` validates (jig to jig, contract v2), against a real `jigd`. A rejected push
//! leaves nothing behind.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Daemon, synthetic_project};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};
use serde_json::{Value, json};

const ORIGIN: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    out.stdout
}

fn line_of(repo: &Path, args: &[&str]) -> String {
    String::from_utf8(git(repo, args))
        .unwrap()
        .trim()
        .to_string()
}

/// A history of `count` commits of one file each: the objects and one line per commit.
fn history(count: usize) -> (Vec<Vec<u8>>, Vec<Value>) {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let (mut objects, mut lines) = (Vec::new(), Vec::new());
    for n in 0..count {
        let name = format!("f{n}.txt");
        let content = format!("contenido {n}\n").into_bytes();
        std::fs::write(repo.path().join(&name), &content).unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", &name]);
        let commit = git(repo.path(), &["cat-file", "commit", "HEAD"]);
        let tree_id = line_of(repo.path(), &["rev-parse", "HEAD^{tree}"]);
        let tree = git(repo.path(), &["cat-file", "tree", &tree_id]);
        let oid = line_of(repo.path(), &["rev-parse", &format!("HEAD:{name}")]);
        lines.push(json!({"commit": Hash::of(&commit).to_hex(),
            "trees": [Hash::of(&tree).to_hex()], "blobs": {oid: Hash::of(&content).to_hex()}}));
        objects.extend([content, tree, commit]);
    }
    (objects, lines)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// The canonical hash of a tree of plain files and its whole `JML1` record. Paths are written as
/// given, so that a hostile one can be sent.
fn listed(files: &[(&str, &[u8])]) -> (Hash, Vec<u8>) {
    let mut tree = Manifest::new();
    let mut body = Vec::new();
    varint(&mut body, files.len() as u64);
    let mut json_size = None;
    for (path, content) in files {
        let entry = Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(content),
            size: content.len() as u64,
            mode: None,
        };
        match RelPath::new(path) {
            Ok(path) => {
                tree.insert(path, entry);
            }
            Err(_) => json_size = Some(1),
        }
        body.push(1);
        varint(&mut body, 0);
        varint(&mut body, path.len() as u64);
        body.extend_from_slice(path.as_bytes());
        body.extend_from_slice(&entry.hash.0);
        varint(&mut body, entry.size);
    }
    let canonical = tree.canonical_bytes();
    let size = json_size.unwrap_or(canonical.len() as u64);
    let mut record = b"JML1".to_vec();
    record.extend_from_slice(&[0, 0]);
    record.extend_from_slice(&size.to_le_bytes());
    record.extend_from_slice(&(body.len() as u32).to_le_bytes());
    let mut crc = crc32fast::Hasher::new();
    crc.update(&record);
    crc.update(&body);
    record.extend_from_slice(&crc.finalize().to_le_bytes());
    record.extend_from_slice(&body);
    (Hash::of(&canonical), record)
}

fn content(n: u64) -> Vec<u8> {
    format!("contenido {n}\n").into_bytes()
}

/// The ficha of `@n`, whose tree is `f1.txt` to `f<n>.txt`.
fn ficha(n: u64) -> Value {
    let files: Vec<(String, Vec<u8>)> = (1..=n.min(20))
        .map(|k| (format!("f{k}.txt"), content(k)))
        .collect();
    let files: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (p.as_str(), &c[..])).collect();
    let (manifest, record) = listed(&files);
    json!({"n": n, "parent": n.saturating_sub(1),
        "kind": {"type": if n == 1 { "import" } else { "land" }},
        "date": now_ms() - 60_000, "agent": "ana", "model": null, "task": format!("tarea {n}"),
        "reason": format!("motivo {n}"), "links": [], "notes": null, "omitted": [],
        "declared_origin": {"project_id": ORIGIN, "check": null, "zones": [],
            "agent_test": null, "green": null},
        "manifest": manifest.to_hex(), "manifest_record": STANDARD.encode(record)})
}

fn jsonl(lines: &[Value]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|l| format!("{l}\n").into_bytes())
        .collect()
}

struct Push {
    contents: Vec<Vec<u8>>,
    fichas: Vec<u8>,
    args: Value,
}

impl Push {
    fn new(fichas: &[Value]) -> Push {
        Push {
            contents: (1..=3).map(content).collect(),
            fichas: jsonl(fichas),
            args: json!({"new": true, "linked_origin": ORIGIN, "expect_pushed_up_to": 0,
                "rules": "huella"}),
        }
    }

    /// `@from..=to`, on a destination that holds up to `@from-1`.
    fn range(from: u64, to: u64) -> Push {
        let fichas: Vec<Value> = (from..=to).map(ficha).collect();
        Push::new(&fichas)
            .with("expect_pushed_up_to", json!(from - 1))
            .with("new", json!(from == 1))
    }

    fn with(mut self, key: &str, value: Value) -> Push {
        self.args[key] = value;
        self
    }
}

struct Server {
    d: Daemon,
}

impl Server {
    fn new() -> Server {
        Server {
            d: Daemon::launch(),
        }
    }

    fn put(&self, project: &str, new: bool, content: &[u8]) -> Result<(), Value> {
        let hash = Hash::of(content).to_hex();
        let mut offset = 0;
        loop {
            let end = content.len().min(offset + (1 << 20));
            let reply = self.d.call(
                "history_put",
                json!({"project": project, "new": new, "hash": hash, "offset": offset,
                    "data": STANDARD.encode(&content[offset..end]), "last": end == content.len()}),
            );
            if reply["ok"] != true {
                return Err(reply);
            }
            if end == content.len() {
                return Ok(());
            }
            offset = end;
        }
    }

    /// Uploads everything and asks for the apply; the first refusal is the answer.
    fn send(&self, project: &str, push: &Push) -> Value {
        let new = push.args["new"] == true;
        for content in push.contents.iter().chain([&push.fichas]) {
            if let Err(reply) = self.put(project, new, content) {
                return reply;
            }
        }
        let mut args = push.args.clone();
        args["project"] = json!(project);
        args["hash"] = json!(Hash::of(&push.fichas).to_hex());
        self.d.call("push_apply", args)
    }

    fn accept(&self, project: &str, push: &Push) -> Value {
        let reply = self.send(project, push);
        assert_eq!(reply["ok"], true, "a good push was refused: {reply}");
        reply["result"].clone()
    }

    fn exists(&self, project: &str) -> bool {
        self.d.call("log", json!({"project": project}))["ok"] == true
    }

    /// The tip, the files of the store and the link of a project.
    fn state(&self, project: &str) -> Option<(u64, BTreeMap<String, u64>)> {
        fn walk(dir: &Path, inside: bool, out: &mut BTreeMap<String, u64>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let name = e.file_name().to_string_lossy().into_owned();
                if meta.is_dir() {
                    walk(&path, inside || name == "blobs", out);
                } else if inside || name == "pushed_from.json" {
                    out.insert(path.to_string_lossy().into_owned(), meta.len());
                }
            }
        }
        if !self.exists(project) {
            return None;
        }
        let mut files = BTreeMap::new();
        walk(
            &self.d.home.path().join("projects").join(project),
            false,
            &mut files,
        );
        Some((self.d.tip(project), files))
    }

    /// Refused for one of `reasons` (any, when empty) and nothing of the project changes.
    fn refused(&self, case: &str, project: &str, push: &Push, reasons: &[&str]) {
        let before = self.state(project);
        let reply = self.send(project, push);
        assert_eq!(
            reply["ok"], false,
            "accepted or changed, {case}: accepted: {reply}"
        );
        let reason = reply["error"]["details"]["reason"].as_str().unwrap_or("");
        assert!(
            reasons.is_empty() || reasons.contains(&reason),
            "{case}: refused as {reason:?}, expected one of {reasons:?}: {reply}"
        );
        assert_eq!(
            self.state(project),
            before,
            "accepted or changed, {case}: something changed"
        );
        self.d.ok("ping", json!({}));
    }

    /// A push of `@1..@2` to a project that does not exist, with its second ficha changed.
    fn bad_ficha(&self, case: &str, change: impl FnOnce(&mut Value), reasons: &[&str]) {
        let mut second = ficha(2);
        change(&mut second);
        let push = Push::new(&[ficha(1), second]);
        self.refused(case, "nuevo", &push, reasons);
    }

    fn raw_fichas(&self, case: &str, fichas: Vec<u8>, reasons: &[&str]) {
        let mut push = Push::range(1, 2);
        push.fichas = fichas;
        self.refused(case, "nuevo", &push, reasons);
    }
}

const BAD: &[&str] = &["bad_ficha", "field_too_long", "impersonation_fields"];

#[test]
fn a_push_keeps_its_numbers_and_records_no_verification() {
    let s = Server::new();
    let push = Push::range(1, 3);
    let done = s.accept("p", &push);
    assert_eq!(done["pushed_up_to"], 3, "{done}");
    assert_eq!(s.d.tip("p"), 3);
    for tx in 1..=3 {
        let shown =
            s.d.ok("show", json!({"project": "p", "tx": tx}))
                .to_string();
        for never in [
            "\"by_verifier\":true",
            "\"green\":\"full\"",
            "\"evidence\":[{",
        ] {
            assert!(!shown.contains(never), "@{tx} says {never}: {shown}");
        }
    }
}

#[test]
fn identity_and_verification_fields_are_rejected() {
    let s = Server::new();
    for field in [
        "responsible",
        "human",
        "evidence",
        "by_verifier",
        "approved_by",
        "merged_by",
        "folder",
        "git",
        "origin",
        "verified",
        "author",
        "green",
        "markers",
        "person",
        "caller",
        "session",
        "file_filter",
        "changes",
    ] {
        s.bad_ficha(
            &format!("{field} in a ficha"),
            |f| f[field] = json!("jefa"),
            BAD,
        );
        s.bad_ficha(
            &format!("{field} in declared_origin"),
            |f| f["declared_origin"][field] = json!("jefa"),
            BAD,
        );
    }
    s.bad_ficha(
        "evidence inside a link",
        |f| f["links"] = json!([{"kind": "follows", "to": 1, "by_verifier": true}]),
        BAD,
    );
    s.bad_ficha(
        "a human inside the kind",
        |f| f["kind"] = json!({"type": "land", "human": "jefa"}),
        BAD,
    );
}

#[test]
fn non_contiguous_numbers_are_rejected() {
    let s = Server::new();
    let reasons = ["tx_not_contiguous", "non_fast_forward", "bad_ficha"];
    for (case, numbers) in [
        ("a jump", vec![1, 3]),
        ("a number twice", vec![1, 1]),
        ("out of order", vec![2, 1]),
        ("it starts at 5", vec![5]),
    ] {
        let fichas: Vec<Value> = numbers.into_iter().map(ficha).collect();
        s.refused(case, "nuevo", &Push::new(&fichas), &reasons);
    }
    let lie = Push::range(1, 2).with("expect_pushed_up_to", json!(7));
    s.refused("a false expectation", "nuevo", &lie, &reasons);
    s.bad_ficha("a false parent", |f| f["parent"] = json!(0), &[]);
    for n in [json!(0), json!(-1), json!(2.5), json!(u64::MAX), json!("2")] {
        s.bad_ficha(&format!("n = {n}"), |f| f["n"] = n.clone(), &[]);
    }
}

#[test]
fn a_destination_with_its_own_history_takes_no_push() {
    let s = Server::new();
    // It came from Git.
    let (objects, lines) = history(2);
    let file = jsonl(&lines);
    for content in objects.iter().chain([&file]) {
        s.put("git", true, content).unwrap();
    }
    s.d.ok(
        "history_apply",
        json!({"project": "git", "new": true, "hash": Hash::of(&file).to_hex(), "agent": "a"}),
    );
    let push = Push::range(1, 1)
        .with("new", json!(false))
        .with("replace_initial", json!(true));
    s.refused("a project from Git", "git", &push, &["from_git"]);

    let own = synthetic_project(&[]);
    s.d.import("lleno", own.path(), false);
    s.refused(
        "a project with files",
        "lleno",
        &push,
        &["not_linked_or_empty"],
    );

    s.d.ok("project_create", json!({"project": "vacio"}));
    let quiet = Push::range(1, 1).with("new", json!(false));
    s.refused(
        "empty, without replace_initial",
        "vacio",
        &quiet,
        &["not_linked_or_empty"],
    );
    s.accept("vacio", &push);
    assert_eq!(s.d.tip("vacio"), 1);
}

#[test]
fn a_project_linked_to_one_origin_takes_no_other() {
    let s = Server::new();
    s.accept("p", &Push::range(1, 2));
    let next = |origin: &str, declared: &str| {
        let mut third = ficha(3);
        third["declared_origin"]["project_id"] = json!(declared);
        Push::new(&[third])
            .with("new", json!(false))
            .with("expect_pushed_up_to", json!(2))
            .with("linked_origin", json!(origin))
    };
    s.refused(
        "another origin",
        "p",
        &next(OTHER, OTHER),
        &["origin_mismatch"],
    );
    s.refused("a ficha of another origin", "p", &next(ORIGIN, OTHER), &[]);
    s.refused("an origin that is no id", "p", &next("x", "x"), &[]);
    for n in [2, 4] {
        s.refused(
            &format!("@{n} after @2"),
            "p",
            &Push::new(&[ficha(n)])
                .with("new", json!(false))
                .with("expect_pushed_up_to", json!(2)),
            &["non_fast_forward", "tx_not_contiguous"],
        );
    }
    let behind = next(ORIGIN, ORIGIN).with("expect_pushed_up_to", json!(1));
    s.refused("a stale expectation", "p", &behind, &["non_fast_forward"]);
}

#[test]
fn a_linked_project_only_receives() {
    let s = Server::new();
    s.accept("p", &Push::range(1, 2));
    let tip = s.d.tip("p");
    for (op, args) in [
        (
            "land",
            json!({"project": "p", "motive": "a mano", "agent": "a",
                "files": [{"path": "mio.txt", "content": "x\n"}]}),
        ),
        (
            "revert",
            json!({"project": "p", "tx": 2, "agent": "a", "motive": "no"}),
        ),
        ("trunk_create", json!({"project": "p", "name": "otro"})),
        (
            "project_server_exec",
            json!({"project": "p", "allow": true}),
        ),
        (
            "graft",
            json!({"project": "p", "source": "p@1", "motive": "no", "agent": "a"}),
        ),
        ("git_push", json!({"project": "p", "agent": "a"})),
    ] {
        let reply = s.d.call(op, args);
        assert_eq!(reply["ok"], false, "{op} on a linked project: {reply}");
        assert_eq!(
            reply["error"]["details"]["reason"], "linked_receive_only",
            "{op}: {reply}"
        );
    }
    let (objects, lines) = history(1);
    let file = jsonl(&lines);
    for content in objects.iter().chain([&file]) {
        if s.put("p", false, content).is_err() {
            break;
        }
    }
    let reply = s.d.call(
        "history_apply",
        json!({"project": "p", "hash": Hash::of(&file).to_hex(), "agent": "a"}),
    );
    assert_eq!(reply["ok"], false, "a plain history entered: {reply}");
    assert_eq!(s.d.tip("p"), tip);
}

/// The second ficha with another tree.
fn with_tree(files: &[(&str, &[u8])]) -> impl FnOnce(&mut Value) {
    let (manifest, record) = listed(files);
    move |f| {
        f["manifest"] = json!(manifest.to_hex());
        f["manifest_record"] = json!(STANDARD.encode(record));
    }
}

#[test]
fn manifests_that_do_not_match_or_hold_reserved_paths_are_rejected() {
    let s = Server::new();
    let one = content(1);
    s.bad_ficha(
        "a false manifest hash",
        |f| f["manifest"] = json!(Hash::of(b"otro").to_hex()),
        &["manifest_mismatch", "bad_ficha"],
    );
    s.bad_ficha(
        "the record of another tree",
        |f| f["manifest_record"] = ficha(1)["manifest_record"].clone(),
        &["manifest_mismatch", "bad_ficha"],
    );
    for garbage in ["????", "SGVsbG8=", ""] {
        s.bad_ficha(
            &format!("a record {garbage:?}"),
            |f| f["manifest_record"] = json!(garbage),
            &[],
        );
    }
    s.bad_ficha(
        "a content never sent",
        with_tree(&[("x.txt", b"nunca mandado")]),
        &["unknown_blob"],
    );
    // `.env` and key files by name are not reserved paths: since the 309 `[scan]` contract they
    // enter by default and only a project's `[scan]` stops them (its own tests).
    for path in ["../fuera", "/etc/passwd", "a/../b", ".jig/folder.json"] {
        s.bad_ficha(&format!("the path {path}"), with_tree(&[(path, &one)]), &[]);
    }
    s.bad_ficha(
        "two names one disk takes for one",
        with_tree(&[("A.txt", &one), ("a.txt", &one)]),
        &[],
    );
}

#[test]
fn notes_over_cap_are_rejected() {
    let s = Server::new();
    s.bad_ficha(
        "notes over the cap",
        |f| f["notes"] = json!("a".repeat((256 << 10) + 1)),
        BAD,
    );
    s.accept(
        "p",
        &Push::new(&[{
            let mut f = ficha(1);
            f["notes"] = json!("a".repeat(256 << 10));
            f
        }]),
    );
}

#[test]
fn oversized_or_malformed_fichas_are_rejected() {
    let s = Server::new();
    let long = "a".repeat(1 << 20);
    for field in ["agent", "model", "task", "reason"] {
        s.bad_ficha(&format!("a huge {field}"), |f| f[field] = json!(long), BAD);
    }
    s.bad_ficha(
        "a huge check command",
        |f| f["declared_origin"]["check"] = json!({"command": long, "duration_ms": 1}),
        BAD,
    );
    for green in [json!("yes"), json!(""), json!(true)] {
        s.bad_ficha(
            &format!("green = {green}"),
            |f| f["declared_origin"]["green"] = green.clone(),
            BAD,
        );
    }
    s.bad_ficha(
        "a control character in a command",
        |f| f["declared_origin"]["zones"] = json!([{"command": "a\u{1b}[2J", "duration_ms": 1}]),
        BAD,
    );
    s.bad_ficha(
        "a hundred thousand links",
        |f| f["links"] = json!(vec![json!({"kind": "follows", "to": 1}); 100_000]),
        &[],
    );
    s.bad_ficha(
        "a link to itself",
        |f| f["links"] = json!([{"kind": "follows", "to": 2}]),
        &[],
    );
    s.bad_ficha(
        "a link of no kind jig has",
        |f| f["links"] = json!([{"kind": "owns", "to": 1}]),
        &[],
    );
    s.bad_ficha(
        "from the future",
        |f| f["date"] = json!(now_ms() + 3_600_000),
        &[],
    );
    s.bad_ficha(
        "an omitted nobody knows",
        |f| f["omitted"] = json!(["human"]),
        &[],
    );

    let first = format!("{}\n", ficha(1)).into_bytes();
    let join = |tail: &[u8]| [&first[..], tail, b"\n"].concat();
    let text = ficha(2).to_string();
    let at = text.find("motivo").unwrap();
    let mut bytes = text.clone().into_bytes();
    bytes[at] = 0xff;
    s.raw_fichas("bad UTF-8", join(&bytes), &["bad_ficha"]);
    s.raw_fichas("not JSON", join(b"{\"n\":2,"), &["bad_ficha"]);
    s.raw_fichas("an array", join(b"[2]"), &["bad_ficha"]);
    let twice = text.replacen("\"n\":2", "\"n\":2,\"n\":3", 1);
    s.raw_fichas("a key twice", join(twice.as_bytes()), &["bad_ficha"]);
    let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
    let bomb = text.replacen("\"links\":[]", &format!("\"links\":{deep}"), 1);
    s.raw_fichas("a JSON bomb", join(bomb.as_bytes()), &["bad_ficha"]);
    s.raw_fichas("no fichas", b"\n".to_vec(), &[]);

    s.bad_ficha(
        "a revert of what is not before",
        |f| f["kind"] = json!({"type": "revert", "of": 2}),
        &[],
    );
    s.bad_ficha(
        "an agent of 65 characters",
        |f| f["agent"] = json!("a".repeat(65)),
        BAD,
    );

    let many: Vec<Value> = (1..=10_001)
        .map(|n| {
            let mut f = ficha(1);
            f["n"] = json!(n);
            f["parent"] = json!(n - 1);
            if n > 1 {
                f["manifest_record"] = Value::Null;
            }
            f
        })
        .collect();
    s.refused("10001 fichas", "nuevo", &Push::new(&many), &[]);
    let reply = s.d.call(
        "push_apply",
        json!({"project": "nuevo", "new": true, "linked_origin": ORIGIN,
            "expect_pushed_up_to": 0, "rules": "h", "hash": Hash::of(b"nunca").to_hex()}),
    );
    assert_eq!(
        reply["error"]["details"]["reason"], "unknown_blob",
        "{reply}"
    );
    assert!(!s.exists("nuevo"));
}

/// Control characters: rejected, or never shown back as they came.
#[test]
fn control_characters_are_not_recorded() {
    for (n, field) in ["agent", "task", "reason", "notes", "model"]
        .iter()
        .enumerate()
    {
        let s = Server::new();
        let mut second = ficha(2);
        second[field] = json!("antes\u{1b}[2J\u{0}despues");
        let project = format!("p{n}");
        let reply = s.send(&project, &Push::new(&[ficha(1), second]));
        if reply["ok"] == true {
            let shown =
                s.d.ok("show", json!({"project": project, "tx": 2}))
                    .to_string();
            for raw in ["\\u001b", "\\u0000"] {
                assert!(!shown.contains(raw), "{field} keeps {raw}: {shown}");
            }
        } else {
            assert!(!s.exists(&project), "{field}: {reply}");
        }
    }
}

/// `@n` on the same tree as `@1`, with the largest commands a ficha may declare.
fn heavy(n: u64, agent: &str) -> Push {
    let mut f = ficha(1);
    f["n"] = json!(n);
    f["parent"] = json!(n - 1);
    f["kind"] = json!({"type": "land"});
    f["agent"] = json!(agent);
    f["manifest_record"] = Value::Null;
    f["declared_origin"]["check"] = json!({"command": "c".repeat(16_000), "duration_ms": 1});
    Push::new(&[f])
        .with("new", json!(false))
        .with("expect_pushed_up_to", json!(n - 1))
}

const QUOTA: u64 = 100_000;

fn small_project(s: &Server) {
    s.accept("p", &Push::range(1, 1));
    s.d.ok(
        "project_quota",
        json!({"project": "p", "quota_bytes": QUOTA}),
    );
}

fn log_bytes(s: &Server) -> u64 {
    let log = s.d.home.path().join("projects/p/log/trunk.log");
    std::fs::metadata(log).unwrap().len()
}

fn over_quota(reply: &Value) -> bool {
    reply["error"]["code"] == "QuotaExceeded"
}

#[test]
fn records_count_against_the_quota_in_repeated_pushes() {
    let s = Server::new();
    small_project(&s);
    let mut entered = 1;
    let refused = loop {
        let reply = s.send("p", &heavy(entered + 1, "ana"));
        if reply["ok"] != true {
            break reply;
        }
        entered += 1;
        assert!(entered < 20, "the quota never stopped the pushes");
    };
    assert!(over_quota(&refused), "{refused}");
    assert!(log_bytes(&s) <= QUOTA, "{}", log_bytes(&s));
    let usage = s.d.ok("usage", json!({"project": "p"}));
    assert!(
        usage["record_bytes"].as_u64().unwrap() >= log_bytes(&s),
        "{usage}"
    );
    let before = s.state("p");
    assert!(over_quota(&s.send("p", &heavy(entered + 1, "ana"))));
    assert_eq!(s.d.tip("p"), entered);
    assert_eq!(before.map(|b| b.0), Some(entered));
}

#[test]
fn one_push_of_many_records_does_not_pass_the_quota() {
    let s = Server::new();
    small_project(&s);
    let fichas: Vec<Value> = (2..=12)
        .map(|n| {
            let mut f: Value = serde_json::from_slice(&heavy(n, "ana").fichas).unwrap();
            f["declared_origin"]["project_id"] = json!(ORIGIN);
            f
        })
        .collect();
    let push = Push::new(&fichas)
        .with("new", json!(false))
        .with("expect_pushed_up_to", json!(1));
    let reply = s.send("p", &push);
    assert!(over_quota(&reply), "{reply}");
    assert_eq!(s.d.tip("p"), 1);
    assert!(log_bytes(&s) < 2_000);
}

#[test]
fn concurrent_pushes_do_not_pass_the_quota() {
    let s = Server::new();
    small_project(&s);
    let mut stopped = false;
    for _ in 0..20 {
        let next = s.d.tip("p") + 1;
        let replies: Vec<Value> = std::thread::scope(|scope| {
            let sending: Vec<_> = (0..4)
                .map(|who| {
                    let s = &s;
                    scope.spawn(move || s.send("p", &heavy(next, &format!("agent-{who}"))))
                })
                .collect();
            sending.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(replies.iter().filter(|r| r["ok"] == true).count() <= 1);
        stopped |= replies.iter().any(over_quota);
    }
    assert!(stopped, "the quota never stopped the pushes");
    assert!(log_bytes(&s) <= QUOTA, "{}", log_bytes(&s));
}
