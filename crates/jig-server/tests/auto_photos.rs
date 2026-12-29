//! Automatic photos: `jigd` photographs a folder by itself once it stops changing, never while an
//! operation holds it, and keeps them within limits of their own.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Daemon, read, send_and_forget, synthetic_project, wait_until, warm_up, write};
use serde_json::{Value, json};

const QUIET: &str = "quiet_ms = 300\nmax_gap_ms = 2000\nmin_gap_ms = 100\npoll_ms = 500\n";
/// Longer than the quiet spell and the pause between looks: what would be photographed has been.
const SETTLED: Duration = Duration::from_millis(2500);

/// A server with these `[auto_photos]` and a project `demo`.
fn server(tuning: &str) -> Daemon {
    let mut d = Daemon::launch();
    d.stop();
    let room = if tuning.contains("min_free_mb") {
        ""
    } else {
        "min_free_mb = 0\n"
    };
    std::fs::write(
        d.home.path().join("jigd.toml"),
        format!("[auto_photos]\n{room}{tuning}"),
    )
    .unwrap();
    d.restart();
    let p = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", p.path(), false);
    d
}

fn photos(d: &Daemon, folder: &str) -> Vec<Value> {
    d.ok("photos", json!({"folder": folder}))["photos"]
        .as_array()
        .unwrap()
        .clone()
}

fn autos(d: &Daemon, folder: &str) -> Vec<Value> {
    let mut all = photos(d, folder);
    all.retain(|p| p["reason"] == "auto");
    all
}

fn next_auto(d: &Daemon, folder: &str, after: u64) -> u64 {
    let mut found = 0;
    assert!(
        wait_until(Duration::from_secs(30), || {
            found = autos(d, folder)
                .last()
                .and_then(|p| p["photo"].as_u64())
                .filter(|id| *id > after)
                .unwrap_or(0);
            found > 0
        }),
        "no automatic photo after {after}: {:?}",
        photos(d, folder)
    );
    found
}

fn undo(d: &Daemon, folder: &str, photo: u64) -> Value {
    d.ok("undo", json!({"folder": folder, "photo": photo}))
}

#[test]
fn what_was_written_and_deleted_without_jig_comes_back() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "new/draft.txt", "work\n");
    write(&path, "a.txt", "changed\n");
    std::fs::remove_file(path.join("README.md")).unwrap();
    let kept = next_auto(&d, &f, 0);
    std::thread::sleep(SETTLED);
    // Everything is lost by hand.
    std::fs::remove_dir_all(path.join("new")).unwrap();
    write(&path, "a.txt", "ruined\n");
    write(&path, "README.md", "back?\n");
    let done = undo(&d, &f, kept);
    assert_eq!(read(&path, "new/draft.txt"), "work\n");
    assert_eq!(read(&path, "a.txt"), "changed\n");
    assert!(!path.join("README.md").exists());
    // And what was there just before is in a photo too.
    undo(&d, &f, done["safety_photo"].as_u64().unwrap());
    assert_eq!(read(&path, "a.txt"), "ruined\n");
    assert_eq!(read(&path, "README.md"), "back?\n");
}

#[test]
fn a_folder_left_alone_gets_no_more_photos_and_a_released_one_none() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "x.txt", "1\n");
    let kept = next_auto(&d, &f, 0);
    std::thread::sleep(SETTLED);
    assert_eq!(autos(&d, &f).len(), 1);
    d.ok("release", json!({"folder": f, "discard": true}));
    // `release` found the folder as the automatic photo: it is its own now.
    let released = photos(&d, &f);
    assert_eq!(released.last().unwrap()["photo"], kept);
    assert_eq!(released.last().unwrap()["reason"], "release");
    write(&path, "y.txt", "2\n");
    std::thread::sleep(SETTLED);
    assert_eq!(photos(&d, &f), released);
}

#[test]
fn a_new_directory_is_watched_and_folders_are_followed_after_a_restart() {
    let mut d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "deep/er/one.txt", "1\n");
    let first = next_auto(&d, &f, 0);
    write(&path, "deep/er/two.txt", "2\n");
    let second = next_auto(&d, &f, first);
    d.stop();
    write(&path, "deep/er/three.txt", "3\n");
    d.restart();
    let third = next_auto(&d, &f, second);
    write(&path, "deep/er/four.txt", "4\n");
    next_auto(&d, &f, third);
}

