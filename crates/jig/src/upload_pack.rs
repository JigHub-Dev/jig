// lang:file
//! The contents of a history upload (blobs, trees and commits) as the records the server keeps
//! (`history_pack`): a version of a file as a delta against the one before it at its path, each
//! compressed here, several lots at once. Trees, commits and the history file go instead as one
//! zstd frame per lot (`frame: true`), which is a fraction of compressing each one alone.
//!
//! A lot's deltas are only against records earlier in it or contents the server already has, so
//! the lots go in any order.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_store::{Record, RecordEncoder};
use jig_types::Hash;
use serde_json::{Value, json};

use crate::git_cmd::Stop;
use crate::git_history::History;
use crate::term::err;
use crate::{App, Fail};
use jig_types::tr;

/// Lots in flight.
const AT_ONCE: usize = 4;
const REQUEST_MAX: usize = 3 * 1024 * 1024;
/// What a lot holds before it is encoded, and how many contents.
const LOT_RAW: usize = 24 * 1024 * 1024;
const LOT_OBJECTS: usize = 8000;
/// A larger content goes by `history_put`.
const OBJECT_MAX: usize = 8 * 1024 * 1024;
/// The longest chain of deltas the server takes.
const CHAIN_MAX: u8 = 50;
/// The window of a frame: the whole of a lot, within what the server takes.
const WINDOW_LOG: u32 = 25;
const DELTA: u8 = 1;
const ZSTD: u8 = 2;

/// The lots a server takes: the largest `data` of one, and whether they may also go to a project
/// that does not exist yet (`history_pack_new`; an older server takes those one content at a
/// time). `ping` is the `result` of `ping`.
#[derive(Clone, Copy)]
pub(crate) struct Lots {
    pub(crate) max: usize,
    pub(crate) creating: bool,
}

pub(crate) fn lots_of(ping: &Value) -> Option<Lots> {
    let able = |wanted: &str| {
        (ping["capabilities"].as_array()).is_some_and(|c| c.iter().any(|c| c == wanted))
    };
    let max = ping["history_pack_max_bytes"].as_u64()?;
    able("history_pack").then(|| Lots {
        // Never more than 3 MiB, whatever is announced: that is what a proxy in front takes.
        max: (max as usize).min(REQUEST_MAX),
        creating: able("history_pack_new"),
    })
}

/// How far the upload is, said on stderr at most four times a second: with `--json`, one object
/// per line, `{"progress":{"sent_bytes":…,"objects":…,"of":…}}`.
pub(crate) struct Progress {
    pub(crate) json: bool,
    pub(crate) of: usize,
    pub(crate) sent_bytes: AtomicU64,
    pub(crate) said: Mutex<(usize, Option<Instant>)>,
}

impl Progress {
    fn add(&self, objects: usize) {
        let mut said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        said.0 += objects;
        let recently = said
            .1
            .is_some_and(|at| at.elapsed() < Duration::from_millis(250));
        if recently && said.0 < self.of {
            return;
        }
        said.1 = Some(Instant::now());
        let (done, sent) = (said.0.min(self.of), self.sent_bytes.load(Ordering::Relaxed));
        err(&match self.json {
            true => format!(
                "{}\n",
                json!({"progress": {"sent_bytes": sent, "objects": done, "of": self.of}})
            ),
            false => {
                tr!(es: "Subiendo: {done} de {} objetos, {:.1} MB enviados\n", en: "Uploading: {done} of {} objects, {:.1} MB sent\n",
                    self.of,
                    sent as f64 / 1e6
                )
            }
        });
    }
}

/// One content to send.
pub(crate) struct Item {
    pub(crate) hash: Hash,
    pub(crate) bytes: Vec<u8>,
    /// The content it may be a delta against: earlier in its lot, or held by the server.
    pub(crate) base: Option<(Hash, Base)>,
}

pub(crate) enum Base {
    /// Its place in the lot.
    Lot(usize),
    /// The content of one the server has.
    Held(Vec<u8>),
}

/// The `data` of one lot: a frame that stands alone.
fn frame(items: &[Item]) -> std::io::Result<String> {
    let mut frame = zstd::stream::write::Encoder::new(Vec::new(), 3)?;
    frame.long_distance_matching(true)?;
    frame.window_log(WINDOW_LOG)?;
    // Said in the frame, so that the server takes a buffer of exactly that.
    let size: usize = items.iter().map(|i| 36 + i.bytes.len()).sum();
    frame.set_pledged_src_size(Some(size as u64))?;
    for item in items {
        frame.write_all(&item.hash.0)?;
        frame.write_all(&(item.bytes.len() as u32).to_le_bytes())?;
        frame.write_all(&item.bytes)?;
    }
    Ok(STANDARD.encode(frame.finish()?))
}

