//! A hostile client of `history_pack`: records crafted byte by byte and sent to a real `jigd`.
//! Every bad lot must be refused and leave nothing behind. Each lot carries a good content too, so
//! that a lot stored in part is seen.
//!
//! A record: `flags u8` (1 delta, 2 zstd), the logical BLAKE3, the base hash (deltas
//! only), `size u64`, `len u32`, the payload. Flag 4 (manifest) is reserved. `data` is base64 of the records, one after another.

mod common;

use jig_fs::os::UnixStream;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Daemon, synthetic_project, write};
use jig_types::Hash;
use serde_json::{Value, json};

const DELTA: u8 = 1;
const ZSTD: u8 = 2;
const MANIFEST: u8 = 4;
const MIB: usize = 1 << 20;
const DATA_MAX: usize = 3 * MIB;

#[derive(Clone)]
struct Rec {
    flags: u8,
    hash: Hash,
    base: Option<Hash>,
    size: u64,
    payload: Vec<u8>,
}

impl Rec {
    fn bytes(&self) -> Vec<u8> {
        let mut out = vec![self.flags];
        out.extend_from_slice(&self.hash.0);
        if let Some(base) = self.base {
            out.extend_from_slice(&base.0);
        }
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

fn zstd(bytes: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(bytes, 3).unwrap()
}

fn full(content: &[u8]) -> Rec {
    Rec {
        flags: 0,
        hash: Hash::of(content),
        base: None,
        size: content.len() as u64,
        payload: content.to_vec(),
    }
}

fn zfull(content: &[u8]) -> Rec {
    Rec {
        flags: ZSTD,
        payload: zstd(content),
        ..full(content)
    }
}

fn varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// The delta that copies the whole base and appends `tail`.
fn append(base_len: usize, tail: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(&mut out, base_len as u64);
    varint(&mut out, (base_len + tail.len()) as u64);
    out.push(1);
    varint(&mut out, 0);
    varint(&mut out, base_len as u64);
    out.push(0);
    varint(&mut out, tail.len() as u64);
    out.extend_from_slice(tail);
    out
}

/// The record of `base` followed by `tail`, as a delta, and that content.
fn grown(base: &[u8], tail: &[u8]) -> (Rec, Vec<u8>) {
    let content = [base, tail].concat();
    let rec = Rec {
        flags: DELTA,
        hash: Hash::of(&content),
        base: Some(Hash::of(base)),
        size: content.len() as u64,
        payload: append(base.len(), tail),
    };
    (rec, content)
}

fn innocent() -> Vec<u8> {
    "una línea que no molesta a nadie\n".repeat(20).into_bytes()
}

fn good() -> Vec<u8> {
    "contenido bueno que acompaña a lo malo\n"
        .repeat(4)
        .into_bytes()
}

fn encoded(records: &[Rec]) -> String {
    let raw: Vec<u8> = records.iter().flat_map(Rec::bytes).collect();
    STANDARD.encode(raw)
}

struct Server {
    d: Daemon,
}

impl Server {
    fn new() -> Server {
        let d = Daemon::launch();
        d.ok("project_create", json!({"project": "p"}));
        Server { d }
    }

    fn send(&self, data: &str) -> Value {
        self.d.call(
            "history_pack",
            json!({"project": "p", "new": false, "data": data}),
        )
    }

    fn accept(&self, records: &[Rec]) {
        let reply = self.send(&encoded(records));
        assert_eq!(reply["ok"], true, "a good lot was refused: {reply}");
    }

    fn missing(&self, project: &str, hashes: &[Hash]) -> usize {
        let hashes: Vec<String> = hashes.iter().map(Hash::to_hex).collect();
        let reply = self.d.ok(
            "history_missing",
            json!({"project": project, "hashes": hashes}),
        );
        reply["missing"].as_array().unwrap().len()
    }

    /// Every file of blobs, packs, staging and pending uploads with its length, and the tip.
    fn state(&self) -> (BTreeMap<String, u64>, u64) {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, u64>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = e.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if meta.is_dir() {
                    walk(root, &path, out);
                } else if meta.is_file()
                    && meta.len() > 0
                    && rel
                        .split('/')
                        .any(|part| ["blobs", "uploads", ".history", "staging"].contains(&part))
                {
                    out.insert(rel, meta.len());
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(self.d.home.path(), self.d.home.path(), &mut files);
        (files, self.d.tip("p"))
    }

    fn intact(&self) {
        let report = self.d.ok(
            "gc",
            json!({"project": "p", "dry_run": true, "verify": true}),
        );
        assert_eq!(report["pack_problems"], json!([]), "{report}");
        assert_eq!(report["pack_check"]["problems"], json!([]), "{report}");
    }

    /// `data` is refused and nothing changes. `reasons` empty: any refusal will do.
    fn refused_data(&self, case: &str, data: &str, reasons: &[&str]) {
        let before = self.state();
        let reply = self.send(data);
        assert_eq!(reply["ok"], false, "HOLE, {case}: accepted: {reply}");
        let reason = reply["error"]["details"]["reason"].as_str().unwrap_or("");
        assert!(
            reasons.is_empty() || reasons.contains(&reason),
            "{case}: refused as {reason:?}, expected one of {reasons:?}: {reply}"
        );
        assert_eq!(self.state(), before, "HOLE, {case}: something was stored");
        self.intact();
    }

    /// The same, for bad records sent after a good one.
    fn refused(&self, case: &str, bad: &[Rec], reasons: &[&str]) {
        let mut records = vec![full(&good())];
        records.extend_from_slice(bad);
        self.refused_data(case, &encoded(&records), reasons);
        assert_eq!(
            self.missing("p", &[Hash::of(&good())]),
            1,
            "HOLE, {case}: the good content of a refused lot stayed"
        );
    }

    fn raw_line(&self, line: &str) -> Option<Value> {
        let mut stream = UnixStream::connect(self.d.socket()).unwrap();
        stream.write_all(line.as_bytes()).ok()?;
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).ok()?;
        serde_json::from_str(&reply).ok()
    }
}

#[test]
fn the_four_kinds_of_record_are_accepted_when_they_are_true() {
    let s = Server::new();
    let base = innocent();
    let other = "otra cosa distinta y repetida\n".repeat(30).into_bytes();
    let (delta, grown_once) = grown(&base, b"uno mas\n");
    let tail = "dos mas\n".repeat(40);
    let (mut zdelta, grown_twice) = grown(&grown_once, tail.as_bytes());
    zdelta.flags |= ZSTD;
    zdelta.payload = zstd(&zdelta.payload);
    s.accept(&[full(&base), zfull(&other), delta, zdelta]);
    let all = [base, other, grown_once, grown_twice].map(|c| Hash::of(&c));
    assert_eq!(s.missing("p", &all), 0);
    s.intact();
}

#[test]
fn a_base_must_be_earlier_and_of_this_project() {
    let s = Server::new();
    let base = innocent();
    let (delta, _) = grown(&base, b"sin base\n");
    s.refused(
        "base that does not exist",
        std::slice::from_ref(&delta),
        &["pack_base"],
    );
    s.refused(
        "base later in the lot",
        &[delta.clone(), full(&base)],
        &["pack_base"],
    );
    let mut itself = full(&base);
    itself.flags = DELTA;
    itself.base = Some(itself.hash);
    itself.payload = append(base.len(), b"");
    s.refused("a record that is its own base", &[itself], &["pack_base"]);

    let secret = "solo existe en el otro proyecto\n".repeat(10);
    let q = synthetic_project(&[("secreto.txt", secret.as_str())]);
    s.d.import("q", q.path(), false);
    let (leak, _) = grown(secret.as_bytes(), b"ahora es mio\n");
    s.refused("base of another project", &[leak], &["pack_base"]);
    assert_eq!(s.missing("p", &[Hash::of(secret.as_bytes())]), 1);

    // Pending in another project's upload is not this project's either.
    s.d.ok("project_create", json!({"project": "r"}));
    let pending = "pendiente en la subida de r\n".repeat(10).into_bytes();
    s.d.ok(
        "history_pack",
        json!({"project": "r", "new": false, "data": encoded(&[full(&pending)])}),
    );
    let (leak, _) = grown(&pending, b"tomado\n");
    s.refused("base pending in another project", &[leak], &["pack_base"]);
}

#[test]
fn a_chain_is_not_longer_than_fifty_deltas() {
    let s = Server::new();
    let mut content = innocent();
    let mut chain = vec![full(&content)];
    for n in 0..51 {
        let (rec, next) = grown(&content, format!("paso {n}\n").as_bytes());
        chain.push(rec);
        content = next;
    }
    s.refused("51 deltas in one lot", &chain, &["pack_depth"]);
    // Cut in two lots: the depth of what is already there counts.
    s.accept(&chain[..30]);
    s.refused("51 deltas across lots", &chain[30..], &["pack_depth"]);
    s.accept(&chain[30..51]);
    s.refused("the 51st alone", &chain[51..], &["pack_depth"]);
    s.intact();
}

#[test]
fn a_chain_does_not_grow_by_sending_its_tip_again_whole() {
    let s = Server::new();
    let mut content = innocent();
    let mut chain = vec![full(&content)];
    for n in 0..50 {
        let (rec, next) = grown(&content, format!("paso {n}\n").as_bytes());
        chain.push(rec);
        content = next;
    }
    s.accept(&chain);
    let (over, _) = grown(&content, b"el 51\n");
    s.refused(
        "the 51st delta behind a repeated full record",
        &[full(&content), over],
        &["pack_depth"],
    );
}

#[test]
fn a_false_size_is_refused() {
    let s = Server::new();
    let base = innocent();
    s.accept(&[full(&base)]);
    let content = "tamaño de mentira\n".repeat(30).into_bytes();
    let (delta, _) = grown(&base, b"cola\n");
    let mut zdelta = delta.clone();
    zdelta.flags |= ZSTD;
    zdelta.payload = zstd(&delta.payload);
    for (name, rec) in [
        ("full", full(&content)),
        ("zstd", zfull(&content)),
        ("delta", delta.clone()),
        ("zstd delta", zdelta),
    ] {
        for size in [0, rec.size - 1, rec.size + 1, 8 * MIB as u64 + 1, u64::MAX] {
            let mut bad = rec.clone();
            bad.size = size;
            s.refused(&format!("{name} that says {size} bytes"), &[bad], &[]);
        }
    }
    let mut wrong_base = delta.clone();
    wrong_base.payload = append(base.len() - 1, b"cola\n");
    s.refused(
        "delta made for a base of another length",
        &[wrong_base],
        &[],
    );
}

#[test]
fn a_delta_that_reads_or_builds_too_much_is_refused() {
    let s = Server::new();
    let base = innocent();
    s.accept(&[full(&base)]);
    let (delta, _) = grown(&base, b"cola\n");
    let ops = |target: u64, ops: &[(u64, u64)]| {
        let mut out = Vec::new();
        varint(&mut out, base.len() as u64);
        varint(&mut out, target);
        for &(off, len) in ops {
            out.push(1);
            varint(&mut out, off);
            varint(&mut out, len);
        }
        out
    };
    let whole = (0, base.len() as u64);
    for (case, payload, size) in [
        (
            "copy past the end of the base",
            ops(100, &[(whole.1 - 1, 100)]),
            100,
        ),
        (
            "copy at an offset that overflows",
            ops(100, &[(u64::MAX, 100)]),
            100,
        ),
        (
            "copy of a length that overflows",
            ops(100, &[(1, u64::MAX)]),
            100,
        ),
        (
            "copies that build gigabytes",
            ops(64, &vec![whole; 100_000]),
            64,
        ),
        ("a number that never ends", vec![0xff; 32], 64),
        ("an unknown op", [ops(64, &[]), vec![9, 9, 9]].concat(), 64),
        ("an empty delta", Vec::new(), 64),
    ] {
        let mut bad = delta.clone();
        bad.payload = payload;
        bad.size = size;
        s.refused(case, &[bad], &[]);
    }
}

/// A zstd frame of one raw block that asks for a window of `2^log` bytes.
fn wide_window(content: &[u8], log: u8) -> Vec<u8> {
    let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, (log - 10) << 3];
    let header = ((content.len() as u32) << 3) | 1;
    out.extend_from_slice(&header.to_le_bytes()[..3]);
    out.extend_from_slice(content);
    out
}

#[test]
fn a_decompression_bomb_is_refused() {
    let s = Server::new();
    let zeros = vec![0u8; 256 * MIB];
    let bomb = zstd(&zeros);
    for size in [100, 8 * MIB as u64, zeros.len() as u64] {
        let mut bad = zfull(b"x");
        bad.payload = bomb.clone();
        bad.size = size;
        s.refused(&format!("256 MiB that say {size}"), &[bad], &[]);
    }

    let eight = vec![0u8; 8 * MIB];
    let mut many: Vec<Rec> = Vec::new();
    for n in 0..9u8 {
        let mut content = eight.clone();
        content[0] = n;
        many.push(zfull(&content));
    }
    s.refused("more than 64 MiB in one lot", &many, &["pack_inflated"]);

    let over = vec![0u8; 8 * MIB + 1];
    s.refused(
        "one content over 8 MiB",
        &[zfull(&over)],
        &["land_too_large"],
    );

    let empty: Vec<Rec> = vec![full(b""); 8193];
    s.refused("8194 records", &empty, &["pack_objects"]);
}

#[test]
fn a_huge_zstd_window_is_refused() {
    let s = Server::new();
    let content = innocent();
    let mut wide = full(&content);
    wide.flags = ZSTD;
    for log in [27, 31, 41] {
        wide.payload = wide_window(&content, log);
        s.refused(&format!("a window of 2^{log}"), &[wide.clone()], &[]);
    }
}

#[test]
fn content_that_is_not_its_hash_is_refused() {
    let s = Server::new();
    let base = innocent();
    s.accept(&[full(&base)]);
    let claimed = Hash::of(b"lo que digo que es");
    let content = "lo que es de verdad\n".repeat(20).into_bytes();
    let (delta, _) = grown(&base, b"cola\n");
    let mut zdelta = delta.clone();
    zdelta.flags |= ZSTD;
    zdelta.payload = zstd(&delta.payload);
    for (name, rec) in [
        ("full", full(&content)),
        ("zstd", zfull(&content)),
        ("delta", delta.clone()),
        ("zstd delta", zdelta),
    ] {
        let mut bad = rec;
        bad.hash = claimed;
        s.refused(
            &format!("{name} with a false hash"),
            &[bad],
            &["hash_mismatch"],
        );
    }
    // A content the project has, sent again with other bytes, must not replace it or pass.
    let mut lie = full(&content);
    lie.hash = Hash::of(&base);
    s.refused(
        "other bytes under a stored hash",
        &[lie],
        &["hash_mismatch"],
    );
    let mut second = full(&content);
    second.payload[0] ^= 1;
    s.refused(
        "two records of one hash with different bytes",
        &[full(&content), second],
        &["hash_mismatch"],
    );
}

#[test]
fn a_record_that_is_not_one_is_refused() {
    let s = Server::new();
    let content = innocent();
    for flags in [MANIFEST, 8, 0x10, 0x80, 0xff] {
        let mut bad = full(&content);
        bad.flags = flags;
        s.refused(&format!("flags {flags:#x}"), &[bad], &[]);
    }
    let mut garbage = full(&content);
    garbage.flags = ZSTD;
    s.refused("the zstd bit on raw bytes", &[garbage], &[]);
    let mut trailing = zfull(&content);
    trailing.payload.extend_from_slice(b"mas cosas");
    s.refused("bytes after the frame", &[trailing], &[]);
    let mut two = zfull(&content);
    two.payload.extend(zstd(b"otro marco"));
    s.refused("two frames", &[two], &[]);
    let mut short = zfull(&content);
    short.payload.truncate(short.payload.len() - 3);
    s.refused("a frame cut short", &[short], &[]);

    let last = full(b"el ultimo registro, que llega cortado\n").bytes();
    let first = full(&good()).bytes();
    for keep in [1, 20, 33, 40, 44, last.len() - 1] {
        let raw = [&first[..], &last[..keep]].concat();
        s.refused_data(
            &format!("cut after {keep} bytes"),
            &STANDARD.encode(raw),
            &["pack_unreadable"],
        );
    }
    let mut endless = full(&content).bytes();
    endless[41..45].copy_from_slice(&u32::MAX.to_le_bytes());
    s.refused_data(
        "a length of 4 GiB",
        &STANDARD.encode([first, endless].concat()),
        &["pack_unreadable"],
    );
    s.refused_data("not base64", "????", &[]);
}

#[test]
fn the_request_keeps_its_limits() {
    let s = Server::new();
    let data = encoded(&[full(&good())]);
    s.refused_data("over 3 MiB", &"A".repeat(DATA_MAX + 4), &["pack_too_large"]);

    // With `new` the name must be free; a lot waits without making the project.
    let before = s.state();
    let reply = s.d.call(
        "history_pack",
        json!({"project": "p", "new": true, "data": data}),
    );
    assert_eq!(
        reply["error"]["details"]["reason"], "project_exists",
        "{reply}"
    );
    let bad = encoded(&[Rec {
        hash: Hash::of(b"otro"),
        ..full(&good())
    }]);
    let reply = s.d.call(
        "history_pack",
        json!({"project": "nuevo", "new": true, "data": bad}),
    );
    assert_eq!(
        reply["error"]["details"]["reason"], "hash_mismatch",
        "{reply}"
    );
    assert_eq!(s.state(), before, "a refused lot leaves no room");
    let reply = s.d.ok(
        "history_pack",
        json!({"project": "nuevo", "new": true, "data": data}),
    );
    assert_eq!(reply["stored"], 1, "{reply}");
    s.d.err("log", json!({"project": "nuevo"}));
    // A few projects that do not exist per identity.
    for n in 2..=4 {
        let name = format!("nuevo{n}");
        s.d.ok(
            "history_pack",
            json!({"project": name, "new": true, "data": data}),
        );
    }
    let reply = s.d.call(
        "history_pack",
        json!({"project": "nuevo5", "new": true, "data": data}),
    );
    assert_eq!(
        reply["error"]["details"]["reason"], "upload_pending",
        "{reply}"
    );
    let before = s.state();

    for name in ["../p", "p/../q", ".history", ""] {
        let reply = s.d.call(
            "history_pack",
            json!({"project": name, "new": false, "data": data}),
        );
        assert_eq!(reply["ok"], false, "project {name:?}: {reply}");
    }
    assert_eq!(s.state(), before);

    // A backslash that reaches `data` is not base64.
    s.refused_data("a backslash in data", &format!("\\{}", &data[1..]), &[]);
    // A JSON escape that writes the same data is the same request, as in any op: nothing else
    // than what `data` says may be stored.
    let escaped = format!("\\u{:04x}{}", data.as_bytes()[0], &data[1..]);
    let line = format!(
        "{{\"id\":\"esc\",\"op\":\"history_pack\",\"args\":{{\"project\":\"p\",\"new\":false,\"data\":\"{escaped}\"}}}}\n"
    );
    let reply = s.raw_line(&line);
    if reply.as_ref().is_none_or(|r| r["ok"] == false) {
        assert_eq!(s.state(), before);
    } else {
        assert_eq!(s.missing("p", &[Hash::of(&good())]), 0, "{reply:?}");
    }
    s.intact();
    s.d.ok("ping", json!({}));
}

/// The server derives the manifests itself: a client cannot hand it one (flag 4 is reserved).
#[test]
fn a_client_cannot_inject_a_manifest() {
    let s = Server::new();
    let base = innocent();
    s.accept(&[full(&base)]);
    let json = format!(
        "{{\"entries\":{{\"a.txt\":{{\"kind\":{{\"type\":\"file\",\"executable\":false}},\"hash\":\"{}\",\"size\":{}}}}}}}",
        Hash::of(&base).to_hex(),
        base.len()
    );
    for flags in [MANIFEST, MANIFEST | ZSTD, MANIFEST | DELTA] {
        let mut bad = full(json.as_bytes());
        bad.flags = flags;
        if flags & ZSTD != 0 {
            bad.payload = zstd(&bad.payload);
        }
        if flags & DELTA != 0 {
            bad.base = Some(Hash::of(&base));
            bad.payload = append(base.len(), json.as_bytes());
        }
        s.refused(&format!("a manifest record, flags {flags:#x}"), &[bad], &[]);
    }
    assert_eq!(s.missing("p", &[Hash::of(json.as_bytes())]), 1);
}

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    out.stdout
}