#[test]
fn writing_without_a_pause_still_gets_photos_but_not_one_per_write() {
    // `min_gap_ms` is what bounds how often: long enough here to be measured.
    let d = server("quiet_ms = 300\nmax_gap_ms = 2000\nmin_gap_ms = 2000\npoll_ms = 500\n");
    let (f, path) = d.start("demo", "t", "a1");
    let started = Instant::now();
    let mut i = 0;
    while started.elapsed() < Duration::from_secs(7) {
        write(&path, &format!("burst/{i}.txt"), "x\n");
        i += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
    let taken = autos(&d, &f).len();
    let most = started.elapsed().as_secs() as usize / 2 + 1;
    assert!((1..=most).contains(&taken), "{taken} photos for {i} writes");
}

#[test]
fn ignored_and_generated_files_neither_enter_nor_cause_one() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    std::thread::sleep(SETTLED);
    let before = photos(&d, &f);
    write(&path, "target/debug/out.bin", "built\n");
    write(&path, ".env", "K=v\n");
    let generated = path.join(".jig/generated-ignore");
    let mut listed = std::fs::read_to_string(&generated).unwrap_or_default();
    listed.push_str("generated.txt\n");
    std::fs::write(generated, listed).unwrap();
    write(&path, "generated.txt", "made by jig\n");
    std::thread::sleep(SETTLED);
    assert_eq!(photos(&d, &f), before);
    write(&path, "real.txt", "mine\n");
    let kept = next_auto(&d, &f, 0);
    let files = photos(&d, &f);
    let count = |id: u64| {
        files.iter().find(|p| p["photo"] == id).unwrap()["files"]
            .as_u64()
            .unwrap()
    };
    let first = before[0]["photo"].as_u64().unwrap();
    assert_eq!(count(kept), count(first) + 1, "{files:?}");
}

#[test]
fn twenty_agents_writing_at_once_each_keep_their_own() {
    let d = server(QUIET);
    let folders: Vec<_> = (0..20)
        .map(|i| d.start("demo", &format!("t{i}"), &format!("a{i}")))
        .collect();
    // What each holds before anything is written: a snapshot of all of it holds 30 files more.
    let held: Vec<u64> = (folders.iter())
        .map(|(f, _)| photos(&d, f).last().unwrap()["files"].as_u64().unwrap())
        .collect();
    std::thread::scope(|s| {
        for (i, (_, path)) in folders.iter().enumerate() {
            s.spawn(move || {
                for n in 0..30 {
                    write(
                        path,
                        &format!("work/{n}.txt"),
                        &format!("agent {i} file {n}\n"),
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
    });
    for (i, (f, path)) in folders.iter().enumerate() {
        let whole = |d: &Daemon| {
            autos(d, f)
                .last()
                .is_some_and(|p| p["files"].as_u64() >= Some(held[i] + 30))
        };
        assert!(
            wait_until(Duration::from_secs(60), || whole(&d)),
            "agent {i}"
        );
        std::thread::sleep(Duration::from_millis(500));
        let kept = autos(&d, f).last().unwrap()["photo"].as_u64().unwrap();
        let done = undo(&d, f, kept);
        assert_eq!(
            (done["written"].as_u64(), done["deleted"].as_u64()),
            (Some(0), Some(0)),
            "agent {i}: the last photo is not what the folder holds"
        );
        assert_eq!(read(path, "work/29.txt"), format!("agent {i} file 29\n"));
    }
}

#[test]
fn a_server_killed_while_it_photographs_loses_nothing_and_goes_on() {
    let mut d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    let mut last = 0;
    for (round, after_ms) in [280u64, 320, 360, 420, 500, 650].into_iter().enumerate() {
        for i in 0..600 {
            let body = format!("round {round} file {i} {}\n", "x".repeat(2000));
            write(&path, &format!("big/{i}.txt"), &body);
        }
        std::thread::sleep(Duration::from_millis(after_ms));
        d.crash_and_restart();
        last = next_auto(&d, &f, last);
        // Every photo the card names can still be read and counted.
        assert!(photos(&d, &f).iter().all(|p| p["files"].is_u64()));
    }
    std::fs::remove_dir_all(path.join("big")).unwrap();
    undo(&d, &f, last);
    for i in [0, 299, 599] {
        assert!(read(&path, &format!("big/{i}.txt")).starts_with("round 5 "));
    }
}

#[test]
fn the_setting_turns_them_off() {
    let d = server(QUIET);
    std::fs::write(d.home.path().join("config"), "auto_photos = off\n").unwrap();
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "x.txt", "1\n");
    std::thread::sleep(SETTLED);
    assert_eq!(autos(&d, &f), Vec::<Value>::new());
    // What an order photographs is as before.
    d.ok("status", json!({"folder": f}));
    assert_eq!(photos(&d, &f).last().unwrap()["reason"], "status");
    std::fs::write(d.home.path().join("config"), "auto_photos = on\n").unwrap();
    write(&path, "y.txt", "2\n");
    d.ok("folders", json!({"project": "demo"}));
    next_auto(&d, &f, 0);
}

#[test]
fn nothing_is_photographed_while_a_land_holds_the_folder() {
    let mut d = Daemon::launch();
    d.stop();
    std::fs::write(
        d.home.path().join("jigd.toml"),
        format!("[auto_photos]\nmin_free_mb = 0\n{QUIET}"),
    )
    .unwrap();
    d.restart();
    let p = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"true\"\n[batch]\nwindow_ms = 4000\n",
    )]);
    d.import("demo", p.path(), true);
    let (f, path) = d.start("demo", "t", "a1");
    warm_up(&d);
    write(&path, "x.txt", "1\n");
    let before = autos(&d, &f).len();
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let sent = now_ms();
    let stream = send_and_forget(
        &d.socket(),
        "land-slow",
        "land",
        json!({"folder": f, "motive": "m"}),
    );
    std::thread::sleep(Duration::from_millis(500));
    write(&path, "during.txt", "2\n");
    let mut answer = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut answer).unwrap();
    let answered = now_ms();
    assert!(answer.contains("\"ok\":true"), "{answer}");
    assert!(
        answered - sent >= 3000,
        "the land did not wait, so this proves nothing: {} ms",
        answered - sent
    );
    // Once the folder is free, they go on.
    write(&path, "after.txt", "3\n");
    next_auto(&d, &f, 0);
    let during: Vec<Value> = autos(&d, &f)
        .into_iter()
        .skip(before)
        .filter(|p| {
            let at = p["time"].as_u64().unwrap();
            at > sent + 100 && at < answered - 100
        })
        .collect();
    assert_eq!(during, Vec::<Value>::new());
}

