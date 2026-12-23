use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::{Bound, RangeBounds};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Mutex, RwLock};

use jig_types::{ErrorCode, Hash, JigError, TxId, TxRecord};

type Result<T> = std::result::Result<T, JigError>;

const MAGIC: &[u8; 8] = b"JIGLOG\0\0";
const VERSION: u32 = 1;
/// Magic plus format version.
const HEADER_LEN: u64 = 12;
/// Bytes before each payload: length and CRC-32, both little endian.
const FRAME_HEAD: u64 = 8;
/// Largest payload a record may have; larger lengths are treated as damage.
const MAX_PAYLOAD: u64 = 256 * 1024 * 1024;

/// How long opening the log waits for its lock before it answers `Busy`: long enough for a child
/// forked by a killed server to exec and let go of its inherited descriptors.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What recovery did when the log was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Recovery {
    /// Bytes of an incomplete or damaged tail that were cut off.
    pub truncated_bytes: u64,
}

/// The append-only trunk log: `u32 len | u32 crc32 | JSON payload` per record after a 12-byte header.
#[derive(Debug)]
pub(crate) struct TrunkLog {
    file: File,
    /// Start offset of record `n + 1` is `offsets[n]`; the vector length is the tip.
    index: RwLock<Index>,
    append_lock: Mutex<()>,
    recovery: Recovery,
}

#[derive(Debug)]
struct Index {
    offsets: Vec<u64>,
    end: u64,
}

fn header_bytes() -> [u8; 12] {
    let mut h = [0u8; 12];
    h[..8].copy_from_slice(MAGIC);
    h[8..].copy_from_slice(&VERSION.to_le_bytes());
    h
}

/// Encodes one framed record.
pub(crate) fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + FRAME_HEAD as usize);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Creates a new log file holding only the header, durably.
pub(crate) fn create(path: &Path) -> Result<()> {
    let f = OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all_at(&header_bytes(), 0)?;
    jig_fs::full_fsync(&f)?;
    if let Some(dir) = path.parent() {
        jig_fs::sync_dir(dir)?;
    }
    Ok(())
}

enum Frame {
    /// A complete frame with a valid CRC.
    Ok { payload: Vec<u8>, next: u64 },
    /// Incomplete, oversized, empty or CRC-mismatching.
    Bad,
}

fn read_frame(r: &mut impl Read, pos: u64, len: u64) -> Result<Frame> {
    if len - pos < FRAME_HEAD {
        return Ok(Frame::Bad);
    }
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    let plen = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as u64;
    let crc = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    if plen == 0 || plen > MAX_PAYLOAD || plen > len - pos - FRAME_HEAD {
        return Ok(Frame::Bad);
    }
    let mut payload = vec![0u8; plen as usize];
    r.read_exact(&mut payload)?;
    if crc32fast::hash(&payload) != crc {
        return Ok(Frame::Bad);
    }
    Ok(Frame::Ok {
        payload,
        next: pos + FRAME_HEAD + plen,
    })
}

/// Whether any offset in `bytes` starts a frame that is complete, has a valid CRC and holds a `TxRecord`.
fn contains_valid_record(bytes: &[u8]) -> bool {
    let n = bytes.len();
    let head = FRAME_HEAD as usize;
    (0..n.saturating_sub(head)).any(|o| {
        if bytes[o + head] != b'{' {
            return false;
        }
        let plen =
            u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]) as usize;
        let crc = u32::from_le_bytes([bytes[o + 4], bytes[o + 5], bytes[o + 6], bytes[o + 7]]);
        let Some(end) = (o + head).checked_add(plen).filter(|&e| e <= n) else {
            return false;
        };
        let payload = &bytes[o + head..end];
        crc32fast::hash(payload) == crc && serde_json::from_slice::<TxRecord>(payload).is_ok()
    })
}

/// A trunk log read without owning it (see [`scan_readonly`]).
#[derive(Debug)]
pub(crate) struct Scan {
    /// The records of the intact prefix, in order.
    pub records: Vec<TxRecord>,
    /// Where the intact prefix ends: the header plus every complete, valid frame.
    pub end: u64,
    /// The length of the file when it was read; bytes after `end` are an incomplete tail.
    pub len: u64,
}

