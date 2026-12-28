//! Conflict marks in a folder's files (F8).
//!
//! When `jig sync` cannot join a text file, it writes the file merged as far as it can go: what both
//! sides changed without clashing is already in, and only each clashing stretch sits between
//! `<<<<<<< mine`, `||||||| base`, `=======` and `>>>>>>> theirs`. The agent edits those stretches and
//! closes the path with `jig resolve <path>`. The card remembers which paths carry marks
//! (`FolderCard::marked`), so a later `sync` or `status` reads the marked file as what it was before
//! (the folder's own lines inside each stretch) instead of merging the marks themselves.

use jig_core::{
    DEFAULT_MAX_BYTES, Merge3, Rule, line_hunks, merge_files, merge3_lines, merge3_lines_marked,
    merge3_lines_union, merge3_lines_union_marked, split_lines,
};
use jig_types::{Entry, EntryKind, JigError, Manifest, RelPath, TxId, tr};
use serde_json::{Value, json};

use crate::card::MarkedFile;
use crate::config::ProjectConfig;
use crate::project::{FolderCtx, TipState};
use crate::rulemerge::MergeKit;
use crate::util::Result;

const BEGIN: &[u8] = b"<<<<<<< mine";
const MIDDLE: &[u8] = b"=======";
const END: &[u8] = b">>>>>>> theirs";
const BASE: &[u8] = b"||||||| base";

/// Lines (with their line ending) of `content`.
fn lines(content: &[u8]) -> Vec<&[u8]> {
    content.split_inclusive(|b| *b == b'\n').collect()
}

fn bare(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Whether `content` still holds a complete block of the marks jig writes.
#[cfg(test)]
pub(crate) fn has_marks(content: &[u8]) -> bool {
    let mut open = false;
    for line in lines(content) {
        let l = bare(line);
        if l.starts_with(BEGIN) {
            open = true;
        } else if open && l.starts_with(END) {
            return true;
        }
    }
    false
}

/// Whether `content` still has any line that is one of the marks jig writes (`<<<<<<< mine`,
/// `||||||| base`, `>>>>>>> theirs`), even an unpaired one left behind by a half-done edit: the
/// file is not finished until none is left. The bare `=======` is not counted (it is common text).
pub(crate) fn has_leftover_marks(content: &[u8]) -> bool {
    lines(content).into_iter().any(|line| {
        let l = bare(line);
        l.starts_with(BEGIN) || l.starts_with(BASE) || l.starts_with(END)
    })
}

/// `content` with every marked block replaced by the folder's own lines of that block.
pub(crate) fn mine_side(content: &[u8]) -> Vec<u8> {
    #[derive(PartialEq)]
    enum Part {
        Mine,
        Base,
        Theirs,
    }
    let all = lines(content);
    let mut out: Vec<u8> = Vec::with_capacity(content.len());
    let mut i = 0;
    while i < all.len() {
        if !bare(all[i]).starts_with(BEGIN) {
            out.extend_from_slice(all[i]);
            i += 1;
            continue;
        }
        let start = i;
        let mut part = Part::Mine;
        let mut kept: Vec<u8> = Vec::new();
        let mut closed = false;
        i += 1;
        while i < all.len() {
            let l = bare(all[i]);
            if part == Part::Mine && l.starts_with(b"|||||||") {
                part = Part::Base;
            } else if part != Part::Theirs && l == MIDDLE {
                part = Part::Theirs;
            } else if part == Part::Theirs && l.starts_with(END) {
                closed = true;
                i += 1;
                break;
            } else if part == Part::Mine {
                kept.extend_from_slice(all[i]);
            }
            i += 1;
        }
        if closed {
            out.extend_from_slice(&kept);
        } else {
            // An unfinished block is not ours: keep it as it is.
            for line in &all[start..i] {
                out.extend_from_slice(line);
            }
        }
    }
    out
}

pub(crate) fn looks_binary(content: &[u8]) -> bool {
    content.iter().take(8192).any(|b| *b == 0)
}

/// How much of one side's work a `resolve` throws away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Discard {
    pub hunks: usize,
    pub added: usize,
    pub removed: usize,
}

