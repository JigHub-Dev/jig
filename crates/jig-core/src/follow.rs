//! Following renames in a three-way merge: an edit to a file the other side renamed lands on the
//! new name, and two sides that disagree about a name are a conflict.
//!
//! A rename is only followed when nothing has to be guessed: one file removed and one added with
//! the same content, the file not empty. Anything less clear ([`History::alike`]) never joins two
//! files; it only stops a merge in which both sides removed the same file.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, Manifest, RelPath, name_key};

use crate::diff::deltas;
use crate::merge::{ConflictKind, ContentMerge, ContentMerger, FileConflict};

/// How many added files are compared by content when a rename is not exact.
const MAX_ALIKE: usize = 200;

/// One trunk transaction as far as following names needs it.
#[derive(Debug, Clone)]
pub struct Step {
    /// The transaction; `None` for a change of the same batch that has no number yet.
    pub tx: Option<u64>,
    /// Its changes, sorted by path.
    pub changes: Arc<Vec<Change>>,
}

/// What a merger knows of how the trunk got to its tip.
pub trait History {
    /// Whether names are followed at all; asked only when there is something to follow.
    fn follows(&self) -> bool {
        true
    }
    /// The transactions from the last one that removed `path` to the newest, oldest first; empty
    /// when none is known.
    fn since_removal(&self, path: &RelPath) -> Vec<Step>;
    /// Paths whose names mean nothing: generated files, which are made again under new names.
    fn ignores(&self, _path: &RelPath) -> bool {
        false
    }
    /// Whether two names that differ only in letter case are two files where the folders are: a
    /// file deleted under one is then not the one the trunk has under the other.
    fn spellings_are_apart(&self) -> bool {
        false
    }
    /// Whether two different entries look like one file (at least half of their lines).
    fn alike(&self, a: &Entry, b: &Entry) -> bool;
}

/// A file whose edits moved to its new name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    /// The name in the folder's base.
    pub from: RelPath,
    /// The name the merge used.
    pub to: RelPath,
    /// Whether the folder's own file moved (the trunk did the rename).
    pub folder_moves: bool,
}

/// Why two sides cannot agree about a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clash {
    /// The folder renamed `old` to the conflicted path, the trunk renamed it to `theirs`.
    BothRenamed {
        /// The name both started from.
        old: RelPath,
        /// The trunk's new name.
        theirs: RelPath,
    },
    /// The folder deleted the conflicted path, the trunk renamed it to `theirs`.
    IDeleted {
        /// The trunk's new name.
        theirs: RelPath,
    },
    /// The folder renamed `old` to the conflicted path, the trunk deleted it.
    TheyDeleted {
        /// The name the folder renamed.
        old: RelPath,
    },
    /// The trunk moved the folder `from` to `to` and the conflicted path is new under `from`.
    FolderMoved {
        /// The directory that moved.
        from: String,
        /// Where it went.
        to: String,
        /// The files the trunk moved with it.
        moves: Vec<(RelPath, RelPath)>,
        /// The folder's new files under `from`.
        new: Vec<RelPath>,
    },
    /// Two different files ended with one name and the same content.
    SameName,
}

/// A conflict about names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameClash {
    /// What disagrees.
    pub clash: Clash,
    /// The trunk transaction that renamed or deleted.
    pub tx: Option<u64>,
}

impl RenameClash {
    /// The paths, besides the conflicted one, that stay as the folder has them until `resolve`.
    pub fn held(&self) -> Vec<&RelPath> {
        match &self.clash {
            Clash::BothRenamed { old, theirs } => vec![old, theirs],
            Clash::IDeleted { theirs } => vec![theirs],
            Clash::TheyDeleted { old } => vec![old],
            Clash::FolderMoved { moves, .. } => moves.iter().flat_map(|(a, c)| [a, c]).collect(),
            Clash::SameName => Vec::new(),
        }
    }
}

/// The three trees with the followed files under one name, and what could not be followed.
pub(crate) struct Followed<'a> {
    pub base: Cow<'a, Manifest>,
    pub mine: Cow<'a, Manifest>,
    pub theirs: Cow<'a, Manifest>,
    pub moved: Vec<Moved>,
    pub clashes: Vec<FileConflict>,
}

enum Trunk {
    Moved(RelPath, Option<u64>),
    Gone(Option<u64>),
    /// Removed, and `0` may or may not be the same file.
    Unclear(RelPath, Option<u64>),
}

