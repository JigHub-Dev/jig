//! Regression tests of the F1 fix round (docs/f1/F-correcciones.md): one or more per reviewed
//! defect, each written to fail on the code before the fix. Real `jigd` processes, real files.

mod common;

use jig_fs::os::UnixStream;
use std::io::{BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use common::{Daemon, alive, read, send_and_forget, synthetic_project, wait_until, write};
use serde_json::{Value, json};

fn paths(v: &Value) -> Vec<String> {
    v["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_string())
        .collect()
}

fn in_trunk(d: &Daemon, path: &str) -> bool {
    d.call("cat", json!({"project": "demo", "path": path}))["ok"] == true
}

// ---------------------------------------------------------------------------------------------
// R1: a command that leaves a background process behind, time limits of relocate and setup
// ---------------------------------------------------------------------------------------------

#[test]
fn r1_a_check_that_leaves_a_background_process_does_not_hang_the_land_and_its_group_dies() {
    let d = Daemon::launch();
    let marker = d.work.path().join("background.pid");
    let project = synthetic_project(&[(
        "jig.toml",
        &format!(
            "[commands]\ncheck = \"sleep 300 & echo $! > {}\"\n",
            marker.display()
        ),
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "fondo", "a1");
    write(&p, "a.txt", "a");
    let started = Instant::now();
    let landed = d.ok(
        "land",
        json!({"folder": f, "motive": "con proceso de fondo"}),
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the land waited for the background process"
    );
    assert_eq!(landed["checked"], true);
    let pid: u32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || !alive(pid)),
        "the process the check left behind is still running"
    );
    // The folder lock was released: another operation on the folder answers at once.
    assert_eq!(d.ok("status", json!({"folder": f}))["draft"]["total"], 0);
}

#[test]
fn r1_relocate_and_setup_have_time_limits() {
    for (command, key) in [
        ("relocate", "relocate_timeout_s"),
        ("setup", "setup_timeout_s"),
    ] {
        let d = Daemon::launch();
        let project = synthetic_project(&[(
            "jig.toml",
            &format!("[commands]\n{command} = \"sleep 30\"\n{key} = 1\n"),
        )]);
        d.import("demo", project.path(), command == "relocate");
        let started = Instant::now();
        let e = d.err(
            "start",
            json!({"project": "demo", "task": "lento", "agent": "a1"}),
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{command} was not stopped at its limit"
        );
        assert!(
            e["message"]
                .as_str()
                .unwrap()
                .contains("superó el límite de 1 s"),
            "{e}"
        );
        assert_eq!(
            d.ok("folders", json!({"project": "demo"}))["folders"],
            json!([]),
            "a creation that failed leaves nothing behind"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// R2: commands run with a cleared environment
// ---------------------------------------------------------------------------------------------

#[test]
fn r2_commands_see_only_the_allow_list_and_what_the_project_passes_through() {
    let d = Daemon::launch();
    // jigd itself was started with JIG_TEST_SECRET set (see common::Daemon).
    let project = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"test -z \\\"$JIG_TEST_SECRET\\\" && test -n \\\"$PATH\\\" && test -n \\\"$HOME\\\" && test -n \\\"$JIG_FOLDER\\\" && test \\\"$GOFLAGS\\\" = -trimpath\"\n",
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "limpio", "a1");
    write(&p, "a.txt", "a");
    let landed = d.ok("land", json!({"folder": f, "motive": "entorno limpio"}));
    assert_eq!(landed["checked"], true, "{landed}");

    let d2 = Daemon::launch();
    let project = synthetic_project(&[(
        "jig.toml",
        "[commands]\nenv_passthrough = [\"JIG_TEST_SECRET\"]\ncheck = \"test \\\"$JIG_TEST_SECRET\\\" = hunter2\"\n",
    )]);
    d2.import("demo", project.path(), true);
    let (f2, p2) = d2.start("demo", "pasa", "a1");
    write(&p2, "a.txt", "a");
    assert_eq!(
        d2.ok("land", json!({"folder": f2, "motive": "lo pasa"}))["checked"],
        true
    );
}

// ---------------------------------------------------------------------------------------------
// R3 and R11: the check and the configuration come from the tip, a bad jig.toml never enters
// ---------------------------------------------------------------------------------------------

#[test]
fn r3_a_change_cannot_switch_off_the_check_that_judges_it() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"test ! -e BROKEN\"\n")]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "trampa", "a1");
    write(&p, "BROKEN", "x");
    write(&p, "jig.toml", "[commands]\ncheck = \"true\"\n");
    let e = d.err("land", json!({"folder": f, "motive": "apago el check"}));
    assert_eq!(e["code"], "CheckFailed", "{e}");
    assert_eq!(d.tip("demo"), 1);

    // A change to jig.toml that the tip's check accepts does enter.
    std::fs::remove_file(p.join("BROKEN")).unwrap();
    let landed = d.ok(
        "land",
        json!({"folder": f, "motive": "solo la configuración"}),
    );
    assert_eq!(landed["checked"], true);
    assert_eq!(landed["tx"], 2);
}

#[test]
fn r3_the_time_limit_also_comes_from_the_tip() {
    let d = Daemon::launch();
    let project = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"sleep 600\"\ncheck_timeout_s = 1\n",
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "tiempo", "a1");
    write(
        &p,
        "jig.toml",
        "[commands]\ncheck = \"sleep 600\"\ncheck_timeout_s = 3600\n",
    );
    let started = Instant::now();
    let e = d.err("land", json!({"folder": f, "motive": "más tiempo"}));
    // The check is killed at the tip's limit, not waited for. The check takes so much longer than
    // the bound that a loaded machine cannot confuse the two.
    assert!(started.elapsed() < Duration::from_secs(300));
    assert_eq!(e["details"]["timed_out"], true, "{e}");
}

