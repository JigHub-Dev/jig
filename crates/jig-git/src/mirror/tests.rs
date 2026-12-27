//! The Git mirror against a small trunk: executable, symlink, rename, deletion, a revert and a
//! file that becomes a directory. Skipped (with a notice) when `git` is not installed.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use jig_store::Store;
use jig_types::{Author, Entry, EntryKind, Hash, Manifest, RelPath, TxId, TxKind, TxRecord};

use super::*;

fn have_git() -> bool {
    let ok = Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("AVISO: git no está instalado; se salta la prueba del espejo Git");
    }
    ok
}

fn out(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[derive(Clone)]
enum Item {
    File(&'static str),
    Exec(&'static str),
    Link(&'static str),
    /// A file with exact permission bits.
    Mode(&'static str, u32),
    /// An empty directory.
    Dir,
}

fn state(items: &[(&str, Item)]) -> BTreeMap<String, Item> {
    items
        .iter()
        .map(|(p, i)| (p.to_string(), i.clone()))
        .collect()
}

/// Appends one change whose tree is exactly `tree`.
fn push(store: &Store, tree: &BTreeMap<String, Item>, kind: TxKind, motive: &str) {
    let mut m = Manifest::new();
    for (path, item) in tree {
        let rel = RelPath::new(path).unwrap();
        if let Item::Mode(s, mode) = item {
            let hash = store.put_bytes(s.as_bytes()).unwrap();
            m.insert(rel, Entry::file_with_mode(*mode, hash, s.len() as u64));
            continue;
        }
        if let Item::Dir = item {
            store.put_bytes(&[]).unwrap();
            m.insert(rel, Entry::empty_dir());
            continue;
        }
        let (kind, bytes) = match item {
            Item::File(s) => (EntryKind::File { executable: false }, s.as_bytes()),
            Item::Exec(s) => (EntryKind::File { executable: true }, s.as_bytes()),
            Item::Link(s) => (EntryKind::Symlink, s.as_bytes()),
            Item::Mode(..) | Item::Dir => unreachable!(),
        };
        let hash = store.put_bytes(bytes).unwrap();
        m.insert(
            rel,
            Entry {
                mode: None,
                kind,
                hash,
                size: bytes.len() as u64,
            },
        );
    }
    let id = store.tip().next();
    let manifest = store.put_manifest(&m).unwrap();
    store.sync_blobs().unwrap();
    store
        .append(&TxRecord {
            by_verifier: false,
            id,
            parent: store.tip(),
            manifest,
            changes: vec![],
            kind,
            motive: motive.into(),
            task: "tarea\ncon salto".into(),
            author: Author {
                agent: "agente uno".into(),
                model: Some("modelo-x".into()),
                human: (id.0 == 2).then(|| "Ana <ana>".to_string()),
                responsible: None,
            },
            folder: None,
            time_unix_ms: 1_700_000_000_000 + id.0 * 1500,
            dossier: Default::default(),
        })
        .unwrap();
}

fn small_trunk(store: &Store) {
    let t1 = state(&[
        ("a.txt", Item::File("uno\n")),
        ("old.txt", Item::File("viejo\n")),
        ("bin/run.sh", Item::Exec("#!/bin/sh\n")),
        ("link", Item::Link("a.txt")),
        ("dir/sub/x.txt", Item::File("x\n")),
        ("raro \"nombre\".txt", Item::File("q\n")),
        ("vacio/hondo", Item::Dir),
        ("privado", Item::Mode("p\n", 0o600)),
        ("tool.sh", Item::Mode("#!/bin/sh\n", 0o750)),
    ]);
    push(store, &t1, TxKind::Import, "importación");
    let mut t2 = t1.clone();
    t2.insert("a.txt".into(), Item::File("dos\n"));
    let moved = t2.remove("old.txt").unwrap();
    t2.insert("new.txt".into(), moved);
    push(store, &t2, TxKind::Land, "renombre y edición");
    let mut t3 = t2.clone();
    t3.insert("bin/run.sh".into(), Item::File("#!/bin/sh\n"));
    push(store, &t3, TxKind::Land, "quita el bit ejecutable");
    let mut t4 = t3.clone();
    t4.remove("dir/sub/x.txt");
    push(
        store,
        &t4,
        TxKind::Land,
        "borra el último archivo de dir/sub",
    );
    push(store, &t1, TxKind::Revert { of: TxId(2) }, "revierte @2");
    let mut t6 = t1.clone();
    t6.remove("a.txt");
    t6.insert("a.txt/dentro".into(), Item::Exec("#!/bin/sh\n"));
    t6.insert("link".into(), Item::File("ya no es enlace\n"));
    push(store, &t6, TxKind::Land, "un archivo se vuelve carpeta");
}

/// Every commit's tree equals the manifest of its `@N`: same paths, modes and content.
fn check_trees(store: &Store, repo: &Path, upto: u64) {
    let revs = out(repo, &["rev-list", "--reverse", "main"]);
    let revs: Vec<&str> = revs.lines().collect();
    assert_eq!(revs.len() as u64, upto);
    for (i, sha) in revs.iter().enumerate() {
        let n = i as u64 + 1;
        let manifest = store.manifest(TxId(n)).unwrap();
        let listing = out(repo, &["ls-tree", "-r", "-z", sha]);
        let mut seen = BTreeMap::new();
        for line in listing.split('\0').filter(|l| !l.is_empty()) {
            let (meta, path) = line.split_once('\t').unwrap();
            let mode = meta.split(' ').next().unwrap().to_string();
            seen.insert(path.to_string(), mode);
        }
        // Git holds no empty directories; the other entries are all there.
        let tracked = manifest
            .entries
            .iter()
            .filter(|(_, e)| e.kind != EntryKind::Dir);
        assert_eq!(seen.len(), tracked.clone().count(), "@{n}: número de rutas");
        for (path, entry) in tracked {
            let mode = seen
                .get(path.as_str())
                .unwrap_or_else(|| panic!("@{n}: falta {path}"));
            assert_eq!(mode, git_view(entry).unwrap().0, "@{n}: modo de {path}");
            let blob = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["cat-file", "blob", &format!("{sha}:{path}")])
                .output()
                .unwrap()
                .stdout;
            assert_eq!(Hash::of(&blob), entry.hash, "@{n}: contenido de {path}");
        }
        let message = out(repo, &["log", "-1", "--format=%B", sha]);
        assert_eq!(trailer(&message, "Jig-Tx"), Some(format!("@{n}").as_str()));
        let record = store.record(TxId(n)).unwrap();
        assert_eq!(
            trailer(&message, "Jig-Manifest"),
            Some(record.manifest.to_hex().as_str())
        );
    }
}

#[test]
fn every_change_becomes_a_commit_with_the_same_tree() {
    if !have_git() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "demo").unwrap();
    small_trunk(&store);
    let dest = tempfile::tempdir().unwrap();
    let repo = dest.path().join("espejo");
    let r = export(
        &store,
        &repo,
        &MirrorOpts {
            upto: store.tip(),
            push: None,
            marks: &[],
        },
    )
    .unwrap();
    assert_eq!(r["commits"], 6);
    check_trees(&store, &repo, 6);
    // Metadata: author from the person, trailers, revert link, one-line task, fixed committer.
    let log = out(&repo, &["log", "--format=%an|%ae|%cn|%ce|%at|%s", "main"]);
    assert!(log.contains("Ana ana|agente-uno+modelo-x@jig.invalid|jig|jig@jig.invalid|1700000003|renombre y edición"), "{log}");
    assert!(
        log.contains("agente uno|agente-uno+modelo-x@jig.invalid"),
        "{log}"
    );
    let head_message = out(
        &repo,
        &["log", "--format=%B", "--grep=Jig-Tx: @5", "-1", "main"],
    );
    assert!(head_message.contains("Jig-Reverts: @2"), "{head_message}");
    assert!(
        head_message.contains("Jig-Task: tarea con salto"),
        "{head_message}"
    );
    let two = out(
        &repo,
        &["log", "--format=%B", "--grep=Jig-Tx: @2", "-1", "main"],
    );
    assert!(
        two.contains("Jig-Human: Ana <ana>") && two.contains("Jig-Model: modelo-x"),
        "{two}"
    );
    // The work tree matches the tip.
    assert_eq!(out(&repo, &["status", "--porcelain"]), "");
    assert!(repo.join("a.txt/dentro").is_file());
}

#[test]
fn incremental_and_from_scratch_agree_and_rerun_adds_nothing() {
    if !have_git() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "demo").unwrap();
    small_trunk(&store);
    let dir = tempfile::tempdir().unwrap();
    let (full, step) = (dir.path().join("full"), dir.path().join("step"));
    let a = export(
        &store,
        &full,
        &MirrorOpts {
            upto: TxId(6),
            push: None,
            marks: &[],
        },
    )
    .unwrap();
    let b1 = export(
        &store,
        &step,
        &MirrorOpts {
            upto: TxId(2),
            push: None,
            marks: &[],
        },
    )
    .unwrap();
    assert_eq!(b1["commits"], 2);
    let b2 = export(
        &store,
        &step,
        &MirrorOpts {
            upto: TxId(6),
            push: None,
            marks: &[],
        },
    )
    .unwrap();
    assert_eq!(
        (b2["from_tx"].as_u64(), b2["commits"].as_u64()),
        (Some(2), Some(4))
    );
    assert_eq!(a["head"], b2["head"], "mismo tronco, mismos SHA");
    check_trees(&store, &step, 6);
    let again = export(
        &store,
        &step,
        &MirrorOpts {
            upto: TxId(6),
            push: None,
            marks: &[],
        },
    )
    .unwrap();
    assert_eq!(again["commits"], 0);
    assert_eq!(again["head"], a["head"]);
    // A mirror never goes back, and a foreign repository is refused.
    let back = export(
        &store,
        &step,
        &MirrorOpts {
            upto: TxId(3),
            push: None,
            marks: &[],
        },
    );
    assert!(back.is_err());
    let other = dir.path().join("otro");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("x"), "x").unwrap();
    assert!(
        export(
            &store,
            &other,
            &MirrorOpts {
                upto: TxId(1),
                push: None,
                marks: &[],
            }
        )
        .is_err()
    );
}

#[test]
fn push_sends_main_to_a_local_bare_remote() {
    if !have_git() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "demo").unwrap();
    small_trunk(&store);
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remoto.git");
    let init = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .status()
        .unwrap();
    assert!(init.success());
    let repo = dir.path().join("espejo");
    let r = export(
        &store,
        &repo,
        &MirrorOpts {
            upto: TxId(6),
            push: Some(remote.to_str().unwrap()),
            marks: &[],
        },
    )
    .unwrap();
    let theirs = out(&remote, &["rev-parse", "refs/heads/main"]);
    assert_eq!(theirs.trim(), r["head"].as_str().unwrap());
}

