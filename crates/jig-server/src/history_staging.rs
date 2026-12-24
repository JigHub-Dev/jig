//! What waits in the room of a history upload, in one append-only file, so that an object costs no
//! file of its own: frames of `tag` (0 the content, 1 the client's record), the BLAKE3 of the
//! content, `len` as `u32` little-endian and `len` bytes. The index is in memory and rebuilt from
//! the file; a frame cut short by a crash is dropped. Callers hold the writer lock of the room to
//! append. Nothing here is trusted: what is read is checked against its hash by who reads it.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use jig_types::Hash;

/// The name of the file within the room.
pub(super) const LOG: &str = "objects";
const HEADER: u64 = 1 + 32 + 4;
/// Contents rebuilt from records that a room keeps: a chain is walked once, not once per link.
const CACHE_BYTES: usize = 64 << 20;

#[derive(Clone, Copy)]
struct Slot {
    offset: u64,
    len: u32,
    record: bool,
}

/// A content and the length of the chain of records it was rebuilt from.
pub(super) type Rebuilt = (Arc<Vec<u8>>, u8);

#[derive(Default)]
struct State {
    file: Option<Arc<File>>,
    index: HashMap<Hash, Slot>,
    end: u64,
    cache: HashMap<Hash, Rebuilt>,
    order: VecDeque<Hash>,
    cached: usize,
}

pub(super) struct Staging {
    path: PathBuf,
    state: Mutex<State>,
}

static OPEN: LazyLock<Mutex<HashMap<PathBuf, Arc<Staging>>>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The staging file of `room`, which need not exist.
pub(super) fn of(room: &Path) -> Arc<Staging> {
    Arc::clone(lock(&OPEN).entry(room.to_path_buf()).or_insert_with(|| {
        let path = room.join(LOG);
        let state = Mutex::new(load(&path).unwrap_or_default());
        Arc::new(Staging { path, state })
    }))
}

/// Frees the contents rebuilt for a request when it ends: the cache is never kept for a room or
/// its project.
pub(super) struct Rebuilding(Arc<Staging>);

impl Drop for Rebuilding {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.cache = HashMap::new();
        state.order = VecDeque::new();
        state.cached = 0;
    }
}

/// Hold it while a request rebuilds contents of `room`.
pub(super) fn rebuilding(room: &Path) -> Rebuilding {
    Rebuilding(of(room))
}

/// Forgets `room`: call it whenever the room is removed.
pub(super) fn forget(room: &Path) {
    lock(&OPEN).remove(room);
}

fn load(path: &Path) -> io::Result<State> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let mut state = State::default();
    let mut header = [0u8; HEADER as usize];
    while state.end + HEADER <= len {
        file.read_exact_at(&mut header, state.end)?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&header[1..33]);
        let size = u32::from_le_bytes([header[33], header[34], header[35], header[36]]);
        let next = state.end + HEADER + u64::from(size);
        if header[0] > 1 || next > len {
            break;
        }
        let slot = Slot {
            offset: state.end + HEADER,
            len: size,
            record: header[0] == 1,
        };
        state.index.insert(Hash(hash), slot);
        state.end = next;
    }
    if state.end < len {
        file.set_len(state.end)?;
    }
    state.file = Some(Arc::new(file));
    Ok(state)
}

/// The frames of one request, written at once.
#[derive(Default)]
pub(super) struct Batch {
    bytes: Vec<u8>,
    slots: Vec<(Hash, Slot)>,
}

impl Batch {
    pub(super) fn add(&mut self, hash: Hash, record: bool, data: &[u8]) {
        let len = data.len() as u32;
        self.bytes.push(u8::from(record));
        self.bytes.extend_from_slice(&hash.0);
        self.bytes.extend_from_slice(&len.to_le_bytes());
        let offset = self.bytes.len() as u64;
        self.bytes.extend_from_slice(data);
        let slot = Slot {
            offset,
            len,
            record,
        };
        self.slots.push((hash, slot));
    }

    pub(super) fn len(&self) -> usize {
        self.slots.len()
    }
}

