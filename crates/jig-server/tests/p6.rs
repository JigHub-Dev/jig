//! P6: copying a project with its history. Against a real `jigd`: the copy has the same records and
//! notes, a cut keeps later changes out, `--no-notes` keeps only the hash, the two projects stay
//! independent (land, `gc --repack`), a name that exists or a crash leaves nothing half-made, and
//! `origin.json` survives a backup and a restore.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

/// A project `origen` with 4 changes, the last three with long notes.
fn origin() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[]);
    d.import("origen", p.path(), false);
    for n in 2..=4 {
        let (folder, path) = d.start("origen", &format!("tarea {n}"), "agente-a");
        write(&path, &format!("nuevo{n}.txt"), &format!("contenido {n}\n"));
        d.ok(
            "land",
            json!({"folder": folder, "agent": "agente-a", "motive": format!("cambio {n}"),
                   "notes": format!("notas largas {n} con un secreto")}),
        );
    }
    assert_eq!(d.tip("origen"), 4);
    (d, p)
}

fn copy(d: &Daemon, to: &str, extra: Value) -> Value {
    let mut args = json!({"project": "origen", "as": to, "agent": "copiador"});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    d.ok("project_copy", args)
}

fn without_project(mut v: Value) -> Value {
    v.as_object_mut().unwrap().remove("project");
    v
}

#[test]
fn two_copies_asked_at_once_both_succeed() {
    let (d, _p) = origin();
    std::thread::scope(|s| {
        for name in ["uno", "dos"] {
            let d = &d;
            s.spawn(move || copy(d, name, json!({})));
        }
    });
    assert_eq!((d.tip("uno"), d.tip("dos")), (4, 4));
}

/// Copies are long readers: without giving way they overlap and `gc` never finds the gate empty.
#[test]
fn gc_gets_its_turn_while_copies_of_the_project_overlap() {
    let d = Daemon::launch();
    let p = synthetic_project(&[]);
    for i in 0..8000 {
        write(
            p.path(),
            &format!("big/{}/{i}.txt", i % 50),
            &format!("{i}\n"),
        );
    }
    d.import("origen", p.path(), false);
    // How long one takes here, to keep the four evenly out of step. A closing attempt of `gc` lasts
    // 400 ms at most: it takes copies longer than that to starve it.
    let started = Instant::now();
    d.ok(
        "project_copy",
        json!({"project": "origen", "as": "medida", "share_store": "none"}),
    );
    let step = started.elapsed() / 4;
    eprintln!("one copy: {:?}", step * 4);
    let stop = AtomicBool::new(false);
    let made = AtomicUsize::new(0);
    std::thread::scope(|s| {
        let (d, stop, made) = (&d, &stop, &made);
        for worker in 0..4u32 {
            s.spawn(move || {
                // Out of step, so that there is always one half way.
                std::thread::sleep(step * worker);
                for i in 0.. {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let name = format!("c{worker}-{i}");
                    let args = json!({"project": "origen", "as": name, "share_store": "none"});
                    let r = d.call("project_copy", args);
                    if r["ok"] == true {
                        made.fetch_add(1, Ordering::SeqCst);
                    } else {
                        assert_eq!(r["error"]["code"], "Busy", "{r}");
                    }
                }
            });
        }
        while made.load(Ordering::SeqCst) < 4 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let gc = d.call(
            "gc",
            json!({"project": "origen", "grace_s": 0, "wait_s": 30}),
        );
        stop.store(true, Ordering::SeqCst);
        assert_eq!(gc["ok"], true, "{gc}");
    });
}