/// What choosing `other` over `source` throws away: the stretches `source` changed from `base` that
/// `other` does not have (a stretch both sides made is not lost). `None` for binary content.
pub(crate) fn lost(base: &[u8], source: &[u8], other: &[u8]) -> Option<Discard> {
    if looks_binary(base) || looks_binary(source) || looks_binary(other) {
        return None;
    }
    let (bl, sl, ol) = (split_lines(base), split_lines(source), split_lines(other));
    let has = |block: &[&[u8]]| !block.is_empty() && ol.windows(block.len()).any(|w| w == block);
    let mut out = Discard {
        hunks: 0,
        added: 0,
        removed: 0,
    };
    for h in line_hunks(base, source) {
        let (kept, was) = (&sl[h.b_start..h.b_end], &bl[h.a_start..h.a_end]);
        // A deletion is lost when `other` still has the deleted lines; anything else, when it lacks the new ones.
        let gone = if kept.is_empty() {
            has(was)
        } else {
            !has(kept)
        };
        if gone {
            out.hunks += 1;
            out.added += kept.len();
            out.removed += was.len();
        }
    }
    Some(out)
}

/// How the folder's latest photo is read for planning: marked files as what they were before marking.
pub(crate) struct PlanPhoto {
    /// The photo with each still-marked file replaced by the folder's own lines.
    pub manifest: Manifest,
    /// Paths that still carry marks.
    pub marked: Vec<RelPath>,
    /// Paths the agent already edited until no marks are left, waiting for `jig resolve`.
    pub edited: Vec<RelPath>,
    /// Marked or edited paths whose marks are still current (the trunk did not change them again):
    /// `sync` leaves their files exactly as they are.
    pub held: Vec<RelPath>,
    /// Marked paths the trunk changed again after the marks were written.
    pub stale: Vec<RelPath>,
}

impl PlanPhoto {
    pub(crate) fn state(&self, path: &RelPath) -> &'static str {
        if self.marked.contains(path) {
            "marked"
        } else if self.edited.contains(path) {
            "edited"
        } else {
            "none"
        }
    }
}

