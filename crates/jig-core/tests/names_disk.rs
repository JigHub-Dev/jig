//! The name rule against the disk the tests run on. It says something on a disk that folds names
//! (APFS on a Mac); on a case-sensitive one there is nothing to take for something else.
#![cfg(unix)]

use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use jig_core::Glob;
use jig_fs::Names;
use jig_types::{RelPath, check_case_collisions, name_key};
use unicode_normalization::UnicodeNormalization;

fn folds(root: &Path) -> bool {
    std::fs::write(root.join("probe"), "").unwrap();
    let folds = root.join("PROBE").exists();
    std::fs::remove_file(root.join("probe")).unwrap();
    assert!(
        folds || !cfg!(target_os = "macos"),
        "these tests need a case-insensitive volume"
    );
    folds
}

/// The characters a disk can fold: the planes with letters, marks and compatibility forms, without
/// the ideographs and private use, which have no other spelling and would take most of the time.
fn candidates() -> impl Iterator<Item = char> {
    [
        1..0x3400,
        0xA000..0xE000,
        0xF900..0x2_0000,
        0x2_F800..0x2_FA20,
        0xE_0000..0xE_0200,
    ]
    .into_iter()
    .flatten()
    .filter_map(char::from_u32)
}

/// The other spellings of `c`: what normalization, folding and the case mappings make of it.
fn spellings(c: char) -> Vec<String> {
    let s = c.to_string();
    let mut all = vec![
        s.nfd().collect::<String>(),
        s.nfc().collect(),
        s.to_uppercase(),
        s.to_lowercase(),
        name_key(&s),
        name_key(&s).nfd().collect(),
        name_key(&s).to_uppercase(),
    ];
    all.retain(|v| *v != s && !v.is_empty() && !v.contains(['/', '\0', '.', ' ']));
    all.sort();
    all.dedup();
    all
}

/// Where a probe for `c` goes: one directory per bucket, since APFS creates ever more slowly in a
/// huge one. Spellings a disk could confuse share their compatibility folding, so also the bucket.
fn bucket(root: &Path, c: char) -> std::path::PathBuf {
    let loose: String = name_key(&std::iter::once(c).nfkc().collect::<String>())
        .nfkd()
        .collect();
    let first = name_key(&loose).chars().next().map_or(0, u32::from);
    root.join(format!("b{}", first % 251))
}

/// Every single character: whenever the disk takes one name for another, so does jig.
#[test]
fn whatever_the_disk_takes_for_one_name_has_one_key() {
    let tmp = tempfile::tempdir().unwrap();
    if !folds(tmp.path()) {
        return;
    }
    // inode of each name created, to say which one the disk took a later name for.
    let mut made: HashMap<u64, String> = HashMap::new();
    let mut same = 0usize;
    let mut missed = Vec::new();
    for c in candidates().filter(|c| *c != '/') {
        let name = format!("z{c}z");
        let dir = bucket(tmp.path(), c);
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.join(&name);
        match std::fs::File::create_new(&at) {
            Ok(f) => {
                made.insert(f.metadata().unwrap().ino(), name);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let other = &made[&std::fs::symlink_metadata(&at).unwrap().ino()];
                same += 1;
                if name_key(other) != name_key(&name) {
                    missed.push((other.clone(), name));
                }
            }
            // Not a name on this disk (unassigned code points).
            Err(_) => {}
        }
    }
    // Spellings of several characters (`ss` for `ß`) that the single ones above do not cover.
    for c in candidates() {
        // The compatibility form too: not a spelling jig claims, asked of the disk anyway.
        let compatible: String = std::iter::once(c).nfkc().collect();
        for v in spellings(c).into_iter().chain([compatible]) {
            if v.contains(['/', '\0']) {
                continue;
            }
            let (name, other) = (format!("z{c}z"), format!("z{v}z"));
            let dir = bucket(tmp.path(), c);
            let Ok(there) = std::fs::symlink_metadata(dir.join(&other)) else {
                continue;
            };
            let Ok(mine) = std::fs::symlink_metadata(dir.join(&name)) else {
                continue;
            };
            if mine.ino() == there.ino() && name_key(&name) != name_key(&other) {
                missed.push((name, other));
            }
        }
    }
    println!(
        "{} names created, {same} taken for an earlier one",
        made.len()
    );
    assert!(made.len() > 20_000 && same > 1_000);
    assert!(
        missed.is_empty(),
        "one name for the disk, two for jig: {} {:?}",
        missed.len(),
        &missed[..missed.len().min(40)]
    );
}