#[test]
fn the_limit_trims_only_the_automatic_ones() {
    let d = server(&format!("{QUIET}keep = 2\n"));
    let (f, path) = d.start("demo", "t", "a1");
    let mut ordered = Vec::new();
    let mut last = 0;
    for i in 0..5 {
        write(&path, "x.txt", &format!("auto {i}\n"));
        last = next_auto(&d, &f, last);
        write(&path, "y.txt", &format!("order {i}\n"));
        d.ok("status", json!({"folder": f}));
        ordered.push(photos(&d, &f).last().unwrap()["photo"].as_u64().unwrap());
        std::thread::sleep(SETTLED);
    }
    assert!(autos(&d, &f).len() <= 3, "{:?}", photos(&d, &f));
    let left: Vec<u64> = photos(&d, &f)
        .iter()
        .filter_map(|p| p["photo"].as_u64())
        .collect();
    assert!(
        ordered.iter().all(|id| left.contains(id)),
        "{ordered:?} {left:?}"
    );
}

#[test]
fn a_full_disk_stops_them_and_says_so_once() {
    let mut d = server("quiet_ms = 300\nmin_free_mb = 1000000000\n");
    let log = d.home.path().join("test.log");
    d.log = Some(log.clone());
    d.crash_and_restart();
    let (f, path) = d.start("demo", "t", "a1");
    for i in 0..3 {
        write(&path, "x.txt", &format!("{i}\n"));
        std::thread::sleep(Duration::from_millis(1200));
    }
    assert_eq!(autos(&d, &f), Vec::<Value>::new());
    let status = d.ok("status", json!({"folder": f}));
    let notices = status["notices"].to_string();
    assert!(
        notices.contains("disk") || notices.contains("disco"),
        "{status}"
    );
    assert_eq!(said(&log), 1, "{}", std::fs::read_to_string(&log).unwrap());
}

fn said(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap()
        .matches("fotos automáticas paradas")
        .count()
}