#[test]
fn r3_r11_a_jig_toml_that_does_not_validate_never_enters_the_trunk() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[commands]\ntest = \"true\"\n")]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "config", "a1");
    let bad = [
        "[folders]\ntemplate_exclude = [\"../outside\"]\n",
        "[folders]\ntemplate_exclude = [\"/etc\"]\n",
        "[resources]\nport_base = 4294967295\nport_step = 10\n",
        "[resources]\nport_step = 4294967295\n",
        "[resources]\nport_base = 65000\nport_step = 100\n",
        "[commands]\ncheck_timeout_s = 0\n",
        "[commands]\ntest_timeout_s = 99999999999999\n",
        "[commands]\ncheck = 5\n",
        "[commands]\nrelocate = \"\"\n",
        "[commands]\nenv_passthrough = [\"BAD NAME\"]\n",
        "this is [[[ not toml",
    ];
    for text in bad {
        write(&p, "jig.toml", text);
        let e = d.err("land", json!({"folder": f, "motive": "config rota"}));
        assert_eq!(e["code"], "InvalidArgument", "{text}: {e}");
        assert!(
            e["message"].as_str().unwrap().contains("jig.toml"),
            "{text}: {e}"
        );
        assert_eq!(d.tip("demo"), 1, "{text}");
    }
    write(
        &p,
        "jig.toml",
        "[commands]\ntest = \"true\"\n[resources]\nport_base = 30000\n",
    );
    assert_eq!(
        d.ok("land", json!({"folder": f, "motive": "config buena"}))["tx"],
        2
    );
}

