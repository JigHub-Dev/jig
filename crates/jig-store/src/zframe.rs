//! The zstd framing of what the store keeps compressed: one frame per record, no dictionary, no
//! checksum of its own (every read is checked against the BLAKE3 of the content).
//!
//! Decompressing never takes more than the caller says the content can be: a frame that would
//! inflate past that is `Corrupt`, whatever it declares about itself.

use std::cell::RefCell;
use std::io::{self, Read};

use jig_types::JigError;

type Result<T> = std::result::Result<T, JigError>;

const LEVEL: i32 = 3;
/// Content bigger than this stays raw: it bounds the memory of a read and keeps ranges cheap.
pub(crate) const MAX_SIZE: u64 = 64 << 20;
/// Payloads smaller than this stay raw.
const MIN_PAYLOAD: usize = 128;
/// A big payload is first tried on this much of it: images and archives are not compressed whole.
const PROBE: usize = 64 << 10;
/// The largest window a frame may ask for.
const WINDOW_LOG_MAX: u32 = 26;

thread_local! {
    static DECODER: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

fn damaged(e: io::Error) -> JigError {
    JigError::corrupt(format!("a compressed record cannot be read: {e}"))
}

/// Refuses anything but one zstd frame whose window is at most [`WINDOW_LOG_MAX`]: what is kept
/// must be readable by a range, which streams. A single-segment frame has its content for window,
/// which the size cap of each reader already bounds.
fn check(frame: &[u8]) -> Result<()> {
    let refused = || JigError::corrupt("a compressed record is not one frame with a small window");
    if !frame.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        || zstd::zstd_safe::find_frame_compressed_size(frame) != Ok(frame.len())
    {
        return Err(refused());
    }
    let single_segment = frame.get(4).is_some_and(|d| d & 0x20 != 0);
    if !single_segment {
        let window = frame.get(5).ok_or_else(refused)?;
        let base = 1u64 << (10 + (window >> 3));
        if base + base / 8 * u64::from(window & 7) > 1 << WINDOW_LOG_MAX {
            return Err(refused());
        }
    }
    Ok(())
}

/// Compresses the payloads of one writer.
pub(crate) struct Compressor(zstd::bulk::Compressor<'static>);

impl Compressor {
    pub(crate) fn new() -> Result<Compressor> {
        Ok(Compressor(zstd::bulk::Compressor::new(LEVEL)?))
    }

    /// The frame to keep instead of `payload`, the record of a content of `size` bytes; `None` when
    /// it is better kept raw (too small, too big, or it saves less than a sixteenth).
    pub(crate) fn shrink(&mut self, payload: &[u8], size: u64) -> Result<Option<Vec<u8>>> {
        let pays = |raw: usize, packed: usize| packed <= raw - raw / 16;
        if payload.len() < MIN_PAYLOAD || size > MAX_SIZE || payload.len() as u64 > MAX_SIZE {
            return Ok(None);
        }
        if payload.len() > 2 * PROBE && !pays(PROBE, self.0.compress(&payload[..PROBE])?.len()) {
            return Ok(None);
        }
        let frame = self.0.compress(payload)?;
        Ok(pays(payload.len(), frame.len()).then_some(frame))
    }
}

/// The content of `frame`, which is at most `cap` bytes.
pub(crate) fn decompress(frame: &[u8], cap: u64) -> Result<Vec<u8>> {
    if cap > MAX_SIZE {
        return Err(JigError::corrupt(format!(
            "a compressed record announces {cap} bytes"
        )));
    }
    check(frame)?;
    DECODER.with_borrow_mut(|slot| {
        let decoder = match slot {
            Some(d) => d,
            None => slot.insert(zstd::bulk::Decompressor::new()?),
        };
        decoder.decompress(frame, cap as usize).map_err(damaged)
    })
}

/// Bytes `off..end` of the content of `frame`, decompressing only up to `end`.
pub(crate) fn range(frame: &[u8], off: u64, end: u64) -> Result<Vec<u8>> {
    if end > MAX_SIZE || off > end {
        return Err(JigError::corrupt(format!(
            "a compressed record announces {end} bytes"
        )));
    }
    check(frame)?;
    let mut decoder = zstd::stream::read::Decoder::with_buffer(frame).map_err(damaged)?;
    decoder.window_log_max(WINDOW_LOG_MAX).map_err(damaged)?;
    io::copy(&mut (&mut decoder).take(off), &mut io::sink()).map_err(damaged)?;
    let mut out = vec![0; (end - off) as usize];
    decoder.read_exact(&mut out).map_err(damaged)?;
    Ok(out)
}