/// With no inotify watches left the folder is looked at from time to time, and the log says it.
#[cfg(target_os = "linux")]
#[test]
fn without_watches_left_a_folder_is_looked_at_from_time_to_time() {
    let mut d = server(&format!("{QUIET}max_watches = 3\n"));
    let log = d.home.path().join("test.log");
    d.log = Some(log.clone());
    d.crash_and_restart();
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "x.txt", "1\n");
    let first = next_auto(&d, &f, 0);
    write(&path, "src/mod1/file0.rs", "// deep\n");
    next_auto(&d, &f, first);
    let said = std::fs::read_to_string(&log).unwrap();
    assert_eq!(said.matches("no se puede vigilar").count(), 1, "{said}");
}

/// Bytes no compression shrinks, different for each `seed`.
fn noise(seed: u8, len: usize) -> Vec<u8> {
    let mut state = u64::from(seed).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

/// Leaves `demo` with room for `more` bytes and no more.
fn limit(d: &Daemon, more: u64) {
    let used = d.ok("usage", json!({"project": "demo"}))["used_bytes"]
        .as_u64()
        .unwrap();
    d.ok(
        "project_quota",
        json!({"project": "demo", "quota_bytes": used + more}),
    );
}

#[test]
fn an_automatic_photo_never_makes_a_land_or_an_ordered_photo_fail() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    limit(&d, 300_000);
    // Kept by itself: it takes most of the room.
    write(&path, "stays.txt", "of every photo\n");
    std::fs::write(path.join("first.bin"), noise(1, 200_000)).unwrap();
    next_auto(&d, &f, 0);
    std::fs::remove_file(path.join("first.bin")).unwrap();
    std::fs::write(path.join("second.bin"), noise(2, 200_000)).unwrap();
    d.ok("photo", json!({"folder": f}));
    std::fs::remove_file(path.join("second.bin")).unwrap();
    d.ok("photo", json!({"folder": f}));
    limit(&d, 300_000);
    std::fs::write(path.join("third.bin"), noise(3, 200_000)).unwrap();
    next_auto(&d, &f, 0);
    std::fs::remove_file(path.join("third.bin")).unwrap();
    std::fs::write(path.join("wanted.bin"), noise(4, 200_000)).unwrap();
    d.ok(
        "land",
        json!({"folder": f, "motive": "it fits without them"}),
    );
}

#[test]
fn an_automatic_photo_that_does_not_fit_is_left_out() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    limit(&d, 100_000);
    std::fs::write(path.join("big.bin"), noise(5, 200_000)).unwrap();
    std::thread::sleep(SETTLED);
    assert!(autos(&d, &f).is_empty(), "{:?}", photos(&d, &f));
    std::fs::remove_file(path.join("big.bin")).unwrap();
    write(&path, "small.txt", "fits\n");
    next_auto(&d, &f, 0);
    d.ok("land", json!({"folder": f, "motive": "small"}));
}

#[test]
fn a_land_short_of_room_for_one_photo_drops_one_and_keeps_the_rest() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    // Three automatic photos, each with 100 000 bytes of its own.
    let mut after = 0;
    for seed in 1..=3 {
        write(&path, "step.txt", &format!("{seed}\n"));
        std::fs::write(path.join("kept.bin"), noise(seed, 100_000)).unwrap();
        after = next_auto(&d, &f, after);
        std::thread::sleep(SETTLED);
    }
    std::fs::remove_file(path.join("kept.bin")).unwrap();
    after = next_auto(&d, &f, after);
    std::thread::sleep(SETTLED);
    let ids = |d: &Daemon| -> Vec<u64> {
        (autos(d, &f).iter())
            .filter_map(|p| p["photo"].as_u64())
            .filter(|id| *id <= after)
            .collect()
    };
    let before = ids(&d);
    // The one with the first content, and nothing else, has to go.
    let first = before[before.len() - 4];
    // An order that nothing would make fit drops none.
    limit(&d, 50_000);
    std::fs::write(path.join("huge.bin"), noise(8, 2_000_000)).unwrap();
    let refused = d.err("land", json!({"folder": f, "motive": "too big"}));
    assert_eq!(refused["code"], "QuotaExceeded", "{refused}");
    assert_eq!(ids(&d), before);
    std::fs::remove_file(path.join("huge.bin")).unwrap();
    std::fs::write(path.join("wanted.bin"), noise(9, 100_000)).unwrap();
    d.ok("land", json!({"folder": f, "motive": "room for one"}));
    let mut expected = before;
    expected.retain(|id| *id != first);
    assert_eq!(ids(&d), expected);
}