/// The record of each content of a lot, as it goes on the wire.
fn encode(items: &[Item]) -> Result<Vec<Vec<u8>>, jig_types::JigError> {
    let mut encoder = RecordEncoder::new()?;
    let mut chain: Vec<u8> = Vec::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let (base, links) = match &item.base {
            Some((hash, Base::Lot(at))) => {
                (Some((*hash, items[*at].bytes.as_slice())), chain[*at] + 1)
            }
            Some((hash, Base::Held(bytes))) => (Some((*hash, bytes.as_slice())), 1),
            None => (None, 0),
        };
        let record = encoder.encode(&item.bytes, base.filter(|_| links < CHAIN_MAX))?;
        chain.push(if record.base.is_some() { links } else { 0 });
        out.push(wire(item.hash, &record));
    }
    Ok(out)
}

/// `flags | hash | base, of a delta | size u64 | length u32 | payload`.
fn wire(hash: Hash, record: &Record) -> Vec<u8> {
    let mut out = Vec::with_capacity(77 + record.payload.len());
    let delta = if record.base.is_some() { DELTA } else { 0 };
    out.push(delta | if record.zstd { ZSTD } else { 0 });
    out.extend_from_slice(&hash.0);
    if let Some(base) = record.base {
        out.extend_from_slice(&base.0);
    }
    out.extend_from_slice(&record.size.to_le_bytes());
    out.extend_from_slice(&(record.payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&record.payload);
    out
}

/// How many of `records` one request of `max` bytes takes: what their base64 and the rest of the
/// body fill. 0 when not even the first fits.
fn fitting(records: &[Vec<u8>], max: usize) -> usize {
    let mut bytes = 0;
    records
        .iter()
        .take_while(|r| {
            bytes += r.len();
            bytes.div_ceil(3) * 4 + 512 <= max
        })
        .count()
}

fn named(hash: &str) -> Result<Hash, String> {
    Hash::from_hex(hash).map_err(|e| e.to_string())
}

/// The `missing` contents in the order they go, each with the one it may be a delta against: the
/// versions of a path together and oldest first. Trees, commits and first versions have none.
fn plan<'a>(history: &'a History, missing: &'a HashSet<String>) -> Vec<(&'a str, Option<&'a str>)> {
    let mut order: Vec<(&str, usize, &str, &str)> = (history.objects.iter())
        .map(|(hash, (oid, kind))| {
            let before = history.before.get(oid);
            (
                before.map_or("", |b| b.path.as_str()),
                before.map_or(usize::MAX, |b| b.seq),
                hash.as_str(),
                *kind,
            )
        })
        .collect();
    order.sort_unstable();
    let mut previous: Option<(&str, &str)> = None;
    let mut out = Vec::new();
    for (path, _, hash, kind) in order {
        if kind != "blob" {
            if missing.contains(hash) {
                out.push((hash, None));
            }
            continue;
        }
        if missing.contains(hash) {
            let base = previous.filter(|(p, _)| *p == path).map(|(_, h)| h);
            out.push((hash, base));
        }
        previous = Some((path, hash));
    }
    out
}

fn too_large(fail: &Fail) -> bool {
    matches!(fail, Fail::Server { error, .. } if error["details"]["reason"] == "body_too_large")
}

impl App {
    /// Sends the records of one lot in order, in as many requests as they need, fewer in each
    /// while a proxy answers 413. A content that does not fit alone goes by `history_put`.
    pub(crate) fn send_lot(
        &self,
        project: &str,
        new: bool,
        items: &[Item],
        max: usize,
        progress: &Progress,
    ) -> Result<(), Fail> {
        let records = encode(items).map_err(|e| {
            Fail::Down(tr!(es: "no se pudo comprimir: {e}", en: "could not compress: {e}"))
        })?;
        let (mut at, mut most) = (0, usize::MAX);
        while at < records.len() {
            let n = fitting(&records[at..], max).min(most);
            if n > 0 {
                let data = STANDARD.encode(records[at..at + n].concat());
                let size = data.len() as u64;
                let args = json!({"project": project, "new": new, "data": data});
                match self.request("history_pack", args) {
                    Ok(_) => {
                        progress.sent_bytes.fetch_add(size, Ordering::Relaxed);
                        progress.add(n);
                        at += n;
                        continue;
                    }
                    Err(fail) if too_large(&fail) && n > 1 => {
                        most = n / 2;
                        continue;
                    }
                    Err(fail) if too_large(&fail) => {}
                    Err(fail) => return Err(fail),
                }
            }
            let one = &items[at];
            self.put_parts(project, new, &one.hash.to_hex(), &one.bytes, max)?;
            progress.add(1);
            at += 1;
        }
        Ok(())
    }