/// Reads a trunk log read-only, without its lock and without changing it, so that a backup can pin a
/// consistent prefix of a log a running server appends to. A torn tail (a frame still being written)
/// is left out: `end < len`. Damage followed by a valid record, a broken id chain or a bad header is
/// `Corrupt`, as in [`TrunkLog::open`]. Unlike `open`, it does not look at the blobs.
pub(crate) fn scan_readonly(path: &Path) -> Result<Scan> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < HEADER_LEN {
        return Err(JigError::corrupt("trunk log has a damaged header"));
    }
    let mut have = [0u8; 12];
    file.read_exact_at(&mut have, 0)?;
    if &have[..8] != MAGIC {
        return Err(JigError::corrupt("trunk log has a bad magic number"));
    }
    let version = u32::from_le_bytes([have[8], have[9], have[10], have[11]]);
    if version != VERSION {
        return Err(JigError::corrupt(format!(
            "trunk log has unsupported version {version}"
        )));
    }
    let mut reader = BufReader::with_capacity(1 << 20, &file);
    reader.seek(SeekFrom::Start(HEADER_LEN))?;
    let mut pos = HEADER_LEN;
    let mut records: Vec<TxRecord> = Vec::new();
    while pos < len {
        match read_frame(&mut reader, pos, len)? {
            Frame::Ok { payload, next } => {
                let expected = TxId(records.len() as u64 + 1);
                let record: TxRecord = serde_json::from_slice(&payload).map_err(|e| {
                    JigError::corrupt(format!(
                        "record at offset {pos} has a valid checksum but is not a record: {e}"
                    ))
                })?;
                if record.id != expected || record.parent != TxId(expected.0 - 1) {
                    return Err(JigError::corrupt(format!(
                        "record at offset {pos} is {} (parent {}) but {expected} was expected",
                        record.id, record.parent
                    )));
                }
                records.push(record);
                pos = next;
            }
            Frame::Bad => {
                let mut rest = vec![0u8; (len - pos - 1) as usize];
                file.read_exact_at(&mut rest, pos + 1)?;
                if contains_valid_record(&rest) {
                    return Err(JigError::corrupt(format!(
                        "record after {} at offset {pos} is damaged but later records are valid",
                        TxId(records.len() as u64)
                    )));
                }
                break;
            }
        }
    }
    Ok(Scan {
        records,
        end: pos,
        len,
    })
}

impl TrunkLog {
    /// Opens the log, runs recovery and takes an exclusive lock on the file.
    ///
    /// An incomplete or damaged tail is truncated. Damage followed by a valid record, a record that
    /// breaks the id chain, or one whose manifest blob is missing is `Corrupt`.
    pub(crate) fn open(path: &Path, manifest_exists: impl Fn(&Hash) -> bool) -> Result<TrunkLog> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if !jig_fs::lock_exclusive_within(&file, LOCK_WAIT)? {
            return Err(JigError::new(
                ErrorCode::Busy,
                format!("trunk log {} is open in another process", path.display()),
            )
            .server_path(path));
        }
        let len = file.metadata()?.len();
        let header = header_bytes();
        if len < HEADER_LEN {
            let mut have = vec![0u8; len as usize];
            file.read_exact_at(&mut have, 0)?;
            if have != header[..len as usize] {
                return Err(JigError::corrupt("trunk log has a damaged header"));
            }
            file.set_len(0)?;
            file.write_all_at(&header, 0)?;
            jig_fs::full_fsync(&file)?;
        } else {
            let mut have = [0u8; 12];
            file.read_exact_at(&mut have, 0)?;
            if &have[..8] != MAGIC {
                return Err(JigError::corrupt("trunk log has a bad magic number"));
            }
            let version = u32::from_le_bytes([have[8], have[9], have[10], have[11]]);
            if version != VERSION {
                return Err(JigError::corrupt(format!(
                    "trunk log has unsupported version {version}"
                )));
            }
        }
        let len = file.metadata()?.len();