#[test]
fn r11_importing_a_project_whose_jig_toml_does_not_validate_is_refused() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[resources]\nport_step = 4294967295\n")]);
    let e = d.err(
        "import",
        json!({"project": "demo", "dir": project.path(), "template": true}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    assert_eq!(d.ok("projects", json!({}))["projects"], json!([]));
}

#[test]
fn r3_folders_root_in_jig_toml_is_ignored_and_status_says_so() {
    let d = Daemon::launch();
    let evil = d.work.path().join("evil-root");
    let project = synthetic_project(&[(
        "jig.toml",
        &format!("[folders]\nroot = \"{}\"\n", evil.display()),
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "raíz", "a1");
    assert!(p.starts_with(d.work.path().join("demo")), "{}", p.display());
    assert!(!evil.exists());
    let status = d.ok("status", json!({"folder": f}));
    let notices = status["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1, "{status}");
    assert!(notices[0].as_str().unwrap().contains("[folders] root"));
}

// ---------------------------------------------------------------------------------------------
// R4: a base never claims content the disk does not have; mass deletion needs a flag
// ---------------------------------------------------------------------------------------------

/// A project whose folders ignore `/vendor` (generated `.ignore`) and a folder A that tracks it.
fn vendor_project() -> (Daemon, tempfile::TempDir, (String, std::path::PathBuf)) {
    let d = Daemon::launch();
    let project =
        synthetic_project(&[("jig.toml", "[folders]\ntemplate_exclude = [\"vendor\"]\n")]);
    d.import("demo", project.path(), true);
    let a = d.start("demo", "a", "a1");
    assert!(read(&a.1, ".ignore").contains("/vendor"));
    // Agent A decides to track vendor/: its own .ignore no longer hides it.
    write(&a.1, ".ignore", "/.ignore\n");
    (d, project, a)
}

#[test]
fn r4_land_does_not_claim_ignored_paths_so_the_next_land_cannot_delete_them() {
    let (d, _project, (fa, pa)) = vendor_project();
    let (fb, pb) = d.start("demo", "b", "a2");
    write(&pa, "vendor/x", "tracked");
    d.ok("land", json!({"folder": fa, "motive": "vendor entra"}));

    write(&pb, "b1.txt", "1");
    d.ok("land", json!({"folder": fb, "motive": "b uno"}));
    assert!(!pb.join("vendor/x").exists(), "B ignores /vendor");
    write(&pb, "b2.txt", "2");
    d.ok("land", json!({"folder": fb, "motive": "b dos"}));
    assert!(
        in_trunk(&d, "vendor/x"),
        "the second land of B deleted vendor/x from the trunk"
    );
    let status = d.ok("status", json!({"folder": fb}));
    assert_eq!(status["draft"]["total"], 0, "{status}");
}

#[test]
fn r4_start_does_not_claim_ignored_paths_either() {
    let (d, _project, (fa, pa)) = vendor_project();
    let (fb, _pb) = d.start("demo", "b", "a2");
    d.ok("release", json!({"folder": fb}));
    write(&pa, "vendor/y", "tracked");
    d.ok("land", json!({"folder": fa, "motive": "vendor entra"}));

    let (reused, pc) = d.start("demo", "c", "a3");
    assert_eq!(reused, fb, "the free folder is reused");
    assert!(!pc.join("vendor/y").exists());
    write(&pc, "c.txt", "c");
    d.ok("land", json!({"folder": reused, "motive": "c"}));
    assert!(
        in_trunk(&d, "vendor/y"),
        "a reused folder claimed content it does not have and its land deleted it"
    );
}

#[test]
fn r4_a_draft_that_deletes_most_of_the_project_needs_allow_mass_delete() {
    let d = Daemon::launch();
    let many: Vec<(String, String)> = (0..100)
        .map(|i| (format!("data/f{i:03}.txt"), format!("{i}")))
        .collect();
    let extra: Vec<(&str, &str)> = many.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let project = synthetic_project(&extra);
    d.import("demo", project.path(), true);
    let total = d.ok("show", json!({"project": "demo", "tx": 1}))["files"]
        .as_u64()
        .unwrap();
    assert!(total > 130);
    let (f, p) = d.start("demo", "limpieza", "a1");

    // Thirty percent of the base is the limit (total * 30 / 100): at the limit it passes.
    let limit = (total * 30 / 100) as usize;
    for i in 0..=limit {
        std::fs::remove_file(p.join(format!("data/f{i:03}.txt"))).unwrap();
    }
    let e = d.err("land", json!({"folder": f, "motive": "borro de más"}));
    assert_eq!(e["code"], "InvalidArgument");
    assert_eq!(e["details"]["reason"], "mass_delete");
    assert_eq!(e["details"]["deleted"], limit + 1);
    assert_eq!(e["details"]["limit"], limit);
    assert_eq!(d.tip("demo"), 1);
    write(&p, "data/f000.txt", "0");
    let ok = d.ok("land", json!({"folder": f, "motive": "borro lo permitido"}));
    assert_eq!(ok["changes"]["deleted"], limit);

    // An emptied folder is the case the guard exists for; the flag makes it explicit.
    let (g, q) = d.start("demo", "vaciar", "a2");
    for entry in std::fs::read_dir(&q).unwrap().flatten() {
        let name = entry.file_name();
        if name != ".jig" && name != ".ignore" {
            if entry.path().is_dir() {
                std::fs::remove_dir_all(entry.path()).unwrap();
            } else {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
    }
    let e = d.err("land", json!({"folder": g, "motive": "vacío"}));
    assert_eq!(e["details"]["reason"], "mass_delete", "{e}");
    let forced = d.ok(
        "land",
        json!({"folder": g, "motive": "vacío a propósito", "allow_mass_delete": true}),
    );
    assert_eq!(
        forced["changes"]["deleted"].as_u64().unwrap(),
        total - limit as u64
    );
}

#[test]
fn r4_moving_a_big_folder_is_not_a_mass_delete_but_deleting_it_is() {
    let d = Daemon::launch();
    let many: Vec<(String, String)> = (0..100)
        .map(|i| (format!("data/f{i:03}.txt"), format!("{i}")))
        .collect();
    let extra: Vec<(&str, &str)> = many.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let project = synthetic_project(&extra);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "mover", "a1");
    std::fs::rename(p.join("data"), p.join("datos")).unwrap();
    let ok = d.ok(
        "land",
        json!({"folder": f, "motive": "renombro la carpeta"}),
    );
    assert_eq!(ok["changes"]["deleted"], 100);

    // Moving and editing keeps the number of files.
    let (g, q) = d.start("demo", "mover y editar", "a2");
    std::fs::create_dir_all(q.join("otros")).unwrap();
    for i in 0..100 {
        let from = q.join(format!("datos/f{i:03}.txt"));
        std::fs::remove_file(&from).unwrap();
        write(&q, &format!("otros/f{i:03}.txt"), &format!("{i} editado"));
    }
    d.ok("land", json!({"folder": g, "motive": "muevo y edito"}));

    // Deleting them and adding a single file is still a loss.
    let (h, r) = d.start("demo", "borrar", "a3");
    for i in 0..100 {
        std::fs::remove_file(r.join(format!("otros/f{i:03}.txt"))).unwrap();
    }
    write(&r, "nuevo.txt", "uno");
    let e = d.err("land", json!({"folder": h, "motive": "borro"}));
    assert_eq!(e["details"]["reason"], "mass_delete", "{e}");
    let (lost, moved) = (
        e["details"]["lost"].as_u64().unwrap(),
        e["details"]["moved"].as_u64().unwrap(),
    );
    assert!(lost >= 90 && lost + moved == 100, "{e}");
}

#[test]
fn r4_the_land_table_comes_from_the_trunk_and_a_bad_percent_is_refused() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);

    // A draft cannot switch off its own brake: its jig.toml is not the one the brake reads.
    let (f, p) = d.start("demo", "apagar", "a1");
    let files: Vec<_> = tree_files(&p);
    write(&p, "jig.toml", "[land]\nmass_delete_guard = false\n");
    for name in files.iter().filter(|n| *n != "jig.toml").take(25) {
        std::fs::remove_file(p.join(name)).unwrap();
    }
    let e = d.err("land", json!({"folder": f, "motive": "apago y borro"}));
    assert_eq!(e["details"]["reason"], "mass_delete", "{e}");

    // An out-of-range percentage never enters the trunk.
    let (g, q) = d.start("demo", "porcentaje", "a2");
    write(&q, "jig.toml", "[land]\nmass_delete_percent = 101\n");
    let e = d.err("land", json!({"folder": g, "motive": "mal"}));
    assert_eq!(e["details"]["reason"], "invalid_config", "{e}");

    // Once the trunk has the setting, it applies to the next draft.
    write(&q, "jig.toml", "[land]\nmass_delete_guard = false\n");
    d.ok("land", json!({"folder": g, "motive": "apago el freno"}));
    let (h, r) = d.start("demo", "borrar", "a3");
    let files: Vec<_> = tree_files(&r);
    for name in files.iter().filter(|n| *n != "jig.toml").take(25) {
        std::fs::remove_file(r.join(name)).unwrap();
    }
    d.ok("land", json!({"folder": h, "motive": "sin freno"}));
}

#[test]
fn r4_a_small_project_may_lose_twenty_files_but_not_twenty_one() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "poco", "a1");
    let files: Vec<_> = tree_files(&p);
    assert!(files.len() >= 30 && files.len() < 100);
    for name in files.iter().take(21) {
        std::fs::remove_file(p.join(name)).unwrap();
    }
    assert_eq!(
        d.err("land", json!({"folder": f, "motive": "21"}))["details"]["reason"],
        "mass_delete"
    );
    write(&p, &files[0], "back");
    assert_eq!(
        d.ok("land", json!({"folder": f, "motive": "20"}))["changes"]["deleted"],
        20
    );
}

fn tree_files(root: &std::path::Path) -> Vec<String> {
    common::tree(root)
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| p != "jig.toml")
        .collect()
}

// ---------------------------------------------------------------------------------------------
// R5: .git and more secrets
// ---------------------------------------------------------------------------------------------