fn same_content(a: &Entry, b: &Entry) -> bool {
    a.hash == b.hash && std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind)
}

fn is_file(e: &Entry) -> bool {
    matches!(e.kind, EntryKind::File { .. })
}

/// The only one of `items`.
fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

fn change_of<'a>(changes: &'a [Change], path: &RelPath) -> Option<&'a ChangeOp> {
    changes
        .binary_search_by(|c| c.path.cmp(path))
        .ok()
        .map(|i| &changes[i].op)
}

/// What the trunk did with `path`, which its tip no longer holds; `None` when its records do not say.
fn track(path: &RelPath, theirs: &Manifest, history: &dyn History) -> Option<Trunk> {
    let mut at = path.clone();
    let mut alive = true;
    let mut tx = None;
    let steps = history.since_removal(path);
    if steps.is_empty() {
        return None;
    }
    for step in steps {
        match change_of(&step.changes, &at) {
            Some(ChangeOp::Delete(gone)) if alive => {
                tx = step.tx;
                let gone = *gone;
                let added = || {
                    step.changes.iter().filter_map(|c| match &c.op {
                        ChangeOp::Add(e) if is_file(e) && !history.ignores(&c.path) => {
                            Some((&c.path, *e))
                        }
                        _ => None,
                    })
                };
                let removed = step
                    .changes
                    .iter()
                    .filter(|c| matches!(&c.op, ChangeOp::Delete(e) if same_content(e, &gone)));
                let exact = only(added().filter(|(_, e)| same_content(e, &gone)));
                match exact {
                    Some((to, _)) if is_file(&gone) && gone.size > 0 && only(removed).is_some() => {
                        at = to.clone();
                    }
                    _ => {
                        let like = added()
                            .take(MAX_ALIKE)
                            .find(|(_, e)| same_content(e, &gone) || history.alike(&gone, e));
                        if let Some((to, _)) = like
                            && theirs.get(to).is_some()
                        {
                            return Some(Trunk::Unclear(to.clone(), tx));
                        }
                        alive = false;
                    }
                }
            }
            Some(ChangeOp::Add(_)) if !alive => alive = true,
            _ => {}
        }
    }
    Some(if alive && at != *path && theirs.get(&at).is_some() {
        Trunk::Moved(at, tx)
    } else {
        Trunk::Gone(tx)
    })
}

/// The files `mine` renamed without touching them: one removed and one added with that content.
fn own_moves(base: &Manifest, mine: &Manifest) -> BTreeMap<RelPath, RelPath> {
    let changed = deltas(base, mine);
    let key = |e: &Entry| (e.hash, is_file(e));
    let mut removed: BTreeMap<(Hash, bool), Vec<&RelPath>> = BTreeMap::new();
    let mut added: BTreeMap<(Hash, bool), Vec<&RelPath>> = BTreeMap::new();
    for (path, b, m) in &changed {
        match (b, m) {
            (Some(b), None) if is_file(b) && b.size > 0 => {
                removed.entry(key(b)).or_default().push(path);
            }
            (None, Some(m)) if is_file(m) && m.size > 0 => {
                added.entry(key(m)).or_default().push(path);
            }
            _ => {}
        }
    }
    removed
        .into_iter()
        .filter_map(|(k, from)| {
            let from = only(from.into_iter())?;
            let to = only(added.get(&k)?.iter())?;
            Some((from.clone(), (*to).clone()))
        })
        .collect()
}

/// `side` with `from` under `to`; `None` when the result is no valid tree.
fn rekey(side: &Manifest, from: &RelPath, to: &RelPath) -> Option<Manifest> {
    let mut out = side.clone();
    let entry = out.entries.remove(from)?;
    if out.entries.insert(to.clone(), entry).is_some() {
        return None;
    }
    out.prune_dirs();
    out.validate().ok()?;
    Some(out)
}

fn clash(
    path: &RelPath,
    kind: ConflictKind,
    base: Option<Entry>,
    mine: Option<&Entry>,
    theirs: Option<&Entry>,
    what: Clash,
    tx: Option<u64>,
) -> FileConflict {
    FileConflict {
        path: path.clone(),
        kind,
        base,
        mine: mine.copied(),
        theirs: theirs.copied(),
        detail: None,
        rename: Some(RenameClash { clash: what, tx }),
    }
}

