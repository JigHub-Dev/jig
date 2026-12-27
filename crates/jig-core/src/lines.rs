//! Three-way merge of text by lines (contract F2 §A.2).
//!
//! Pure functions over bytes: no allocation limits beyond the inputs, no clocks, no I/O.

use std::collections::HashMap;

/// A range of lines: `start` is 1-based; `count` may be zero (a position between lines).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// First line of the range (1-based); for an empty range, the line the range sits before.
    pub start: usize,
    /// Number of lines.
    pub count: usize,
}

/// A stretch both sides changed differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictHunk {
    /// Lines of the common ancestor.
    pub base: Span,
    /// Lines of the folder's side.
    pub mine: Span,
    /// Lines of the trunk's side.
    pub theirs: Span,
    /// The folder's lines, without line terminators (UTF-8 with replacement).
    pub mine_lines: Vec<String>,
    /// The trunk's lines, without line terminators.
    pub theirs_lines: Vec<String>,
}

/// Outcome of [`merge3_lines`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge3 {
    /// The merged content.
    Clean(Vec<u8>),
    /// The exact stretches that clash; never empty.
    Conflict(Vec<ConflictHunk>),
}

/// The Myers search stops past this many saved entries (8 bytes each, 64 MB) or this many
/// steps (cells visited plus lines compared, a few hundred ms); larger differences are treated as
/// one changed block, which is coarser but never wrong (review RA6: the search used to take up to
/// 256 MB and an unbounded time on a 4 MiB file of one-character lines).
const MYERS_BUDGET: usize = 8_000_000;
const MYERS_STEPS: usize = 60_000_000;

/// Splits `data` into lines that keep their terminator; the last one may lack it.
pub fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in memchr::memchr_iter(b'\n', data) {
        out.push(&data[start..=i]);
        start = i + 1;
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

/// One changed block: `a` lines of the old side replaced by `b` lines of the new side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hunk {
    a_start: usize,
    a_end: usize,
    b_start: usize,
    b_end: usize,
}

/// Minimal edit script between two id sequences as changed blocks, sorted and disjoint.
fn diff_ids(a: &[u32], b: &[u32]) -> Vec<Hunk> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a_end, b_end) = (a.len() - suffix, b.len() - suffix);
    let (ia, ib) = (&a[prefix..a_end], &b[prefix..b_end]);
    if ia.is_empty() && ib.is_empty() {
        return Vec::new();
    }
    let whole = Hunk {
        a_start: prefix,
        a_end,
        b_start: prefix,
        b_end,
    };
    if ia.is_empty() || ib.is_empty() {
        return vec![whole];
    }
    match myers(ia, ib) {
        Some((a_changed, b_changed)) => hunks_from_marks(&a_changed, &b_changed, prefix),
        None => vec![whole],
    }
}

/// Turns per-line "changed" marks into blocks; `offset` shifts both sides (the trimmed prefix).
fn hunks_from_marks(a_changed: &[bool], b_changed: &[bool], offset: usize) -> Vec<Hunk> {
    let (n, m) = (a_changed.len(), b_changed.len());
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < n || j < m {
        let a_same = i < n && !a_changed[i];
        let b_same = j < m && !b_changed[j];
        if a_same && b_same {
            i += 1;
            j += 1;
            continue;
        }
        let (si, sj) = (i, j);
        while i < n && a_changed[i] {
            i += 1;
        }
        while j < m && b_changed[j] {
            j += 1;
        }
        out.push(Hunk {
            a_start: offset + si,
            a_end: offset + i,
            b_start: offset + sj,
            b_end: offset + j,
        });
    }
    out
}

/// Myers' O(ND) shortest edit script; returns which lines of `a` are deleted and which of `b`
/// are inserted, or `None` when the search would exceed the memory budget.
fn myers(a: &[u32], b: &[u32]) -> Option<(Vec<bool>, Vec<bool>)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = n + m;
    let offset = max + 1;
    let mut v = vec![0isize; (2 * max + 3) as usize];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut used = 0usize;
    let mut steps = 0usize;
    let idx = |k: isize| (k + offset) as usize;
    let mut found = None;
    'search: for d in 0..=max {
        used += (2 * d + 3) as usize;
        if used > MYERS_BUDGET || steps > MYERS_STEPS {
            return None;
        }
        trace.push(v[idx(-d - 1)..=idx(d + 1)].to_vec());
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && v[idx(k - 1)] < v[idx(k + 1)]) {
                v[idx(k + 1)]
            } else {
                v[idx(k - 1)] + 1
            };
            let mut y = x - k;
            let from = x;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            steps += (x - from) as usize + 1;
            v[idx(k)] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'search;
            }
            k += 2;
        }
    }
    let d_total = found?;
    let mut a_changed = vec![false; a.len()];
    let mut b_changed = vec![false; b.len()];
    let (mut x, mut y) = (n, m);
    for d in (1..=d_total).rev() {
        let snap = &trace[d as usize];
        let at = |k: isize| snap[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        if prev_k == k + 1 {
            b_changed[prev_y as usize] = true;
        } else {
            a_changed[prev_x as usize] = true;
        }
        x = prev_x;
        y = prev_y;
    }
    Some((a_changed, b_changed))
}