#[test]
fn r5_git_directories_are_never_imported_and_scan_keeps_secrets_out() {
    let d = Daemon::launch();
    let project = synthetic_project(&[
        (
            ".git/config",
            "[remote \"origin\"] url = https://token@host/x",
        ),
        ("vendor/lib/.git/HEAD", "ref"),
        ("vendor/lib/lib.rs", "// lib"),
    ]);
    d.import("demo", project.path(), true);
    assert!(!in_trunk(&d, ".git/config"));
    assert!(!in_trunk(&d, "vendor/lib/.git/HEAD"));
    assert!(in_trunk(&d, "vendor/lib/lib.rs"));
    let (_, p) = d.start("demo", "clon", "a1");
    assert!(!p.join(".git").exists());
    assert!(!p.join("vendor/lib/.git").exists());
    assert!(p.join("vendor/lib/lib.rs").exists());

    // A new project blocks nothing by itself and says what entered; its `[scan]` keeps them out.
    let block = "[scan]\nenv = \"block\"\nkeys = \"block\"\n";
    for (n, secret) in [
        "id_rsa",
        "deploy/.aws/credentials",
        ".npmrc",
        "keys/cert.p12",
    ]
    .into_iter()
    .enumerate()
    {
        let open = synthetic_project(&[(secret, "hunter2-value")]);
        let r = d.import(&format!("open{n}"), open.path(), false);
        assert_eq!(r["secrets_entered"], json!([secret]), "{r}");
        assert!(!r.to_string().contains("hunter2-value"), "{r}");

        let kept = synthetic_project(&[(secret, "hunter2-value"), ("jig.toml", block)]);
        let name = format!("kept{n}");
        let r = d.import(&name, kept.path(), false);
        assert_eq!(r["secrets_entered"], json!([]), "{r}");
        assert_eq!(r["excluded"][0]["path"], secret, "{r}");
        let why = r["excluded"][0]["why"].as_str().unwrap();
        assert!(why.contains("[scan]"), "{r}");
        assert!(!r.to_string().contains("hunter2-value"), "{r}");
        let cat = d.call("cat", json!({"project": name, "path": secret}));
        assert_eq!(cat["ok"], false, "{cat}");
    }
}

// ---------------------------------------------------------------------------------------------
// R9: import is staged and published whole
// ---------------------------------------------------------------------------------------------

#[test]
fn r9_staging_leftovers_are_removed_at_startup_and_do_not_block_the_import() {
    let mut d = Daemon::launch();
    d.stop();
    let staging = d.home.path().join("projects/.demo.4242-0.stage");
    write(&staging, "log/trunk.log", "half written");
    write(&staging, "project.json", "{}");
    d.restart();
    assert!(!staging.exists());
    assert_eq!(d.ok("projects", json!({}))["projects"], json!([]));
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn r9_a_kill_at_any_moment_of_an_import_leaves_all_or_nothing_and_the_retry_works() {
    let many: Vec<(String, String)> = (0..1500)
        .map(|i| (format!("d{}/f{i}.txt", i % 30), format!("content {i}")))
        .collect();
    let extra: Vec<(&str, &str)> = many.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let project = synthetic_project(&extra);
    let mut d = Daemon::launch();
    for (round, delay_ms) in [5u64, 40, 90, 150, 260, 400].into_iter().enumerate() {
        let name = format!("demo{round}");
        let id = format!("import-{round}");
        let sock = d.socket();
        let args = json!({"project": name, "dir": project.path(), "template": true});
        let _inflight = send_and_forget(&sock, &id, "import", args.clone());
        std::thread::sleep(Duration::from_millis(delay_ms));
        d.crash_and_restart();
        let listed = d.ok("projects", json!({}))["projects"].clone();
        let exists = listed.as_array().unwrap().iter().any(|p| *p == name);
        if exists {
            assert_eq!(d.tip(&name), 1, "a project that exists is complete");
        }
        // The retry with the same id succeeds with one and the same result.
        let again = d.call_with_id(&id, "import", args.clone());
        assert_eq!(
            again["ok"], true,
            "round {round} (exists={exists}): {again}"
        );
        assert_eq!(again["result"]["tx"], 1);
        assert_eq!(d.tip(&name), 1);
        let twice = d.call_with_id(&id, "import", args);
        assert_eq!(twice["result"], again["result"]);
        let leftovers: Vec<_> = std::fs::read_dir(d.home.path().join("projects"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "round {round}: {leftovers:?}");
    }
}

#[test]
fn r9_r14_a_retried_import_returns_the_original_result_even_after_a_restart() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    let args = json!({"project": "demo", "dir": project.path(), "template": true});
    let first = d.call_with_id("import-once", "import", args.clone());
    assert_eq!(first["ok"], true);
    d.crash_and_restart();
    let second = d.call_with_id("import-once", "import", args.clone());
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["result"], first["result"]);
    // A different request for the same name is a real conflict.
    let other = d.call_with_id("import-other", "import", args);
    assert_eq!(other["error"]["code"], "Conflict");
}

#[test]
fn r9_two_imports_of_the_same_name_do_not_share_a_staging_directory() {
    let many: Vec<(String, String)> = (0..600)
        .map(|i| (format!("d{}/f{i}.txt", i % 20), format!("content {i}")))
        .collect();
    let extra: Vec<(&str, &str)> = many.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let project = synthetic_project(&extra);
    let d = Arc::new(Daemon::launch());
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let (d, barrier) = (Arc::clone(&d), Arc::clone(&barrier));
            let dir = project.path().to_path_buf();
            std::thread::spawn(move || {
                barrier.wait();
                d.call_with_id(
                    &format!("import-{i}"),
                    "import",
                    json!({"project": "demo", "dir": dir, "template": false}),
                )
            })
        })
        .collect();
    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok = results.iter().filter(|r| r["ok"] == true).count();
    assert_eq!(ok, 1, "exactly one import wins: {results:?}");
    let loser = results.iter().find(|r| r["ok"] == false).unwrap();
    assert_eq!(loser["error"]["code"], "Conflict", "{loser}");
    assert_eq!(d.tip("demo"), 1);
    let (_, p) = d.start("demo", "tarea", "a1");
    assert_eq!(read(&p, "d3/f3.txt"), "content 3");
}

// ---------------------------------------------------------------------------------------------
// R10: file replaced by a directory in the trunk while the folder modifies the file
// ---------------------------------------------------------------------------------------------

