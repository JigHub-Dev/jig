//! `history_pack`: many contents of a history upload in one request, as the records the client
//! already compressed (`jig_store::Record`). The server rebuilds each one to check its hash and
//! keeps the record as it came. It stores what `history_put` would, by the same limits, all of the
//! lot or none of it.
//!
//! With `frame: true` (the Git trees and commits, and the history file) `data` is base64 of one
//! zstd frame of entries: the BLAKE3 of the content, its length as `u32` little-endian and the
//! content. Compressed together, a history's trees are a fraction of what each alone would be.
//!
//! Otherwise `data` is base64 of the records, one after another: `flags` (0x01 delta, 0x02 zstd), the BLAKE3
//! of the content, that of its base for a delta, `size` as `u64` and `len` as `u32` (both
//! little-endian) and `len` bytes of payload.

// lang:file
use jig_types::tr;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Condvar;

use jig_store::Record;

use super::staging;
use super::*;

/// The largest `data` of a lot, as `ping` announces it.
pub(crate) const PACK_MAX_BYTES: usize = 3 * 1024 * 1024;
/// The most the contents of a lot may add up to.
const INFLATED_MAX: u64 = 64 * 1024 * 1024;
/// The most contents one lot carries.
const OBJECTS_MAX: usize = 8192;
/// The largest content a lot may carry: a larger one goes by `history_put`.
const OBJECT_MAX: u64 = 8 * 1024 * 1024;
/// Lots being decompressed at once, whoever sends them: it bounds the memory they take.
const AT_ONCE: usize = 2;

/// Lots rebuilt at once: what a lot inflates to is held while it is checked.
static BUSY: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());
/// The largest window a frame may ask to be decompressed with.
const WINDOW_LOG: u32 = 25;
/// The most a frame may decompress to.
const FRAME_MAX: usize = 32 * 1024 * 1024;
/// The longest chain of deltas.
const DEPTH_MAX: u8 = 50;
const DELTA: u8 = 0x01;
const ZSTD: u8 = 0x02;

struct Turn;

impl Turn {
    fn take() -> Turn {
        let mut busy = lock(&BUSY.0);
        while *busy >= AT_ONCE {
            busy = BUSY.1.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        *busy += 1;
        Turn
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *lock(&BUSY.0) -= 1;
        BUSY.1.notify_one();
    }
}

fn bad(reason: &str, text: impl Into<String>) -> JigError {
    JigError::invalid(text.into()).with_details(json!({"reason": reason}))
}

fn unreadable(text: impl Into<String>) -> JigError {
    bad("pack_unreadable", text)
}

/// `record` of the content `hash` as it travels: the shape [`parse`] reads.
pub(crate) fn framed(hash: &Hash, record: &Record) -> Result<Vec<u8>> {
    let length = u32::try_from(record.payload.len()).map_err(|_| {
        JigError::new(
            ErrorCode::Unsupported,
            tr!(es: "un contenido de 4 GiB o más no viaja en un registro", en: "a content of 4 GiB or more does not travel in a record"),
        )
    })?;
    let mut out = Vec::with_capacity(77 + record.payload.len());
    let delta = if record.base.is_some() { DELTA } else { 0 };
    out.push(delta | if record.zstd { ZSTD } else { 0 });
    out.extend_from_slice(&hash.0);
    if let Some(base) = record.base {
        out.extend_from_slice(&base.0);
    }
    out.extend_from_slice(&record.size.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&record.payload);
    Ok(out)
}

/// The record at the start of `left`, which is left after it.
pub(crate) fn parse(left: &mut &[u8]) -> Result<(Hash, Record)> {
    fn take<'a>(left: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        let (head, tail) = left.split_at_checked(n).ok_or_else(|| {
            unreadable(tr!(es: "el lote está cortado", en: "the batch is cut off"))
        })?;
        *left = tail;
        Ok(head)
    }
    fn array<const N: usize>(left: &mut &[u8]) -> Result<[u8; N]> {
        (take(left, N)?.try_into())
            .map_err(|_| unreadable(tr!(es: "el lote está cortado", en: "the batch is cut off")))
    }
    let [flags] = array(left)?;
    if flags & !(DELTA | ZSTD) != 0 {
        return Err(unreadable(
            tr!(es: "un registro de una clase que no se conoce", en: "a record of an unknown kind"),
        ));
    }
    let hash = Hash(array(left)?);
    let base = match flags & DELTA {
        0 => None,
        _ => Some(Hash(array(left)?)),
    };
    let size = u64::from_le_bytes(array(left)?);
    let length = u32::from_le_bytes(array(left)?);
    let record = Record {
        base,
        size,
        zstd: flags & ZSTD != 0,
        payload: take(left, length as usize)?.to_vec(),
    };
    Ok((hash, record))
}

