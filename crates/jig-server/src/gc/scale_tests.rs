//! The bounds of a collection on an aged store. Apart from the other tests of `gc` because it writes
//! the history itself (`append_unsynced`, listed in `writer.rs`), in a project nobody else has open.

use super::*;

/// `count` changes of one file each over a tree of `files`, as `land` leaves them in the log.
fn history(project: &Project, files: usize, from: u64, count: u64) {
    use jig_types::{Author, ChangeOp, Entry, EntryKind, RelPath, TxId, TxKind, TxRecord};
    let store = &project.store;
    let entry = |text: String| Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: store.put_bytes(text.as_bytes()).unwrap(),
        size: text.len() as u64,
    };
    let mut tree = store.tip_manifest().unwrap().1;
    for id in from..from + count {
        let mut changes = Vec::new();
        let touched: Vec<usize> = match tree.entries.is_empty() {
            true => (0..files).collect(),
            false => vec![id as usize % files],
        };
        for i in touched {
            let path = RelPath::new(&format!("src/f{i}")).unwrap();
            let new = entry(format!("f{i} at {id}"));
            let op = match tree.entries.insert(path.clone(), new) {
                Some(old) => ChangeOp::Modify { from: old, to: new },
                None => ChangeOp::Add(new),
            };
            changes.push(jig_types::Change { path, op });
        }
        let manifest = store.put_manifest(&tree).unwrap();
        store
            .append_unsynced(&TxRecord {
                by_verifier: false,
                id: TxId(id),
                parent: TxId(id - 1),
                manifest,
                changes,
                kind: if id == 1 {
                    TxKind::Import
                } else {
                    TxKind::Land
                },
                motive: "historia".into(),
                task: String::new(),
                author: Author {
                    agent: "historia".into(),
                    model: None,
                    human: None,
                    responsible: None,
                },
                folder: None,
                time_unix_ms: now_ms(),
                dossier: Default::default(),
            })
            .unwrap();
        if id % 500 == 0 {
            store.sync_blobs().unwrap();
        }
    }
    store.sync_blobs().unwrap();
    store.sync_log().unwrap();
}

/// A project with `changes` changes and a folder that took `photos` photos; `(start, project)`.
fn aged(changes: u64, photos: usize) -> (tempfile::TempDir, tempfile::TempDir, Project, Duration) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let store = jig_store::Store::create(home.path(), "p").unwrap();
    let project = Project::from_store(home.path(), work.path(), store);
    history(&project, 200, 1, changes);
    let started = project.start("tarea", Some("a1"), None).unwrap();
    let folder = started["folder"].as_str().unwrap().to_string();
    project
        .with_folder(&folder, |ctx| {
            let base = ctx.card.base;
            let other = ctx.p.store.put_manifest(&Manifest::new())?;
            for i in 0..photos {
                ctx.card.add_photo([base, other][i % 2], "status");
            }
            ctx.save()
        })
        .unwrap();
    project.release(&folder, Some("a1")).unwrap();
    // What a week of operations leaves remembered: a file per request.
    for i in 0..changes * 3 / 2 {
        let shard = home.path().join(format!("requests/{:02x}", i % 256));
        if i < 256 {
            std::fs::create_dir_all(&shard).unwrap();
        }
        std::fs::write(shard.join(format!("{i}.json")), "{}").unwrap();
    }
    let mut times: Vec<Duration> = (0..9)
        .map(|_| {
            let began = Instant::now();
            let started = project.start("tarea", Some("a1"), None).unwrap();
            let took = began.elapsed();
            project
                .release(started["folder"].as_str().unwrap(), Some("a1"))
                .unwrap();
            took
        })
        .collect();
    times.sort();
    (home, work, project, times[times.len() / 2])
}

/// One `gc` with repack while another thread keeps asking for a folder: `(ms, longest wait)`.
fn collect_while_asked(project: &Project) -> (u64, Duration) {
    let done = std::sync::atomic::AtomicBool::new(false);
    let folder = project.list_cards().unwrap()[0].id.clone();
    std::thread::scope(|s| {
        let asking = s.spawn(|| {
            let mut worst = Duration::ZERO;
            let mut asked = 0u64;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let began = Instant::now();
                let waited = project
                    .with_folder(&folder, |ctx| {
                        let waited = began.elapsed();
                        // Work goes on while it collects: new contents and a card that changes.
                        let text = format!("asked {asked} {}", now_ms());
                        ctx.p.store.put_bytes(text.as_bytes())?;
                        Ok(waited)
                    })
                    .unwrap();
                worst = worst.max(waited);
                asked += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            worst
        });
        let out = project
            .gc(&GcOptions {
                repack: true,
                grace: Duration::ZERO,
                ..GcOptions::default()
            })
            .unwrap();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        (out["ms"].as_u64().unwrap(), asking.join().unwrap())
    })
}

/// The acceptance bounds, on a store with 20,000 changes (`JIG_CHANGES`, `JIG_PHOTOS`):
/// `cargo test --release -p jig-server --lib bounds_on_an_aged_store -- --ignored --nocapture`
#[test]
#[ignore = "slow: builds a history of 20,000 changes"]
fn start_and_gc_bounds_on_an_aged_store() {
    let env = |name: &str, or: u64| std::env::var(name).map_or(or, |n| n.parse().unwrap());
    let (changes, photos) = (env("JIG_CHANGES", 20_000), env("JIG_PHOTOS", 10_000));
    let (_h0, _w0, _young, young) = aged(10, 0);
    let (_h, _w, project, old) = aged(changes, photos as usize);
    println!("start: {young:?} with 10 changes, {old:?} with {changes} and {photos} photos");
    let first = collect_while_asked(&project);
    history(&project, 200, changes + 1, 100);
    let second = collect_while_asked(&project);
    let third = collect_while_asked(&project);
    for (run, (ms, worst)) in [
        ("first", first),
        ("after 100 more", second),
        ("idle", third),
    ] {
        println!("gc {run}: {ms} ms, longest wait of a request {worst:?}");
    }
    for (_, worst) in [first, second, third] {
        assert!(
            worst < Duration::from_millis(100),
            "a request waited {worst:?}"
        );
    }
    assert!(third.0 * 3 < first.0, "a pass with nothing to do is cheap");
}