impl FolderCtx<'_> {
    /// Reads `photo` for planning (see [`PlanPhoto`]).
    pub(crate) fn plan_photo(&self, photo: &Manifest, tip: &Manifest) -> Result<PlanPhoto> {
        let mut manifest = photo.clone();
        let (mut marked, mut edited) = (Vec::new(), Vec::new());
        let (mut held, mut stale) = (Vec::new(), Vec::new());
        for file in &self.card.marked {
            let Ok(path) = RelPath::new(&file.path) else {
                continue;
            };
            if tip.get(&path).map(|e| e.hash) == file.theirs {
                held.push(path.clone());
            } else {
                stale.push(path.clone());
            }
            let Some(entry) = photo.get(&path).copied() else {
                continue;
            };
            let Ok(content) = self.p.store.read(&entry.hash) else {
                continue;
            };
            if has_leftover_marks(&content) {
                let mine = mine_side(&content);
                let hash = self.p.store.put_bytes(&mine)?;
                manifest.entries.insert(
                    path.clone(),
                    Entry {
                        hash,
                        size: mine.len() as u64,
                        ..entry
                    },
                );
                marked.push(path);
            } else {
                edited.push(path);
            }
        }
        Ok(PlanPhoto {
            manifest,
            marked,
            edited,
            held,
            stale,
        })
    }

    /// A marked file the agent already resolved by hand, after the trunk changed it again: the
    /// entry with only the newer trunk changes merged over the resolution. `None` when there is
    /// nothing newer, marks are left, or those changes touch what was resolved (then it must be
    /// marked and looked at again).
    pub(crate) fn follow_trunk(
        &self,
        path: &RelPath,
        photo: &Manifest,
        base: &Manifest,
        tip: &Manifest,
        cfg: &ProjectConfig,
    ) -> Result<Option<Entry>> {
        let Some(file) = self.card.marked.iter().find(|f| f.path == path.as_str()) else {
            return Ok(None);
        };
        let (Some(seen), Some(mine), Some(theirs)) = (file.theirs, photo.get(path), tip.get(path))
        else {
            return Ok(None);
        };
        if theirs.hash == seen
            || !matches!(mine.kind, EntryKind::File { .. })
            || !matches!(theirs.kind, EntryKind::File { .. })
            || mine.size.max(theirs.size) > DEFAULT_MAX_BYTES
        {
            return Ok(None);
        }
        let read = |hash| self.p.store.read(hash).ok();
        let (Some(b), Some(m), Some(t)) = (read(&seen), read(&mine.hash), read(&theirs.hash))
        else {
            return Ok(None);
        };
        if has_leftover_marks(&m) || looks_binary(&b) || looks_binary(&m) || looks_binary(&t) {
            return Ok(None);
        }
        let merged = match cfg.rule_set()?.by_path(path.as_str()) {
            Some(Rule::Union) => merge3_lines_union(&b, &m, &t),
            None | Some(Rule::Lines) => merge3_lines(&b, &m, &t),
            Some(_) => return Ok(None),
        };
        let Merge3::Clean(bytes) = merged else {
            return Ok(None);
        };
        // Kind and mode are the trunk's unless the folder had changed them.
        let shape = match base.get(path) {
            Some(was) if was.kind == mine.kind && was.mode == mine.mode => theirs,
            _ => mine,
        };
        Ok(Some(Entry {
            hash: self.p.store.put_bytes(&bytes)?,
            size: bytes.len() as u64,
            ..*shape
        }))
    }

    /// After a `sync` that left conflicts: writes the marked merge into every text file that clashes,
    /// remembers which paths carry marks and says so in `result["conflicts"]` (`marks`: `marked`,
    /// `edited` or `none`). With no conflicts left it forgets the marks.
    ///
    /// `snap` is the trunk photo `sync` joined against: the marks are computed from that same `@N`
    /// (never a newer read), and only paths the answer lists as conflicts get marks.
    pub(crate) fn mark_conflicts(&mut self, result: &mut Value, snap: &TipState) -> Result<()> {
        // Nothing clashes and nothing was marked: there is nothing to write or to forget.
        if self.card.marked.is_empty() && result["conflicts"].as_array().is_none_or(Vec::is_empty) {
            return Ok(());
        }
        let photo = self.photo("sync")?;
        let base = self.base()?;
        let (tip_manifest, cfg) = (&snap.1, &snap.2);
        let listed: Vec<String> = result["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["path"].as_str().map(str::to_string))
            .collect();
        let kit = MergeKit::new(&self.p.store, cfg)?
            .by_hand(!self.p.runs_commands())
            .following(self.p);
        let mut write = photo.manifest.clone();
        let marked_before = self.card.marked.clone();
        for file in &marked_before {
            if !listed.contains(&file.path) {
                continue;
            }
            let path = RelPath::new(&file.path)?;
            if let Some(entry) =
                self.follow_trunk(&path, &photo.manifest, &base, tip_manifest, cfg)?
            {
                write.entries.insert(path.clone(), entry);
                let theirs = tip_manifest.get(&path).map(|e| e.hash);
                for seen in self.card.marked.iter_mut().filter(|f| f.path == file.path) {
                    seen.theirs = theirs;
                }
            }
        }
        let plan = self.plan_photo(&write, tip_manifest)?;
        let merged = merge_files(&base, &plan.manifest, tip_manifest, &kit.merger());
        let mut keep: Vec<MarkedFile> = Vec::new();
        let mut states: Vec<(String, &'static str)> = Vec::new();
        for c in merged
            .conflicts
            .iter()
            .filter(|c| listed.iter().any(|p| p == c.path.as_str()))
        {
            if plan.held.contains(&c.path)
                && let Some(file) = self.card.marked.iter().find(|f| f.path == c.path.as_str())
            {
                keep.push(file.clone());
                states.push((c.path.as_str().to_string(), plan.state(&c.path)));
                continue;
            }
            let markable = c.detail.as_ref().is_some_and(|d| {
                matches!(d.rule.as_str(), "lines" | "union")
                    && !d.hunks.is_empty()
                    && d.fallback.is_none()
            });
            let (Some(mine), Some(theirs), true) = (c.mine, c.theirs, markable) else {
                continue;
            };
            if !matches!(mine.kind, EntryKind::File { .. })
                || !matches!(theirs.kind, EntryKind::File { .. })
                || mine.size.max(theirs.size) > DEFAULT_MAX_BYTES
            {
                continue;
            }
            let read = |e: Option<Entry>| -> Option<Vec<u8>> {
                match e {
                    Some(e) => self.p.store.read(&e.hash).ok(),
                    None => Some(Vec::new()),
                }
            };
            let (Some(b), Some(m), Some(t)) = (read(c.base), read(Some(mine)), read(Some(theirs)))
            else {
                continue;
            };
            if looks_binary(&b) || looks_binary(&m) || looks_binary(&t) {
                continue;
            }
            let union = c.detail.as_ref().is_some_and(|d| d.rule == "union");
            let marked = if union {
                merge3_lines_union_marked(&b, &m, &t)
            } else {
                merge3_lines_marked(&b, &m, &t)
            };
            let Some(text) = marked else {
                continue;
            };
            let hash = self.p.store.put_bytes(&text)?;
            write.entries.insert(
                c.path.clone(),
                Entry {
                    hash,
                    size: text.len() as u64,
                    ..mine
                },
            );
            keep.push(MarkedFile {
                path: c.path.as_str().to_string(),
                theirs: Some(theirs.hash),
            });
            states.push((c.path.as_str().to_string(), "marked"));
        }
        if write != photo.manifest {
            self.p.store.sync_blobs()?;
            let tx = TxId(self.card.base_tx);
            let marked = Some(keep.clone());
            self.rebase_apply_noting(&photo.manifest, &write, &base, tx, marked, None)?;
            crate::util::crash_point("marks_written");
        }
        let changed = marked_before != keep;
        self.card.marked = keep;
        if changed {
            self.save()?;
        }
        if let Some(list) = result["conflicts"].as_array_mut() {
            for item in list {
                let state = states
                    .iter()
                    .find(|(p, _)| Some(p.as_str()) == item["path"].as_str())
                    .map_or("none", |(_, s)| s);
                item["marks"] = json!(state);
            }
        }
        Ok(())
    }

    /// After a `land` refused for a clash: photographs the folder and writes the marks `sync` would
    /// write into the files that clash, and into nothing else. The base does not move and no other
    /// file takes anything from the trunk. The refusal comes back saying which files carry marks
    /// (`marked`) and which photo holds the folder as it was (`photo`).
    pub(crate) fn mark_land_clash(&mut self, refused: &mut JigError) -> Result<()> {
        // Recorded before anything is written: without it nothing is marked.
        let photo = self.photo("land")?;
        let before = self.card.marked.clone();
        let snap = self.p.tip_state()?;
        let mut conflicts = refused.details["conflicts"].clone();
        // Only a file with that same name here and on the trunk. One that was renamed is left to
        // `sync`, which moves it first: marked here, the folder would hold both names.
        let here: Vec<Value> = (conflicts.as_array().into_iter().flatten())
            .filter(|c| {
                let path = c["path"].as_str().and_then(|p| RelPath::new(p).ok());
                path.is_some_and(|p| photo.manifest.get(&p).is_some() && snap.1.get(&p).is_some())
            })
            .cloned()
            .collect();
        let mut result = json!({"conflicts": here});
        self.mark_conflicts(&mut result, &snap)?;
        let done = result["conflicts"].take();
        let done: &[Value] = done.as_array().map_or(&[], Vec::as_slice);
        for item in conflicts.as_array_mut().into_iter().flatten() {
            if let Some(seen) = done.iter().find(|c| c["path"] == item["path"]) {
                *item = seen.clone();
            }
        }
        let listed = |path: &str| done.iter().any(|c| c["path"] == path);
        // What an earlier clash marked and this `land` did not send is still to be closed.
        let kept: Vec<MarkedFile> = before.into_iter().filter(|f| !listed(&f.path)).collect();
        if !kept.is_empty() {
            self.card.marked.extend(kept);
            self.save()?;
        }
        if conflicts
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c["marks"] == "marked"))
        {
            refused.details["marked"] = conflicts.clone();
            refused.details["photo"] = json!(photo.id.0);
            refused.details["next"] = json!(
                tr!(es: "edita los tramos marcados, cierra cada archivo con jig resolve <ruta> y repite jig land", en: "edit the marked sections, close each file with jig resolve <path> and run jig land again")
            );
        }
        refused.details["conflicts"] = conflicts;
        Ok(())
    }

    /// `undo` put back files that carry no marks: they are not marked files any more, so closing
    /// their clash takes an explicit `--mine` or `--theirs`, never "the file as it stands".
    pub(crate) fn forget_marks_undone(&mut self, written: &[RelPath], now: &Manifest) {
        let store = &self.p.store;
        self.card.marked.retain(|file| {
            !written.iter().any(|p| p.as_str() == file.path)
                || RelPath::new(&file.path)
                    .ok()
                    .and_then(|p| now.get(&p).copied())
                    .and_then(|e| store.read(&e.hash).ok())
                    .is_some_and(|content| has_leftover_marks(&content))
        });
    }

    /// Paths of `photo` that still hold the marks `sync` wrote and were not closed with `jig resolve`.
    pub(crate) fn marks_left(&self, photo: &Manifest) -> Vec<String> {
        self.card
            .marked
            .iter()
            .filter(|file| {
                RelPath::new(&file.path)
                    .ok()
                    .and_then(|p| photo.get(&p).copied())
                    .and_then(|e| self.p.store.read(&e.hash).ok())
                    .is_some_and(|content| has_leftover_marks(&content))
            })
            .map(|file| file.path.clone())
            .collect()
    }

    /// A conflict round of the resolver is about to start: the folder's files go back to the
    /// agent's own lines (no marks) and nothing is tracked as marked.
    pub(crate) fn drop_marks(&mut self) -> Result<()> {
        if self.card.marked.is_empty() {
            return Ok(());
        }
        let photo = self.photo("resolve")?;
        let (_, tip_manifest, _) = self.p.tip_state()?;
        let plan = self.plan_photo(&photo.manifest, &tip_manifest)?;
        self.card.marked.clear();
        if !plan.marked.is_empty() {
            let base = self.base()?;
            let tx = TxId(self.card.base_tx);
            self.p.store.sync_blobs()?;
            self.rebase_apply(&photo.manifest, &plan.manifest, &base, tx)?;
        }
        self.save()
    }

    /// Adds `marks` to each conflict of a `status` report.
    pub(crate) fn annotate_marks(&self, conflicts: &mut Value, plan: &PlanPhoto) {
        if let Some(list) = conflicts.as_array_mut() {
            for item in list {
                let markable = item["rule"] == "lines"
                    && item["hunks"].as_array().is_some_and(|h| !h.is_empty());
                let state = item["path"]
                    .as_str()
                    .and_then(|p| RelPath::new(p).ok())
                    .map_or("none", |p| plan.state(&p));
                // `pending`: `jig sync` has not marked this one yet.
                let state = if state == "none" && markable {
                    "pending"
                } else {
                    state
                };
                item["marks"] = json!(state);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folders_own_lines_come_back_out_of_a_marked_file() {
        let marked = b"a\n<<<<<<< mine\nM1\nM2\n||||||| base\nb\n=======\nT\n>>>>>>> theirs\nc\n";
        assert!(has_marks(marked));
        assert_eq!(mine_side(marked), b"a\nM1\nM2\nc\n");
        let two = b"x\n<<<<<<< mine\n1\n||||||| base\n0\n=======\n2\n>>>>>>> theirs\ny\n<<<<<<< mine\n3\n=======\n4\n>>>>>>> theirs\n";
        assert_eq!(mine_side(two), b"x\n1\ny\n3\n");
    }

    #[test]
    fn crlf_files_and_unfinished_blocks_are_handled() {
        let crlf =
            b"a\r\n<<<<<<< mine\r\nM\r\n||||||| base\r\nb\r\n=======\r\nT\r\n>>>>>>> theirs\r\n";
        assert_eq!(mine_side(crlf), b"a\r\nM\r\n");
        let open = b"a\n<<<<<<< mine\nM\n=======\nT\n";
        assert!(!has_marks(open));
        assert_eq!(mine_side(open), open);
        assert!(!has_marks(b"plain\n=======\ntext\n"));
        // A lone `||||||| base` (or any single mark) left behind still counts as unfinished.
        assert!(has_leftover_marks(b"a\nM\n||||||| base\nb\nT\n"));
        assert!(has_leftover_marks(open));
        assert!(!has_leftover_marks(b"plain\n=======\ntext\n|||| x\n"));
    }

    #[test]
    fn a_stretch_both_sides_made_is_not_lost() {
        let base = b"a\nb\nc\nd\n";
        let mine = b"a\nB\nc\nD\n";
        let theirs = b"a\nB\nc\nd\n";
        // Choosing theirs loses only the `d` -> `D` change.
        assert_eq!(
            lost(base, mine, theirs),
            Some(Discard {
                hunks: 1,
                added: 1,
                removed: 1
            })
        );
        // Choosing mine loses nothing of theirs.
        assert_eq!(lost(base, theirs, mine).unwrap().hunks, 0);
        assert_eq!(lost(b"a\0b", b"x", b"y"), None);
    }
}