fn line(repo: &Path, args: &[&str]) -> String {
    String::from_utf8(git(repo, args))
        .unwrap()
        .trim()
        .to_string()
}

const HIDDEN_KEY: &str = "AAAAprueba";
const HIDDEN_VALUE: &str = "de-mentira";

/// A history of one commit whose `.env`, key file and program travel as deltas of an innocent file.
struct Hidden {
    records: Vec<Rec>,
    history: Vec<u8>,
    files: [(&'static str, Vec<u8>); 3],
}

/// With `filler` more files: enough of them make the server keep the upload in a pack.
fn hidden_history(filler: usize) -> Hidden {
    let base = innocent();
    let marker = "-----BEGIN ".to_string() + "PRIVATE KEY-----\n" + HIDDEN_KEY + "\n";
    let token = format!("TOKEN={HIDDEN_VALUE}\n");
    let program = b"\x7fELF\x02\x01\x01\0";
    let files: [(&str, Vec<u8>); 3] = [
        (".env", [&base[..], token.as_bytes()].concat()),
        ("server.pem", [&base[..], marker.as_bytes()].concat()),
        ("herramienta", [&program[..], &base[..]].concat()),
    ];
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    std::fs::write(repo.path().join("a.txt"), &base).unwrap();
    for (name, content) in &files {
        std::fs::write(repo.path().join(name), content).unwrap();
    }
    let mut names: Vec<String> = ["a.txt", "b.txt", ".env", "server.pem", "herramienta"]
        .map(String::from)
        .to_vec();
    write(repo.path(), "b.txt", "normal\n");
    let mut records = vec![full(&base), full(b"normal\n")];
    for n in 0..filler {
        let (name, text) = (format!("f{n}.txt"), format!("relleno {n}\n"));
        write(repo.path(), &name, &text);
        records.push(full(text.as_bytes()));
        names.push(name);
    }
    git(repo.path(), &["add", "-f", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "uno"]);

    let commit = git(repo.path(), &["cat-file", "commit", "HEAD"]);
    let tree_id = line(repo.path(), &["rev-parse", "HEAD^{tree}"]);
    let tree = git(repo.path(), &["cat-file", "tree", &tree_id]);
    records.extend([full(&commit), full(&tree)]);
    let mut blobs = serde_json::Map::new();
    for name in names {
        let oid = line(repo.path(), &["rev-parse", &format!("HEAD:{name}")]);
        let bytes = git(repo.path(), &["cat-file", "blob", &oid]);
        blobs.insert(oid, json!(Hash::of(&bytes).to_hex()));
    }
    for (name, content) in &files {
        let delta = if *name == "herramienta" {
            // The program's header goes in front: literal bytes, then the whole base.
            let mut payload = Vec::new();
            varint(&mut payload, base.len() as u64);
            varint(&mut payload, content.len() as u64);
            payload.push(0);
            varint(&mut payload, program.len() as u64);
            payload.extend_from_slice(program);
            payload.push(1);
            varint(&mut payload, 0);
            varint(&mut payload, base.len() as u64);
            Rec {
                flags: DELTA,
                hash: Hash::of(content),
                base: Some(Hash::of(&base)),
                size: content.len() as u64,
                payload,
            }
        } else {
            grown(&base, &content[base.len()..]).0
        };
        records.push(delta);
    }
    let history = json!({"commit": Hash::of(&commit).to_hex(),
        "trees": [Hash::of(&tree).to_hex()], "blobs": blobs});
    let history = format!("{history}\n").into_bytes();
    records.push(full(&history));
    Hidden {
        records,
        history,
        files,
    }
}

impl Server {
    fn apply(&self, history: &[u8], takes_secrets: bool) -> Value {
        let reply = self.d.ok(
            "history_apply",
            json!({"project": "p", "hash": Hash::of(history).to_hex(), "agent": "subidor",
                   "takes_secrets": takes_secrets}),
        );
        let said = reply.to_string();
        assert!(
            !said.contains(HIDDEN_KEY) && !said.contains(HIDDEN_VALUE),
            "a value was said: {said}"
        );
        reply
    }

    /// `content` is left out of the project: not stored, and not served by its hash.
    fn gone(&self, name: &str, content: &[u8]) {
        let hash = Hash::of(content);
        assert_eq!(
            self.missing("p", &[hash]),
            1,
            "HOLE: the content of {name} stayed in the project"
        );
        self.d.err(
            "trunk_blobs",
            json!({"project": "p", "tx": self.d.tip("p"), "hashes": [hash.to_hex()]}),
        );
    }
}

fn excluded(reply: &Value) -> Vec<&str> {
    reply["excluded"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["path"].as_str())
        .collect()
}

/// The filter that blocks: a client that does not take `[scan]` has every secret name kept out.
fn withheld(filler: usize, refused_first: bool) {
    let s = Server::new();
    let h = hidden_history(filler);
    if refused_first {
        // The history comes before its contents are all there, and is sent again.
        let short: Vec<Rec> = (h.records.iter())
            .filter(|r| r.hash != Hash::of(b"normal\n"))
            .cloned()
            .collect();
        s.accept(&short);
        let error = s.d.err(
            "history_apply",
            json!({"project": "p", "hash": Hash::of(&h.history).to_hex(), "agent": "subidor"}),
        );
        assert_eq!(error["details"]["reason"], "unknown_blob", "{error}");
    }
    s.accept(&h.records);
    let applied = s.apply(&h.history, false);
    for (name, content) in &h.files {
        assert!(
            excluded(&applied).contains(name),
            "HOLE: {name} entered: {applied}"
        );
        s.gone(name, content);
    }
    assert_eq!(s.missing("p", &[Hash::of(&innocent())]), 0);
    assert_eq!(s.missing("p", &[Hash::of(b"normal\n")]), 0);
    s.intact();
}

#[test]
fn a_secret_or_a_binary_hidden_in_a_delta_meets_the_same_filter() {
    withheld(0, false);
}

#[test]
fn what_the_filter_leaves_out_does_not_stay_in_a_pack() {
    withheld(80, false);
}

#[test]
fn what_an_earlier_attempt_sent_does_not_stay_either() {
    withheld(80, true);
}

#[test]
fn without_a_filter_for_secrets_they_go_up_and_only_the_binary_stays_out() {
    let s = Server::new();
    let h = hidden_history(80);
    s.accept(&h.records);
    let applied = s.apply(&h.history, true);
    for (name, content) in &h.files {
        if *name == "herramienta" {
            s.gone(name, content);
        } else {
            assert!(!excluded(&applied).contains(name), "{name}: {applied}");
            assert_eq!(s.missing("p", &[Hash::of(content)]), 0, "{name}");
        }
    }
    s.intact();
}

#[test]
fn a_history_cannot_name_a_content_of_another_project() {
    let s = Server::new();
    let secret = "solo existe en el otro proyecto\n".repeat(10);
    let q = synthetic_project(&[("secreto.txt", secret.as_str())]);
    s.d.import("q", q.path(), false);
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    write(repo.path(), "mio.txt", &secret);
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "uno"]);
    let commit = git(repo.path(), &["cat-file", "commit", "HEAD"]);
    let tree_id = line(repo.path(), &["rev-parse", "HEAD^{tree}"]);
    let tree = git(repo.path(), &["cat-file", "tree", &tree_id]);
    let oid = line(repo.path(), &["rev-parse", "HEAD:mio.txt"]);
    let history = json!({"commit": Hash::of(&commit).to_hex(),
        "trees": [Hash::of(&tree).to_hex()], "blobs": {oid: Hash::of(secret.as_bytes()).to_hex()}});
    let history = format!("{history}\n").into_bytes();
    assert_eq!(s.missing("p", &[Hash::of(secret.as_bytes())]), 1);
    s.accept(&[full(&commit), full(&tree), full(&history)]);
    let error = s.d.err(
        "history_apply",
        json!({"project": "p", "hash": Hash::of(&history).to_hex(), "agent": "subidor"}),
    );
    assert_eq!(error["details"]["reason"], "unknown_blob", "{error}");
    assert_eq!(s.d.tip("p"), 1);
    assert_eq!(s.missing("p", &[Hash::of(secret.as_bytes())]), 1);
    s.intact();
}

#[test]
fn a_refused_lot_sent_again_right_goes_in_and_leaves_no_trace() {
    let s = Server::new();
    let base = innocent();
    let (delta, content) = grown(&base, b"cola\n");
    let mut wrong = delta.clone();
    wrong.hash = Hash::of(b"otra");
    s.refused("first try", &[full(&base), wrong], &["hash_mismatch"]);
    s.accept(&[full(&good()), full(&base), delta]);
    let all = [good(), base, content].map(|c| Hash::of(&c));
    assert_eq!(s.missing("p", &all), 0);
    assert_eq!(s.missing("p", &[Hash::of(b"otra")]), 1);
    let (files, _) = s.state();
    let left: Vec<&String> = files
        .keys()
        .filter(|f| f.contains(".part") || f.contains("/tmp/") || f.contains(".pack"))
        .collect();
    assert!(left.is_empty(), "leftovers: {left:?}");
    s.intact();
}
