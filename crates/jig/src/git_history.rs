//! The client's side of `history_apply` (`docs/diseno/GIT-EN-CLIENTE.md`): this machine's `git`
//! reads the commits, and their objects go to the server as they are.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::process::Command as Process;

use jig_git::CatFile;
use jig_scan::is_blocked_path;
use jig_types::{Hash, RelPath};
use serde_json::{Value, json};

use crate::git_cmd::git;

/// The history file and every object it names: the hash each is uploaded under, to its Git name
/// and kind. The contents are read again when they are sent, so a long history is not held.
pub(crate) struct History {
    pub(crate) file: String,
    pub(crate) objects: HashMap<String, (String, &'static str)>,
    /// Every file version the commits bring, oldest first: path, Git object (empty when the commit
    /// removes it), whether it is a link, and the commit.
    pub(crate) files: Vec<(String, String, bool, String)>,
    /// Of the trees and blobs (by Git name): where and when each first appears.
    pub(crate) before: HashMap<String, Before>,
}

pub(crate) struct Before {
    /// The order it appears in, oldest first.
    pub(crate) seq: usize,
    pub(crate) path: String,
}

fn note_before(before: &mut HashMap<String, Before>, new: &str, path: &str) {
    let seq = before.len();
    before.entry(new.to_string()).or_insert_with(|| Before {
        seq,
        path: path.to_string(),
    });
}

/// Whether the security rules block `path`, as they would in a `land`.
pub(crate) fn is_secret(path: &str) -> bool {
    RelPath::new(path).is_ok_and(|p| is_blocked_path(&p))
}

/// The paths of an upload that carry exactly what a secret one does (`files` of [`History`]), with
/// that one's path. They are not left out: `.env.example` may well be a copy of `.env`.
pub(crate) fn twins(files: &[(String, String, bool, String)]) -> BTreeSet<(&str, &str)> {
    // Git's name of the empty content: nothing to say of it.
    const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    let secrets: HashMap<&str, &str> = (files.iter())
        .filter(|(path, oid, ..)| !oid.is_empty() && oid != EMPTY && is_secret(path))
        .map(|(path, oid, ..)| (oid.as_str(), path.as_str()))
        .collect();
    (files.iter())
        .filter(|(path, ..)| !is_secret(path))
        .filter_map(|(path, oid, ..)| Some((path.as_str(), *secrets.get(oid.as_str())?)))
        .collect()
}

/// Every secret any commit reachable from `sha` ever held, with the first one that did.
pub(crate) fn secrets(dir: &Path, sha: &str) -> Result<Vec<(String, String)>, String> {
    let log = git(
        dir,
        &[
            "--no-replace-objects",
            "log",
            "--reverse",
            "--topo-order",
            "-m",
            "--no-renames",
            "--diff-filter=AMT",
            "--name-only",
            "-z",
            "--format=%x01%H",
            sha,
            "--",
        ],
    )?;
    let mut commit = "";
    let mut found: Vec<(String, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for token in log.split('\0') {
        let token = token.trim_start_matches('\n');
        if let Some(name) = token.strip_prefix('\u{1}') {
            commit = name.trim_end();
        } else if !token.is_empty() && is_secret(token) && seen.insert(token.to_string()) {
            found.push((token.to_string(), commit.to_string()));
        }
    }
    Ok(found)
}

/// A `cat-file` of the repository `dir`, blind to its replace refs: they would change the names.
pub(crate) fn reader(dir: &Path) -> Result<CatFile, String> {
    let mut cmd = Process::new("git");
    cmd.arg("-C")
        .arg(dir)
        .arg("--no-replace-objects")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    CatFile::open_with(cmd).map_err(|e| e.message)
}

impl History {
    /// Also sends the contents of the secrets in `taken`, which the server says it takes.
    pub(crate) fn send_secrets(
        &mut self,
        dir: &Path,
        taken: &BTreeSet<String>,
    ) -> Result<(), String> {
        if taken.is_empty() {
            return Ok(());
        }
        let mut cat = reader(dir)?;
        for (path, oid, ..) in &self.files {
            if !oid.is_empty() && taken.contains(path) {
                let bytes = cat.read_object(oid, "blob").map_err(|e| e.message)?;
                let hash = Hash::of(&bytes).to_hex();
                self.objects.insert(hash, (oid.clone(), "blob"));
            }
        }
        Ok(())
    }
}

/// Reads objects once each and notes what will be sent.
struct Objects {
    cat: CatFile,
    /// Git object name to the hash it is uploaded under.
    named: HashMap<String, String>,
    sent: HashMap<String, (String, &'static str)>,
}

impl Objects {
    fn take(&mut self, oid: &str, kind: &'static str) -> Result<String, String> {
        if let Some(hash) = self.named.get(oid) {
            self.sent
                .entry(hash.clone())
                .or_insert_with(|| (oid.to_string(), kind));
            return Ok(hash.clone());
        }
        let bytes = self.cat.read_object(oid, kind).map_err(|e| e.message)?;
        Ok(self.note(oid, kind, &bytes))
    }

    /// The hash of a content that stays here.
    fn keep(&mut self, oid: &str) -> Result<String, String> {
        if let Some(hash) = self.named.get(oid) {
            return Ok(hash.clone());
        }
        let bytes = self.cat.read_object(oid, "blob").map_err(|e| e.message)?;
        let hash = Hash::of(&bytes).to_hex();
        self.named.insert(oid.to_string(), hash.clone());
        Ok(hash)
    }

    fn note(&mut self, oid: &str, kind: &'static str, bytes: &[u8]) -> String {
        let hash = Hash::of(bytes).to_hex();
        self.named.insert(oid.to_string(), hash.clone());
        self.sent.insert(hash.clone(), (oid.to_string(), kind));
        hash
    }

    /// A commit, with the tree and the first parent it names.
    fn commit(&mut self, oid: &str) -> Result<(String, String, Option<String>), String> {
        let bytes = self.cat.read_object(oid, "commit").map_err(|e| e.message)?;
        let (tree, parent) = tree_and_parent(&bytes);
        Ok((self.note(oid, "commit", &bytes), tree, parent))
    }
}

/// The tree and the first parent a commit object names.
fn tree_and_parent(commit: &[u8]) -> (String, Option<String>) {
    let text = String::from_utf8_lossy(commit);
    let head = text.split("\n\n").next().unwrap_or("");
    let first = |key: &str| head.lines().find_map(|l| l.strip_prefix(key));
    (
        first("tree ").unwrap_or("").to_string(),
        first("parent ").map(str::to_string),
    )
}

/// The first-parent history from `base` (or the start) to `sha`, converted; `alone`, the tree of
/// `sha` by itself. `None` when it cannot go this way: it does not follow `base` by first parents.
pub(crate) fn convert(
    dir: &Path,
    base: Option<&str>,
    sha: &str,
    alone: bool,
) -> Result<Option<History>, String> {
    let range = base.map_or_else(|| sha.to_string(), |b| format!("{b}..{sha}"));
    let commits = git(
        dir,
        &[
            "--no-replace-objects",
            "rev-list",
            "--reverse",
            "--first-parent",
            &range,
            "--",
        ],
    )?;
    let commits: Vec<&str> = match alone {
        true => vec![sha],
        false => commits.lines().collect(),
    };
    // What a commit with nothing before it is compared with.
    let empty = git(dir, &["hash-object", "-t", "tree", "/dev/null"])?;
    if commits.is_empty() {
        return Ok(None);
    }
    let mut objects = Objects {
        cat: reader(dir)?,
        named: HashMap::new(),
        sent: HashMap::new(),
    };
    let mut before: Option<(String, String)> = None;
    let mut base_commit = None;
    if let Some(base) = base {
        let (hash, tree, _) = objects.commit(base)?;
        before = Some((base.to_string(), tree));
        base_commit = Some(hash);
    }
    let mut file = String::new();
    let mut files = Vec::new();
    let mut versions = BTreeSet::new();
    let mut earlier = HashMap::new();
    for commit in commits {
        let (hash, tree, parent) = objects.commit(commit)?;
        if !alone && parent.as_deref() != before.as_ref().map(|(c, _)| c.as_str()) {
            return Ok(None);
        }
        let mut trees = BTreeSet::new();
        let mut blobs = BTreeMap::new();
        trees.insert(objects.take(&tree, "tree")?);
        note_before(&mut earlier, &tree, "");
        if let Some((_, old)) = &before {
            trees.insert(objects.take(old, "tree")?);
        }
        let mut args = vec![
            "--no-replace-objects",
            "diff-tree",
            "-r",
            "-t",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-commit-id",
        ];
        match &before {
            Some((parent, _)) => args.extend([parent.as_str(), commit]),
            None => args.extend([empty.as_str(), commit]),
        }
        let changed = git(dir, &args)?;
        // Pairs of `:modes names status` and a path.
        let tokens: Vec<&str> = changed.split('\0').collect();
        for pair in tokens.as_chunks::<2>().0 {
            let (meta, path) = (pair[0], pair[1]);
            let fields: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old, new, _] = fields[..] else {
                continue;
            };
            if !matches!(new_mode, "000000" | "160000") {
                note_before(&mut earlier, new, path);
            }
            if old_mode == "040000" {
                trees.insert(objects.take(old, "tree")?);
            }
            match new_mode {
                "040000" => {
                    trees.insert(objects.take(new, "tree")?);
                }
                // Removed, or a submodule, which holds no content.
                "000000" | "160000" => {
                    versions.retain(|(p, _): &(String, String)| p != path);
                    let gone = String::new();
                    files.push((path.to_string(), gone, false, commit.to_string()));
                }
                _ => {
                    if versions.insert((path.to_string(), new.to_string())) {
                        let link = new_mode == "120000";
                        files.push((path.to_string(), new.to_string(), link, commit.to_string()));
                    }
                    // A secret never leaves this machine: the server leaves it out by its path.
                    let hash = match is_secret(path) {
                        true => objects.keep(new)?,
                        false => objects.take(new, "blob")?,
                    };
                    blobs.insert(new.to_string(), hash);
                }
            }
        }
        let mut line = json!({"commit": hash, "trees": trees, "blobs": blobs});
        if let Some(base) = base_commit.take() {
            line["base"] = Value::String(base);
        }
        file.push_str(&format!("{line}\n"));
        before = Some((commit.to_string(), tree));
    }
    Ok(Some(History {
        file,
        objects: objects.sent,
        files,
        before: earlier,
    }))
}
