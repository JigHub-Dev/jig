//! Hostile or oversized uploads are refused by a limit of their own, and the server goes on.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::*;
use crate::gitupload::{Fixture, apply_new, fixture, put_new};

/// `len` bytes no compressor shrinks.
fn noise(len: usize) -> Vec<u8> {
    (0u64..)
        .flat_map(|i| Hash::of(&i.to_le_bytes()).0)
        .take(len)
        .collect()
}

fn write(fx: &Fixture, path: &str, bytes: &[u8]) {
    std::fs::write(fx.repo.path().join(path), bytes).unwrap();
    fx.git(&["add", "-A"]);
    fx.git(&["commit", "-q", "-m", path]);
}

fn reason(reply: &Value) -> &str {
    reply["error"]["details"]["reason"].as_str().unwrap_or("")
}

/// With the default limits again, the server takes an ordinary history.
fn still_works(fx: &mut Fixture) {
    fx.server.intake = Intake::default();
    // Without `checkout`, which would write out whatever HEAD holds.
    fx.git(&["symbolic-ref", "HEAD", "refs/heads/sana"]);
    fx.git(&["read-tree", "--empty"]);
    for entry in std::fs::read_dir(fx.repo.path()).unwrap().flatten() {
        if entry.file_name() != ".git" {
            let path = entry.path();
            let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir_all(&path));
        }
    }
    write(fx, "ok.txt", b"bien\n");
    let made = fx.upload("sano", "sana", true);
    assert_eq!(made["ok"], true, "{made}");
}

#[test]
fn a_delta_that_needs_too_much_memory_is_refused() {
    let mut fx = fixture();
    let mut big = b"una linea repetida muchas veces\n".repeat(4 << 20);
    write(&fx, "big.txt", &big);
    let middle = big.len() / 2;
    big[middle..middle + 6].copy_from_slice(b"cambio");
    write(&fx, "big.txt", &big);
    fx.server.intake.git_memory_mb = 96;
    fx.server.intake.git_blob_max_mb = 512;
    let refused = fx.upload("p", "main", true);
    assert_eq!(reason(&refused), "git_limit", "{refused}");
    assert_eq!(refused["error"]["details"]["limit"], "memory", "{refused}");
    assert!(fx.server.project("p").is_err());
    still_works(&mut fx);
}

#[test]
fn a_git_that_writes_too_big_a_file_is_refused() {
    let mut fx = fixture();
    write(&fx, "ruido", &noise(3 << 20));
    fx.server.intake.git_file_mb = 1;
    let refused = fx.upload("p", "main", true);
    assert_eq!(
        refused["error"]["details"]["limit"], "file_size",
        "{refused}"
    );
    assert!(fx.server.project("p").is_err());
    still_works(&mut fx);
}