#[test]
fn photos_of_what_changed_hold_what_the_folder_holds() {
    let d = server(QUIET);
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "one/a.txt", "1\n");
    let mut last = next_auto(&d, &f, 0);
    let steps: [&dyn Fn(); 7] = [
        &|| write(&path, "one/a.txt", "changed\n"),
        &|| write(&path, "new/deep/er/b.txt", "2\n"),
        &|| write(&path, "new/deep/er/c.txt", "3\n"),
        &|| std::fs::rename(path.join("new"), path.join("moved")).unwrap(),
        &|| std::fs::remove_dir_all(path.join("moved/deep")).unwrap(),
        &|| {
            std::fs::remove_dir_all(path.join("one")).unwrap();
            write(&path, "one", "a file now\n");
        },
        &|| {
            write(&path, "tmp", "saved by renaming\n");
            std::fs::rename(path.join("tmp"), path.join("a.txt")).unwrap();
        },
    ];
    for (i, step) in steps.iter().enumerate() {
        step();
        last = next_auto(&d, &f, last);
        // A photo that looks at the whole folder and finds the same is the same photo.
        let whole = d.ok("photo", json!({"folder": f, "reason": "whole"}));
        assert_eq!(whole["photo"], last, "step {i}: {whole}");
    }
}

const CHECK: Duration = Duration::from_secs(4);

/// A folder with `apart/x.txt` in a photo, and another name of that file outside: what is written by it
/// changes `apart/x.txt` and the watcher of the folder is told nothing. In a directory of its own: one
/// where files come and go is read whole.
fn with_a_name_outside(d: &Daemon) -> (String, PathBuf, PathBuf, u64) {
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "apart/x.txt", "first\n");
    let outside = d.work.path().join("outside.txt");
    std::fs::hard_link(path.join("apart/x.txt"), &outside).unwrap();
    let first = next_auto(d, &f, 0);
    std::thread::sleep(SETTLED);
    // What was written just before a photo is read again by the next one: `apart/x.txt` no longer is.
    write(&path, "z.txt", "later\n");
    let last = next_auto(d, &f, first);
    std::thread::sleep(SETTLED);
    (f, path, outside, last)
}

fn checked_often() -> Daemon {
    server(&format!("{QUIET}whole_ms = {}\n", CHECK.as_millis()))
}

#[test]
fn a_change_no_watcher_tells_is_kept_once() {
    // Only a folder where something was done since is looked at whole: it must not be before the
    // change is made.
    let every = Duration::from_secs(12);
    let d = server(&format!("{QUIET}whole_ms = {}\n", every.as_millis()));
    let (f, path, outside, last) = with_a_name_outside(&d);
    std::fs::write(&outside, "untold\n").unwrap();
    let kept = next_auto(&d, &f, last);
    std::thread::sleep(every * 2);
    assert_eq!(autos(&d, &f).last().unwrap()["photo"], kept, "only once");
    write(&path, "apart/x.txt", "ruined\n");
    undo(&d, &f, kept);
    assert_eq!(read(&path, "apart/x.txt"), "untold\n");
}

#[test]
fn a_change_the_watcher_lost_among_others_is_kept() {
    let d = checked_often();
    let (f, path, outside, last) = with_a_name_outside(&d);
    std::fs::write(&outside, "lost\n").unwrap();
    write(&path, "y.txt", "told\n");
    next_auto(&d, &f, last);
    std::thread::sleep(CHECK * 2);
    let kept = autos(&d, &f).last().unwrap()["photo"].as_u64().unwrap();
    write(&path, "apart/x.txt", "ruined\n");
    undo(&d, &f, kept);
    assert_eq!(read(&path, "apart/x.txt"), "lost\n");
    assert_eq!(read(&path, "y.txt"), "told\n");
}

#[test]
fn a_change_the_watcher_lost_is_kept_while_the_work_goes_on() {
    let d = checked_often();
    let (f, path, outside, mut last) = with_a_name_outside(&d);
    std::fs::write(&outside, "lost\n").unwrap();
    let started = Instant::now();
    for i in 0.. {
        write(&path, "y.txt", &format!("{i}\n"));
        last = next_auto(&d, &f, last);
        if started.elapsed() > CHECK * 2 {
            break;
        }
    }
    write(&path, "apart/x.txt", "ruined\n");
    undo(&d, &f, last);
    assert_eq!(read(&path, "apart/x.txt"), "lost\n");
}