/// Interned lines: equal byte lines get equal ids across all three sides.
struct Interner<'a> {
    ids: HashMap<&'a [u8], u32>,
}

impl<'a> Interner<'a> {
    fn ids(&mut self, lines: &[&'a [u8]]) -> Vec<u32> {
        lines
            .iter()
            .map(|l| {
                let next = self.ids.len() as u32;
                *self.ids.entry(l).or_insert(next)
            })
            .collect()
    }
}

fn text(lines: &[&[u8]]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            let trimmed = l.strip_suffix(b"\n").unwrap_or(l);
            let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
            String::from_utf8_lossy(trimmed).into_owned()
        })
        .collect()
}

/// Which side a changed block of the base comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Mine,
    Theirs,
}

/// Three-way merge of `mine` and `theirs` over `base`, line by line (contract F2 §A.2).
pub fn merge3_lines(base: &[u8], mine: &[u8], theirs: &[u8]) -> Merge3 {
    merge3_impl(base, mine, theirs, false)
}

/// Like [`merge3_lines`], but when both sides only insert lines at the same point (neither deletes
/// or edits a base line there) both insertions are kept: the trunk's (`theirs`) first, then the
/// folder's (`mine`), leaving out of the folder's the lines the trunk's insertion already holds.
/// Meant for registry files that grow by appending (contract F2 §A.4, rule `union`).
pub fn merge3_lines_union(base: &[u8], mine: &[u8], theirs: &[u8]) -> Merge3 {
    merge3_impl(base, mine, theirs, true)
}