/// Names that only change case, on a disk that takes both for one (macOS).
#[test]
fn a_rename_that_only_changes_case_reaches_the_mirror_and_its_folder() {
    if !have_git() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "demo").unwrap();
    let t1 = state(&[
        ("Leeme.md", Item::File("x\n")),
        ("Dir/a.txt", Item::File("a\n")),
    ]);
    push(&store, &t1, TxKind::Import, "importación");
    let t2 = state(&[
        ("LEEME.md", Item::File("x\n")),
        ("dir/a.txt", Item::File("a\n")),
    ]);
    push(&store, &t2, TxKind::Land, "renombra");
    let dir = tempfile::tempdir().unwrap();
    // Both ways a mirror grows: at once, and one change after the other.
    for (name, bare, steps) in [
        ("full", false, &[2][..]),
        ("step", false, &[1, 2]),
        ("bare", true, &[1, 2]),
    ] {
        let repo = dir.path().join(name);
        for &upto in steps {
            let opts = MirrorOpts {
                upto: TxId(upto),
                push: None,
                marks: &[],
            };
            export_to(&store, &repo, &opts, bare).unwrap();
        }
        check_trees(&store, &repo, 2);
        if !bare {
            let listed = |at: &Path| {
                let mut names: Vec<String> = std::fs::read_dir(at)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n != ".git")
                    .collect();
                names.sort();
                names
            };
            assert_eq!(listed(&repo), ["LEEME.md", "dir"], "{name}");
            assert_eq!(out(&repo, &["status", "--porcelain"]), "", "{name}");
        }
    }
}
