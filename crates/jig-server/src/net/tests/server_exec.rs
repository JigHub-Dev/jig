//! D79, against a real listener: a project made over the network runs nothing on the server until an
//! administrator allows it; one made on the local socket runs as always.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use super::e2e::{Client, Fixture, IMPORT_ROOT};
use crate::server::Server;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// `project_create` arguments for a project whose `check` leaves `witness` behind.
fn create_args(name: &str, witness: &std::path::Path) -> Value {
    let toml = format!(
        "[commands]\ncheck = \"echo check >> {}\"\n",
        witness.display()
    );
    json!({"project": name, "files": [
        {"path": "jig.toml", "content": toml},
        {"path": "a.txt", "content": "uno\n"},
    ]})
}

/// Lands one change of `project` from a working folder, through the local socket.
fn land(fx: &Fixture, project: &str, text: &str) -> Value {
    let started = fx.local(
        "start",
        json!({"project": project, "task": text, "agent": "a"}),
    );
    let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
    std::fs::write(path.join("a.txt"), text).unwrap();
    let landed = fx.local(
        "land",
        json!({"folder": started["folder"], "agent": "a", "motive": text}),
    );
    fx.local(
        "release",
        json!({"folder": started["folder"], "agent": "a"}),
    );
    landed
}

#[test]
fn a_project_made_over_the_network_runs_nothing_until_an_administrator_allows_it() {
    let fx = Fixture::start("", "");
    let out = tempfile::tempdir().unwrap();
    let witness = out.path().join("testigo");
    runtime().block_on(async {
        let maker = Client::new("all:create");
        let r = fx
            .call(
                &maker,
                false,
                "project_create",
                create_args("red", &witness),
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.json());
    });
    assert_eq!(
        fx.local("project_info", json!({"project": "red"}))["server_exec"],
        false
    );
    assert_eq!(land(&fx, "red", "dos\n")["checked"], false);
    assert!(!witness.exists(), "nothing ran on the server");
    let refused = fx.local_raw("repair", json!({"project": "red", "tx": 1}));
    assert_eq!(
        refused["error"]["details"]["reason"], "server_exec_off",
        "{refused}"
    );

    // Neither a token without `admin` nor the administrator of one project may allow it.
    let allow = json!({"project": "red", "allow": true});
    runtime().block_on(async {
        for scope in ["all:create all:land", "project:red:admin"] {
            let r = fx
                .call(
                    &Client::new(scope),
                    false,
                    "project_server_exec",
                    allow.clone(),
                )
                .await;
            assert_eq!(r.status, 403, "{scope}: {}", r.json());
        }
    });
    assert_eq!(land(&fx, "red", "tres\n")["checked"], false);
    assert!(!witness.exists());

    runtime().block_on(async {
        let admin = Client::new("all:admin");
        let r = fx.call(&admin, false, "project_server_exec", allow).await;
        assert_eq!(r.status, 200, "{}", r.json());
    });
    assert_eq!(land(&fx, "red", "cuatro\n")["checked"], true);
    assert!(witness.exists(), "once allowed the check runs");
}

#[test]
fn a_project_made_on_the_local_socket_runs_as_always() {
    let fx = Fixture::start("", "");
    let out = tempfile::tempdir().unwrap();
    let witness = out.path().join("testigo");
    fx.local("project_create", create_args("local", &witness));
    assert_eq!(
        fx.local("project_info", json!({"project": "local"}))["server_exec"],
        true
    );
    assert_eq!(land(&fx, "local", "dos\n")["checked"], true);
    assert!(witness.exists());
    // A copy asked over the network is born closed.
    runtime().block_on(async {
        let maker = Client::new("all:read all:create");
        let r = fx
            .call(
                &maker,
                false,
                "project_copy",
                json!({"project": "local", "as": "copia"}),
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.json());
    });
    assert_eq!(
        fx.local("project_info", json!({"project": "copia"}))["server_exec"],
        false
    );
}

fn flag(fx: &Fixture, project: &str) -> Value {
    fx.local("project_info", json!({"project": project}))["server_exec"].clone()
}

fn net(fx: &Fixture, scope: &'static str, op: &str, args: Value) -> Value {
    runtime().block_on(async {
        let r = fx.call(&Client::new(scope), false, op, args).await;
        assert_eq!(r.status, 200, "{op}: {}", r.json());
        r.json()["result"].clone()
    })
}

