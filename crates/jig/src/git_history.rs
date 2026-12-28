//! The client's side of `history_apply` (`docs/diseno/GIT-EN-CLIENTE.md`): this machine's `git`
//! reads the commits, and their objects go to the server as they are.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command as Process, Stdio};

use jig_git::CatFile;
use jig_types::{
    Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, NameIndex, RelPath, Spellings, tr,
};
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
    /// Bytes of the trees and commits among [`Self::objects`]: they go to the server as they are,
    /// not compressed, unlike the files.
    pub(crate) whole: u64,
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

/// Kept with the filter of `jig push`, which decides by it too.
pub(crate) use crate::push_content::is_secret;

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

/// A `git` of the repository `dir`, blind to its replace refs: they would change the names.
fn blind(dir: &Path) -> Process {
    let mut cmd = Process::new("git");
    cmd.arg("-C")
        .arg(dir)
        .arg("--no-replace-objects")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

/// A [`blind`] `cat-file` of `dir`.
pub(crate) fn reader(dir: &Path) -> Result<CatFile, String> {
    CatFile::open_with(blind(dir)).map_err(|e| e.message)
}

/// Written after each question to [`DiffTrees`]: no object is named like this.
const END: &str = "end";

/// `git diff-tree --stdin` keeps every top tree it is asked about: past these bytes of them it is
/// replaced, so that its memory does not grow with the history.
const ROOM: usize = 32 << 20;

/// What trees change, asked to `git diff-tree --stdin`, a pair at a time. After each pair goes
/// [`END`], a line git writes back and flushes: what was read up to it is all that pair has, and a
/// git that dies halfway cannot pass for one that finished.
struct DiffTrees {
    dir: PathBuf,
    /// Bytes of the trees this git has been asked about, and past how many it is replaced.
    held: usize,
    room: usize,
    child: Child,
    stdin: Option<ChildStdin>,
    out: BufReader<ChildStdout>,
    errors: Option<std::thread::JoinHandle<Vec<u8>>>,
}

impl DiffTrees {
    fn open(dir: &Path, room: usize) -> Result<DiffTrees, String> {
        let mut child = blind(dir)
            .args([
                "diff-tree",
                "--stdin",
                "-r",
                "-t",
                "-z",
                "--no-renames",
                "--no-abbrev",
            ])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "file:git:ssh:http:https")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| tr!(es: "no se pudo ejecutar git ({e}); ¿está instalado?", en: "could not run git ({e}); is it installed?"))?;
        let mut stderr = child.stderr.take().expect("stderr was piped");
        let errors = std::thread::spawn(move || {
            let mut said = Vec::new();
            let _ = (&mut stderr).take(8 << 10).read_to_end(&mut said);
            // The rest is read too: git must not stop on a full pipe.
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            said
        });
        Ok(DiffTrees {
            dir: dir.to_path_buf(),
            held: 0,
            room,
            stdin: child.stdin.take(),
            out: BufReader::with_capacity(1 << 16, child.stdout.take().expect("stdout was piped")),
            errors: Some(errors),
            child,
        })
    }

    /// Gives `each` change of the tree `new` over `old`: its `:modes names status` and its path.
    /// `size` is what `new` takes, nothing when it was already asked about.
    fn diff(
        &mut self,
        old: &str,
        new: &str,
        size: usize,
        each: impl FnMut(&str, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.held > self.room {
            let next = DiffTrees::open(&self.dir, self.room)?;
            std::mem::replace(self, next).finish()?;
        }
        self.held += size;
        let question = format!("{old} {new}\n{END}\n");
        let asked = self.stdin.as_mut().is_some_and(|stdin| {
            let written = stdin.write_all(question.as_bytes());
            written.and_then(|()| stdin.flush()).is_ok()
        });
        if asked && read_changes(&mut self.out, old, new, each)? {
            return Ok(());
        }
        Err(self.stopped())
    }

    /// After the last pair: git says nothing more and ends well.
    fn finish(mut self) -> Result<(), String> {
        drop(self.stdin.take());
        let more = std::io::copy(&mut self.out, &mut std::io::sink());
        if matches!(more, Ok(0)) && self.child.wait().is_ok_and(|s| s.success()) {
            return Ok(());
        }
        Err(self.stopped())
    }

    /// Why it cannot go on, in git's words when it said any.
    fn stopped(&mut self) -> String {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        let said = self.errors.take().and_then(|t| t.join().ok());
        let said = String::from_utf8_lossy(&said.unwrap_or_default())
            .trim()
            .to_string();
        if said.is_empty() {
            return tr!(es: "git diff-tree no terminó de dar los cambios", en: "git diff-tree did not finish giving the changes");
        }
        said
    }
}