        let mut reader = BufReader::with_capacity(1 << 20, &file);
        reader.seek(SeekFrom::Start(HEADER_LEN))?;
        let mut pos = HEADER_LEN;
        let mut offsets: Vec<u64> = Vec::new();
        let mut truncated = 0;
        while pos < len {
            match read_frame(&mut reader, pos, len)? {
                Frame::Ok { payload, next } => {
                    let expected = TxId(offsets.len() as u64 + 1);
                    let record: TxRecord = serde_json::from_slice(&payload).map_err(|e| {
                        JigError::corrupt(format!(
                            "record at offset {pos} has a valid checksum but is not a record: {e}"
                        ))
                    })?;
                    if record.id != expected || record.parent != TxId(expected.0 - 1) {
                        return Err(JigError::corrupt(format!(
                            "record at offset {pos} is {} (parent {}) but {expected} was expected",
                            record.id, record.parent
                        )));
                    }
                    if !manifest_exists(&record.manifest) {
                        return Err(JigError::corrupt(format!(
                            "manifest {} of {} is missing",
                            record.manifest, record.id
                        )));
                    }
                    offsets.push(pos);
                    pos = next;
                }
                Frame::Bad => {
                    let mut rest = vec![0u8; (len - pos - 1) as usize];
                    file.read_exact_at(&mut rest, pos + 1)?;
                    if contains_valid_record(&rest) {
                        return Err(JigError::corrupt(format!(
                            "record after {} at offset {pos} is damaged but later records are valid",
                            TxId(offsets.len() as u64)
                        )));
                    }
                    truncated = len - pos;
                    break;
                }
            }
        }
        drop(reader);
        if truncated > 0 {
            file.set_len(pos)?;
            jig_fs::full_fsync(&file)?;
        }
        Ok(TrunkLog {
            file,
            index: RwLock::new(Index { offsets, end: pos }),
            append_lock: Mutex::new(()),
            recovery: Recovery {
                truncated_bytes: truncated,
            },
        })
    }

    pub(crate) fn recovery(&self) -> Recovery {
        self.recovery
    }

    pub(crate) fn tip(&self) -> TxId {
        TxId(
            self.index
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .offsets
                .len() as u64,
        )
    }

    /// Appends `record` and flushes it with `F_FULLFSYNC` before returning.
    pub(crate) fn append(&self, record: &TxRecord) -> Result<()> {
        self.append_with(record, true)
    }

    /// Flushes everything appended so far (the closing step of a run of unsynced appends).
    pub(crate) fn sync(&self) -> Result<()> {
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        jig_fs::full_fsync(&self.file)?;
        Ok(())
    }

    /// Appends `record`; with `durable` it is flushed before returning, without it the caller
    /// flushes later with [`TrunkLog::sync`].
    pub(crate) fn append_with(&self, record: &TxRecord, durable: bool) -> Result<()> {
        let payload = serde_json::to_vec(record)?;
        if payload.len() as u64 > MAX_PAYLOAD {
            return Err(JigError::invalid("record is too large"));
        }
        let framed = frame(&payload);
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (tip, end) = {
            let ix = self.index.read().unwrap_or_else(|e| e.into_inner());
            (TxId(ix.offsets.len() as u64), ix.end)
        };
        if record.id != tip.next() || record.parent != tip {
            return Err(JigError::new(
                ErrorCode::Conflict,
                format!(
                    "trunk tip is {tip}, cannot append {} with parent {}",
                    record.id, record.parent
                ),
            ));
        }
        let written = self.file.write_all_at(&framed, end).and_then(|()| {
            if durable {
                jig_fs::full_fsync(&self.file)
            } else {
                Ok(())
            }
        });
        if let Err(e) = written {
            let _ = self.file.set_len(end);
            return Err(e.into());
        }
        let mut ix = self.index.write().unwrap_or_else(|e| e.into_inner());
        ix.offsets.push(end);
        ix.end = end + framed.len() as u64;
        Ok(())
    }

    pub(crate) fn record(&self, id: TxId) -> Result<TxRecord> {
        let offset = {
            let ix = self.index.read().unwrap_or_else(|e| e.into_inner());
            match id.0.checked_sub(1).and_then(|i| ix.offsets.get(i as usize)) {
                Some(&o) => o,
                None => {
                    return Err(JigError::not_found(format!(
                        "{id} is not in the trunk (tip is @{})",
                        ix.offsets.len()
                    )));
                }
            }
        };
        let mut head = [0u8; 8];
        self.file.read_exact_at(&mut head, offset)?;
        let plen = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let crc = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        if plen as u64 > MAX_PAYLOAD {
            return Err(JigError::corrupt(format!(
                "record {id} has an impossible length"
            )));
        }
        let mut payload = vec![0u8; plen];
        self.file.read_exact_at(&mut payload, offset + FRAME_HEAD)?;
        if crc32fast::hash(&payload) != crc {
            return Err(JigError::corrupt(format!("record {id} fails its checksum")));
        }
        serde_json::from_slice(&payload).map_err(|e| JigError::corrupt(format!("record {id}: {e}")))
    }

    pub(crate) fn records(&self, range: impl RangeBounds<u64>) -> Result<Vec<TxRecord>> {
        let tip = self.tip().0;
        let start = match range.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s.saturating_add(1),
            Bound::Unbounded => 1,
        }
        .max(1);
        let end = match range.end_bound() {
            Bound::Included(&e) => e,
            Bound::Excluded(&e) => e.saturating_sub(1),
            Bound::Unbounded => tip,
        }
        .min(tip);
        (start..=end).map(|i| self.record(TxId(i))).collect()
    }
}