    /// Whether the server took `bytes` as a compressed lot of one.
    pub(crate) fn put_framed(&self, project: &str, new: bool, bytes: &[u8], max: usize) -> bool {
        let item = Item {
            hash: Hash::of(bytes),
            bytes: bytes.to_vec(),
            base: None,
        };
        let Ok(data) = frame(&[item]) else {
            return false;
        };
        if data.len() + 512 > max {
            return false;
        }
        let args = json!({"project": project, "new": new, "frame": true, "data": data});
        self.request("history_pack", args).is_ok()
    }

    /// Sends one lot as a frame, in halves while it does not fit the announced size or a proxy
    /// answers 413. What does not fit alone goes by `history_put`.
    fn send_frame(
        &self,
        project: &str,
        new: bool,
        items: &[Item],
        max: usize,
        progress: &Progress,
    ) -> Result<(), Fail> {
        let data = frame(items).map_err(|e| {
            Fail::Down(tr!(es: "no se pudo comprimir: {e}", en: "could not compress: {e}"))
        })?;
        // The rest of the body: the id, the operation and the project.
        if data.len() + 512 <= max {
            let size = data.len() as u64;
            let args = json!({"project": project, "new": new, "frame": true, "data": data});
            match self.request("history_pack", args) {
                Ok(_) => {
                    progress.sent_bytes.fetch_add(size, Ordering::Relaxed);
                    progress.add(items.len());
                    return Ok(());
                }
                Err(fail) if too_large(&fail) => {}
                Err(fail) => return Err(fail),
            }
        }
        match items {
            [one] => {
                self.put_parts(project, new, &one.hash.to_hex(), &one.bytes, max)?;
                progress.add(1);
                Ok(())
            }
            _ => {
                let (first, rest) = items.split_at(items.len() / 2);
                self.send_frame(project, new, first, max, progress)?;
                self.send_frame(project, new, rest, max, progress)
            }
        }
    }