/// The directory `d` of `path` and, for each one, its parents, the outermost first.
fn parents(path: &RelPath) -> impl Iterator<Item = &str> {
    let s = path.as_str();
    s.match_indices('/').map(move |(i, _)| &s[..i])
}

fn under<'a>(tree: &'a Manifest, dir: &str) -> impl Iterator<Item = (&'a RelPath, &'a Entry)> {
    let prefix = format!("{dir}/");
    tree.entries
        .iter()
        .filter(move |(p, _)| p.as_str().starts_with(&prefix))
}

/// The folder's new files under a directory the trunk moved whole.
fn folder_moves(
    base: &Manifest,
    mine: &Manifest,
    theirs: &Manifest,
    taken: &BTreeSet<RelPath>,
    history: &dyn History,
) -> Vec<FileConflict> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let new: Vec<&RelPath> = mine
        .entries
        .iter()
        .filter(|(p, e)| {
            e.kind != EntryKind::Dir
                && base.get(p).is_none()
                && theirs.get(p).is_none()
                && !taken.contains(*p)
                && !history.ignores(p)
        })
        .map(|(p, _)| p)
        .collect();
    for path in &new {
        let Some(dir) = parents(path).find(|d| under(theirs, d).next().is_none()) else {
            continue;
        };
        if !seen.insert(dir.to_string()) {
            continue;
        }
        let mut target: Option<String> = None;
        let mut moves = Vec::new();
        let mut tx = None;
        let mut whole = true;
        for (old, _) in
            under(base, dir).filter(|(p, e)| e.kind != EntryKind::Dir && !history.ignores(p))
        {
            let Some(Trunk::Moved(to, at)) = track(old, theirs, history) else {
                whole = false;
                break;
            };
            let rest = &old.as_str()[dir.len()..];
            let Some(into) = to.as_str().strip_suffix(rest) else {
                whole = false;
                break;
            };
            if target.get_or_insert_with(|| into.to_string()) != into {
                whole = false;
                break;
            }
            tx = at;
            moves.push((old.clone(), to));
        }
        let Some(to) = target.filter(|_| whole) else {
            continue;
        };
        let inside: Vec<RelPath> = new
            .iter()
            .filter(|p| {
                p.as_str()
                    .strip_prefix(dir)
                    .is_some_and(|r| r.starts_with('/'))
            })
            .map(|p| (*p).clone())
            .collect();
        for file in &inside {
            out.push(clash(
                file,
                ConflictKind::ModifyDelete,
                None,
                mine.get(file),
                None,
                Clash::FolderMoved {
                    from: dir.to_string(),
                    to: to.clone(),
                    moves: moves.clone(),
                    new: inside.clone(),
                },
                tx,
            ));
        }
    }
    out
}

/// Whether the folder removed a file, or changed or added one where the trunk has none any more.
fn something_to_follow(base: &Manifest, mine: &Manifest, theirs: &Manifest) -> bool {
    deltas(base, mine)
        .into_iter()
        .any(|(p, b, m)| match (b, m) {
            (Some(_), None) => true,
            (Some(_), Some(_)) => theirs.get(p).is_none(),
            _ => {
                theirs.get(p).is_none()
                    && parents(p).any(|d| {
                        under(theirs, d).next().is_none() && under(base, d).next().is_some()
                    })
            }
        })
}