#[test]
fn a_revocation_is_never_lost_to_the_writes_of_other_settings() {
    let fx = Fixture::start("", "");
    let stop = AtomicBool::new(false);
    let lost = std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    fx.local_raw(
                        "project_access",
                        json!({"project": "demo", "public": false}),
                    );
                }
            });
        }
        let lost = (0..200)
            .filter(|_| {
                for allow in [true, false] {
                    fx.local(
                        "project_server_exec",
                        json!({"project": "demo", "allow": allow}),
                    );
                }
                std::thread::yield_now();
                flag(&fx, "demo") != false
            })
            .count();
        stop.store(true, Ordering::SeqCst);
        lost
    });
    assert_eq!(lost, 0);
}

#[test]
fn a_deleted_project_still_held_allows_nothing() {
    let fx = Fixture::start("", "");
    let files = json!({"project": "p", "files": [{"path": "a.txt", "content": "x\n"}]});
    fx.local("project_create", files.clone());
    let held = fx.server.project("p").unwrap();
    assert!(held.runs_commands());
    fx.local("project_delete", json!({"project": "p", "confirm": "p"}));
    assert!(!held.runs_commands());
    fx.local("project_create", files);
    assert!(!held.runs_commands(), "the new one is another project");
}

#[test]
fn every_way_in_over_the_network_is_born_off_and_a_local_copy_inherits() {
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let src = root_path.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), "uno\n").unwrap();
    std::fs::write(src.join("server_exec.json"), "{\"allow\": true}").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@b.invalid",
            "commit",
            "-qm",
            "x",
        ],
    ] {
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(args)
            .status()
            .unwrap();
        assert!(git.success());
    }
    IMPORT_ROOT.with(|r| *r.borrow_mut() = Some(root_path.clone()));
    let fx = Fixture::start("", "");
    for (name, op, args) in [
        ("imp", "import", json!({"dir": src, "over_network": false})),
        (
            "git",
            "git_import",
            json!({"repo": src, "over_network": false}),
        ),
        (
            "made",
            "project_create",
            json!({"over_network": false, "files": [{"path": "server_exec.json", "content": "{\"allow\": true}"}]}),
        ),
    ] {
        let mut args = args;
        args["project"] = json!(name);
        net(&fx, "all:admin", op, args);
        assert_eq!(flag(&fx, name), false, "{op}");
    }
    // The local copy of a closed project is closed; asked over the network, always.
    fx.local(
        "project_copy",
        json!({"project": "made", "as": "local-off"}),
    );
    assert_eq!(flag(&fx, "local-off"), false);
    fx.local("project_copy", json!({"project": "demo", "as": "local-on"}));
    assert_eq!(flag(&fx, "local-on"), true);
    let copy = json!({"project": "demo", "as": "remote"});
    net(&fx, "all:read all:create", "project_copy", copy);
    assert_eq!(flag(&fx, "remote"), false);
}

#[test]
fn no_kind_of_command_runs_while_the_permission_is_off() {
    let fx = Fixture::start("", "");
    let out = tempfile::tempdir().unwrap();
    let ran = out.path().join("testigo");
    let w = format!("echo x >> {}", ran.display());
    let toml = format!(
        "[commands]\ncheck = \"{w}\"\nsetup = \"{w}\"\nrelocate = \"{w}\"\ntest = \"{w}\"\n\
         [verify]\nmode = \"idle\"\nbusy_when = \"{w}\"\n"
    );
    net(
        &fx,
        "all:create",
        "project_create",
        json!({"project": "red", "files": [
            {"path": "jig.toml", "content": toml},
            {"path": "a.txt", "content": "uno\n"},
        ]}),
    );
    for text in ["dos\n", "tres\n"] {
        assert_eq!(land(&fx, "red", text)["checked"], false);
    }
    fx.local_raw("verify_now", json!({"project": "red"}));
    let refused = fx.local_raw("repair", json!({"project": "red", "tx": 2}));
    assert_eq!(refused["error"]["details"]["reason"], "server_exec_off");
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(!ran.exists(), "nothing ran");
}

/// A home from before `server_exec`: projects without the file, one made on the machine and one
/// made by a network identity.
fn old_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    for (name, owner) in [("viejo", "local:ana"), ("deRed", "agent-x")] {
        jig_store::Store::create(home.path(), name).unwrap();
        std::fs::write(
            home.path().join("projects").join(name).join("server.json"),
            json!({"owner": owner}).to_string(),
        )
        .unwrap();
    }
    home
}

fn open(home: &std::path::Path) -> Server {
    Server::open(home, &home.join("work")).unwrap()
}

fn op(server: &Server, op: &str, args: Value) -> Value {
    let r = server.handle_value(json!({"id": "", "op": op, "args": args}));
    assert_eq!(r["ok"], true, "{op}: {r}");
    r["result"].clone()
}