#[test]
fn r10_a_file_replaced_by_a_directory_never_gives_an_invalid_base_or_a_half_applied_folder() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("a", "old a\n"), ("keep.txt", "keep\n")]);
    d.import("demo", project.path(), true);
    let (fa, pa) = d.start("demo", "modifica a", "a1");
    let (fb, pb) = d.start("demo", "a pasa a ser directorio", "a2");
    std::fs::remove_file(pb.join("a")).unwrap();
    write(&pb, "a/x", "x\n");
    write(&pb, "a/y", "y\n");
    d.ok(
        "land",
        json!({"folder": fb, "motive": "a es un directorio"}),
    );

    write(&pa, "a", "my a\n");
    write(&pa, "other.txt", "other\n");
    let sync = d.ok("sync", json!({"folder": fa}));
    let conflicted: Vec<&str> = sync["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert!(conflicted.contains(&"a"), "{sync}");
    // The folder was not half applied: its file `a` is still mine, no directory `a/` appeared.
    assert_eq!(read(&pa, "a"), "my a\n");
    assert!(pa.join("a").is_file());
    // Repeating the sync works (it did not leave a base that fails validation).
    let again = d.ok("sync", json!({"folder": fa}));
    assert_eq!(again["conflicts"], sync["conflicts"]);

    // Closing a path of the new directory before the old file is refused with the order to follow,
    // and changes nothing.
    let refused = d.err(
        "resolve",
        json!({"folder": fa, "path": "a/x", "take": "theirs"}),
    );
    assert_eq!(refused["code"], "InvalidArgument", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("resuelve primero a"),
        "{refused}"
    );
    assert_eq!(read(&pa, "a"), "my a\n");
    assert_eq!(
        d.ok("sync", json!({"folder": fa}))["conflicts"],
        sync["conflicts"]
    );

    // In the right order it works and the directory arrives.
    d.ok(
        "resolve",
        json!({"folder": fa, "path": "a", "take": "theirs"}),
    );
    let after = d.ok("sync", json!({"folder": fa}));
    assert_eq!(after["conflicts"], json!([]), "{after}");
    assert!(pa.join("a").is_dir());
    assert_eq!(read(&pa, "a/x"), "x\n");
    assert_eq!(read(&pa, "a/y"), "y\n");
    assert_eq!(read(&pa, "other.txt"), "other\n");
    let landed = d.ok("land", json!({"folder": fa, "motive": "other"}));
    assert_eq!(landed["changes"]["total"], 1);
}

// ---------------------------------------------------------------------------------------------
// R12: start does not hold the allocation lock during slow work
// ---------------------------------------------------------------------------------------------

#[test]
fn r12_a_start_waiting_on_a_folder_in_a_check_does_not_block_other_starts() {
    let d = Arc::new(Daemon::launch());
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"sleep 3\"\n")]);
    d.import("demo", project.path(), true);
    let (fa, pa) = d.start("demo", "larga", "a1");
    write(&pa, "a.txt", "a");
    let lander = {
        let d = Arc::clone(&d);
        let fa = fa.clone();
        std::thread::spawn(move || d.ok("land", json!({"folder": fa, "motive": "lento"})))
    };
    std::thread::sleep(Duration::from_millis(400));
    // The same task and agent again: it must wait for the folder, which is inside its check.
    let waiter = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            d.ok(
                "start",
                json!({"project": "demo", "task": "larga", "agent": "a1"}),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    let (other, _) = d.start("demo", "otra", "a2");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "a start of another task waited {:?} behind a folder inside its check",
        started.elapsed()
    );
    assert_ne!(other, fa);
    lander.join().unwrap();
    let existing = waiter.join().unwrap();
    assert_eq!(existing["status"], "existing");
    assert_eq!(existing["folder"], fa);
}

#[test]
fn r12_a_creation_cut_short_by_a_real_kill_leaves_nothing_and_its_command_group_dies() {
    let mut d = Daemon::launch();
    let flag = d.work.path().join("go-ahead");
    let project = synthetic_project(&[(
        "jig.toml",
        &format!(
            "[commands]\nrelocate = \"if [ -e {} ]; then exit 0; else sleep 60; fi\"\n",
            flag.display()
        ),
    )]);
    d.import("demo", project.path(), true);
    let sock = d.socket();
    let _inflight = send_and_forget(
        &sock,
        "creation",
        "start",
        json!({"project": "demo", "task": "se corta", "agent": "a1"}),
    );
    // Wait until the folder exists in state `creating` and its relocate command is running.
    let folder_dir = d.work.path().join("demo/demo-01");
    let pids_dir = folder_dir.join(".jig/pids");
    let mut command_pid = None;
    let seen = wait_until(Duration::from_secs(20), || {
        let listed = d.call("folders", json!({"project": "demo"}));
        let creating = listed["result"]["folders"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x["state"] == "creating"));
        command_pid = std::fs::read_dir(&pids_dir)
            .ok()
            .and_then(|mut e| e.next())
            .and_then(|e| e.ok())
            .and_then(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()));
        creating && command_pid.is_some()
    });
    assert!(seen, "the creation never reached its relocate command");
    let pid = command_pid.unwrap();
    assert!(alive(pid));

    d.crash_and_restart();
    assert!(
        wait_until(Duration::from_secs(10), || !alive(pid)),
        "the command the dead server left running was not killed at start-up"
    );
    assert!(
        !folder_dir.exists(),
        "the half-created folder is still there"
    );
    assert_eq!(
        d.ok("folders", json!({"project": "demo"}))["folders"],
        json!([])
    );
    // Creation works again (the command now exits at once) and reuses the slot.
    write(d.work.path(), "go-ahead", "");
    let (again, p) = d.start("demo", "otra vez", "a1");
    assert_eq!(again, "demo-01");
    assert!(p.join("README.md").exists());
}

// ---------------------------------------------------------------------------------------------
// R13: agent identity
// ---------------------------------------------------------------------------------------------