/// Puts each file one side renamed and the other edited under one name, and lists the conflicts
/// about names.
pub(crate) fn follow<'a>(
    base: &'a Manifest,
    mine: &'a Manifest,
    theirs: &'a Manifest,
    history: &dyn History,
) -> Followed<'a> {
    let mut out = Followed {
        base: Cow::Borrowed(base),
        mine: Cow::Borrowed(mine),
        theirs: Cow::Borrowed(theirs),
        moved: Vec::new(),
        clashes: Vec::new(),
    };
    if !something_to_follow(base, mine, theirs) || !history.follows() {
        return out;
    }
    let mut own = own_moves(base, mine);
    own.retain(|a, b| !history.ignores(a) && !history.ignores(b));
    let own_added: Vec<(&RelPath, &Entry)> = deltas(base, mine)
        .into_iter()
        .filter_map(|(p, b, m)| match (b, m) {
            (None, Some(m)) if is_file(m) && !history.ignores(p) => Some((p, m)),
            _ => None,
        })
        .collect();
    // Names a clash or a follow already speaks for.
    let mut taken: BTreeSet<RelPath> = BTreeSet::new();

    for (a, was, now) in deltas(base, mine) {
        let Some(was) = was.filter(|e| e.kind != EntryKind::Dir) else {
            continue;
        };
        if theirs.get(a).is_some() || history.ignores(a) {
            continue;
        }
        let Some(trunk) = track(a, theirs, history) else {
            continue;
        };
        // Where the folder's file went: the exact rename, or one that looks like it.
        let to = match now {
            Some(_) => None,
            None => own.get(a).or_else(|| {
                own_added
                    .iter()
                    .take(MAX_ALIKE)
                    .find(|(_, e)| same_content(e, was) || history.alike(was, e))
                    .map(|(p, _)| *p)
            }),
        };
        // The folder already holds what the trunk has there: both did the same.
        if let Trunk::Moved(c, _) | Trunk::Unclear(c, _) = &trunk
            && now.is_none()
            && base.get(c).is_none()
            && mine.get(c).is_some()
            && mine.get(c) == theirs.get(c)
        {
            taken.insert(c.clone());
            continue;
        }
        match (now, to, trunk) {
            (Some(_), _, Trunk::Moved(c, _)) => {
                if base.get(&c).is_some() || mine.get(&c).is_some() {
                    continue;
                }
                if let (Some(b), Some(m)) = (rekey(&out.base, a, &c), rekey(&out.mine, a, &c)) {
                    (out.base, out.mine) = (Cow::Owned(b), Cow::Owned(m));
                    out.moved.push(Moved {
                        from: a.clone(),
                        to: c.clone(),
                        folder_moves: true,
                    });
                    taken.insert(c);
                }
            }
            (Some(_), _, _) => {}
            (None, Some(b), Trunk::Moved(c, tx)) => {
                taken.insert(b.clone());
                if *b == c {
                    if base.get(&c).is_none()
                        && let Some(moved) = rekey(&out.base, a, &c)
                    {
                        out.base = Cow::Owned(moved);
                        out.moved.push(Moved {
                            from: a.clone(),
                            to: c,
                            folder_moves: false,
                        });
                    }
                    continue;
                }
                let what = Clash::BothRenamed {
                    old: a.clone(),
                    theirs: c.clone(),
                };
                out.clashes.push(clash(
                    b,
                    ConflictKind::ModifyModify,
                    Some(*was),
                    mine.get(b),
                    theirs.get(&c),
                    what,
                    tx,
                ));
            }
            (None, Some(b), Trunk::Unclear(c, tx)) => {
                if *b == c {
                    continue;
                }
                taken.insert(b.clone());
                let what = Clash::BothRenamed {
                    old: a.clone(),
                    theirs: c.clone(),
                };
                out.clashes.push(clash(
                    b,
                    ConflictKind::ModifyModify,
                    Some(*was),
                    mine.get(b),
                    theirs.get(&c),
                    what,
                    tx,
                ));
            }
            (None, Some(b), Trunk::Gone(tx)) => {
                taken.insert(b.clone());
                out.clashes.push(clash(
                    b,
                    ConflictKind::ModifyDelete,
                    Some(*was),
                    mine.get(b),
                    None,
                    Clash::TheyDeleted { old: a.clone() },
                    tx,
                ));
            }
            // Deleted here and only respelled in the trunk, where that is another file: a plain
            // delete and add, so the trunk's arrives.
            (None, None, Trunk::Moved(c, tx) | Trunk::Unclear(c, tx))
                if !(name_key(a.as_str()) == name_key(c.as_str())
                    && history.spellings_are_apart()) =>
            {
                out.clashes.push(clash(
                    a,
                    ConflictKind::DeleteModify,
                    Some(*was),
                    None,
                    theirs.get(&c),
                    Clash::IDeleted { theirs: c.clone() },
                    tx,
                ));
            }
            (None, None, _) => {}
        }
    }

    // The folder renamed a file the trunk only edited: the trunk's edit goes to the new name.
    for (a, b) in &own {
        let (Some(was), Some(now)) = (base.get(a), theirs.get(a)) else {
            continue;
        };
        if was == now || theirs.get(b).is_some() {
            continue;
        }
        if let (Some(moved_base), Some(moved_theirs)) =
            (rekey(&out.base, a, b), rekey(&out.theirs, a, b))
        {
            (out.base, out.theirs) = (Cow::Owned(moved_base), Cow::Owned(moved_theirs));
            out.moved.push(Moved {
                from: a.clone(),
                to: b.clone(),
                folder_moves: false,
            });
        }
    }

    // Two files that ended with one name: with different content the merge already says so.
    for (a, b) in &own {
        if taken.contains(b) || base.get(b).is_some() {
            continue;
        }
        if theirs.get(b).is_some() && theirs.get(b) == mine.get(b) {
            out.clashes.push(clash(
                b,
                ConflictKind::AddAdd,
                None,
                mine.get(b),
                theirs.get(b),
                Clash::SameName,
                None,
            ));
            taken.insert(a.clone());
        }
    }

    let folders = folder_moves(base, mine, theirs, &taken, history);
    out.clashes.extend(folders);
    out
}