impl Drop for DiffTrees {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The bytes up to the next `end`, without it; false when the output stops before.
fn up_to(out: &mut impl BufRead, end: u8, into: &mut Vec<u8>) -> bool {
    into.clear();
    out.read_until(end, into).is_ok() && into.pop() == Some(end)
}

/// Reads what [`DiffTrees`] answers for the trees `old` and `new`: their names, the changes and
/// [`END`]. False when it is not all there.
fn read_changes(
    out: &mut impl BufRead,
    old: &str,
    new: &str,
    mut each: impl FnMut(&str, &str) -> Result<(), String>,
) -> Result<bool, String> {
    let (mut meta, mut path) = (Vec::new(), Vec::new());
    if !up_to(out, b'\n', &mut meta) || meta != format!("{old} {new}").as_bytes() {
        return Ok(false);
    }
    while out.fill_buf().is_ok_and(|rest| rest.first() == Some(&b':')) {
        // A path may hold anything but a NUL, line ends too.
        if !up_to(out, 0, &mut meta) || !up_to(out, 0, &mut path) {
            return Ok(false);
        }
        each(
            &String::from_utf8_lossy(&meta),
            &String::from_utf8_lossy(&path),
        )?;
    }
    Ok(up_to(out, b'\n', &mut meta) && meta == END.as_bytes())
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
    /// Bytes of the objects read to be sent.
    read: usize,
    /// Those of the trees and commits to be sent, once each.
    whole: u64,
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
        self.read += bytes.len();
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
        match self.sent.insert(hash.clone(), (oid.to_string(), kind)) {
            None if kind != "blob" => self.whole += bytes.len() as u64,
            // The same bytes are also a file: they go once, compressed.
            Some((_, was)) if was != "blob" && kind == "blob" => self.whole -= bytes.len() as u64,
            _ => {}
        }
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

/// The Git objects an upload of the first-parent history of `sha` (`alone`, of its tree only)
/// would carry, when they are more than `max`: counted before anything is read. Secrets stay here.
pub(crate) fn more_objects_than(
    dir: &Path,
    sha: &str,
    alone: bool,
    max: u64,
) -> Result<Option<u64>, String> {
    let held = git(dir, &["count-objects", "-v"])?;
    let number = |key: &str| {
        let said = held.lines().find_map(|l| l.strip_prefix(key));
        said.and_then(|n| n.trim().parse::<u64>().ok()).unwrap_or(0)
    };
    // Most repositories do not even hold that many.
    if !held.contains("alternate: ") && number("count:") + number("in-pack:") <= max {
        return Ok(None);
    }
    let walk = if alone { "--no-walk" } else { "--first-parent" };
    let mut child = blind(dir)
        .args(["rev-list", "--objects", walk, sha, "--"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = BufReader::new(child.stdout.take().expect("stdout was piped"));
    let (mut line, mut count) = (Vec::new(), 0u64);
    // A line each: the name, and after a space the path of what is not a commit.
    while out
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?
        > 0
    {
        let path = line.splitn(2, |b| *b == b' ').nth(1).unwrap_or_default();
        let path = String::from_utf8_lossy(path);
        let path = path.trim_end_matches('\n');
        count += u64::from(path.is_empty() || !is_secret(path));
        line.clear();
    }
    let ended = child.wait_with_output().map_err(|e| e.to_string())?;
    if !ended.status.success() {
        return Err(String::from_utf8_lossy(&ended.stderr).trim().to_string());
    }
    Ok((count > max).then_some(count))
}

/// Two names that the server takes for one on some disk, and the commit that brings the second.
pub(crate) struct Clash {
    pub(crate) commit: String,
    pub(crate) paths: [String; 2],
    /// Only their Unicode normalization differs.
    pub(crate) unicode: bool,
}

/// How many collisions the server's filter may excuse before the rest is left to the server.
const EXCUSED: usize = 8;

/// The first commit of `files` ([`History::files`]) that the server would refuse for its names, by
/// the functions the server goes by. `keeps` says whether the server takes a version, and no when
/// it cannot tell: what its filter leaves out collides with nothing.
pub(crate) fn clash<E>(
    files: &[(String, String, bool, String)],
    mut keeps: impl FnMut(&(String, String, bool, String)) -> Result<bool, E>,
) -> Result<Option<Clash>, E> {
    // Only the name of an entry counts here.
    let entry = Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: Hash::of(b""),
        size: 0,
    };
    let mut tree = Manifest::new();
    // The first version of each path since it was last removed: once the server takes one, it
    // keeps the path until Git removes it.
    let mut born: BTreeMap<RelPath, _> = BTreeMap::new();
    let mut index = NameIndex::default();
    let mut spellings = Spellings::default();
    let mut excused = 0;
    for commit in files.chunk_by(|a, b| a.3 == b.3) {
        // A secret is left out there by its name.
        let sent = || commit.iter().filter(|(path, ..)| !is_secret(path));
        let (mut removed, mut added) = (Vec::new(), Vec::new());
        // Deletions first, as the server: one commit may change how a name is spelled.
        for (path, ..) in sent().filter(|f| f.1.is_empty()) {
            spellings.remove(path);
            if let Ok(path) = RelPath::new(path)
                && tree.entries.remove(&path).is_some()
            {
                born.remove(&path);
                removed.push(path);
            }
        }
        for file @ (path, .., at) in sent().filter(|f| !f.1.is_empty()) {
            // Refused there before its filter looks at anything.
            if let Err(e) = spellings.add(path) {
                return Ok(named(&e, at, true));
            }
            let Ok(path) = RelPath::new(path) else {
                continue;
            };
            born.entry(path.clone()).or_insert(file);
            if tree.entries.insert(path.clone(), entry).is_none() {
                added.push(path);
            }
        }
        if !index.apply(&removed, &added) {
            continue;
        }
        let mut before = tree.clone();
        for path in &added {
            before.entries.remove(path);
        }
        before
            .entries
            .extend(removed.into_iter().map(|path| (path, entry)));
        let refused = tree.check_new_names(&before).err();
        let Some(found) = refused.and_then(|e| named(&e, &commit[0].3, false)) else {
            continue;
        };
        let mut both = true;
        for name in &found.paths {
            // The file or, of a directory, a few of those below it.
            let Ok(from) = RelPath::new(name) else {
                continue;
            };
            let below = format!("{name}/");
            let under = (born.range(from..))
                .take_while(|(path, _)| path.as_str().starts_with(name))
                .filter(|(path, _)| path.as_str() == name || path.as_str().starts_with(&below))
                .take(4);
            let mut kept = false;
            for (_, file) in under {
                kept = kept || keeps(file)?;
            }
            both = both && kept;
        }
        if both {
            return Ok(Some(found));
        }
        excused += 1;
        if excused == EXCUSED {
            break;
        }
    }
    Ok(None)
}

/// The two paths of a refusal of names that collide; `None` of any other.
fn named(refusal: &JigError, commit: &str, unicode: bool) -> Option<Clash> {
    let path = |at: usize| refusal.details["paths"][at].as_str().map(str::to_string);
    (refusal.code == ErrorCode::CaseCollision).then_some(())?;
    Some(Clash {
        commit: commit.to_string(),
        paths: [path(0)?, path(1)?],
        unicode,
    })
}

/// The mode, Git object and path of everything in the tree of `commit`.
pub(crate) fn listed(dir: &Path, commit: &str) -> Result<Vec<(String, String, String)>, String> {
    let tree = [
        "--no-replace-objects",
        "ls-tree",
        "-r",
        "-z",
        "--full-tree",
        commit,
        "--",
    ];
    Ok((git(dir, &tree)?.split('\0'))
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (mode, _, oid) = (meta.next()?, meta.next()?, meta.next()?);
            Some((mode.to_string(), oid.to_string(), path.to_string()))
        })
        .collect())
}

/// Takes every version of `path` out of `versions`, without reading the rest of them.
fn forget(versions: &mut BTreeSet<(String, String)>, path: &str) {
    let from = (path.to_string(), String::new());
    let gone: Vec<(String, String)> = (versions.range(from..))
        .take_while(|(p, _)| p == path)
        .cloned()
        .collect();
    for version in gone {
        versions.remove(&version);
    }
}

/// The first-parent history from `base` (or the start) to `sha`, converted; `alone`, the tree of
/// `sha` by itself. `None` when it cannot go this way: it does not follow `base` by first parents.
pub(crate) fn convert(
    dir: &Path,
    base: Option<&str>,
    sha: &str,
    alone: bool,
) -> Result<Option<History>, String> {
    convert_within(ROOM, dir, base, sha, alone)
}

/// [`convert`], with the `room` of [`DiffTrees`].
fn convert_within(
    room: usize,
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
        read: 0,
        whole: 0,
    };
    let mut changes = DiffTrees::open(dir, room)?;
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
        let read = objects.read;
        trees.insert(objects.take(&tree, "tree")?);
        let size = objects.read - read;
        note_before(&mut earlier, &tree, "");
        if let Some((_, old)) = &before {
            trees.insert(objects.take(old, "tree")?);
        }
        let old_tree = before.as_ref().map_or(empty.as_str(), |(_, tree)| tree);
        changes.diff(old_tree, &tree, size, |meta, path| {
            let fields: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old, new, _] = fields[..] else {
                return Ok(());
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
                    forget(&mut versions, path);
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
            Ok(())
        })?;
        let mut line = json!({"commit": hash, "trees": trees, "blobs": blobs});
        if let Some(base) = base_commit.take() {
            line["base"] = Value::String(base);
        }
        file.push_str(&format!("{line}\n"));
        before = Some((commit.to_string(), tree));
    }
    changes.finish()?;
    Ok(Some(History {
        file,
        objects: objects.sent,
        files,
        before: earlier,
        whole: objects.whole,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_stops_anywhere_is_not_taken_as_whole() {
        let whole = b"o n\n:000000 100644 0 1 A\0a\nb\0end\n";
        let read = |out: &[u8]| {
            let mut paths = Vec::new();
            let all = read_changes(&mut &out[..], "o", "n", |_, path| {
                paths.push(path.to_string());
                Ok(())
            });
            (all.unwrap(), paths)
        };
        assert_eq!(read(whole), (true, vec!["a\nb".to_string()]));
        for cut in 0..whole.len() {
            assert!(!read(&whole[..cut]).0, "cut at {cut}");
        }
        assert!(!read(b"o other\nend\n").0, "the answer to another question");
        assert!(!read(b"end\n").0, "no answer: git did not know a tree");
    }

    /// A bare repository with the history of a `git fast-import` stream.
    fn repository(stream: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str], input: &str| {
            let mut child = blind(dir.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
            drop(stdin);
            assert!(child.wait().unwrap().success(), "git {args:?}");
        };
        run(&["init", "-q", "--bare"], "");
        // Loose objects, so that one can be taken away.
        run(
            &[
                "-c",
                "fastimport.unpackLimit=1000",
                "fast-import",
                "--quiet",
            ],
            stream,
        );
        dir
    }

    fn data(text: &str) -> String {
        format!("data {}\n{text}\n", text.len())
    }

    /// One commit of the stream, marked `mark`, on `branch`.
    fn step(branch: &str, mark: u32, parents: &str, changes: &str) -> String {
        format!(
            "commit refs/heads/{branch}\nmark :{mark}\ncommitter A <a@x> {mark} +0000\n{}{parents}{changes}\n",
            data("m")
        )
    }

    fn odd_history() -> String {
        let link = format!("M 120000 inline link\n{}", data("a.txt"));
        let env = format!("M 100644 inline .env\n{}", data("A=1\n"));
        let one = "1111111111111111111111111111111111111111";
        let two = "2222222222222222222222222222222222222222";
        [
            format!("blob\nmark :1\n{}", data("uno\n")),
            format!("blob\nmark :2\n{}", data("dos\n")),
            step(
                "main",
                10,
                "",
                &format!(
                    "M 100644 :1 a.txt\nM 100644 :1 \"bad\\377\"\nM 100644 :1 \"dir/new\\nline\"\n\
                     M 100644 :1 dir/sub/deep\n{link}{env}M 160000 {one} sub\n"
                ),
            ),
            step("main", 11, "from :10\n", "M 100755 :1 a.txt\n"),
            step("main", 12, "from :11\n", "R a.txt b.txt\n"),
            step("main", 13, "from :12\n", ""),
            step(
                "main",
                14,
                "from :13\n",
                &format!("D dir\nM 160000 {two} sub\n"),
            ),
            step("side", 15, "from :12\n", "M 100644 :2 feat.txt\n"),
            step("main", 16, "from :14\n", "M 100644 :2 d.txt\n"),
            step(
                "main",
                17,
                "from :16\nmerge :15\n",
                "M 100644 :2 feat.txt\n",
            ),
            step(
                "main",
                18,
                "from :17\n",
                "D b.txt\nM 100644 :2 b.txt/inner\n",
            ),
            step("main", 19, "from :18\n", "M 100644 :1 a.txt\n"),
        ]
        .concat()
    }

    fn lines(history: &History) -> Vec<Value> {
        (history.file.lines())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn have_git() -> bool {
        Process::new("git").arg("--version").output().is_ok()
    }

    #[test]
    fn every_commit_gets_its_own_changes_however_odd() {
        if !have_git() {
            return;
        }
        let repo = repository(&odd_history());
        let dir = repo.path();
        let listed = git(dir, &["rev-list", "--reverse", "--first-parent", "main"]).unwrap();
        let commits: Vec<&str> = listed.lines().collect();
        let tip = commits[commits.len() - 1];
        let full = convert(dir, None, tip, false).unwrap().unwrap();
        let told: Vec<(usize, &str, &str)> = (full.files.iter())
            .map(|(path, oid, link, commit)| {
                let what = match (oid.is_empty(), link) {
                    (true, _) => "gone",
                    (_, true) => "link",
                    _ => "file",
                };
                let nth = commits.iter().position(|c| c == commit).unwrap();
                (nth, path.as_str(), what)
            })
            .collect();
        assert_eq!(
            told,
            [
                (0, ".env", "file"),
                (0, "a.txt", "file"),
                (0, "bad\u{fffd}", "file"),
                (0, "dir/new\nline", "file"),
                (0, "dir/sub/deep", "file"),
                (0, "link", "link"),
                (0, "sub", "gone"),
                // 1 changes only a mode, 3 nothing.
                (2, "a.txt", "gone"),
                (2, "b.txt", "file"),
                (4, "dir", "gone"),
                (4, "dir/new\nline", "gone"),
                (4, "dir/sub", "gone"),
                (4, "dir/sub/deep", "gone"),
                (4, "sub", "gone"),
                (5, "d.txt", "file"),
                (6, "feat.txt", "file"),
                (7, "b.txt", "gone"),
                (7, "b.txt/inner", "file"),
                // The content it had before being removed, again.
                (8, "a.txt", "file"),
            ]
        );
        let all = lines(&full);
        assert_eq!(all.len(), commits.len());
        // The same when git is replaced every few commits.
        let replaced = convert_within(600, dir, None, tip, false).unwrap().unwrap();
        assert_eq!(replaced.file, full.file);
        assert_eq!(replaced.files, full.files);
        assert_eq!(all[1]["blobs"].as_object().unwrap().len(), 1);
        assert_eq!(all[3]["blobs"].as_object().unwrap().len(), 0);
        let secret = git(dir, &["rev-parse", &format!("{tip}:.env")]).unwrap();
        assert!(full.objects.values().all(|(oid, _)| *oid != secret));

        // Counted before converting: what goes, no more and no less.
        let sends = full.objects.len() as u64;
        let over = |max| more_objects_than(dir, tip, false, max).unwrap();
        assert_eq!(over(sends - 1), Some(sends));
        assert_eq!(over(sends), None);

        // Going on from a base gives the same lines, the first one naming it.
        let mut on = lines(&convert(dir, Some(commits[4]), tip, false).unwrap().unwrap());
        let base = on[0].as_object_mut().unwrap().remove("base");
        assert!(base.is_some());
        assert_eq!(on, all[5..]);
        let side = git(dir, &["rev-parse", "side"]).unwrap();
        assert!(convert(dir, Some(&side), tip, false).unwrap().is_none());
        let alone = convert(dir, None, tip, true).unwrap().unwrap();
        assert_eq!(lines(&alone).len(), 1);
        let paths: Vec<&str> = alone.files.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(
            paths,
            [
                ".env",
                "a.txt",
                "b.txt/inner",
                "bad\u{fffd}",
                "d.txt",
                "feat.txt",
                "link",
                "sub"
            ]
        );
    }

    #[test]
    fn a_git_that_cannot_read_a_tree_halfway_gives_no_history() {
        if !have_git() {
            return;
        }
        let repo = repository(&odd_history());
        let dir = repo.path();
        let tree = git(dir, &["rev-parse", "main~1:b.txt"]).unwrap();
        let (two, rest) = tree.split_at(2);
        std::fs::remove_file(dir.join("objects").join(two).join(rest)).unwrap();
        let tip = git(dir, &["rev-parse", "main"]).unwrap();
        for room in [600, ROOM] {
            let why = convert_within(room, dir, None, &tip, false).err().unwrap();
            assert!(why.contains(&tree), "{why}");
        }
    }

    /// The paths of each commit, as [`History::files`]: `-path` removes it.
    fn versions(commits: &[&str]) -> Vec<(String, String, bool, String)> {
        let mut files = Vec::new();
        for (at, commit) in commits.iter().enumerate() {
            for path in commit.split(' ') {
                let (path, oid) = match path.strip_prefix('-') {
                    Some(gone) => (gone, ""),
                    None => (path, "1"),
                };
                let commit = format!("c{}", at + 1);
                files.push((path.to_string(), oid.to_string(), false, commit));
            }
        }
        files
    }

    /// Where `commits` are refused and for what, when the server takes what `keeps` says.
    fn refused(commits: &[&str], keeps: fn(&str) -> bool) -> Option<(String, [String; 2], bool)> {
        let found = clash(&versions(commits), |file| Ok::<_, ()>(keeps(&file.0)));
        found.unwrap().map(|c| (c.commit, c.paths, c.unicode))
    }

    fn pair(commit: &str, a: &str, b: &str) -> Option<(String, [String; 2], bool)> {
        Some((commit.to_string(), [a.to_string(), b.to_string()], false))
    }

    #[test]
    fn two_names_for_one_are_found_where_they_enter_and_only_if_the_server_takes_both() {
        let all: fn(&str) -> bool = |_| true;
        let fixed_later = ["a.txt MIGRATION", "migration", "-migration"];
        assert_eq!(
            refused(&fixed_later, all),
            pair("c2", "MIGRATION", "migration")
        );
        // Of what the server leaves out, no name collides: either side.
        assert_eq!(refused(&fixed_later, |p| p != "MIGRATION"), None);
        assert_eq!(refused(&fixed_later, |p| p != "migration"), None);
        // Directories, and a file against a directory.
        assert_eq!(refused(&["Src/x", "src/y"], all), pair("c2", "Src", "src"));
        assert_eq!(refused(&["Doc", "doc/y"], all), pair("c2", "Doc", "doc"));
        // One that is left out does not hide the next.
        assert_eq!(
            refused(&["A", "a", "B", "b"], |p| p != "A"),
            pair("c4", "B", "b")
        );
        // What the server takes: a rename, a name that had left, a secret and a submodule.
        for fine in [
            &["Readme", "-Readme README"][..],
            &["Src/x", "-Src/x src/x"],
            &["A", "-A", "a"],
            &["A b", "a.txt"],
            &["ID_RSA", "id_rsa"],
            &["sub", "-Sub", "-sub Sub"],
        ] {
            assert_eq!(refused(fine, all), None, "{fine:?}");
        }
        // Only the normalization differs: refused before the filter, which is not asked.
        let found = refused(&["caf\u{e9}", "cafe\u{301}"], |_| false).unwrap();
        assert_eq!((found.0.as_str(), found.2), ("c2", true));
    }
}