/// Whether `hash` waits in `room`, as it is or as its record.
pub(super) fn waits(room: &Path, hash: &Hash) -> bool {
    staging::of(room).holds(hash) || room.join(hash.to_hex()).is_file()
}

/// What `history_put` left in `room` for `hash`, unchecked: in the room's one file, or in a file
/// of its own when it came in parts.
pub(super) fn whole(room: &Path, hash: &Hash) -> Option<Vec<u8>> {
    match staging::of(room).get(hash) {
        Ok(Some((false, bytes))) => Some(bytes),
        Ok(Some((true, _))) => None,
        _ => std::fs::read(room.join(hash.to_hex())).ok(),
    }
}

/// The content `hash` as it waits in `room` or is in the store, with the length of the chain of
/// records it was rebuilt from. A room keeps a content as it is (`history_put`) or its record.
pub(super) fn waiting_content(
    store: Option<&Store>,
    room: &Path,
    hash: &Hash,
    left: u8,
) -> Result<Option<(Vec<u8>, u8)>> {
    if let Some(store) = store
        && store.blobs().contains(hash)
    {
        return Ok(Some((store.blobs().read_verified(hash)?, 0)));
    }
    let staged = staging::of(room);
    if let Some((content, depth)) = staged.cached(hash) {
        return Ok(Some((content.to_vec(), depth)));
    }
    let Some(record) = record_of(room, hash) else {
        return Ok(whole(room, hash)
            .filter(|bytes| Hash::of(bytes) == *hash)
            .map(|bytes| (bytes, 0)));
    };
    if record.size > OBJECT_MAX {
        return Ok(None);
    }
    let base = match record.base {
        None => None,
        Some(base) => {
            let Some(left) = left.checked_sub(1) else {
                return Ok(None);
            };
            match waiting_content(store, room, &base, left)? {
                Some(found) => Some(found),
                None => return Ok(None),
            }
        }
    };
    let content = record.rebuild(base.as_ref().map(|(bytes, _)| bytes.as_slice()))?;
    if Hash::of(&content) != *hash {
        return Ok(None);
    }
    let depth = base.map_or(0, |(_, depth)| depth + 1);
    // Later links of the chain start from here instead of walking it again.
    staged.keep(*hash, (Arc::new(content.clone()), depth));
    Ok(Some((content, depth)))
}

/// The window a zstd frame asks for; 0 when its content is its window (one segment).
fn window_of(frame: &[u8]) -> Option<u64> {
    let descriptor = *frame.get(4)?;
    if descriptor & 0x20 != 0 {
        return Some(0);
    }
    let window = *frame.get(5)?;
    let base = 1u64 << (10 + (window >> 3));
    Some(base + base / 8 * u64::from(window & 7))
}

/// The content of `frame`, in a buffer of the size the frame declares ([`FRAME_MAX`] when it says
/// none) that lives as long as its request: nothing is kept for the next one.
fn decompressed(frame: &[u8]) -> Result<Vec<u8>> {
    let unreadable = || {
        bad(
            "pack_unreadable",
            tr!(es: "el lote no se puede descomprimir (o pide una ventana mayor que la anunciada)", en: "the batch cannot be decompressed (or it asks for a larger window than announced)"),
        )
    };
    let inflated = || {
        bad(
            "pack_inflated",
            tr!(es: "un lote descomprimido no pasa de {FRAME_MAX} bytes", en: "a decompressed batch holds at most {FRAME_MAX} bytes"),
        )
    };
    if window_of(frame).is_none_or(|w| w > 1 << WINDOW_LOG) {
        return Err(unreadable());
    }
    let size = match zstd::zstd_safe::get_frame_content_size(frame) {
        Ok(Some(declared)) if declared > FRAME_MAX as u64 => return Err(inflated()),
        Ok(declared) => declared.map_or(FRAME_MAX, |n| n as usize),
        Err(_) => return Err(unreadable()),
    };
    let mut out = Vec::with_capacity(size);
    match zstd::bulk::Decompressor::new()?.decompress_to_buffer(frame, &mut out) {
        Ok(_) => Ok(out),
        Err(e) if e.to_string().contains("too small") => Err(inflated()),
        Err(_) => Err(unreadable()),
    }
}

