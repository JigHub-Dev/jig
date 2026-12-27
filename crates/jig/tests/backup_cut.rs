//! `jig backup` and `jig restore` killed half way, for real: the process aborts at a named point
//! (`JIG_FAULT`), with nothing run after it, and what it left behind must not pass for a backup or
//! for a home.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use jig_types::{Author, Entry, EntryKind, Manifest, RelPath, TxId, TxKind, TxRecord};

const PROJECTS: [&str; 2] = ["demo", "extra"];
const CHANGES: u64 = 3;

/// `jig` with `home` as the user's home of jig, dying at `fault` when there is one.
fn jig(home: &Path, args: &[&str], fault: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jig"));
    command
        .args(args)
        .env("JIG_HOME", home)
        .env("JIG_NO_AUTOSTART", "1")
        .env_remove("JIG_BACKUPS")
        .env_remove("JIG_FAULT");
    if let Some(fault) = fault {
        command.env("JIG_FAULT", fault);
    }
    command.output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{:?} {}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ran(out: Output) {
    assert!(out.status.success(), "{}", said(&out));
}

/// The point was reached: the process died there, and not of anything else.
fn cut(out: Output, point: &str) {
    assert_eq!(
        out.status.signal(),
        Some(libc::SIGABRT),
        "{point}: {}",
        said(&out)
    );
}

fn make_home(dir: &Path) {
    for name in PROJECTS {
        let store = jig_store::Store::create(dir, name).unwrap();
        let mut manifest = Manifest::new();
        for id in 1..=CHANGES {
            let body = format!("{name} {id} {}", "x".repeat(2000 * id as usize));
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
        let project = dir.join("projects").join(name);
        std::fs::create_dir_all(project.join("receipts/abc")).unwrap();
        std::fs::write(project.join("receipts/abc/run.json"), b"{}").unwrap();
    }
}

/// The home restored from a backup of [`make_home`]: every project whole, every content readable.
fn assert_restored(home: &Path) {
    for name in PROJECTS {
        let store = jig_store::Store::open(home, name).unwrap();
        assert_eq!(store.tip(), TxId(CHANGES), "{name}");
        for entry in store.manifest(TxId(CHANGES)).unwrap().entries.values() {
            store.read(&entry.hash).unwrap();
        }
    }
}

/// The names in `dir` that start with `prefix`.
fn named(dir: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix))
        .collect();
    names.sort();
    names
}

fn listed(dest: &Path) -> Vec<String> {
    jig_store::list_backups(dest)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

fn verifies(dir: &Path) -> bool {
    jig_store::verify_backup(dir, false, &[]).is_ok_and(|r| r.ok())
}

struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    dest: PathBuf,
}

/// A home and one good backup of it.
fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (home, dest) = (root.join("home"), root.join("backups"));
    make_home(&home);
    ran(jig(&home, &["backup", dest.to_str().unwrap()], None));
    Rig {
        _tmp: tmp,
        root,
        home,
        dest,
    }
}

fn a_cut_backup_leaves_nothing_usable(point: &str) {
    let rig = rig();
    let dest = rig.dest.to_str().unwrap();
    let good = listed(&rig.dest);
    assert_eq!(good.len(), 1);

    cut(jig(&rig.home, &["backup", dest], Some(point)), point);

    assert_eq!(named(&rig.dest, "jig-backup-"), good, "{point}");
    assert_eq!(listed(&rig.dest), good, "{point}");
    let partials = named(&rig.dest, ".jig-backup-20");
    assert_eq!(partials.len(), 1, "{point}: {partials:?}");
    let partial = rig.dest.join(&partials[0]);
    let target = rig.root.join("from-partial");
    assert!(!verifies(&partial), "{point}");
    for args in [
        vec!["restore", "--check", partial.to_str().unwrap()],
        vec![
            "restore",
            partial.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
    ] {
        let out = jig(&rig.home, &args, None);
        let refused = out.status.code().is_some_and(|code| code != 0);
        assert!(refused, "{point}: {}", said(&out));
    }
    assert!(!target.exists(), "{point}");

    // The next backup runs, and is not the cut one: that one is too new to be removed.
    ran(jig(&rig.home, &["backup", dest], None));
    let after = listed(&rig.dest);
    assert_eq!(after.len(), 2, "{point}: {after:?}");
    assert!(verifies(&rig.dest.join(&after[1])), "{point}");
    assert_eq!(named(&rig.dest, ".jig-backup-20"), partials, "{point}");

    // A day later it is.
    std::fs::File::open(&partial)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(25 * 3600))
        .unwrap();
    ran(jig(&rig.home, &["backup", dest], None));
    assert!(!partial.exists(), "{point}");
}