/// For every character that folding or normalization changes, a protected path and each other
/// spelling of it: the zone covers the spelling, the two cannot be in one tree, and where the disk
/// takes one for the other nothing is written or removed through it.
#[test]
fn every_other_spelling_of_a_protected_path_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let folds = folds(tmp.path());
    let (mut pairs, mut aliased, mut characters) = (0usize, 0usize, 0usize);
    for c in (1..=0x10FFFF_u32)
        .filter_map(char::from_u32)
        .filter(|c| !matches!(c, '/' | '*' | '?' | '[' | ']' | '{' | '}' | '\\'))
    {
        let s = c.to_string();
        if name_key(&s) == s && s.nfd().eq(s.chars()) {
            continue;
        }
        characters += 1;
        let dir = format!("z{c}z");
        let protected = RelPath::new(&format!("{dir}/ledger")).unwrap();
        let zone = Glob::new(&format!("{dir}/**")).unwrap();
        // The entry on disk, under its NFC name as jig writes it.
        let root = tmp.path().join("d");
        let written = folds && std::fs::create_dir_all(protected.to_fs_path(&root)).is_ok();
        for v in spellings(c) {
            if v.contains(['*', '?', '[', ']', '{', '}', '\\']) {
                continue;
            }
            let other = RelPath::new(&format!("z{v}z/evil")).unwrap();
            let other_dir = other.parent().unwrap();
            let protected_dir = protected.parent().unwrap();
            if other_dir == protected_dir {
                continue; // NFC already made them one path.
            }
            pairs += 1;
            assert_eq!(name_key(&v), name_key(&s), "{c:?} {v:?}");
            assert!(zone.matches(other.as_str()), "zone {c:?} misses {v:?}");
            let back = Glob::new(&format!("{}/**", other_dir.as_str())).unwrap();
            assert!(back.matches(protected.as_str()), "zone {v:?} misses {c:?}");
            assert!(
                check_case_collisions([&protected, &other]).is_err(),
                "{c:?} and {v:?} fit in one tree"
            );
            if written && root.join(other_dir.as_str()).exists() {
                aliased += 1;
                let found = Names::default().aliased(&root, other.as_str()).unwrap();
                assert_eq!(
                    found.as_deref(),
                    Some(other_dir.as_str()),
                    "{c:?}: writing {v:?} would go into it"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
    println!("{characters} characters, {pairs} spellings, {aliased} taken by the disk for another");
    assert!(characters > 3_000 && pairs > 2_000);
    assert!(!folds || aliased > 1_000);
}

/// Every code point between two letters: the disk ignores none, and neither does the key.
#[test]
fn no_code_point_is_left_out_of_a_collision_key() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("ab"), "").unwrap();
    let mut wrong = Vec::new();
    for c in (1..=0x10FFFF_u32).filter_map(char::from_u32) {
        if c == '/' {
            continue;
        }
        let name = format!("a{c}b");
        let disk = std::fs::symlink_metadata(tmp.path().join(&name)).is_ok();
        if disk != (name_key(&name) == "ab") {
            wrong.push(u32::from(c));
        }
    }
    assert!(wrong.is_empty(), "{wrong:X?}");
}

/// Short random names of awkward characters and their variants: whatever the disk takes for one
/// has one key (the blind review's fuzz, a fixed number of rounds).
#[test]
fn random_names_the_disk_merges_share_a_key() {
    let alphabet: Vec<char> = "AaIiSsKk=\u{338}\u{df}\u{1e9e}\u{17f}\u{130}\u{131}\u{212a}\u{212b}\u{c5}\u{e9}\u{300}\u{301}\u{307}\u{308}\u{323}\u{342}\u{345}\u{34f}\u{374}\u{37e}\u{391}\u{3b1}\u{399}\u{3b9}\u{1fbe}\u{3a3}\u{3c2}\u{390}\u{1fb3}\u{1f80}\u{1ffc}\u{3d0}\u{3f4}\u{1e9b}\u{149}\u{1f0}\u{587}\u{fb00}\u{fb05}\u{1100}\u{1161}\u{11a8}\u{ac00}\u{13a0}\u{ab70}\u{10400}\u{10428}\u{1c80}\u{a64b}\u{2160}\u{24b6}\u{ff21}\u{1c5}\u{200d}\u{ad}\u{fe0f}\u{f900}\u{2f800}\u{340}\u{2764}"
        .chars()
        .collect();
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let tmp = tempfile::tempdir().unwrap();
    for _ in 0..3000 {
        let name: String = (0..=next(3))
            .map(|_| alphabet[next(alphabet.len())])
            .collect();
        let file = tmp.path().join(format!("z{name}z"));
        if std::fs::write(&file, "").is_err() {
            continue;
        }
        let nfd: Vec<char> = name.nfd().collect();
        let mut others = vec![
            name.to_uppercase(),
            name.to_lowercase(),
            nfd.iter().collect(),
            name.nfc().collect(),
            name.nfkc().collect(),
            name_key(&name),
        ];
        for i in 0..nfd.len().saturating_sub(1) {
            let mut swapped = nfd.clone();
            swapped.swap(i, i + 1);
            others.push(swapped.into_iter().collect());
        }
        for other in others {
            if other.is_empty() || other.contains(['/', '\0']) {
                continue;
            }
            if std::fs::symlink_metadata(tmp.path().join(format!("z{other}z"))).is_ok() {
                assert_eq!(name_key(&name), name_key(&other), "{name:?} {other:?}");
            }
        }
        std::fs::remove_file(&file).unwrap();
    }
}