/// The entries of a decompressed frame.
fn entries(mut left: &[u8]) -> Result<Vec<(Hash, &[u8])>> {
    let cut = || unreadable(tr!(es: "el lote está cortado", en: "the batch is cut off"));
    let mut entries = Vec::new();
    while !left.is_empty() {
        if entries.len() == OBJECTS_MAX {
            return Err(bad(
                "pack_objects",
                tr!(es: "un lote no pasa de {OBJECTS_MAX} contenidos", en: "a batch holds at most {OBJECTS_MAX} contents"),
            ));
        }
        let (hash, rest) = left.split_first_chunk::<32>().ok_or_else(cut)?;
        let (length, rest) = rest.split_first_chunk::<4>().ok_or_else(cut)?;
        let (content, rest) = rest
            .split_at_checked(u32::from_le_bytes(*length) as usize)
            .ok_or_else(cut)?;
        entries.push((Hash(*hash), content));
        left = rest;
    }
    Ok(entries)
}

/// What a lot adds to a room: all of it is appended at the end, or nothing.
struct Lot<'a> {
    room: &'a Path,
    held: u64,
    files: usize,
    total: u64,
    /// Contents the room may hold.
    most: u64,
    added: u64,
    batch: staging::Batch,
}

impl Lot<'_> {
    fn keep(&mut self, hash: &Hash, record: bool, kept: &[u8]) -> Result<()> {
        self.added += kept.len() as u64;
        if self.held.saturating_add(self.added) > self.total {
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                tr!(es: "la subida pasa de {} bytes", en: "the upload is over {} bytes", self.total),
            )
            .with_details(json!({"reason": "upload_too_large", "max": self.total})));
        }
        let most = self.most;
        if (self.files + self.batch.len()) as u64 >= most {
            return Err(bad(
                "too_large",
                tr!(es: "una subida de historia no pasa de {most} objetos ([intake] history_objects_max de jigd.toml)", en: "a history upload holds at most {most} objects ([intake] history_objects_max in jigd.toml)"),
            ));
        }
        self.batch.add(*hash, record, kept);
        Ok(())
    }
}

/// The record that waits in `room` for `hash`; `None` for a content that waits as it is.
pub(super) fn record_of(room: &Path, hash: &Hash) -> Option<Record> {
    let Ok(Some((true, bytes))) = staging::of(room).get(hash) else {
        return None;
    };
    let (named, record) = parse(&mut bytes.as_slice()).ok()?;
    (named == *hash).then_some(record)
}

impl Server {
    /// `history_pack(project, data, new?, frame?)`: a lot of contents of a history. With `new`
    /// the project does not exist yet, under the limits of `history_put`.
    pub(crate) fn history_pack(&self, args: &Args<'_>) -> Result<Value> {
        let outcome = self.pack_one(args);
        if outcome.is_ok() {
            self.note_upload(args, "history_pack");
        }
        self.drop_if_over_quota(args, &outcome);
        outcome
    }