#[test]
fn a_backup_cut_with_the_first_project_half_copied() {
    a_cut_backup_leaves_nothing_usable("backup_copying");
}

#[test]
fn a_backup_cut_with_one_project_copied_and_the_next_half() {
    a_cut_backup_leaves_nothing_usable("backup_copying#2");
}

#[test]
fn a_backup_cut_after_the_flush_and_before_the_manifest() {
    a_cut_backup_leaves_nothing_usable("backup_flushed");
}

#[test]
fn a_backup_cut_after_the_manifest_and_before_the_verification() {
    a_cut_backup_leaves_nothing_usable("backup_manifest");
}

#[test]
fn a_backup_cut_just_before_the_rename() {
    a_cut_backup_leaves_nothing_usable("backup_publish");
}

#[test]
fn a_backup_cut_just_after_the_rename_is_a_whole_backup() {
    let rig = rig();
    let dest = rig.dest.to_str().unwrap();
    cut(
        jig(&rig.home, &["backup", dest], Some("backup_renamed")),
        "backup_renamed",
    );
    let after = listed(&rig.dest);
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(verifies(&rig.dest.join(&after[1])));
    assert!(named(&rig.dest, ".jig-backup-20").is_empty());
}

fn revoked(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

/// Every file under `dir`, with its content.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            let content = std::fs::read(&path).unwrap();
            out.push((path, content));
        }
    }
    out.sort();
    out
}

/// Cut before publishing, the target is as it was: not there, or holding only its revocations.
fn a_cut_restore_leaves_the_target_as_it_was(point: &str, with_revocations: bool) {
    let rig = rig();
    let target = rig.root.join("new-home");
    if with_revocations {
        jig_store::write_revoked(&target, &revoked(&["gone"])).unwrap();
    }
    let before = with_revocations.then(|| files(&target));
    let args = [
        "restore",
        rig.dest.to_str().unwrap(),
        target.to_str().unwrap(),
    ];

    cut(jig(&rig.home, &args, Some(point)), point);

    assert_eq!(target.exists().then(|| files(&target)), before, "{point}");
    // What the cut one had staged is no backup.
    for left in named(&rig.root, ".new-home.restoring-") {
        assert!(!verifies(&rig.root.join(left)), "{point}");
    }
    let done = jig(&rig.home, &args, None);
    let text = String::from_utf8_lossy(&done.stdout).into_owned();
    assert!(
        text.contains("restauración sin terminar"),
        "{point}: {text}"
    );
    ran(done);
    assert_restored(&target);
    if with_revocations {
        assert_eq!(
            jig_store::read_revoked(&target).unwrap(),
            revoked(&["gone"])
        );
    }
    assert!(named(&rig.root, ".new-home.").is_empty(), "{point}");
}

#[test]
fn a_restore_cut_while_copying() {
    for with_revocations in [false, true] {
        a_cut_restore_leaves_the_target_as_it_was("restore_copying", with_revocations);
        a_cut_restore_leaves_the_target_as_it_was("restore_copying#2", with_revocations);
    }
}

#[test]
fn a_restore_cut_after_the_flush() {
    for with_revocations in [false, true] {
        a_cut_restore_leaves_the_target_as_it_was("restore_flushed", with_revocations);
    }
}

#[test]
fn a_restore_cut_just_before_publishing() {
    for with_revocations in [false, true] {
        a_cut_restore_leaves_the_target_as_it_was("restore_publish", with_revocations);
    }
}

/// `jigd` next to `jig`, built if this run did not build it.
fn jigd_path() -> PathBuf {
    let jigd = PathBuf::from(env!("CARGO_BIN_EXE_jig")).with_file_name("jigd");
    let mut build = Command::new(env!("CARGO"));
    build
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["build", "-p", "jigd", "--bin", "jigd"]);
    if jigd.parent().is_some_and(|d| d.ends_with("release")) {
        build.arg("--release");
    }
    assert!(build.status().unwrap().success(), "could not build jigd");
    jigd
}