#[test]
fn an_apply_past_its_time_is_refused() {
    let mut fx = fixture();
    write(&fx, "a.txt", b"a\n");
    fx.server.intake.import_timeout_s = 0;
    let refused = fx.upload("p", "main", true);
    let message = refused["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("import_timeout_s"), "{refused}");
    assert!(fx.server.project("p").is_err());
    still_works(&mut fx);
}

#[test]
fn a_file_over_the_per_file_limit_is_named_and_nothing_is_stored() {
    let mut fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    write(&fx, "chico.txt", b"chico\n");
    write(&fx, "grande.bin", &vec![0; 2 << 20]);
    fx.server.intake.git_blob_max_mb = 1;
    for new in [false, true] {
        let project = if new { "q" } else { "p" };
        let refused = fx.upload(project, "main", new);
        assert_eq!(reason(&refused), "file_too_large", "{refused}");
        assert_eq!(refused["error"]["details"]["path"], "grande.bin");
        assert_eq!(refused["error"]["details"]["max"], 1 << 20);
    }
    let store = &fx.server.project("p").unwrap().store;
    assert_eq!(store.tip().0, 1);
    assert!(!store.contains(&Hash::of(b"chico\n")));
    assert!(fx.server.project("q").is_err());
    still_works(&mut fx);
}

#[test]
fn a_history_that_unpacks_past_the_total_is_refused() {
    let mut fx = fixture();
    write(&fx, "uno", &vec![1; 700_000]);
    write(&fx, "dos", &vec![2; 700_000]);
    fx.server.intake.import_max_mb = 1;
    let refused = fx.upload("p", "main", true);
    assert_eq!(reason(&refused), "unpacked_too_large", "{refused}");
    assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
    assert!(fx.server.project("p").is_err());
    still_works(&mut fx);
}

#[test]
fn a_file_bigger_than_what_is_held_in_memory_arrives_whole() {
    let fx = fixture();
    let bytes = noise((3 << 20) + 5);
    write(&fx, "ruido", &bytes);
    let made = fx.upload("p", "main", true);
    assert_eq!(made["ok"], true, "{made}");
    let project = fx.server.project("p").unwrap();
    assert_eq!(project.store.read(&Hash::of(&bytes)).unwrap(), bytes);
}

#[test]
fn an_apply_whose_turn_does_not_come_is_told_to_retry_and_keeps_its_upload() {
    let mut fx = fixture();
    fx.server.applies.wait = Duration::from_millis(100);
    let owner = |who: &str| Hash::of(who.as_bytes()).to_hex()[..32].to_string();
    put_new(&fx, "ana", "p", b"no soy un bundle", true);
    let held = fx
        .server
        .applies
        .enter(&owner("eva"), &fx.server.intake)
        .unwrap();
    let busy = apply_new(&fx, "ana", "p", b"no soy un bundle");
    assert_eq!(busy["error"]["code"], "Busy", "{busy}");
    assert_eq!(reason(&busy), "apply_busy", "{busy}");
    drop(held);
    // It is still there, and now it is opened.
    let opened = apply_new(&fx, "ana", "p", b"no soy un bundle");
    assert_eq!(reason(&opened), "bad_bundle", "{opened}");
}

#[test]
fn too_many_commits_says_how_many_and_the_most() {
    let mut fx = fixture();
    // A project takes this limit when it is opened.
    fx.server.intake.push_commits = 1;
    fx.ok("project_create", json!({"project": "p"}));
    write(&fx, "a", b"a\n");
    // A project with nothing in it takes any history, so it takes one commit before the cap counts.
    let made = fx.upload("p", "main", false);
    assert_eq!(made["ok"], true, "{made}");
    write(&fx, "b", b"b\n");
    write(&fx, "c", b"c\n");
    let refused = fx.upload("p", "main", false);
    let message = refused["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("2 confirmaciones") && message.contains("como mucho 1"),
        "{refused}"
    );
}

#[test]
fn the_git_of_an_export_is_capped_too() {
    let mut fx = fixture();
    write(&fx, "ruido", &noise(3 << 20));
    assert_eq!(fx.upload("p", "main", true)["ok"], true);
    fx.ok("git_bundle", json!({"project": "p"}));
    let kept = fx.server.project("p").unwrap().mirror_dir();
    std::fs::remove_dir_all(kept.join("jig-bundles")).unwrap();
    fx.server.intake.git_file_mb = 1;
    let refused = fx.call("git_bundle", json!({"project": "p"}));
    assert_eq!(
        refused["error"]["details"]["limit"], "file_size",
        "{refused}"
    );
    fx.server.intake = Intake::default();
    fx.ok("git_bundle", json!({"project": "p"}));
}

#[test]
fn a_mirror_over_the_file_cap_says_so_and_leaves_no_half_pack() {
    let mut fx = fixture();
    write(&fx, "ruido", &noise(3 << 20));
    assert_eq!(fx.upload("p", "main", true)["ok"], true);
    let project = fx.server.project("p").unwrap();
    let mirror = project.mirror_dir();
    let _ = std::fs::remove_dir_all(&mirror);
    fx.server.intake.git_file_mb = 1;
    let half = || -> Vec<String> {
        (std::fs::read_dir(mirror.join("objects/pack")).unwrap())
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("tmp_"))
            .collect()
    };
    let ask = || fx.call("git_mirror", json!({"project": "p", "sync": true}));
    // One that fails and, asked while it runs, one without that limit, which goes on.
    let (refused, made) = std::thread::scope(|threads| {
        let failing = threads.spawn(ask);
        let other = threads.spawn(|| {
            // The mirror appears once the first one has the turn.
            for _ in 0..10_000 {
                if mirror.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            project.git_mirror(true)
        });
        (failing.join().unwrap(), other.join().unwrap())
    });
    assert_eq!(
        refused["error"]["details"]["limit"], "file_size",
        "{refused}"
    );
    let said = refused["error"]["message"].as_str().unwrap();
    assert!(
        said.contains("git_file_mb") && said.contains("1 MiB") && said.contains("jigd.toml"),
        "{said}"
    );
    assert!(!said.contains(mirror.to_str().unwrap()), "{said}");
    assert_eq!(made.unwrap()["exported_up_to"], 1);
    assert!(half().is_empty(), "{:?}", half());

    // What was there before an attempt is not its own to remove.
    std::fs::remove_dir_all(&mirror).unwrap();
    let init = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&mirror)
        .status()
        .unwrap();
    assert!(init.success());
    std::fs::write(mirror.join("objects/pack/tmp_pack_ajeno"), b"x").unwrap();
    assert_eq!(reason(&ask()), "git_limit");
    assert_eq!(half(), ["tmp_pack_ajeno"]);
}