#[test]
fn r13_without_an_agent_id_start_never_returns_a_busy_folder() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let start = |task: &str, agent: Option<&str>| {
        let args = match agent {
            Some(a) => json!({"project": "demo", "task": task, "agent": a}),
            None => json!({"project": "demo", "task": task}),
        };
        d.ok("start", args)
    };
    let one = start("misma tarea", None);
    let two = start("misma tarea", None);
    assert_ne!(one["folder"], two["folder"], "two agents shared a folder");
    assert_eq!(two["status"], "created");

    let named = start("misma tarea", Some("claude-7"));
    let again = start("misma tarea", Some("claude-7"));
    assert_eq!(named["folder"], again["folder"]);
    assert_eq!(again["status"], "existing");
    let other = start("misma tarea", Some("claude-8"));
    assert_ne!(other["folder"], named["folder"]);

    // An explicit-agent start never adopts the folder of an anonymous one.
    let anonymous_again = start("misma tarea", Some("agent"));
    assert_ne!(anonymous_again["folder"], one["folder"]);
    assert_ne!(anonymous_again["folder"], two["folder"]);
}

#[test]
fn r13_a_late_request_from_the_previous_holder_cannot_touch_the_folder_now_held_by_another_agent() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, _) = d.start("demo", "uno", "a1");
    d.ok("release", json!({"folder": f, "agent": "a1"}));
    let (g, p) = d.start("demo", "dos", "a2");
    assert_eq!(f, g, "the released folder is reused at once");
    write(&p, "b.txt", "b");

    // a1's release is sent again (its first answer was lost): a new request, same folder.
    let late = d.ok("release", json!({"folder": f, "agent": "a1"}));
    assert_eq!(late["already"], true, "{late}");
    let status = d.ok("status", json!({"folder": f, "agent": "a2"}));
    assert_eq!(status["state"], "busy");
    assert_eq!(status["task"], "dos");
    assert_eq!(status["draft"]["total"], 1, "a2's work was not touched");

    // Every other request from a1 is refused; a2 and anonymous callers are not.
    for (op, args) in [
        (
            "land",
            json!({"folder": f, "agent": "a1", "motive": "tarde"}),
        ),
        ("sync", json!({"folder": f, "agent": "a1"})),
        ("photo", json!({"folder": f, "agent": "a1"})),
        ("status", json!({"folder": f, "agent": "a1"})),
    ] {
        let e = d.err(op, args);
        assert_eq!(e["details"]["reason"], "not_owner", "{op}: {e}");
    }
    let landed = d.ok("land", json!({"folder": f, "agent": "a2", "motive": "b"}));
    assert_eq!(landed["landed"], true);
}

// ---------------------------------------------------------------------------------------------
// R14: the same request id at once, resolve by id, ledger pruning
// ---------------------------------------------------------------------------------------------