    fn pack_one(&self, args: &Args<'_>) -> Result<Value> {
        self.refuse_disk_full()?;
        let project = self.room_project(args)?;
        let name = args.str("project")?;
        jig_store::validate_name(name)?;
        if let Some(project) = &project {
            project.ensure_open()?;
        }
        let data = args.str("data")?;
        if data.len() > PACK_MAX_BYTES {
            return Err(bad(
                "pack_too_large",
                tr!(es: "un lote no pasa de {PACK_MAX_BYTES} bytes", en: "a batch holds at most {PACK_MAX_BYTES} bytes"),
            ));
        }
        let _turn = Turn::take();
        let raw = STANDARD.decode(data).map_err(|e| {
            JigError::invalid(tr!(es: "data ilegible ({e})", en: "unreadable data ({e})"))
        })?;
        sweep_rooms(&self.home);
        let owner = uploader(args);
        let room = room_of(&self.home, &owner, name);
        let writer = crate::uploads::writer_of(&room);
        let _one = lock(&writer);
        if project.is_none() {
            self.refuse_more_pending(&owner, &room)?;
        }
        std::fs::create_dir_all(&room)?;
        // A refused lot leaves no empty room. Dropped before the writer lock is.
        let _tidy = Tidy(&room);
        in_use(&room, args);
        let _cache = staging::rebuilding(&room);
        let (held, files) = size_of(&room);
        let store = project.as_deref().map(|p| &p.store);
        let stored = |hash: &Hash| store.is_some_and(|s| s.blobs().contains(hash));
        let (each, total) = self.room_caps(args, project.as_deref());
        let each = each.min(OBJECT_MAX);
        let mut lot = Lot {
            room: &room,
            held,
            files,
            total,
            most: self.intake.history_objects_max,
            added: 0,
            batch: staging::Batch::default(),
        };
        if args.flag("frame") {
            let inflated = decompressed(&raw)?;
            let mut seen = HashSet::new();
            for (hash, content) in entries(&inflated)? {
                if content.len() as u64 > each {
                    return Err(bad(
                        "land_too_large",
                        tr!(es: "un contenido de un lote no pasa de {each} bytes", en: "a content in a batch holds at most {each} bytes"),
                    ));
                }
                if Hash::of(content) != hash {
                    return Err(bad(
                        "hash_mismatch",
                        tr!(es: "un contenido del lote no coincide con su hash: no se guarda nada de él", en: "a content in the batch does not match its hash: nothing from it is stored"),
                    ));
                }
                if seen.insert(hash) && !waits(&room, &hash) && !stored(&hash) {
                    lot.keep(&hash, false, content)?;
                }
            }
            return finish(self, project.as_deref(), args, lot);
        }
        // What this lot carries, rebuilt: a later record may be a delta against it.
        let mut seen: HashMap<Hash, (Vec<u8>, u8)> = HashMap::new();
        let (mut inflated, mut records) = (0u64, 0usize);
        let mut left = raw.as_slice();
        while !left.is_empty() {
            records += 1;
            if records > OBJECTS_MAX {
                return Err(bad(
                    "pack_objects",
                    tr!(es: "un lote no pasa de {OBJECTS_MAX} contenidos", en: "a batch holds at most {OBJECTS_MAX} contents"),
                ));
            }
            let before = left;
            let (hash, record) = parse(&mut left)?;
            let kept = &before[..before.len() - left.len()];
            if record.size > each {
                return Err(bad(
                    "land_too_large",
                    tr!(es: "un contenido de un lote no pasa de {each} bytes", en: "a content in a batch holds at most {each} bytes"),
                ));
            }
            inflated += record.size;
            if inflated > INFLATED_MAX {
                return Err(bad(
                    "pack_inflated",
                    tr!(es: "los contenidos de un lote no suman más de {INFLATED_MAX} bytes", en: "the contents of a batch add up to at most {INFLATED_MAX} bytes"),
                ));
            }
            // Checked even when it is already here: nothing wrong is answered as stored.
            let from_project;
            let base = match record.base {
                None => None,
                Some(base) => match seen.get(&base) {
                    Some((bytes, depth)) => Some((bytes.as_slice(), *depth)),
                    None => {
                        from_project = waiting_content(store, &room, &base, DEPTH_MAX)?
                            .ok_or_else(|| {
                                bad("pack_base", tr!(es: "falta la base de un delta del lote", en: "the base of a delta in the batch is missing"))
                            })?;
                        Some((from_project.0.as_slice(), from_project.1))
                    }
                },
            };
            let depth = base.map_or(0, |(_, depth)| depth + 1);
            if depth > DEPTH_MAX {
                return Err(bad(
                    "pack_depth",
                    tr!(es: "una cadena de deltas no pasa de {DEPTH_MAX}", en: "a delta chain holds at most {DEPTH_MAX}"),
                ));
            }
            let content = record.rebuild(base.map(|(bytes, _)| bytes))?;
            if content.len() as u64 != record.size || Hash::of(&content) != hash {
                return Err(bad(
                    "hash_mismatch",
                    tr!(es: "un contenido del lote no coincide con su hash: no se guarda nada de él", en: "a content in the batch does not match its hash: nothing from it is stored"),
                ));
            }
            let new = !seen.contains_key(&hash);
            // What already waits keeps its own chain: sent again whole, it is still as deep.
            let depth = match new && waits(&room, &hash) {
                true => {
                    waiting_content(store, &room, &hash, DEPTH_MAX)?.map_or(depth, |(_, kept)| kept)
                }
                false => depth,
            };
            seen.insert(hash, (content, depth));
            if !new || waits(&room, &hash) || stored(&hash) {
                continue;
            }
            lot.keep(&hash, true, kept)?;
        }
        finish(self, project.as_deref(), args, lot)
    }
}