impl Staging {
    /// Appends `batch` durably; all of it or, on an error, none of it.
    pub(super) fn append(&self, batch: Batch) -> io::Result<()> {
        if batch.slots.is_empty() {
            return Ok(());
        }
        let mut state = lock(&self.state);
        let file = match &state.file {
            Some(file) => Arc::clone(file),
            None => {
                let file = Arc::new(
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&self.path)?,
                );
                state.file = Some(Arc::clone(&file));
                file
            }
        };
        let end = state.end;
        let written = file
            .write_all_at(&batch.bytes, end)
            .and_then(|()| jig_fs::fsync_submit(&file));
        if let Err(e) = written {
            let _ = file.set_len(end);
            return Err(e);
        }
        for (hash, mut slot) in batch.slots {
            slot.offset += end;
            state.index.insert(hash, slot);
        }
        state.end = end + batch.bytes.len() as u64;
        Ok(())
    }

    pub(super) fn holds(&self, hash: &Hash) -> bool {
        lock(&self.state).index.contains_key(hash)
    }

    /// How many objects wait here.
    pub(super) fn objects(&self) -> usize {
        lock(&self.state).index.len()
    }

    /// Stops holding `done` (their bytes go with the file); `true` when nothing is held.
    pub(super) fn release(&self, done: &[Hash]) -> bool {
        let mut state = lock(&self.state);
        for hash in done {
            state.index.remove(hash);
        }
        state.index.is_empty()
    }

    /// Whether `hash` waits as a record, and what was sent for it.
    pub(super) fn get(&self, hash: &Hash) -> io::Result<Option<(bool, Vec<u8>)>> {
        let (slot, file) = {
            let state = lock(&self.state);
            match (state.index.get(hash), &state.file) {
                (Some(slot), Some(file)) => (*slot, Arc::clone(file)),
                _ => return Ok(None),
            }
        };
        let mut bytes = vec![0; slot.len as usize];
        file.read_exact_at(&mut bytes, slot.offset)?;
        Ok(Some((slot.record, bytes)))
    }

    /// Bytes of rebuilt contents held now.
    #[cfg(test)]
    pub(super) fn cached_bytes(&self) -> usize {
        lock(&self.state).cached
    }

    pub(super) fn cached(&self, hash: &Hash) -> Option<Rebuilt> {
        lock(&self.state).cache.get(hash).cloned()
    }

    /// Keeps a content already checked against its hash.
    pub(super) fn keep(&self, hash: Hash, content: Rebuilt) {
        let size = content.0.len();
        if size > CACHE_BYTES / 4 {
            return;
        }
        let mut state = lock(&self.state);
        if state.cache.contains_key(&hash) {
            return;
        }
        while state.cached + size > CACHE_BYTES {
            let Some(old) = state.order.pop_front() else {
                break;
            };
            if let Some((bytes, _)) = state.cache.remove(&old) {
                state.cached -= bytes.len();
            }
        }
        state.cached += size;
        state.order.push_back(hash);
        state.cache.insert(hash, content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_appended_is_found_again_and_a_cut_frame_is_dropped() {
        let room = tempfile::tempdir().unwrap();
        let (one, two) = (Hash::of(b"one"), Hash::of(b"two"));
        let mut batch = Batch::default();
        batch.add(one, false, b"one");
        batch.add(two, true, b"record of two");
        of(room.path()).append(batch).unwrap();
        forget(room.path());
        let log = room.path().join(LOG);
        let full = std::fs::metadata(&log).unwrap().len();
        let mut bytes = std::fs::read(&log).unwrap();
        bytes.extend_from_slice(&[0; 20]);
        std::fs::write(&log, bytes).unwrap();
        let staged = of(room.path());
        assert_eq!(staged.get(&one).unwrap(), Some((false, b"one".to_vec())));
        assert_eq!(
            staged.get(&two).unwrap(),
            Some((true, b"record of two".to_vec()))
        );
        assert_eq!(staged.objects(), 2);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), full);
        forget(room.path());
    }
}