    /// The contents `missing` of `history` (and its file) in lots, [`AT_ONCE`] in flight. The
    /// first failure stops the rest and is the one returned.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_lots(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        history: &History,
        (file_hash, file): (&str, &[u8]),
        missing: &HashSet<String>,
        max: usize,
    ) -> Result<(), Stop> {
        let mut cat =
            crate::git_history::reader(dir).map_err(|e| Stop::Said(self.git_refuse(&e)))?;
        let plan = plan(history, missing);
        let progress = Progress {
            json: self.cli.json,
            of: missing.len(),
            sent_bytes: AtomicU64::new(0),
            said: Mutex::new((0, None)),
        };
        let failed: Mutex<Option<Fail>> = Mutex::new(None);
        let (lots, todo) = sync_channel::<(bool, Vec<Item>)>(1);
        let todo = Mutex::new(todo);
        let read = std::thread::scope(|scope| {
            for _ in 0..AT_ONCE {
                scope.spawn(|| {
                    loop {
                        let next = todo.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok((framed, lot)) = next else {
                            break;
                        };
                        // After a failure the queue is only emptied.
                        if failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                            continue;
                        }
                        let sent = match framed {
                            true => self.send_frame(project, new, &lot, max, &progress),
                            false => self.send_lot(project, new, &lot, max, &progress),
                        };
                        if let Err(fail) = sent {
                            (failed.lock().unwrap_or_else(|e| e.into_inner())).get_or_insert(fail);
                        }
                    }
                });
            }
            let lots = lots;
            let mut lot: Vec<Item> = Vec::new();
            let mut placed: HashMap<&str, usize> = HashMap::new();
            let mut size = 0;
            // Trees, commits and the history file.
            let mut whole: Vec<Item> = Vec::new();
            let mut whole_size = 0;
            for (hash, before) in &plan {
                if failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                    return Ok(());
                }
                let (oid, kind) = &history.objects[*hash];
                let bytes = cat.read_object(oid, kind).map_err(|e| e.message)?;
                if bytes.len() > OBJECT_MAX {
                    if let Err(fail) = self.put_parts(project, new, hash, &bytes, max) {
                        (failed.lock().unwrap_or_else(|e| e.into_inner())).get_or_insert(fail);
                    }
                    continue;
                }
                if *kind != "blob" {
                    whole_size += bytes.len();
                    whole.push(Item {
                        hash: named(hash)?,
                        bytes,
                        base: None,
                    });
                    if whole_size >= LOT_RAW || whole.len() >= LOT_OBJECTS {
                        whole_size = 0;
                        let _ = lots.send((true, std::mem::take(&mut whole)));
                    }
                    continue;
                }
                let base = match before {
                    Some(before) => match placed.get(before) {
                        Some(at) => Some((named(before)?, Base::Lot(*at))),
                        // One of another lot may not be there yet: this one goes whole.
                        None if missing.contains(*before) => None,
                        None => {
                            let (oid, kind) = &history.objects[*before];
                            let held = cat.read_object(oid, kind).map_err(|e| e.message)?;
                            size += held.len();
                            Some((named(before)?, Base::Held(held)))
                        }
                    },
                    None => None,
                };
                size += bytes.len();
                placed.insert(hash, lot.len());
                lot.push(Item {
                    hash: named(hash)?,
                    bytes,
                    base,
                });
                if size >= LOT_RAW || lot.len() >= LOT_OBJECTS {
                    size = 0;
                    placed.clear();
                    // The workers outlive this side of the channel.
                    let _ = lots.send((false, std::mem::take(&mut lot)));
                }
            }
            if missing.contains(file_hash) {
                if file.len() > OBJECT_MAX {
                    if let Err(fail) = self.put_parts(project, new, file_hash, file, max) {
                        (failed.lock().unwrap_or_else(|e| e.into_inner())).get_or_insert(fail);
                    }
                } else {
                    whole.push(Item {
                        hash: named(file_hash)?,
                        bytes: file.to_vec(),
                        base: None,
                    });
                }
            }
            for (framed, last) in [(false, lot), (true, whole)] {
                if !last.is_empty() {
                    let _ = lots.send((framed, last));
                }
            }
            Ok::<(), String>(())
        });
        if let Some(fail) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(Stop::Failed(fail));
        }
        read.map_err(|e| Stop::Said(self.git_refuse(&e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(version: usize) -> Vec<u8> {
        let mut out: Vec<u8> = (0..400)
            .flat_map(|n| format!("line {n} of the file\n").into_bytes())
            .collect();
        out.extend(format!("version {version}\n").into_bytes());
        out
    }

    fn item(version: usize, base: Option<usize>) -> Item {
        let bytes = text(version);
        Item {
            hash: Hash::of(&bytes),
            bytes,
            base: base.map(|at| (Hash::of(&text(at)), Base::Lot(at))),
        }
    }

    #[test]
    fn a_later_version_goes_as_the_record_the_store_builds() {
        let items = [item(0, None), item(1, Some(0))];
        let records = encode(&items).unwrap();
        let want = RecordEncoder::new()
            .unwrap()
            .encode(&text(1), Some((Hash::of(&text(0)), &text(0))))
            .unwrap();
        assert!(want.base.is_some());
        assert_eq!(records[1], wire(items[1].hash, &want));
        assert_eq!(records[1][0] & DELTA, DELTA);
        assert_eq!(&records[1][33..65], &Hash::of(&text(0)).0);
    }

    #[test]
    fn a_chain_never_passes_what_the_server_takes() {
        let items: Vec<Item> = (0..120).map(|n| item(n, n.checked_sub(1))).collect();
        let records = encode(&items).unwrap();
        let mut links = 0;
        for record in records {
            links = if record[0] & DELTA != 0 { links + 1 } else { 0 };
            assert!(links < CHAIN_MAX);
        }
    }

    #[test]
    fn a_request_takes_what_fits_it() {
        let records = vec![vec![0; 300]; 4];
        assert_eq!(fitting(&records, 512 + 800), 2);
        assert_eq!(fitting(&records, 512), 0);
    }
}