/// `jigd` on `home` has to end by itself: what it said.
fn jigd_refuses(home: &Path, work: &Path) -> String {
    let mut child = Command::new(jigd_path())
        .arg("--home")
        .arg(home)
        .arg("--work")
        .arg(work)
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env_remove("JIG_FAULT")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("jigd started on {}", home.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", said(&out));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Between the two renames that publish over a target with revocations there is no target; the list
/// is set aside and the next restore takes it. Nothing starts there meanwhile.
#[test]
fn a_restore_cut_between_its_two_renames_keeps_the_revocations() {
    let rig = rig();
    let target = rig.root.join("new-home");
    jig_store::write_revoked(&target, &revoked(&["gone"])).unwrap();
    let args = [
        "restore",
        rig.dest.to_str().unwrap(),
        target.to_str().unwrap(),
    ];

    cut(
        jig(&rig.home, &args, Some("restore_set_aside")),
        "restore_set_aside",
    );

    assert!(!target.exists());
    let aside = named(&rig.root, ".new-home.replaced-");
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(
        jig_store::read_revoked(&rig.root.join(&aside[0])).unwrap(),
        revoked(&["gone"])
    );
    // Neither `jigd` nor a command that would start one, and neither leaves anything there.
    let finish = format!(
        "jig restore {}",
        rig.dest.join(&listed(&rig.dest)[0]).display()
    );
    let work = rig.root.join("work");
    let refusal = jigd_refuses(&target, &work);
    assert!(
        refusal.contains("restauración sin terminar") && refusal.contains(&finish),
        "{refusal}"
    );
    let client = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["--project", "demo", "log"])
        .env("JIG_HOME", &target)
        .env("JIG_JIGD", jigd_path())
        .env_remove("JIG_NO_AUTOSTART")
        .env_remove("JIG_FAULT")
        .output()
        .unwrap();
    assert!(!client.status.success(), "{}", said(&client));
    assert!(said(&client).contains(&finish), "{}", said(&client));
    assert!(!target.exists());

    // A home made there by other means lacks the revocations: not served either.
    jig_store::Store::create(&target, "other").unwrap();
    let refusal = jigd_refuses(&target, &work);
    assert!(refusal.contains("faltan revocaciones"), "{refusal}");
    let again = jig(&rig.home, &args, None);
    assert!(!again.status.success(), "{}", said(&again));
    assert!(
        said(&again).contains("faltan revocaciones"),
        "{}",
        said(&again)
    );
    std::fs::remove_dir_all(&target).unwrap();

    // The command it gave finishes it.
    let done = jig(&rig.home, &args, None);
    let text = String::from_utf8_lossy(&done.stdout).into_owned();
    assert!(text.contains("restauración sin terminar"), "{text}");
    ran(done);
    assert_restored(&target);
    assert_eq!(
        jig_store::read_revoked(&target).unwrap(),
        revoked(&["gone"])
    );
    assert!(named(&rig.root, ".new-home.").is_empty());
    assert_eq!(jig_store::check_unfinished_restore(&target).unwrap(), None);
}

#[test]
fn a_restore_cut_just_after_publishing_leaves_the_whole_home() {
    for with_revocations in [false, true] {
        let rig = rig();
        let target = rig.root.join("new-home");
        if with_revocations {
            jig_store::write_revoked(&target, &revoked(&["gone"])).unwrap();
        }
        let args = [
            "restore",
            rig.dest.to_str().unwrap(),
            target.to_str().unwrap(),
        ];
        cut(
            jig(&rig.home, &args, Some("restore_published")),
            "restore_published",
        );
        assert_restored(&target);
        if with_revocations {
            assert_eq!(
                jig_store::read_revoked(&target).unwrap(),
                revoked(&["gone"])
            );
        }
        // Its leftovers hold nothing the home lacks: a warning, not a refusal.
        let warning = jig_store::check_unfinished_restore(&target).unwrap();
        assert!(warning.is_some_and(|w| w.contains("rm -rf")));
        // It is a home now: a restore never writes over it.
        let again = jig(&rig.home, &args, None);
        assert_eq!(again.status.code(), Some(1), "{}", said(&again));
        assert!(said(&again).contains("rm -rf"), "{}", said(&again));
    }
}
