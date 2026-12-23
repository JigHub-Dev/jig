//! A pack record on its own: what a client builds and sends, and what the server checks and appends
//! to a pack as it is. One encoding, shared by both: a [`crate::delta`] against a base when that
//! is at most half the content, and a zstd frame when that saves enough.

use std::borrow::Cow;

use jig_types::{Hash, JigError};

use crate::delta;
use crate::zframe;

type Result<T> = std::result::Result<T, JigError>;

/// Contents smaller than this are kept whole (a delta cannot pay off).
pub(crate) const MIN_DELTA_BLOB: u64 = 128;
/// Contents bigger than this are kept whole.
pub(crate) const MAX_DELTA_BLOB: u64 = 1 << 30;

/// One content as a pack keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// What the payload is a delta against; `None` for a whole content.
    pub base: Option<Hash>,
    /// Length of the content.
    pub size: u64,
    /// Whether the payload is one zstd frame.
    pub zstd: bool,
    pub payload: Vec<u8>,
}

impl Record {
    /// The content, from the payload and, for a delta, the content of its base. The hash is the
    /// caller's to compare, and `size` to bound before calling: no more than `size` is built.
    pub fn rebuild(&self, base: Option<&[u8]>) -> Result<Vec<u8>> {
        let payload = unpack(&self.payload, self.zstd, self.base.is_some(), self.size)?;
        match (self.base, base) {
            (None, _) => Ok(payload.into_owned()),
            (Some(_), Some(base)) => delta::apply(base, &payload),
            (Some(hash), None) => Err(JigError::invalid(format!(
                "a delta needs the content of its base {hash}"
            ))),
        }
    }
}

/// The payload of a record with its compression undone. A whole content is `size` long and a
/// delta rebuilds exactly `size`; a compressed delta is at most half of it, as it is encoded.
pub(crate) fn unpack(
    payload: &[u8],
    compressed: bool,
    is_delta: bool,
    size: u64,
) -> Result<Cow<'_, [u8]>> {
    let wrong = || JigError::corrupt("a record does not have the length it announces");
    let payload = if compressed {
        if size > zframe::MAX_SIZE {
            return Err(wrong());
        }
        let cap = if is_delta { size / 2 } else { size };
        Cow::Owned(zframe::decompress(payload, cap)?)
    } else {
        Cow::Borrowed(payload)
    };
    let announced = if is_delta {
        delta::header(&payload)?.1
    } else {
        payload.len() as u64
    };
    if announced != size {
        return Err(wrong());
    }
    Ok(payload)
}

/// Builds records; one per thread that encodes.
pub struct RecordEncoder(zframe::Compressor);

impl RecordEncoder {
    pub fn new() -> Result<RecordEncoder> {
        Ok(RecordEncoder(zframe::Compressor::new()?))
    }

    /// The record of `content`, as a delta against `base` when one is given and it pays.
    pub fn encode(&mut self, content: &[u8], base: Option<(Hash, &[u8])>) -> Result<Record> {
        let size = content.len() as u64;
        let delta = base
            .filter(|_| (MIN_DELTA_BLOB..=MAX_DELTA_BLOB).contains(&size))
            .and_then(|(hash, base)| {
                delta::encode(base, content, content.len() / 2).map(|d| (hash, d))
            });
        let (base, payload) = match &delta {
            Some((hash, d)) => (Some(*hash), d.as_slice()),
            None => (None, content),
        };
        let frame = self.0.shrink(payload, size)?;
        Ok(Record {
            base,
            size,
            zstd: frame.is_some(),
            payload: frame.unwrap_or_else(|| payload.to_vec()),
        })
    }
}