/// The line without its terminator.
fn bare(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Alphanumeric characters that make a block of lines "distinctive" enough to be one entry written
/// twice (a table row, a record) and not scaffolding that records share (a blank line, `},`, `[[r]]`).
const DISTINCTIVE_ALNUM: usize = 12;
/// Largest `theirs.len() * mine.len()` aligned; beyond it the insertions are simply concatenated.
const ALIGN_CELLS: usize = 4_000_000;

fn alnum(line: &[u8]) -> usize {
    line.iter().filter(|b| b.is_ascii_alphanumeric()).count()
}

/// The pairs `(i, j)` of a heaviest common subsequence of the two insertions, comparing lines
/// without terminator; a match weighs `1 + alnum`, so substantial lines win over scaffolding.
fn align(theirs: &[&[u8]], mine: &[&[u8]]) -> Vec<(usize, usize)> {
    let (n, m) = (theirs.len(), mine.len());
    let width = m + 1;
    let mut best = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            let a = bare(theirs[i]);
            let mut v = best[(i + 1) * width + j].max(best[i * width + j + 1]);
            if a == bare(mine[j]) {
                v = v.max(best[(i + 1) * width + j + 1] + 1 + alnum(a) as u32);
            }
            best[i * width + j] = v;
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut pairs = Vec::new();
    while i < n && j < m {
        let a = bare(theirs[i]);
        if a == bare(mine[j])
            && best[i * width + j] == best[(i + 1) * width + j + 1] + 1 + alnum(a) as u32
        {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if best[(i + 1) * width + j] >= best[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// The two insertions made at one point, treated as two edits of an empty base (contract F7 §2):
/// the trunk's lines and the folder's lines are laid out in order, and a block of lines that both
/// hold, contiguous in both and distinctive (at least `DISTINCTIVE_ALNUM` alphanumeric characters),
/// is written once. Between two such blocks the trunk's lines come first, then the folder's. A line
/// equal to another line is never dropped for being equal alone: only whole shared blocks collapse.
/// A trunk line without terminator gets one when something follows it.
fn union_insertions(theirs: &[&[u8]], mine: &[&[u8]], out: &mut Vec<u8>) {
    let same =
        theirs.len() == mine.len() && theirs.iter().zip(mine).all(|(t, m)| bare(t) == bare(m));
    let mut anchors: Vec<(usize, usize, usize)> = Vec::new();
    if same {
        anchors.push((0, 0, theirs.len()));
    } else if theirs.len().saturating_mul(mine.len()) <= ALIGN_CELLS {
        let mut run: Option<(usize, usize, usize)> = None;
        let flush = |run: &mut Option<(usize, usize, usize)>, anchors: &mut Vec<_>| {
            if let Some((i, j, len)) = run.take()
                && theirs[i..i + len].iter().map(|l| alnum(l)).sum::<usize>() >= DISTINCTIVE_ALNUM
            {
                anchors.push((i, j, len));
            }
        };
        for (i, j) in align(theirs, mine) {
            match &mut run {
                Some((ri, rj, len)) if *ri + *len == i && *rj + *len == j => *len += 1,
                _ => {
                    flush(&mut run, &mut anchors);
                    run = Some((i, j, 1));
                }
            }
        }
        flush(&mut run, &mut anchors);
    }
    let mut open = false;
    let mut put = |line: &[u8], out: &mut Vec<u8>| {
        if open {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
        open = !line.ends_with(b"\n");
    };
    let (mut i, mut j) = (0, 0);
    for (ai, aj, len) in anchors.into_iter().chain([(theirs.len(), mine.len(), 0)]) {
        theirs[i..ai].iter().for_each(|l| put(l, out));
        mine[j..aj].iter().for_each(|l| put(l, out));
        theirs[ai..ai + len].iter().for_each(|l| put(l, out));
        (i, j) = (ai + len, aj + len);
    }
}

fn merge3_impl(base: &[u8], mine: &[u8], theirs: &[u8], union: bool) -> Merge3 {
    merge3_core(base, mine, theirs, union, None)
}

/// The merge itself. With `marked`, when the sides clash the whole merged file is also written
/// there with each clashing stretch between conflict markers (see [`merge3_lines_marked`]).
fn merge3_core(
    base: &[u8],
    mine: &[u8],
    theirs: &[u8],
    union: bool,
    marked: Option<&mut Vec<u8>>,
) -> Merge3 {
    if mine == theirs {
        return Merge3::Clean(mine.to_vec());
    }
    if base == mine {
        return Merge3::Clean(theirs.to_vec());
    }
    if base == theirs {
        return Merge3::Clean(mine.to_vec());
    }
    let (bl, ml, tl) = (split_lines(base), split_lines(mine), split_lines(theirs));
    let mut interner = Interner {
        ids: HashMap::new(),
    };
    let (bi, mi, ti) = (interner.ids(&bl), interner.ids(&ml), interner.ids(&tl));
    let hm = diff_ids(&bi, &mi);
    let ht = diff_ids(&bi, &ti);

    let mut merged: Vec<u8> = Vec::with_capacity(mine.len().max(theirs.len()));
    let mut conflicts: Vec<ConflictHunk> = Vec::new();
    let (mut pm, mut pt) = (0usize, 0usize);
    let mut pos = 0usize; // next base line not yet emitted
    // Offsets of each side relative to the base at `pos`.
    let (mut dm, mut dt) = (0isize, 0isize);

    while pm < hm.len() || pt < ht.len() {
        let next_m = hm.get(pm).map(|h| (h.a_start, Side::Mine));
        let next_t = ht.get(pt).map(|h| (h.a_start, Side::Theirs));
        let first = match (next_m, next_t) {
            (Some(m), Some(t)) => {
                if m.0 <= t.0 {
                    m
                } else {
                    t
                }
            }
            (Some(m), None) => m,
            (None, Some(t)) => t,
            (None, None) => break,
        };
        // Emit untouched base lines up to the group.
        let group_start = first.0;
        for line in &bl[pos..group_start] {
            merged.extend_from_slice(line);
        }
        // Grow the group while a block of either side touches it.
        let mut group_end = match first.1 {
            Side::Mine => hm[pm].a_end,
            Side::Theirs => ht[pt].a_end,
        };
        let (m_from, t_from) = (pm, pt);
        let mut m_count = 0;
        let mut t_count = 0;
        match first.1 {
            Side::Mine => {
                pm += 1;
                m_count += 1;
            }
            Side::Theirs => {
                pt += 1;
                t_count += 1;
            }
        }
        loop {
            let mut grew = false;
            if let Some(h) = hm.get(pm)
                && h.a_start <= group_end
            {
                group_end = group_end.max(h.a_end);
                pm += 1;
                m_count += 1;
                grew = true;
            }
            if let Some(h) = ht.get(pt)
                && h.a_start <= group_end
            {
                group_end = group_end.max(h.a_end);
                pt += 1;
                t_count += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        // Each side's lines over the group's base range.
        let side_range = |hunks: &[Hunk], from: usize, count: usize, delta: isize| {
            if count == 0 {
                let s = (group_start as isize + delta) as usize;
                let e = (group_end as isize + delta) as usize;
                (s, e)
            } else {
                let first = &hunks[from];
                let last = &hunks[from + count - 1];
                let s = first.b_start - (first.a_start - group_start);
                let e = last.b_end + (group_end - last.a_end);
                (s, e)
            }
        };
        let (ms, me) = side_range(&hm, m_from, m_count, dm);
        let (ts, te) = side_range(&ht, t_from, t_count, dt);
        // Both sides' offsets advance past the group.
        dm = me as isize - group_end as isize;
        dt = te as isize - group_end as isize;
        let mine_seg = &ml[ms..me];
        let theirs_seg = &tl[ts..te];
        match (m_count > 0, t_count > 0) {
            (true, false) => mine_seg.iter().for_each(|l| merged.extend_from_slice(l)),
            (false, true) => theirs_seg.iter().for_each(|l| merged.extend_from_slice(l)),
            _ if mine_seg == theirs_seg => {
                mine_seg.iter().for_each(|l| merged.extend_from_slice(l));
            }
            // Both only inserted at one point: the base range of the group is empty.
            _ if union && group_start == group_end => {
                union_insertions(theirs_seg, mine_seg, &mut merged);
            }
            _ => {
                let lead = mine_seg
                    .iter()
                    .zip(theirs_seg)
                    .take_while(|(a, b)| a == b)
                    .count();
                let trail = mine_seg[lead..]
                    .iter()
                    .rev()
                    .zip(theirs_seg[lead..].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                let (m_mid, t_mid) = (
                    &mine_seg[lead..mine_seg.len() - trail],
                    &theirs_seg[lead..theirs_seg.len() - trail],
                );
                if marked.is_some() {
                    emit_marked(
                        &mut merged,
                        &mine_seg[..lead],
                        &bl[group_start..group_end],
                        [
                            &mine_seg[lead..mine_seg.len() - trail],
                            &theirs_seg[lead..theirs_seg.len() - trail],
                        ],
                        &mine_seg[mine_seg.len() - trail..],
                    );
                }
                conflicts.push(ConflictHunk {
                    base: Span {
                        start: group_start + 1,
                        count: group_end - group_start,
                    },
                    mine: Span {
                        start: ms + lead + 1,
                        count: m_mid.len(),
                    },
                    theirs: Span {
                        start: ts + lead + 1,
                        count: t_mid.len(),
                    },
                    mine_lines: text(m_mid),
                    theirs_lines: text(t_mid),
                });
            }
        }
        pos = group_end;
    }
    for line in &bl[pos..] {
        merged.extend_from_slice(line);
    }
    if !conflicts.is_empty() {
        if let Some(out) = marked {
            *out = merged;
        }
        return Merge3::Conflict(conflicts);
    }
    Merge3::Clean(merged)
}

/// Writes one clashing stretch with conflict markers: the lines both sides share above it, then
/// `<<<<<<< mine`, the folder's lines, `||||||| base`, the base's, `=======`, the trunk's lines,
/// `>>>>>>> theirs`, and the shared lines below. Markers use the line ending of the stretch.
fn emit_marked(
    out: &mut Vec<u8>,
    lead: &[&[u8]],
    base: &[&[u8]],
    [mine, theirs]: [&[&[u8]]; 2],
    trail: &[&[u8]],
) {
    let eol: &[u8] = if lead
        .iter()
        .chain(mine)
        .chain(theirs)
        .chain(base)
        .any(|l| l.ends_with(b"\r\n"))
    {
        b"\r\n"
    } else {
        b"\n"
    };
    let lines = |out: &mut Vec<u8>, lines: &[&[u8]]| {
        for line in lines {
            out.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                out.extend_from_slice(eol);
            }
        }
    };
    lines(out, lead);
    out.extend_from_slice(b"<<<<<<< mine");
    out.extend_from_slice(eol);
    lines(out, mine);
    out.extend_from_slice(b"||||||| base");
    out.extend_from_slice(eol);
    lines(out, base);
    out.extend_from_slice(b"=======");
    out.extend_from_slice(eol);
    lines(out, theirs);
    out.extend_from_slice(b">>>>>>> theirs");
    out.extend_from_slice(eol);
    out.extend_from_slice(&trail.concat());
}

/// The whole merged file with conflict markers around every stretch that clashes (`None` when the
/// merge is clean). Meant for showing a conflict to a resolver: what does not clash is already merged.
pub fn merge3_lines_marked(base: &[u8], mine: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    marked_by(base, mine, theirs, false)
}

/// [`merge3_lines_marked`] for a file under the `union` rule: additions of both sides at one point
/// are joined, and only what still clashes is marked.
pub fn merge3_lines_union_marked(base: &[u8], mine: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    marked_by(base, mine, theirs, true)
}

fn marked_by(base: &[u8], mine: &[u8], theirs: &[u8], union: bool) -> Option<Vec<u8>> {
    let mut marked = Vec::new();
    match merge3_core(base, mine, theirs, union, Some(&mut marked)) {
        Merge3::Clean(_) => None,
        Merge3::Conflict(_) => Some(marked),
    }
}

/// A block that differs between two texts: lines `a_start..a_end` of the first (0-based, end
/// exclusive) became `b_start..b_end` of the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineHunk {
    /// First changed line of the first text.
    pub a_start: usize,
    /// One past the last changed line of the first text.
    pub a_end: usize,
    /// First changed line of the second text.
    pub b_start: usize,
    /// One past the last changed line of the second text.
    pub b_end: usize,
}

/// Bytes compared at once while looking for the common ends of two texts.
const CHUNK: usize = 64;

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let chunks = a
        .as_chunks::<CHUNK>()
        .0
        .iter()
        .zip(b.as_chunks::<CHUNK>().0);
    let whole = chunks.take_while(|(x, y)| x == y).count() * CHUNK;
    let rest = a[whole..].iter().zip(&b[whole..]);
    whole + rest.take_while(|(x, y)| x == y).count()
}

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let chunks =
        (a.as_rchunks::<CHUNK>().1.iter().rev()).zip(b.as_rchunks::<CHUNK>().1.iter().rev());
    let whole = chunks.take_while(|(x, y)| x == y).count() * CHUNK;
    let rest = a[..a.len() - whole]
        .iter()
        .rev()
        .zip(b[..b.len() - whole].iter().rev());
    whole + rest.take_while(|(x, y)| x == y).count()
}

/// What is left of `a` and `b` without the whole lines they share at the start and at the end,
/// after the number of lines dropped at the start. Comparing bytes is far cheaper than splitting
/// and hashing every line of two files that differ in a few.
///
/// The start drops exactly the common leading lines (all but an unterminated last line of equal
/// texts, which the end drops), as [`diff_ids`] would before looking at the end; so the blocks of
/// the middle, shifted by that number, are those of the whole texts.
fn differing_middle<'a>(a: &'a [u8], b: &'a [u8]) -> (usize, &'a [u8], &'a [u8]) {
    let same = common_prefix(a, b);
    let cut = memchr::memrchr(b'\n', &a[..same]).map_or(0, |i| i + 1);
    let skipped = memchr::memchr_iter(b'\n', &a[..cut]).count();
    let (a, b) = (&a[cut..], &b[cut..]);
    let shared = common_suffix(a, b);
    // The shared bytes are dropped from the first position where a line starts in both texts.
    let starts_line = |s: &[u8]| s.len() == shared || s[s.len() - shared - 1] == b'\n';
    let drop = if starts_line(a) && starts_line(b) {
        shared
    } else {
        memchr::memchr(b'\n', &a[a.len() - shared..]).map_or(0, |i| shared - i - 1)
    };
    (skipped, &a[..a.len() - drop], &b[..b.len() - drop])
}

/// The blocks that differ between `a` and `b` (a minimal edit script, sorted, disjoint).
pub fn line_hunks(a: &[u8], b: &[u8]) -> Vec<LineHunk> {
    let (skipped, a, b) = differing_middle(a, b);
    let (al, bl) = (split_lines(a), split_lines(b));
    let mut interner = Interner {
        ids: HashMap::new(),
    };
    let (ai, bi) = (interner.ids(&al), interner.ids(&bl));
    diff_ids(&ai, &bi)
        .into_iter()
        .map(|h| LineHunk {
            a_start: skipped + h.a_start,
            a_end: skipped + h.a_end,
            b_start: skipped + h.b_start,
            b_end: skipped + h.b_end,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(base: &str, mine: &str, theirs: &str) -> String {
        match merge3_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
            Merge3::Clean(v) => String::from_utf8(v).unwrap(),
            Merge3::Conflict(h) => panic!("unexpected conflict: {h:?}"),
        }
    }

    fn conflict(base: &str, mine: &str, theirs: &str) -> Vec<ConflictHunk> {
        match merge3_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
            Merge3::Conflict(h) => h,
            Merge3::Clean(v) => panic!("unexpected clean: {:?}", String::from_utf8_lossy(&v)),
        }
    }

    #[test]
    fn marked_merge_keeps_what_joins_and_marks_what_clashes() {
        let base = "a\nb\nc\nd\ne\n";
        let marked = |m: &str, t: &str| {
            merge3_lines_marked(base.as_bytes(), m.as_bytes(), t.as_bytes())
                .map(|v| String::from_utf8(v).unwrap())
        };
        assert_eq!(marked("a\nb\nc\nd\ne\n", "a\nb\nC\nd\ne\n"), None);
        // `a` changes in both (clash); the trunk also changes `e`, which is not in the clash.
        let got = marked("A1\nb\nc\nd\ne\n", "A2\nb\nc\nd\nE\n").unwrap();
        assert_eq!(
            got,
            "<<<<<<< mine\nA1\n||||||| base\na\n=======\nA2\n>>>>>>> theirs\nb\nc\nd\nE\n"
        );
        // A clash with shared lines around it; the last line has no terminator and CRLF is kept.
        let got = merge3_lines_marked(b"x\r\ny\r\nz", b"x\r\nY1\r\nz", b"x\r\nY2\r\nz").unwrap();
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "x\r\n<<<<<<< mine\r\nY1\r\n||||||| base\r\ny\r\n=======\r\nY2\r\n>>>>>>> theirs\r\nz"
        );
    }

    #[test]
    fn line_hunks_are_the_minimal_blocks() {
        let h = line_hunks(b"a\nb\nc\nd\n", b"a\nB\nc\nd\nnew\n");
        assert_eq!(
            h,
            vec![
                LineHunk {
                    a_start: 1,
                    a_end: 2,
                    b_start: 1,
                    b_end: 2
                },
                LineHunk {
                    a_start: 4,
                    a_end: 4,
                    b_start: 4,
                    b_end: 5
                },
            ]
        );
        assert!(line_hunks(b"same\n", b"same\n").is_empty());
    }

    /// `split_lines` as it was, one byte at a time.
    fn split_bytewise(data: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut start = 0;
        for (i, b) in data.iter().enumerate() {
            if *b == b'\n' {
                out.push(&data[start..=i]);
                start = i + 1;
            }
        }
        if start < data.len() {
            out.push(&data[start..]);
        }
        out
    }

    /// `line_hunks` as it was: every line of both texts split and interned.
    fn hunks_of_whole_texts(a: &[u8], b: &[u8]) -> Vec<LineHunk> {
        let (al, bl) = (split_bytewise(a), split_bytewise(b));
        let mut interner = Interner {
            ids: HashMap::new(),
        };
        let (ai, bi) = (interner.ids(&al), interner.ids(&bl));
        diff_ids(&ai, &bi)
            .into_iter()
            .map(|h| LineHunk {
                a_start: h.a_start,
                a_end: h.a_end,
                b_start: h.b_start,
                b_end: h.b_end,
            })
            .collect()
    }

    fn below(seed: &mut u64, n: usize) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed % n as u64) as usize
    }

    /// Few different lines, so they repeat; some end in CRLF, some are longer than [`CHUNK`].
    fn some_lines(seed: &mut u64, most: usize) -> Vec<Vec<u8>> {
        let long = "z".repeat(CHUNK + 7);
        let words = ["", "a", "b", "ab", "a\r", "\r", long.as_str()];
        (0..below(seed, most + 1))
            .map(|_| format!("{}\n", words[below(seed, words.len())]).into_bytes())
            .collect()
    }

    /// Changes `text` at the start, at the end or anywhere: by whole lines or by bytes, so one
    /// text can be a prefix of the other or end without a newline.
    fn changed(seed: &mut u64, text: &[u8]) -> Vec<u8> {
        let mut out = text.to_vec();
        for _ in 0..1 + below(seed, 3) {
            let at = match below(seed, 3) {
                0 => 0,
                1 => out.len(),
                _ => below(seed, out.len() + 1),
            };
            match below(seed, 5) {
                0 => {
                    let new = some_lines(seed, 3).concat();
                    out.splice(at..at, new);
                }
                1 => {
                    let end = (at + 1 + below(seed, 8)).min(out.len());
                    out.drain(at.min(end)..end);
                }
                2 => out.insert(at, b"ab\r\n"[below(seed, 4)]),
                3 => out.truncate(at),
                _ => {
                    out.pop();
                }
            }
        }
        out
    }

    #[test]
    fn line_hunks_and_split_lines_match_the_plain_algorithm() {
        let check = |a: &[u8], b: &[u8]| {
            assert_eq!(split_lines(a), split_bytewise(a), "{:?}", a.escape_ascii());
            for (x, y) in [(a, b), (b, a), (a, a)] {
                assert_eq!(
                    line_hunks(x, y),
                    hunks_of_whole_texts(x, y),
                    "{} -> {}",
                    x.escape_ascii(),
                    y.escape_ascii()
                );
            }
        };
        let edges: [&[u8]; 14] = [
            b"",
            b"\n",
            b"\n\n",
            b"a",
            b"a\n",
            b"a\r\n",
            b"a\na",
            b"a\na\n",
            b"a\n\na\n",
            b"ba\n",
            b"b\na\n",
            b"x\ny\nz\n",
            b"x\ny\nz",
            b"q\nr\n",
        ];
        for a in edges {
            for b in edges {
                check(a, b);
            }
        }
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..6000 {
            let most = [3, 12, 60][below(&mut seed, 3)];
            let a = some_lines(&mut seed, most).concat();
            let b = if below(&mut seed, 8) == 0 {
                some_lines(&mut seed, most).concat()
            } else {
                changed(&mut seed, &a)
            };
            check(&a, &b);
        }
    }

    #[test]
    fn only_the_changed_middle_is_split_into_lines() {
        let old: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 1000\n", "line one thousand\n");
        assert_eq!(
            differing_middle(old.as_bytes(), new.as_bytes()),
            (1000, &b"line 1000\n"[..], &b"line one thousand\n"[..])
        );
        assert_eq!(
            differing_middle(old.as_bytes(), old.as_bytes()),
            (2000, &b""[..], &b""[..])
        );
    }

    #[test]
    fn split_keeps_terminators() {
        let lines = split_lines(b"a\r\nb\nc");
        assert_eq!(lines, vec![&b"a\r\n"[..], b"b\n", b"c"]);
        assert!(split_lines(b"").is_empty());
    }

    #[test]
    fn distinct_lines_of_one_file_join() {
        let base = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let mine = "1\nTWO\n3\n4\n5\n6\n7\n8\n";
        let theirs = "1\n2\n3\n4\n5\n6\nSEVEN\n8\n";
        assert_eq!(clean(base, mine, theirs), "1\nTWO\n3\n4\n5\n6\nSEVEN\n8\n");
        assert_eq!(clean(base, theirs, mine), clean(base, mine, theirs));
    }

    #[test]
    fn same_lines_clash_with_exact_hunk() {
        let base = "a\nb\nc\nd\n";
        let h = conflict(base, "a\nB1\nc\nd\n", "a\nB2\nc\nd\n");
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].base, Span { start: 2, count: 1 });
        assert_eq!(h[0].mine, Span { start: 2, count: 1 });
        assert_eq!(h[0].theirs, Span { start: 2, count: 1 });
        assert_eq!(h[0].mine_lines, vec!["B1"]);
        assert_eq!(h[0].theirs_lines, vec!["B2"]);
    }

    #[test]
    fn identical_edits_join() {
        let base = "a\nb\nc\n";
        assert_eq!(clean(base, "a\nX\nc\n", "a\nX\nc\n"), "a\nX\nc\n");
        // Same insertion at the same point from both sides.
        assert_eq!(clean(base, "a\nN\nb\nc\n", "a\nN\nb\nc\n"), "a\nN\nb\nc\n");
    }

    #[test]
    fn adjacent_changes_touch_and_clash() {
        let base = "a\nb\nc\nd\n";
        let h = conflict(base, "a\nB\nc\nd\n", "a\nb\nC\nd\n");
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].base, Span { start: 2, count: 2 });
    }

    #[test]
    fn insertions_at_the_same_point_clash() {
        let h = conflict("a\nb\n", "a\nM\nb\n", "a\nT\nb\n");
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].base, Span { start: 2, count: 0 });
        assert_eq!(h[0].mine_lines, vec!["M"]);
        assert_eq!(h[0].theirs_lines, vec!["T"]);
    }

    #[test]
    fn insertion_and_deletion_far_apart_join() {
        let base = "a\nb\nc\nd\ne\nf\n";
        assert_eq!(
            clean(base, "a\nb\nNEW\nc\nd\ne\nf\n", "a\nb\nc\nd\ne\n"),
            "a\nb\nNEW\nc\nd\ne\n"
        );
    }

    #[test]
    fn crlf_is_preserved_and_exact() {
        let base = "a\r\nb\r\nc\r\n";
        assert_eq!(
            clean(base, "A\r\nb\r\nc\r\n", "a\r\nb\r\nC\r\n"),
            "A\r\nb\r\nC\r\n"
        );
        // A line ending change on one side against an edit of the same line on the other clashes.
        conflict(base, "a\nb\r\nc\r\n", "A\r\nb\r\nc\r\n");
    }

    #[test]
    fn missing_final_newline_is_kept_per_side() {
        // Only theirs touches the last line: its form (no newline) wins.
        assert_eq!(clean("a\nb\nc\n", "A\nb\nc\n", "a\nb\nc"), "A\nb\nc");
        // Mine appends after a last line without newline; theirs edits an earlier line.
        assert_eq!(clean("a\nx\nb", "a\nx\nb\nc\n", "A\nx\nb"), "A\nx\nb\nc\n");
        // The last line gaining its newline touches an edit right before it: a clash, like any adjacent change.
        conflict("a\nb", "a\nb\nc\n", "A\nb");
        // Both change the final line differently: clash.
        conflict("a\nb", "a\nb1", "a\nb2\n");
    }

    #[test]
    fn empty_base_add_add() {
        assert_eq!(clean("", "x\n", "x\n"), "x\n");
        let h = conflict("", "x\ny\n", "x\nz\n");
        assert_eq!(h[0].mine_lines, vec!["y"]);
        assert_eq!(h[0].theirs_lines, vec!["z"]);
    }

    #[test]
    fn delete_vs_edit_of_same_line_clashes_but_deletes_far_away_join() {
        let base = "a\nb\nc\nd\ne\n";
        conflict(base, "a\nc\nd\ne\n", "a\nB\nc\nd\ne\n");
        assert_eq!(clean(base, "b\nc\nd\ne\n", "a\nb\nc\nd\n"), "b\nc\nd\n");
    }

    #[test]
    fn shifted_blocks_use_each_sides_offsets() {
        let base = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let mine = "0\n0b\n1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let theirs = "1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n";
        assert_eq!(
            clean(base, mine, theirs),
            "0\n0b\n1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n"
        );
    }

    #[test]
    fn huge_difference_degrades_to_one_block_without_wrongness() {
        let base: String = (0..4000).map(|i| format!("b{i}\n")).collect();
        let mine: String = (0..4000).map(|i| format!("m{i}\n")).collect();
        let theirs = format!("{base}tail\n");
        // Mine rewrote everything, theirs appended: the append touches the rewritten block.
        conflict(&base, &mine, &theirs);
    }

    fn union(base: &str, mine: &str, theirs: &str) -> Result<String, Vec<ConflictHunk>> {
        match merge3_lines_union(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
            Merge3::Clean(v) => Ok(String::from_utf8(v).unwrap()),
            Merge3::Conflict(h) => Err(h),
        }
    }

    #[test]
    fn union_keeps_both_insertions_trunk_first() {
        let base = "a\nb\n";
        // Mine is the folder, theirs the trunk: the trunk's line comes first.
        assert_eq!(
            union(base, "a\nb\nM\n", "a\nb\nT\n").unwrap(),
            "a\nb\nT\nM\n"
        );
        assert_eq!(
            union(base, "a\nM\nb\n", "a\nT\nb\n").unwrap(),
            "a\nT\nM\nb\n"
        );
        // Several lines each, in their own order.
        assert_eq!(
            union(base, "a\nb\nM1\nM2\n", "a\nb\nT1\nT2\n").unwrap(),
            "a\nb\nT1\nT2\nM1\nM2\n"
        );
    }

    #[test]
    fn union_repeats_nothing_but_a_whole_identical_insertion() {
        let base = "a\nb\n";
        // Review RA5: only an insertion that is the same on both sides is kept once; a line that
        // merely equals a line of the other insertion is kept (it may belong to another record).
        assert_eq!(
            union(base, "a\nb\nX\nM\n", "a\nb\nT\nX\n").unwrap(),
            "a\nb\nT\nX\nX\nM\n"
        );
        assert_eq!(union(base, "a\nb\nX\n", "a\nb\nX\n").unwrap(), "a\nb\nX\n");
        assert_eq!(
            union(base, "a\nb\nX\nY\n", "a\nb\nX\nY\n").unwrap(),
            "a\nb\nX\nY\n"
        );
    }

    #[test]
    fn union_keeps_the_lines_of_a_record_that_look_like_the_trunks() {
        let base = "x = 1\n";
        let theirs = "x = 1\n\n[[r]]\nname = \"c\"\n";
        let mine = "x = 1\n\n[[r]]\nname = \"b\"\n";
        assert_eq!(
            union(base, mine, theirs).unwrap(),
            "x = 1\n\n[[r]]\nname = \"c\"\n\n[[r]]\nname = \"b\"\n"
        );
    }

    #[test]
    fn union_adds_the_missing_terminator_between_the_two_insertions() {
        let base = "a\n";
        assert_eq!(union(base, "a\nM\n", "a\nT").unwrap(), "a\nT\nM\n");
    }

    #[test]
    fn union_still_clashes_when_a_side_edits_or_deletes_there() {
        let base = "a\nb\nc\n";
        // One side rewrites the line the other inserts next to.
        assert!(union(base, "a\nB\nc\n", "a\nb\nT\nc\n").is_err());
        // Both rewrite the same line.
        assert!(union(base, "a\nB1\nc\n", "a\nB2\nc\n").is_err());
        // One side deletes a line the other leaves, and inserts at its edge.
        assert!(union(base, "a\nc\n", "a\nb\nT\nc\n").is_err());
    }

    #[test]
    fn union_leaves_other_hunks_to_the_plain_merge() {
        let base = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let mine = "1\nM\n2\n3\n4\n5\n6\n7\nMINE8\n";
        let theirs = "1\nT\n2\n3\n4\n5\n6\n7\n8\nT9\n";
        // The insertion before 2 joins by union; line 8 changes on one side and a line is appended on the other: they touch.
        assert!(union(base, mine, theirs).is_err());
        let mine = "1\nM\n2\n3\n4\n5\n6\n7\n8\n";
        assert_eq!(
            union(base, mine, theirs).unwrap(),
            "1\nT\nM\n2\n3\n4\n5\n6\n7\n8\nT9\n"
        );
    }

    #[test]
    fn binary_like_bytes_do_not_panic() {
        let _ = merge3_lines(b"\x00\xff\n\xfe", b"\x00\xff\nx", b"y\n\xfe");
    }
}