#[test]
fn a_restart_removes_what_a_killed_server_left() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    drop(Server::open(home.path(), work.path()).unwrap());
    let scratch = home.path().join(SCRATCH).join("tmp123");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(scratch.join("upload.bundle"), b"x").unwrap();
    let new = home.path().join("uploads").join(".new");
    std::fs::create_dir_all(&new).unwrap();
    for name in ["vieja.part", "reciente.part"] {
        std::fs::write(new.join(name), b"x").unwrap();
    }
    std::fs::File::options()
        .write(true)
        .open(new.join("vieja.part"))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(7200))
        .unwrap();
    let _server = Server::open(home.path(), work.path()).unwrap();
    assert!(!scratch.exists());
    assert!(!new.join("vieja.part").exists());
    assert!(new.join("reciente.part").exists());
}

/// A tree bomb: a billion paths in a few shared trees.
fn tree_bomb(fx: &Fixture) {
    let mktree = |lines: String| {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(fx.repo.path())
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(lines.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    std::fs::write(fx.repo.path().join("hoja"), b"x\n").unwrap();
    let leaf = fx.git(&["hash-object", "-w", "hoja"]);
    std::fs::remove_file(fx.repo.path().join("hoja")).unwrap();
    let ten = |mode: &str, kind: &str, name: &str, id: &str| {
        (0..10)
            .map(|i| format!("{mode} {kind} {id}\t{name}{i}\n"))
            .collect::<String>()
    };
    let mut level = mktree(ten("100644", "blob", "f", &leaf));
    for _ in 0..8 {
        level = mktree(ten("040000", "tree", "d", &level));
    }
    let commit = fx.git(&["commit-tree", &level, "-m", "bomba"]);
    fx.git(&["update-ref", "refs/heads/main", &commit]);
}

fn files_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

#[test]
fn a_tree_bomb_is_refused_before_git_expands_it_and_then_up_front() {
    let mut fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    tree_bomb(&fx);
    for (project, new) in [("p", false), ("q", true)] {
        let started = std::time::Instant::now();
        let refused = fx.upload(project, "main", new);
        assert_eq!(reason(&refused), "too_many_entries", "{refused}");
        assert!(started.elapsed() < Duration::from_secs(20));
        let again = fx.upload(project, "main", new);
        assert_eq!(reason(&again), "upload_refused", "{again}");
        assert_eq!(again["error"]["details"]["cause"], "too_many_entries");
    }
    assert_eq!(fx.tip("p"), 1);
    assert!(fx.server.project("q").is_err());
    assert_eq!(files_in(&fx.server.home.join(SCRATCH)), 0);
    assert_eq!(files_in(&fx.server.home.join("uploads").join(".new")), 0);
    let imported = fx.call(
        "git_import",
        json!({"project": "r", "repo": fx.repo.path()}),
    );
    assert_eq!(reason(&imported), "too_many_entries", "{imported}");
    still_works(&mut fx);
}

#[test]
fn the_memory_limit_stops_a_git_that_expands_the_bomb() {
    let mut fx = fixture();
    tree_bomb(&fx);
    fx.server.intake.git_memory_mb = 64;
    let dir = fx.repo.path().to_path_buf();
    let stopped = fx.server.git_capped(|| {
        let mut cmd = jig_git::git(Some(&dir));
        cmd.args(["diff-tree", "-r", "--root", "main"]);
        jig_git::run_git(cmd, "diff-tree").map(|_| ())
    });
    assert_eq!(stopped.unwrap_err().details["reason"], "git_limit");
}

#[test]
fn a_history_with_more_files_than_a_project_holds_is_refused() {
    let mut fx = fixture();
    write(&fx, "a", b"a\n");
    write(&fx, "b", b"b\n");
    fx.server.intake.quota.files_per_project = 1;
    let refused = fx.upload("p", "main", true);
    assert_eq!(reason(&refused), "files_per_project", "{refused}");
}

/// A server that died while applying a bundle twice does not try it a third time.
#[test]
fn a_bundle_that_keeps_killing_the_server_is_refused_up_front() {
    let fx = fixture();
    let bytes = b"no soy un bundle";
    let key = |home: &Path| attempt_file(home, "p", &Hash::of(bytes).to_hex());
    let marker = key(&fx.server.home);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "running 1").unwrap();
    put_new(&fx, "ana", "p", bytes, true);
    assert_eq!(reason(&apply_new(&fx, "ana", "p", bytes)), "bad_bundle");
    std::fs::write(&marker, "running 2").unwrap();
    put_new(&fx, "ana", "p", bytes, true);
    assert_eq!(reason(&apply_new(&fx, "ana", "p", bytes)), "upload_refused");
}

/// One history at a time on the whole server: the others wait for their turn, and then go in.
#[test]
fn an_apply_waits_its_turn_while_lands_go_on() {
    let fx = fixture();
    let owner = |who: &str| Hash::of(who.as_bytes()).to_hex()[..32].to_string();
    for (who, project) in [("ana", "p"), ("ana", "q"), ("eva", "r")] {
        put_new(&fx, who, project, b"no soy un bundle", true);
    }
    fx.ok("project_create", json!({"project": "otro"}));
    let held = fx
        .server
        .applies
        .enter(&owner("luz"), &fx.server.intake)
        .unwrap();
    std::thread::scope(|s| {
        let fx = &fx;
        let waiting: Vec<_> = [("ana", "p"), ("ana", "q"), ("eva", "r")]
            .map(|(who, project)| s.spawn(move || apply_new(fx, who, project, b"no soy un bundle")))
            .into_iter()
            .collect();
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            waiting.iter().all(|w| !w.is_finished()),
            "they did not wait"
        );
        // A `land` on a project of its own does not wait for them.
        let started = std::time::Instant::now();
        fx.ok(
            "land",
            json!({"project": "otro", "motive": "mientras", "agent": "ana",
                   "files": [{"path": "a.txt", "content": "sigue\n"}]}),
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            waiting.iter().all(|w| !w.is_finished()),
            "they did not wait"
        );
        drop(held);
        // Each one is opened in its turn (and found to be no bundle).
        for reply in waiting {
            let reply = reply.join().unwrap();
            assert_eq!(reason(&reply), "bad_bundle", "{reply}");
        }
    });
    assert_eq!(fx.server.applies.peak(), 1, "two applies at once");
}