/// Appends what a whole lot brought.
fn finish(
    server: &Server,
    project: Option<&Project>,
    args: &Args<'_>,
    lot: Lot<'_>,
) -> Result<Value> {
    // Again before storing: the disk may have filled while the lot was read.
    server.refuse_disk_full()?;
    server.check_pending_uploads(args, lot.added)?;
    if let Some(project) = project {
        project.check_staging_quota(lot.added, server.intake.staging_slack())?;
    }
    let stored = lot.batch.len();
    staging::of(lot.room).append(lot.batch)?;
    in_use(lot.room, args);
    lock(&SIZES).insert(
        lot.room.to_path_buf(),
        (lot.held + lot.added, lot.files + stored),
    );
    Ok(json!({"stored": stored}))
}

#[cfg(test)]
mod tests {
    use jig_store::RecordEncoder;

    use super::*;
    use crate::gitupload::{Fixture, fixture};

    fn put(out: &mut Vec<u8>, hash: Hash, record: &Record) {
        let flags = u8::from(record.base.is_some()) * DELTA + u8::from(record.zstd) * ZSTD;
        out.push(flags);
        out.extend_from_slice(&hash.0);
        if let Some(base) = record.base {
            out.extend_from_slice(&base.0);
        }
        out.extend_from_slice(&record.size.to_le_bytes());
        out.extend_from_slice(&(record.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&record.payload);
    }

    /// The `data` of a lot of `contents`, each a delta against the one before when that pays.
    fn lot(contents: &[&[u8]]) -> String {
        let mut encoder = RecordEncoder::new().unwrap();
        let mut out = Vec::new();
        let mut before: Option<(Hash, &[u8])> = None;
        for content in contents {
            let hash = Hash::of(content);
            put(&mut out, hash, &encoder.encode(content, before).unwrap());
            before = Some((hash, content));
        }
        STANDARD.encode(out)
    }

    fn with_project() -> Fixture {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        fx
    }

    fn send(fx: &Fixture, data: &str) -> Value {
        fx.ok("history_pack", json!({"project": "p", "data": data}))
    }

    fn refused_for(fx: &Fixture, data: &str) -> String {
        let reply = fx.call("history_pack", json!({"project": "p", "data": data}));
        assert_eq!(reply["ok"], false, "{reply}");
        reply["error"]["details"]["reason"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    fn missing(fx: &Fixture, hashes: &[Hash]) -> usize {
        let hashes: Vec<String> = hashes.iter().map(Hash::to_hex).collect();
        let reply = fx.ok("history_missing", json!({"project": "p", "hashes": hashes}));
        reply["missing"].as_array().unwrap().len()
    }

    #[test]
    fn a_lot_keeps_the_records_as_they_came_and_rebuilds_them() {
        let fx = with_project();
        let one: Vec<u8> = (0..4000u32).flat_map(|n| n.to_le_bytes()).collect();
        let mut two = one.clone();
        two.extend_from_slice(b"one line more");
        assert_eq!(send(&fx, &lot(&[&one, &two]))["stored"], 2);
        let hashes = [Hash::of(&one), Hash::of(&two)];
        assert_eq!(missing(&fx, &hashes), 0);
        let project = fx.server.project("p").unwrap();
        let owner = &Hash::of(b"local").to_hex()[..32];
        let room = room_of(&fx.server.home, owner, "p");
        let found = waiting_content(Some(&project.store), &room, &hashes[1], DEPTH_MAX).unwrap();
        assert_eq!(found, Some((two.clone(), 1)));
        let (record, bytes) = staging::of(&room).get(&hashes[1]).unwrap().unwrap();
        assert!(record && bytes.len() < 200);
        // Nothing rebuilt outlives the request that rebuilt it.
        let mut three = two.clone();
        three.extend_from_slice(b"and another");
        let mut out = Vec::new();
        let record = RecordEncoder::new()
            .unwrap()
            .encode(&three, Some((hashes[1], &two)))
            .unwrap();
        put(&mut out, Hash::of(&three), &record);
        send(&fx, &STANDARD.encode(out));
        assert_eq!(staging::of(&room).cached_bytes(), 0);
    }

    #[test]
    fn a_room_holds_as_many_contents_as_jigd_toml_says() {
        let mut fx = with_project();
        let most = |fx: &mut Fixture, n: u64| fx.server.intake.history_objects_max = n;
        let one = |content: &[u8]| {
            json!({"project": "p", "new": false, "hash": Hash::of(content).to_hex(), "offset": 0,
                   "last": true, "data": STANDARD.encode(content)})
        };
        most(&mut fx, 2);
        send(&fx, &lot(&[b"a", b"b"]));
        for (op, args) in [
            (
                "history_pack",
                json!({"project": "p", "data": lot(&[b"c"])}),
            ),
            ("history_put", one(b"c")),
        ] {
            let reply = fx.call(op, args);
            assert_eq!(reply["error"]["details"]["reason"], "too_large", "{reply}");
            let message = reply["error"]["message"].as_str().unwrap();
            assert!(message.contains(" 2 "), "{reply}");
        }
        assert_eq!(missing(&fx, &[Hash::of(b"c")]), 1);
        most(&mut fx, 3);
        fx.ok("history_put", one(b"c"));
        assert_eq!(missing(&fx, &[Hash::of(b"c")]), 0);
    }

    #[test]
    fn a_lot_with_one_wrong_record_stores_nothing() {
        let fx = with_project();
        let good = b"good".as_slice();
        let mut encoder = RecordEncoder::new().unwrap();
        let mut out = Vec::new();
        put(
            &mut out,
            Hash::of(good),
            &encoder.encode(good, None).unwrap(),
        );
        put(
            &mut out,
            Hash::of(b"other"),
            &encoder.encode(b"wrong", None).unwrap(),
        );
        assert_eq!(refused_for(&fx, &STANDARD.encode(&out)), "hash_mismatch");
        assert_eq!(missing(&fx, &[Hash::of(good)]), 1);
        let cut = STANDARD.encode(&out[..out.len() - 1]);
        assert_eq!(refused_for(&fx, &cut), "pack_unreadable");
    }

    #[test]
    fn a_frame_keeps_trees_and_commits_whole() {
        let fx = with_project();
        let trees: Vec<Vec<u8>> = (0..50)
            .map(|n| format!("tree of version {n}\n").repeat(20).into_bytes())
            .collect();
        let mut raw = Vec::new();
        for tree in &trees {
            raw.extend_from_slice(&Hash::of(tree).0);
            raw.extend_from_slice(&(tree.len() as u32).to_le_bytes());
            raw.extend_from_slice(tree);
        }
        let frame = zstd::stream::encode_all(raw.as_slice(), 3).unwrap();
        let reply = fx.ok(
            "history_pack",
            json!({"project": "p", "frame": true, "data": STANDARD.encode(frame)}),
        );
        assert_eq!(reply["stored"], 50);
        let hashes: Vec<Hash> = trees.iter().map(|t| Hash::of(t)).collect();
        assert_eq!(missing(&fx, &hashes), 0);
    }

    #[test]
    fn a_frame_is_held_in_a_buffer_of_its_own_size() {
        let content = b"a tree\n".repeat(1000);
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        encoder
            .set_pledged_src_size(Some(content.len() as u64))
            .unwrap();
        std::io::Write::write_all(&mut encoder, &content).unwrap();
        let out = decompressed(&encoder.finish().unwrap()).unwrap();
        assert_eq!((out.len(), out.capacity()), (content.len(), content.len()));
    }

    #[test]
    fn a_delta_needs_its_base_here_and_the_sizes_are_bounded() {
        let fx = with_project();
        let one: Vec<u8> = (0..4000u32).flat_map(|n| n.to_le_bytes()).collect();
        let mut two = one.clone();
        two.push(1);
        let record = RecordEncoder::new()
            .unwrap()
            .encode(&two, Some((Hash::of(&one), &one)))
            .unwrap();
        let mut out = Vec::new();
        put(&mut out, Hash::of(&two), &record);
        assert_eq!(refused_for(&fx, &STANDARD.encode(&out)), "pack_base");
        let mut out = Vec::new();
        let large = Record {
            base: None,
            size: OBJECT_MAX + 1,
            zstd: false,
            payload: Vec::new(),
        };
        put(&mut out, Hash::of(b""), &large);
        assert_eq!(refused_for(&fx, &STANDARD.encode(&out)), "land_too_large");
    }
}