/// The folder's base and tree after closing a conflict about names.
///
/// `theirs` takes the trunk's name; `mine` keeps the folder's, with the trunk's later changes of the
/// file when they join without clashing.
pub fn resolve_rename(
    base: &Manifest,
    folder: &Manifest,
    tip: &Manifest,
    path: &RelPath,
    clash: &RenameClash,
    take_theirs: bool,
    merger: &dyn ContentMerger,
) -> (Manifest, Manifest) {
    let mut new_base = base.clone();
    let mut after = folder.clone();
    // The folder's `mine` with what the trunk changed from `was` to `theirs`, when they join.
    let joined = |at: &RelPath, was: Option<&Entry>, mine: &Entry, theirs: &Entry| {
        if was.is_some_and(|w| same_content(w, mine)) {
            return Some(*theirs);
        }
        if was.is_some_and(|w| same_content(w, theirs)) || same_content(mine, theirs) {
            return Some(*mine);
        }
        match merger.merge(at, was, Some(mine), Some(theirs)) {
            ContentMerge::Merged(entry) | ContentMerge::Joined { entry, .. } => Some(entry),
            _ => None,
        }
    };
    let set = |tree: &mut Manifest, at: &RelPath, entry: Option<&Entry>| match entry {
        Some(e) => {
            tree.entries.insert(at.clone(), *e);
        }
        None => {
            tree.entries.remove(at);
        }
    };
    match &clash.clash {
        Clash::BothRenamed { old, theirs } => {
            new_base.entries.remove(old);
            set(&mut new_base, theirs, tip.get(theirs));
            if take_theirs {
                after.entries.remove(path);
                set(&mut after, theirs, tip.get(theirs));
            } else if let (Some(mine), Some(new)) = (folder.get(path), tip.get(theirs))
                && let Some(entry) = joined(path, base.get(old), mine, new)
            {
                after.entries.insert(path.clone(), entry);
            }
        }
        Clash::IDeleted { theirs } => {
            new_base.entries.remove(path);
            set(&mut new_base, theirs, tip.get(theirs));
            if take_theirs {
                set(&mut after, theirs, tip.get(theirs));
            }
        }
        Clash::TheyDeleted { old } => {
            new_base.entries.remove(old);
            if take_theirs {
                after.entries.remove(path);
            }
        }
        Clash::FolderMoved {
            from,
            to,
            moves,
            new,
        } => {
            for (a, c) in moves {
                let was = base.get(a);
                new_base.entries.remove(a);
                set(&mut new_base, c, tip.get(c));
                let Some(mine) = after.entries.remove(a) else {
                    continue;
                };
                let entry = tip.get(c).and_then(|t| joined(c, was, &mine, t));
                if entry.is_none() {
                    // They clash: the old base stays, so the next merge says so at the new name.
                    set(&mut new_base, c, was);
                }
                after.entries.insert(c.clone(), entry.unwrap_or(mine));
            }
            if take_theirs {
                for file in new {
                    let Some(rest) = file.as_str().strip_prefix(from.as_str()) else {
                        continue;
                    };
                    if let Ok(into) = RelPath::new(&format!("{to}{rest}"))
                        && !after.entries.contains_key(&into)
                        && let Some(entry) = after.entries.remove(file)
                    {
                        after.entries.insert(into, entry);
                    }
                }
            }
        }
        Clash::SameName => {
            set(&mut new_base, path, tip.get(path));
            if take_theirs {
                set(&mut after, path, tip.get(path));
            }
        }
    }
    new_base.prune_dirs();
    after.prune_dirs();
    (new_base, after)
}
