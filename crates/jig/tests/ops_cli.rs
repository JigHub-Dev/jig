//! Phase 1, operation, from the command line: `jig backup`, `jig restore` and `jig health` against temporary homes.
//! They need no `jigd`: backup and restore read the files, and `health` must never start one.

use std::path::Path;
use std::process::Command;

use jig_types::{Author, Entry, EntryKind, Manifest, RelPath, TxId, TxKind, TxRecord};

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn jig(args: &[&str]) -> Out {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jig"));
    command.args(args).env_remove("JIG_HOME");
    // `--home` only names one of the user's homes: the test's is.
    if let Some(at) = args.iter().position(|a| *a == "--home") {
        command.env("JIG_HOME", args[at + 1]);
    }
    let out = command
        .env_remove("JIG_BACKUPS")
        .env("JIG_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    Out {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A system user with no `~/.jig`, whose home is named by `JIG_HOME`, as a server's daily backup.
#[test]
fn a_backup_with_jig_home_and_no_dot_jig_works() {
    let user = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    make_home(home.path());
    let out = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["backup", dest.path().to_str().unwrap()])
        .env("HOME", user.path())
        .env("JIG_HOME", home.path())
        .env_remove("JIG_BACKUPS")
        .env("JIG_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(std::fs::read_dir(dest.path()).unwrap().count() > 0);
    assert!(!user.path().join(".jig").exists());
}

/// A home with one project of two changes.
fn make_home(dir: &Path) {
    let store = jig_store::Store::create(dir, "demo").unwrap();
    let mut manifest = Manifest::new();
    for id in 1..=2u64 {
        let body = format!("contenido {id}");
        let hash = store.put_bytes(body.as_bytes()).unwrap();
        manifest.insert(
            RelPath::new(&format!("f{id}.txt")).unwrap(),
            Entry {
                kind: EntryKind::File { executable: false },
                hash,
                size: body.len() as u64,
                mode: None,
            },
        );
        let manifest_hash = store.put_manifest(&manifest).unwrap();
        store.sync_blobs().unwrap();
        store
            .append(&TxRecord {
                by_verifier: false,
                id: TxId(id),
                parent: TxId(id - 1),
                manifest: manifest_hash,
                changes: Vec::new(),
                kind: TxKind::Land,
                motive: "m".into(),
                task: "t".into(),
                author: Author {
                    agent: "a".into(),
                    model: None,
                    human: None,
                    responsible: None,
                },
                folder: None,
                time_unix_ms: 1_700_000_000_000 + id,
                dossier: Default::default(),
            })
            .unwrap();
    }
}

#[test]
fn restore_without_folders_of_a_project_with_a_second_trunk() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, new_home) = (tmp.path().join("home"), tmp.path().join("new"));
    make_home(&home);
    let open = |home: &std::path::Path, work: &str| {
        jig_server::Server::open_with(home, &tmp.path().join(work), Default::default()).unwrap()
    };
    let ok = |server: &jig_server::Server, op: &str, args: serde_json::Value| {
        let reply = server.handle_value(serde_json::json!({"id": "", "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    };
    let start = |server: &jig_server::Server, trunk: &str| {
        ok(
            server,
            "start",
            serde_json::json!({"project": "demo", "task": trunk, "agent": "a", "trunk": trunk}),
        )
    };
    let server = open(&home, "work");
    ok(
        &server,
        "trunk_create",
        serde_json::json!({"project": "demo", "name": "v2", "purpose": "p"}),
    );
    start(&server, "principal");
    start(&server, "v2");
    drop(server);
    let tips = |home: &std::path::Path| {
        let store = jig_store::Store::open(home, "demo").unwrap();
        (store.tip(), store.open_trunk("v2").unwrap().tip())
    };
    let before = tips(&home);
    let backups = tmp.path().join("backups");
    let backups = backups.to_str().unwrap();
    let done = jig(&["backup", backups, "--home", home.to_str().unwrap()]);
    assert_eq!(done.code, 0, "{}", done.stderr);

    let restored = jig(&[
        "restore",
        backups,
        new_home.to_str().unwrap(),
        "--no-folders",
    ]);
    assert_eq!(restored.code, 0, "{}{}", restored.stdout, restored.stderr);
    assert_eq!(tips(&new_home), before);
    let project = new_home.join("projects").join("demo");
    let mut cards = vec![project.join("folders")];
    for trunk in std::fs::read_dir(project.join("trunks")).unwrap() {
        cards.push(trunk.unwrap().path().join("folders"));
    }
    for dir in cards {
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "{}",
            dir.display()
        );
    }
    let check = jig(&["restore", "--check", backups]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    let server = open(&new_home, "work2");
    for trunk in ["principal", "v2"] {
        start(&server, trunk);
    }
}

#[test]
fn backup_check_and_restore_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    make_home(&home);
    let (h, backups) = (
        home.to_str().unwrap(),
        tmp.path().join("backups").to_str().unwrap().to_string(),
    );

    let b = jig(&["--home", h, "backup", &backups, "--keep", "2"]);
    assert_eq!(b.code, 0, "{}{}", b.stdout, b.stderr);
    assert!(
        b.stdout.contains("Respaldo listo") && b.stdout.contains("demo @2"),
        "{}",
        b.stdout
    );

    let list = jig(&["--home", h, "--json", "backup", &backups, "--list"]);
    let v: serde_json::Value = serde_json::from_str(&list.stdout).unwrap();
    assert_eq!(v["backups"][0]["projects"][0]["tip"], 2, "{}", list.stdout);

    let check = jig(&["restore", "--check", &backups]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    assert!(
        check.stdout.contains("Respaldo íntegro"),
        "{}",
        check.stdout
    );

    let new_home = tmp.path().join("new-home");
    let r = jig(&["restore", &backups, new_home.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let store = jig_store::Store::open(&new_home, "demo").unwrap();
    assert_eq!(store.tip(), TxId(2));

    // Never over an existing home.
    let again = jig(&["restore", &backups, new_home.to_str().unwrap()]);
    assert_eq!(again.code, 1);
    assert!(
        again.stderr.contains("nunca escribe sobre un hogar"),
        "{}",
        again.stderr
    );
}

#[test]
fn a_damaged_backup_fails_the_check_with_a_nonzero_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    make_home(&home);
    let backups = tmp.path().join("backups");
    let b = jig(&[
        "--home",
        home.to_str().unwrap(),
        "backup",
        backups.to_str().unwrap(),
    ]);
    assert_eq!(b.code, 0, "{}", b.stderr);
    let dir = jig_store::list_backups(&backups).unwrap().pop().unwrap().0;
    let log = backups.join(dir).join("projects/demo/log/trunk.log");
    let mut bytes = std::fs::read(&log).unwrap();
    let n = bytes.len();
    bytes[n - 5] ^= 0xff;
    std::fs::write(&log, bytes).unwrap();
    let check = jig(&["restore", "--check", backups.to_str().unwrap()]);
    assert_eq!(check.code, 1);
    assert!(check.stderr.contains("DAÑADO"), "{}", check.stderr);
    let r = jig(&[
        "restore",
        backups.to_str().unwrap(),
        tmp.path().join("x").to_str().unwrap(),
    ]);
    assert_eq!(r.code, 1);
    assert!(!tmp.path().join("x").exists());
}

#[test]
fn health_reports_a_server_that_is_down_with_code_2_and_never_starts_it() {
    let tmp = tempfile::tempdir().unwrap();
    let h = tmp.path().to_str().unwrap();
    let out = jig(&["--home", h, "health"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("CRÍTICO") && out.stdout.contains("no responde"),
        "{}",
        out.stdout
    );
    let json = jig(&["--home", h, "--json", "health"]);
    assert_eq!(json.code, 2);
    let v: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(
        (v["status"].as_str(), v["exit_code"].as_u64()),
        (Some("crit"), Some(2))
    );
    assert!(
        !tmp.path().join("jigd.sock").exists(),
        "health must not start jigd"
    );
}