#[test]
fn r14_the_same_request_id_on_two_connections_runs_once_for_every_kind_of_operation() {
    let d = Arc::new(Daemon::launch());
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"sleep 1\"\n")]);
    d.import("demo", project.path(), true);

    // start (anonymous, so a second execution would create a second folder)
    let race = |id: &str, op: &str, args: Value| -> Vec<Value> {
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (d, barrier) = (Arc::clone(&d), Arc::clone(&barrier));
                let (id, op, args) = (id.to_string(), op.to_string(), args.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    d.call_with_id(&id, &op, args)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    };
    let started = race(
        "start-twice",
        "start",
        json!({"project": "demo", "task": "uno"}),
    );
    assert_eq!(started[0], started[1], "{started:?}");
    assert_eq!(started[0]["result"]["status"], "created");
    assert_eq!(
        d.ok("folders", json!({"project": "demo"}))["folders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let folder = started[0]["result"]["folder"].as_str().unwrap().to_string();
    let path = std::path::PathBuf::from(started[0]["result"]["path"].as_str().unwrap());

    // land
    write(&path, "a.txt", "a");
    let landed = race(
        "land-twice",
        "land",
        json!({"folder": folder, "motive": "una vez"}),
    );
    assert_eq!(landed[0]["ok"], true, "{landed:?}");
    assert_eq!(landed[0]["result"], landed[1]["result"]);
    assert_eq!(d.tip("demo"), 2);

    // resolve: a conflict, then the same resolution requested twice at once
    let (other, other_path) = d.start("demo", "otro", "a9");
    write(&other_path, "src/mod0/file0.rs", "// other\n");
    d.ok("land", json!({"folder": other, "motive": "otro"}));
    write(&path, "src/mod0/file0.rs", "// mine\n");
    assert_eq!(
        d.ok("sync", json!({"folder": folder}))["conflicts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let resolved = race(
        "resolve-twice",
        "resolve",
        json!({"folder": folder, "path": "src/mod0/file0.rs", "take": "mine"}),
    );
    assert_eq!(resolved[0]["ok"], true, "{resolved:?}");
    assert_eq!(resolved[0]["result"], resolved[1]["result"]);

    // release
    let released = race("release-twice", "release", json!({"folder": folder}));
    assert_eq!(released[0], released[1]);

    // import
    let project2 = synthetic_project(&[]);
    let imported = race(
        "import-twice",
        "import",
        json!({"project": "second", "dir": project2.path(), "template": false}),
    );
    assert_eq!(imported[0]["ok"], true, "{imported:?}");
    assert_eq!(imported[0], imported[1]);
}

#[test]
fn r14_resolve_is_idempotent_by_request_id_like_land() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "src/mod0/file0.rs", "// one\n");
    write(&p2, "src/mod0/file0.rs", "// two\n");
    d.ok("land", json!({"folder": f1, "motive": "uno"}));
    assert_eq!(
        d.ok("sync", json!({"folder": f2}))["conflicts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let args = json!({"folder": f2, "path": "src/mod0/file0.rs", "take": "theirs"});
    let first = d.call_with_id("resolve-1", "resolve", args.clone());
    assert_eq!(first["ok"], true, "{first}");
    // The answer was lost; the retry gets the same answer, not "no conflict".
    let retry = d.call_with_id("resolve-1", "resolve", args.clone());
    assert_eq!(retry["result"], first["result"], "{retry}");
    // A new request for a conflict that is closed is still refused.
    let fresh = d.call_with_id("resolve-2", "resolve", args);
    assert_eq!(fresh["error"]["code"], "InvalidArgument");
    // The same id with another path is not a replay.
    let wrong = d.call_with_id(
        "resolve-1",
        "resolve",
        json!({"folder": f2, "path": "README.md", "take": "theirs"}),
    );
    assert_eq!(wrong["ok"], false);
}

// ---------------------------------------------------------------------------------------------
// Contract: a land whose content is already in the trunk answers with the @N that holds it
// ---------------------------------------------------------------------------------------------

#[test]
fn contract_a_land_whose_change_is_already_in_the_trunk_returns_the_transaction_that_holds_it() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "same.txt", "same content");
    write(&p2, "same.txt", "same content");
    write(&p1, "only1.txt", "1");
    let landed = d.ok("land", json!({"folder": f1, "motive": "uno"}));
    assert_eq!(landed["tx"], 2);
    d.ok("land", json!({"folder": f1, "motive": "dos"}));
    let already = d.ok("land", json!({"folder": f2, "motive": "lo mismo"}));
    assert_eq!(already["landed"], false);
    assert_eq!(already["already_in_trunk"], true, "{already}");
    assert_eq!(already["tx"], 2, "the transaction that holds it: {already}");
    assert_eq!(d.tip("demo"), 2);

    // A folder with nothing at all to land has no transaction to name.
    let nothing = d.ok("land", json!({"folder": f2, "motive": "nada"}));
    assert_eq!(nothing["landed"], false);
    assert!(nothing.get("tx").is_none(), "{nothing}");
}

// ---------------------------------------------------------------------------------------------
// Weak test: concurrent lands on overlapping paths, the re-plan path and its limit
// ---------------------------------------------------------------------------------------------

fn overlapping_lands(d: &Arc<Daemon>, n: usize) -> Vec<(usize, Value)> {
    let folders: Vec<_> = (0..n)
        .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
        .collect();
    for (i, (_, path)) in folders.iter().enumerate() {
        write(path, "shared/common.txt", "same for everyone");
        write(path, &format!("own/{i}.txt"), &format!("own {i}"));
    }
    let barrier = Arc::new(Barrier::new(n));
    let handles: Vec<_> = folders
        .into_iter()
        .enumerate()
        .map(|(i, (folder, _))| {
            let (d, barrier) = (Arc::clone(d), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                (
                    i,
                    d.call(
                        "land",
                        json!({"folder": folder, "motive": format!("land {i}")}),
                    ),
                )
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

#[test]
fn many_lands_on_overlapping_paths_enter_in_batches_and_lose_nothing() {
    let d = Arc::new(Daemon::launch());
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"sleep 0.3\"\n")]);
    d.import("demo", project.path(), true);
    let n = 5;
    let results = overlapping_lands(&d, n);
    for (i, r) in &results {
        assert_eq!(r["ok"], true, "land {i}: {r}");
    }
    // However many batches the arrivals made, each one paid a single check.
    let mut batches: std::collections::BTreeMap<u64, (u64, u64)> = Default::default();
    for (_, r) in &results {
        let (tx, b) = (&r["result"]["tx"], &r["result"]["batch"]);
        let first = tx.as_u64().unwrap() - b["position"].as_u64().unwrap() + 1;
        batches.insert(
            first,
            (b["size"].as_u64().unwrap(), b["checks"].as_u64().unwrap()),
        );
    }
    assert!(
        batches.values().all(|(_, checks)| *checks == 1),
        "{batches:?}"
    );
    assert_eq!(
        batches.values().map(|(size, _)| size).sum::<u64>(),
        n as u64
    );
    assert_eq!(d.tip("demo"), 1 + n as u64);
    // Contiguous ids; the shared file entered exactly once, every own file with its content.
    let mut txs: Vec<u64> = results
        .iter()
        .filter_map(|(_, r)| r["result"]["tx"].as_u64())
        .collect();
    txs.sort();
    assert_eq!(txs, (2..=1 + n as u64).collect::<Vec<_>>());
    let mut with_shared = 0;
    for tx in 2..=1 + n as u64 {
        let shown = d.ok("show", json!({"project": "demo", "tx": tx}));
        if paths(&shown).contains(&"shared/common.txt".to_string()) {
            with_shared += 1;
        }
    }
    assert_eq!(with_shared, 1);
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    assert_eq!(read(&dest, "shared/common.txt"), "same for everyone");
    for i in 0..n {
        assert_eq!(read(&dest, &format!("own/{i}.txt")), format!("own {i}"));
    }
}

// ---------------------------------------------------------------------------------------------
// R15/R16 mtime option
// ---------------------------------------------------------------------------------------------

#[test]
fn files_get_the_time_of_the_write_unless_the_project_asks_to_preserve_mtime() {
    for (preserve, config) in [
        (false, "[commands]\ntest = \"true\"\n"),
        (true, "[folders]\npreserve_mtime = true\n"),
    ] {
        let d = Daemon::launch();
        let project = synthetic_project(&[("jig.toml", config)]);
        jig_fs::set_mtime_ns(&project.path().join("README.md"), 1_000_000_000_000_000_000).unwrap();
        d.import("demo", project.path(), false);
        let (_, p) = d.start("demo", "mtime", "a1");
        let modified = std::fs::metadata(p.join("README.md"))
            .unwrap()
            .modified()
            .unwrap();
        let age = std::time::SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        if preserve {
            assert!(age > Duration::from_secs(3600 * 24 * 365 * 20), "{age:?}");
        } else {
            assert!(age < Duration::from_secs(120), "{age:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// R17
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn r17_the_home_is_made_private_on_every_start() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "perm", "a1");
    write(&p, "a.txt", "a");
    d.ok("land", json!({"folder": f, "motive": "a"}));
    d.stop();
    let home = d.home.path().to_path_buf();
    let loosen = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    loosen(&home, 0o755);
    loosen(&home.join("activity.log"), 0o644);
    loosen(&home.join("projects/demo"), 0o755);
    loosen(&home.join("projects/demo/project.json"), 0o644);
    loosen(&home.join(format!("projects/demo/folders/{f}.json")), 0o644);
    d.restart();
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&home), 0o700);
    assert_eq!(mode(&home.join("projects/demo")), 0o700);
    assert_eq!(mode(&home.join("activity.log")), 0o600);
    assert_eq!(mode(&home.join("projects/demo/project.json")), 0o600);
    assert_eq!(
        mode(&home.join(format!("projects/demo/folders/{f}.json"))),
        0o600
    );
    for entry in std::fs::read_dir(home.join("requests")).unwrap().flatten() {
        for file in std::fs::read_dir(entry.path()).unwrap().flatten() {
            assert_eq!(mode(&file.path()), 0o600, "{}", file.path().display());
        }
    }
}

#[test]
fn r17_a_test_receipt_needs_both_manifests_to_exist() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, _) = d.start("demo", "recibo", "a1");
    let photo = d.ok("photo", json!({"folder": f}));
    let real = photo["manifest"].as_str().unwrap().to_string();
    let invented = "ab".repeat(32);
    let e = d.err(
        "test_result",
        json!({"folder": f, "command": "x", "exit_code": 0, "manifest_before": invented, "manifest_after": invented}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    let e = d.err(
        "test_result",
        json!({"folder": f, "command": "x", "exit_code": 0, "manifest_before": real, "manifest_after": invented}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    let ok = d.ok(
        "test_result",
        json!({"folder": f, "command": "x", "exit_code": 0, "manifest_before": real, "manifest_after": real}),
    );
    assert_eq!(ok["stored"], true);
}

#[test]
fn r17_a_silent_connection_is_closed_after_the_read_timeout() {
    let d = Daemon::launch_with(&["--read-timeout-ms", "300"]);
    let stream = UnixStream::connect(d.socket()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let started = Instant::now();
    let mut buf = [0u8; 16];
    let n = (&stream)
        .read(&mut buf)
        .expect("the server closes the connection");
    assert_eq!(n, 0);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(d.ok("ping", json!({}))["pid"], d.pid());
}

#[test]
fn r17_connections_above_the_cap_are_answered_busy_and_the_server_recovers() {
    let d = Daemon::launch_with(&["--max-connections", "2"]);
    // Two connections the server has certainly accepted: each answers a ping and stays open.
    let mut held: Vec<UnixStream> = Vec::new();
    while held.len() < 2 {
        let mut stream = UnixStream::connect(d.socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        std::io::Write::write_all(
            &mut stream,
            b"{\"id\":\"hold\",\"op\":\"ping\",\"args\":{}}\n",
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        if serde_json::from_str::<Value>(&line).unwrap()["ok"] == true {
            held.push(stream);
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let third = UnixStream::connect(d.socket()).unwrap();
    third
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(third).read_line(&mut line).unwrap();
    let answer: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["error"]["code"], "Busy", "{answer}");
    drop(held);
    assert!(
        wait_until(Duration::from_secs(5), || d.call("ping", json!({}))["ok"]
            == true),
        "the server did not accept connections again"
    );
}

#[test]
fn r17_a_command_group_left_by_a_dead_server_is_killed_at_the_next_start() {
    let mut d = Daemon::launch();
    let marker = d.work.path().join("check.pid");
    let project = synthetic_project(&[(
        "jig.toml",
        &format!(
            "[commands]\ncheck = \"echo $$ > {}; sleep 120; true\"\n",
            marker.display()
        ),
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "colgado", "a1");
    write(&p, "a.txt", "a");
    let sock = d.socket();
    let _inflight = send_and_forget(
        &sock,
        "hung-land",
        "land",
        json!({"folder": f, "motive": "x"}),
    );
    assert!(wait_until(Duration::from_secs(10), || {
        std::fs::read_to_string(&marker).is_ok_and(|t| t.trim().parse::<u32>().is_ok())
    }));
    let pid: u32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(pid));
    d.crash_and_restart();
    assert!(
        wait_until(Duration::from_secs(10), || !alive(pid)),
        "the check of the dead server is still running"
    );
    assert!(
        !p.join(".jig/pids")
            .read_dir()
            .map(|mut r| r.next().is_some())
            .unwrap_or(false)
    );
}

// ---------------------------------------------------------------------------------------------
// D1 of docs/f1/G-jig-se-guarda.md: `folders` must not count what a start or sync brought in
// ---------------------------------------------------------------------------------------------

#[test]
fn d1_folders_reports_an_empty_draft_for_a_folder_just_brought_up_to_the_tip() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (idle, _) = d.start("demo", "quieta", "a1");
    let (busy, p) = d.start("demo", "cambia", "a2");
    assert_ne!(idle, busy);
    write(&p, "b.txt", "b");
    d.ok(
        "land",
        json!({"folder": busy, "agent": "a2", "motive": "cambio ajeno"}),
    );
    d.ok("release", json!({"folder": idle, "agent": "a1"}));

    // The released folder is behind the trunk: starting a task brings the landed change in.
    let (again, folder_path) = d.start("demo", "nueva", "a3");
    assert_eq!(again, idle, "the released folder is reused");
    assert_eq!(read(&folder_path, "b.txt"), "b");
    let status = d.ok("status", json!({"folder": idle, "agent": "a3"}));
    assert_eq!(status["draft"]["total"], 0, "{status}");
    let listed = d.ok("folders", json!({"project": "demo"}));
    let row = listed["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["folder"] == idle.as_str())
        .unwrap();
    assert_eq!(row["draft_total"], 0, "{row}");

    // The same after a sync of a busy folder that is behind.
    let (third, _) = d.start("demo", "tercera", "a4");
    let (fourth, q) = d.start("demo", "cuarta", "a5");
    write(&q, "c.txt", "c");
    d.ok(
        "land",
        json!({"folder": fourth, "agent": "a5", "motive": "otro cambio ajeno"}),
    );
    d.ok("sync", json!({"folder": third, "agent": "a4"}));
    let listed = d.ok("folders", json!({"project": "demo"}));
    let row = listed["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["folder"] == third.as_str())
        .unwrap();
    assert_eq!(row["draft_total"], 0, "{row}");
}
