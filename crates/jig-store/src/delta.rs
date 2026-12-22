//! A small copy/insert delta (the same idea as git's packfile deltas): the new content is described
//! as runs copied from a base content plus literal bytes.
//!
//! Format: `varint(base_len) varint(target_len)` then ops. `0x00 varint(n) <n bytes>` inserts literal
//! bytes; `0x01 varint(offset) varint(n)` copies `n` bytes of the base starting at `offset`. A delta
//! is only ever applied to the exact base it was made from, and the result of every read is checked
//! against the BLAKE3 hash of the content, so a damaged delta can never produce wrong data silently.
//!
//! The encoder indexes the base in aligned 16-byte blocks and slides a rolling hash over the target;
//! a hit is extended forwards and backwards. Own code rather than a crate: it is ~150 lines with no
//! dependency, the format is ours to keep stable on disk, and it can abort early (see `max_out`)
//! as soon as the delta cannot be small enough, which keeps wasted work on unrelated binaries low.

use jig_types::JigError;

type Result<T> = std::result::Result<T, JigError>;

const W: usize = 16;
const P: u64 = 0x0000_0100_0000_01b3;
const OP_INSERT: u8 = 0;
const OP_COPY: u8 = 1;
const PROBES: usize = 4;

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(input: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = *input
            .get(*pos)
            .ok_or_else(|| JigError::corrupt("delta: truncated number"))?;
        *pos += 1;
        if shift > 63 {
            return Err(JigError::corrupt("delta: number too long"));
        }
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn block_hash(b: &[u8]) -> u64 {
    let mut h = 0u64;
    for &x in b {
        h = h.wrapping_mul(P).wrapping_add(u64::from(x) + 1);
    }
    h
}

fn slot(h: u64, bits: u32) -> usize {
    (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as usize
}

fn flush_literals(out: &mut Vec<u8>, lits: &[u8]) {
    if lits.is_empty() {
        return;
    }
    out.push(OP_INSERT);
    put_varint(out, lits.len() as u64);
    out.extend_from_slice(lits);
}

/// Encodes `target` as a delta against `base`; `None` when the delta would be longer than `max_out`
/// bytes (or the inputs are too small to be worth it). The work stops as soon as that is certain.
pub fn encode(base: &[u8], target: &[u8], max_out: usize) -> Option<Vec<u8>> {
    if base.len() < W || target.len() < W || base.len() >= (u32::MAX as usize) * W {
        return None;
    }
    let nblocks = base.len() / W;
    let bits = ((nblocks * 2).next_power_of_two().trailing_zeros()).clamp(4, 32);
    let mut table = vec![0u32; 1usize << bits];
    let mask = table.len() - 1;
    for i in 0..nblocks {
        let h = block_hash(&base[i * W..i * W + W]);
        let mut s = slot(h, bits);
        for _ in 0..PROBES {
            if table[s] == 0 {
                table[s] = i as u32 + 1;
                break;
            }
            s = (s + 1) & mask;
        }
    }
    let mut pow = 1u64;
    for _ in 0..W - 1 {
        pow = pow.wrapping_mul(P);
    }

    let mut out = Vec::with_capacity(max_out.min(target.len() / 4 + 64));
    put_varint(&mut out, base.len() as u64);
    put_varint(&mut out, target.len() as u64);
    let (mut pos, mut lit_start) = (0usize, 0usize);
    let mut h = block_hash(&target[..W]);
    while pos + W <= target.len() {
        let mut found = None;
        let mut s = slot(h, bits);
        for _ in 0..PROBES {
            let t = table[s];
            if t == 0 {
                break;
            }
            let off = (t as usize - 1) * W;
            if base[off..off + W] == target[pos..pos + W] {
                found = Some(off);
                break;
            }
            s = (s + 1) & mask;
        }
        if let Some(bo) = found {
            let mut fwd = W;
            while pos + fwd < target.len()
                && bo + fwd < base.len()
                && target[pos + fwd] == base[bo + fwd]
            {
                fwd += 1;
            }
            let mut back = 0;
            while pos - back > lit_start
                && bo > back
                && target[pos - back - 1] == base[bo - back - 1]
            {
                back += 1;
            }
            flush_literals(&mut out, &target[lit_start..pos - back]);
            out.push(OP_COPY);
            put_varint(&mut out, (bo - back) as u64);
            put_varint(&mut out, (fwd + back) as u64);
            pos += fwd;
            lit_start = pos;
            if out.len() > max_out {
                return None;
            }
            if pos + W <= target.len() {
                h = block_hash(&target[pos..pos + W]);
            }
        } else {
            if pos + W < target.len() {
                h = h
                    .wrapping_sub((u64::from(target[pos]) + 1).wrapping_mul(pow))
                    .wrapping_mul(P)
                    .wrapping_add(u64::from(target[pos + W]) + 1);
            }
            pos += 1;
            if out.len() + (pos - lit_start) > max_out {
                return None;
            }
        }
    }
    flush_literals(&mut out, &target[lit_start..]);
    if out.len() > max_out {
        return None;
    }
    Some(out)
}

/// One step of a delta.
pub(crate) enum Op<'a> {
    Insert(&'a [u8]),
    Copy { off: usize, len: usize },
}

/// The lengths in the header of `delta` and the position of its first op.
pub(crate) fn header(delta: &[u8]) -> Result<(u64, u64, usize)> {
    let mut pos = 0;
    let base_len = get_varint(delta, &mut pos)?;
    let target_len = get_varint(delta, &mut pos)?;
    Ok((base_len, target_len, pos))
}

/// The op at `*pos` (advancing it), or `None` at the end.
pub(crate) fn next_op<'a>(delta: &'a [u8], pos: &mut usize) -> Result<Option<Op<'a>>> {
    if *pos >= delta.len() {
        return Ok(None);
    }
    let op = delta[*pos];
    *pos += 1;
    match op {
        OP_INSERT => {
            let n = get_varint(delta, pos)? as usize;
            let end = pos
                .checked_add(n)
                .filter(|&e| e <= delta.len())
                .ok_or_else(|| JigError::corrupt("delta: literal past the end"))?;
            let lit = &delta[*pos..end];
            *pos = end;
            Ok(Some(Op::Insert(lit)))
        }
        OP_COPY => {
            let off = get_varint(delta, pos)? as usize;
            let len = get_varint(delta, pos)? as usize;
            Ok(Some(Op::Copy { off, len }))
        }
        other => Err(JigError::corrupt(format!("delta: unknown op {other}"))),
    }
}