#[test]
fn a_copy_has_the_same_history_notes_and_files() {
    let (d, _p) = origin();
    for share in ["clone", "link", "none"] {
        let name = format!("d-{share}");
        let r = copy(&d, &name, json!({"share_store": share}));
        assert_eq!(r["derived_from"]["project"], "origen");
        assert_eq!(r["derived_from"]["tx"], 4);
        assert_eq!(r["share_store"], share);
        assert_eq!(d.tip(&name), 4);
        let a = d.ok("log", json!({"project": "origen"}))["records"].clone();
        let b = d.ok("log", json!({"project": name}))["records"].clone();
        assert_eq!(a, b, "{share}: los registros");
        for tx in 1..=4 {
            let sa = d.ok("show", json!({"project": "origen", "tx": tx}));
            let sb = d.ok("show", json!({"project": name, "tx": tx}));
            assert_eq!(
                without_project(sa),
                without_project(sb),
                "{share}: show @{tx}"
            );
        }
        let notes = d.ok("show", json!({"project": name, "tx": 3}));
        assert!(
            notes["agent_says"]["notes"]["text"]
                .as_str()
                .unwrap()
                .contains("secreto")
        );
        let ca = d.ok(
            "cat",
            json!({"project": "origen", "tx": 4, "path": "nuevo4.txt", "inline": true}),
        );
        let cb = d.ok(
            "cat",
            json!({"project": name, "tx": 4, "path": "nuevo4.txt", "inline": true}),
        );
        assert_eq!(ca["content"], cb["content"]);
        assert_eq!(ca["hash"], cb["hash"]);
        // Born unverified and with no working state of the origin.
        let folders = d.ok("folders", json!({"project": name}));
        assert!(
            folders["folders"]
                .as_array()
                .is_none_or(|f| f.iter().all(|x| x["state"] != "busy")),
            "{folders}"
        );
    }
    // What the origin says about its copies, and what the copy says about its origin.
    let info = d.ok("project_info", json!({"project": "d-link"}));
    assert_eq!(info["derived_from"]["project"], "origen");
    assert_eq!(info["origin"]["map"]["identity_through"], 4);
    let shares: Vec<String> = serde_json::from_value(info["shares_store_with"].clone()).unwrap();
    assert!(
        shares.contains(&"origen".to_string()) && shares.contains(&"d-clone".to_string()),
        "{shares:?}"
    );
    let list = d.ok("derivatives", json!({"project": "origen"}));
    assert_eq!(list["derivatives"].as_array().unwrap().len(), 3);
    let projects = d.ok("projects", json!({}));
    assert_eq!(projects["origins"]["d-none"]["project"], "origen");
    assert_eq!(projects["origins"]["d-none"]["copied_by"], "copiador");
    assert!(projects["origins"].get("origen").is_none());
}

#[test]
fn a_cut_and_no_notes_keep_what_they_say() {
    let (d, _p) = origin();
    let r = copy(&d, "corte", json!({"until": "@2", "no_notes": true}));
    assert_eq!(r["tip"], 2);
    assert_eq!(d.tip("corte"), 2);
    assert_eq!(
        d.err(
            "cat",
            json!({"project": "corte", "tx": 3, "path": "nuevo3.txt"})
        )["code"],
        "NotFound"
    );
    let show = d.ok("show", json!({"project": "corte", "tx": 2}));
    assert!(show["agent_says"]["notes"].is_null(), "{show}");
    assert_eq!(show["agent_says"]["notes_redacted"]["reason"], "not_copied");
    let original = d.ok("show", json!({"project": "origen", "tx": 2}));
    assert_eq!(
        show["agent_says"]["notes_redacted"]["hash"], original["agent_says"]["notes"]["hash"],
        "conserva el hash"
    );
    // @3 of the copy is its own next change, @3 of the origin is untouched.
    let (folder, path) = d.start("corte", "propio", "agente-b");
    write(&path, "propio.txt", "solo en la copia\n");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "agente-b", "motive": "propio"}),
    );
    assert_eq!(landed["tx"], 3);
    let o3 = d.ok("show", json!({"project": "origen", "tx": 3}));
    assert_eq!(o3["agent_says"]["motive"], "cambio 3");
    assert_eq!(
        d.ok("show", json!({"project": "corte", "tx": 3}))["agent_says"]["motive"],
        "propio"
    );
    assert_eq!(
        d.err(
            "project_copy",
            json!({"project": "origen", "as": "mas", "until": 9})
        )["code"],
        "NotFound"
    );
}