fn allowed(server: &Server, project: &str) -> bool {
    op(server, "project_info", json!({"project": project}))["server_exec"] == true
}

fn problems(server: &Server) -> String {
    op(server, "health", json!({}))["problems"].to_string()
}

const TURN_ON: &str = "jig project server-exec viejo on";

#[test]
fn the_migration_runs_once_and_afterwards_a_missing_or_broken_value_is_off() {
    let home = old_home();
    let file = home.path().join("projects/viejo/server_exec.json");
    let marker = home.path().join("server-exec-migration.json");
    let server = open(home.path());
    assert!(allowed(&server, "viejo") && allowed(&server, "deRed"));
    let said = problems(&server);
    assert!(
        said.contains(": deRed;") && !said.contains(TURN_ON),
        "{said}"
    );
    // Whoever looks at it settles it.
    op(
        &server,
        "project_server_exec",
        json!({"project": "deRed", "allow": true}),
    );
    assert!(!problems(&server).contains("quedaron permitidos"));
    drop(server);

    std::fs::remove_file(&file).unwrap();
    let server = open(home.path());
    assert!(!allowed(&server, "viejo") && problems(&server).contains(TURN_ON));
    assert!(!file.exists(), "the migration did not run again");
    drop(server);

    // Even without the marker: another project has the file, so this home was migrated.
    std::fs::remove_file(&marker).unwrap();
    let server = open(home.path());
    assert!(!allowed(&server, "viejo"));
    drop(server);

    std::fs::write(&file, "{ roto").unwrap();
    let server = open(home.path());
    assert!(!allowed(&server, "viejo") && problems(&server).contains(TURN_ON));
    op(
        &server,
        "project_server_exec",
        json!({"project": "viejo", "allow": true}),
    );
    assert!(allowed(&server, "viejo") && !problems(&server).contains(TURN_ON));
}

#[test]
fn a_migration_cut_short_finishes_its_list_and_takes_in_nothing_else() {
    let home = old_home();
    std::fs::write(
        home.path().join("server-exec-migration.json"),
        json!({"pending": ["viejo"]}).to_string(),
    )
    .unwrap();
    let server = open(home.path());
    assert!(allowed(&server, "viejo") && !allowed(&server, "deRed"));
}

#[test]
fn a_restored_old_backup_is_off_unless_whoever_restores_asks() {
    let home = old_home();
    let dest = tempfile::tempdir().unwrap();
    let backup = jig_store::backup(home.path(), dest.path(), &Default::default()).unwrap();
    for ask in [false, true] {
        let target = tempfile::tempdir().unwrap();
        let restored = target.path().join("hogar");
        let options = jig_store::RestoreOptions {
            server_exec: ask,
            ..Default::default()
        };
        jig_store::restore(&backup.dir, &restored, &options).unwrap();
        let server = open(&restored);
        assert_eq!(allowed(&server, "viejo"), ask);
        assert_eq!(problems(&server).contains(TURN_ON), !ask);
    }
}

/// A project with one change, so that it can be copied.
fn create_with_content(server: &Server, name: &str) {
    let files = json!([{"path": "a.txt", "content": "x\n"}]);
    op(
        server,
        "project_create",
        json!({"project": name, "files": files}),
    );
}

#[test]
fn the_migration_lists_for_review_whatever_is_not_shown_to_be_local() {
    let home = old_home();
    // A copy as older versions left it (`origin.json`, no owner), and projects with no owner.
    let server = open(home.path());
    create_with_content(&server, "base");
    op(
        &server,
        "project_copy",
        json!({"project": "base", "as": "copia"}),
    );
    drop(server);
    jig_store::Store::create(home.path(), "suelto").unwrap();
    for name in ["viejo", "deRed", "base", "copia"] {
        let dir = home.path().join("projects").join(name);
        std::fs::remove_file(dir.join("server_exec.json")).unwrap();
    }
    std::fs::remove_file(home.path().join("server-exec-migration.json")).unwrap();
    let server = open(home.path());
    let said = problems(&server);
    assert!(said.contains(": base, copia, deRed, suelto;"), "{said}");
}

#[test]
fn a_local_copy_of_a_project_awaiting_review_awaits_it_too() {
    let home = tempfile::tempdir().unwrap();
    let server = open(home.path());
    create_with_content(&server, "base");
    jig_store::write_server_exec(&home.path().join("projects/base"), true, true).unwrap();
    op(
        &server,
        "project_copy",
        json!({"project": "base", "as": "copia"}),
    );
    assert!(allowed(&server, "copia"));
    let said = problems(&server);
    assert!(said.contains(": base, copia;"), "{said}");
}