/// Applies `delta` to `base`. `Corrupt` if the delta does not belong to this base or is damaged.
pub fn apply(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0;
    let base_len = get_varint(delta, &mut pos)?;
    let target_len = get_varint(delta, &mut pos)?;
    if base_len != base.len() as u64 {
        return Err(JigError::corrupt(format!(
            "delta made for a base of {base_len} bytes, applied to one of {}",
            base.len()
        )));
    }
    let target_len = usize::try_from(target_len)
        .map_err(|_| JigError::corrupt("delta: the result is too large"))?;
    // The delta announces the length: do not reserve whatever it says.
    let mut out = Vec::with_capacity(target_len.min(1 << 26));
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        match op {
            OP_INSERT => {
                let n = get_varint(delta, &mut pos)? as usize;
                let end = pos
                    .checked_add(n)
                    .filter(|&e| e <= delta.len())
                    .ok_or_else(|| JigError::corrupt("delta: literal past the end"))?;
                out.extend_from_slice(&delta[pos..end]);
                pos = end;
            }
            OP_COPY => {
                let off = get_varint(delta, &mut pos)? as usize;
                let n = get_varint(delta, &mut pos)? as usize;
                let end = off
                    .checked_add(n)
                    .filter(|&e| e <= base.len())
                    .ok_or_else(|| JigError::corrupt("delta: copy past the end of the base"))?;
                out.extend_from_slice(&base[off..end]);
            }
            other => return Err(JigError::corrupt(format!("delta: unknown op {other}"))),
        }
        if out.len() > target_len {
            return Err(JigError::corrupt("delta: result longer than announced"));
        }
    }
    if out.len() != target_len {
        return Err(JigError::corrupt("delta: result shorter than announced"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u8 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as u8
    }

    fn random(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n).map(|_| lcg(&mut s)).collect()
    }

    #[test]
    fn roundtrip_with_edits_in_the_middle() {
        let base = random(100_000, 1);
        let mut target = base.clone();
        target.splice(40_000..40_010, *b"HELLO WORLD!!!");
        target.extend_from_slice(b"tail");
        target.splice(0..0, *b"head");
        let d = encode(&base, &target, target.len() / 2).expect("small delta");
        assert!(d.len() < 200, "{}", d.len());
        assert_eq!(apply(&base, &d).unwrap(), target);
    }

    #[test]
    fn unrelated_content_gives_no_delta() {
        let a = random(50_000, 1);
        let b = random(50_000, 2);
        assert!(encode(&a, &b, b.len() / 2).is_none());
    }

    #[test]
    fn identical_and_tiny_inputs() {
        let a = random(5_000, 3);
        let d = encode(&a, &a, 100).unwrap();
        assert_eq!(apply(&a, &d).unwrap(), a);
        assert!(encode(b"short", b"short", 100).is_none());
    }

    #[test]
    fn repeated_content_and_shifted_blocks() {
        let base: Vec<u8> = b"abcdefghijklmnop".repeat(500);
        let mut target = b"XYZ".to_vec();
        target.extend_from_slice(&base[7..]);
        let d = encode(&base, &target, target.len() / 2).unwrap();
        assert_eq!(apply(&base, &d).unwrap(), target);
    }

    #[test]
    fn a_damaged_or_misapplied_delta_is_refused() {
        let base = random(10_000, 4);
        let mut target = base.clone();
        target[5_000] ^= 0xff;
        let d = encode(&base, &target, 5_000).unwrap();
        assert!(apply(&base[..9_999], &d).is_err());
        assert!(apply(&base, &d[..d.len() - 1]).is_err());
        let mut bad = d.clone();
        bad[2] = 9;
        assert!(apply(&base, &bad).is_err());
    }
}