#[test]
fn operating_one_never_alters_the_other() {
    let (d, _p) = origin();
    copy(&d, "hijo", json!({"share_store": "link"}));
    // Origin: land and collect with a repack.
    let (folder, path) = d.start("origen", "más", "agente-a");
    write(&path, "mas.txt", "más\n");
    d.ok(
        "land",
        json!({"folder": folder, "agent": "agente-a", "motive": "cambio 5"}),
    );
    d.ok(
        "gc",
        json!({"project": "origen", "repack": true, "grace_s": 0}),
    );
    assert_eq!(d.tip("origen"), 5);
    assert_eq!(d.tip("hijo"), 4);
    for tx in 1..=4 {
        let c = d.ok("tree", json!({"project": "hijo", "tx": tx}));
        assert!(c["entries"].as_array().unwrap().len() > 1);
    }
    let c = d.ok(
        "cat",
        json!({"project": "hijo", "tx": 4, "path": "src/mod0/file0.rs", "inline": true}),
    );
    assert!(c["content"].as_str().unwrap().contains("module 0"));
    // The copy collects too, and the origin still reads.
    d.ok(
        "gc",
        json!({"project": "hijo", "repack": true, "grace_s": 0}),
    );
    let c = d.ok(
        "cat",
        json!({"project": "origen", "tx": 5, "path": "mas.txt", "inline": true}),
    );
    assert_eq!(c["content"], "más\n");
    let c = d.ok(
        "cat",
        json!({"project": "hijo", "tx": 3, "path": "nuevo3.txt", "inline": true}),
    );
    assert_eq!(c["content"], "contenido 3\n");
}

#[test]
fn a_name_that_exists_and_a_crash_leave_nothing_half_made() {
    let (mut d, _p) = origin();
    assert_eq!(
        d.err("project_copy", json!({"project": "origen", "as": "origen"}))["code"],
        "Conflict"
    );
    assert_eq!(
        d.err("project_copy", json!({"project": "nada", "as": "x"}))["code"],
        "NotFound"
    );
    assert_eq!(
        d.err(
            "project_copy",
            json!({"project": "origen", "as": "mal nombre"})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err(
            "project_copy",
            json!({"project": "origen", "as": "x", "share_store": "otro"})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err(
            "project_copy",
            json!({"project": "origen", "as": "x", "trunk": "v1"})
        )["code"],
        "Unsupported"
    );
    let names = d.ok("projects", json!({}))["projects"].clone();
    assert_eq!(names, json!(["origen"]));
    // What a `kill -9` in the middle of a copy leaves: a staging directory, which is not a project.
    let stage = d.home.path().join("projects").join(".medio.99-0.stage");
    std::fs::create_dir_all(stage.join("blobs")).unwrap();
    std::fs::write(stage.join("project.json"), "{}").unwrap();
    d.crash_and_restart();
    assert!(!stage.exists(), "el arranque borra la preparación");
    assert_eq!(d.ok("projects", json!({}))["projects"], json!(["origen"]));
    // The copy that completes is complete.
    copy(&d, "entera", json!({}));
    d.crash_and_restart();
    assert_eq!(d.tip("entera"), 4);
}

#[test]
fn origin_json_travels_in_a_backup_and_a_restore() {
    let (d, _p) = origin();
    copy(&d, "respaldada", json!({"until": 3}));
    let dest = tempfile::tempdir().unwrap();
    let report = jig_store::backup(
        d.home.path(),
        dest.path(),
        &jig_store::BackupOptions::default(),
    )
    .unwrap();
    let dir = report.dir.clone();
    let restored = tempfile::tempdir().unwrap();
    let home = restored.path().join("hogar");
    jig_store::restore(&dir, &home, &jig_store::RestoreOptions::default()).unwrap();
    let origin = jig_store::read_origin(&jig_store::project_dir(&home, "respaldada"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            origin.project.as_str(),
            origin.cut_tx,
            origin.copied_by.as_str()
        ),
        ("origen", 3, "copiador")
    );
    assert!(
        jig_store::read_origin(&jig_store::project_dir(&home, "origen"))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        jig_store::shares_store_with(&home, "origen").unwrap(),
        ["respaldada"]
    );
}
