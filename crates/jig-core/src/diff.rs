use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Bound;

use jig_types::{Change, ChangeOp, Entry, Manifest, RelPath, name_key};

/// One differing path with its entry on each side.
pub(crate) type Delta<'a> = (&'a RelPath, Option<&'a Entry>, Option<&'a Entry>);

/// Every path whose entry differs between `a` and `b`, sorted by path.
pub(crate) fn deltas<'a>(a: &'a Manifest, b: &'a Manifest) -> Vec<Delta<'a>> {
    let mut out = Vec::new();
    let mut left = a.entries.iter().peekable();
    let mut right = b.entries.iter().peekable();
    loop {
        match (left.peek(), right.peek()) {
            (None, None) => break,
            (Some(&(p, e)), None) => {
                out.push((p, Some(e), None));
                left.next();
            }
            (None, Some(&(p, e))) => {
                out.push((p, None, Some(e)));
                right.next();
            }
            (Some(&(pl, el)), Some(&(pr, er))) => match pl.cmp(pr) {
                std::cmp::Ordering::Less => {
                    out.push((pl, Some(el), None));
                    left.next();
                }
                std::cmp::Ordering::Greater => {
                    out.push((pr, None, Some(er)));
                    right.next();
                }
                std::cmp::Ordering::Equal => {
                    if el != er {
                        out.push((pl, Some(el), Some(er)));
                    }
                    left.next();
                    right.next();
                }
            },
        }
    }
    out
}

/// The changes that turn manifest `a` into manifest `b`, sorted by path.
pub fn diff(a: &Manifest, b: &Manifest) -> Vec<Change> {
    deltas(a, b)
        .into_iter()
        .filter_map(|(path, from, to)| {
            let op = match (from, to) {
                (None, Some(to)) => ChangeOp::Add(*to),
                (Some(from), None) => ChangeOp::Delete(*from),
                (Some(from), Some(to)) => ChangeOp::Modify {
                    from: *from,
                    to: *to,
                },
                (None, None) => return None,
            };
            Some(Change {
                path: path.clone(),
                op,
            })
        })
        .collect()
}

/// A folder's draft: the changes from its base to its latest photo.
pub fn draft(base: &Manifest, photo: &Manifest) -> Vec<Change> {
    diff(base, photo)
}

/// Whether two change sets share a path, one path is a directory prefix of the other, or two
/// paths (or their directories) are one name on some disks: all of which can make merging interact.
pub fn touches(changes_a: &[Change], changes_b: &[Change]) -> bool {
    let paths: BTreeSet<&str> = changes_a.iter().map(|c| c.path.as_str()).collect();
    let mut folded: HashMap<String, HashSet<&str>> = HashMap::new();
    for path in &paths {
        for prefix in prefixes(path) {
            folded.entry(name_key(prefix)).or_default().insert(prefix);
        }
    }
    changes_b.iter().any(|change| {
        let s = change.path.as_str();
        if paths.contains(s) {
            return true;
        }
        if s.match_indices('/').any(|(i, _)| paths.contains(&s[..i])) {
            return true;
        }
        // Descendants of `s` sort between "s/" and "s0" ('0' is the byte after '/').
        let from = format!("{s}/");
        let to = format!("{s}0");
        if paths
            .range::<str, _>((Bound::Included(from.as_str()), Bound::Excluded(to.as_str())))
            .next()
            .is_some()
        {
            return true;
        }
        prefixes(s).any(|prefix| {
            folded
                .get(&name_key(prefix))
                .is_some_and(|originals| !originals.contains(prefix))
        })
    })
}

/// The directory prefixes of `path` followed by `path` itself.
fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(i, _)| &path[..i])
        .chain(std::iter::once(path))
}
