//! What bounds the work jigd does over Git content somebody else wrote: the limits of every `git`
//! it starts for a request (`jig_git::confined`), how many uploads are applied at once, the sizes a
//! history unpacks to, and the temporary files a killed server leaves.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jig_fs::{ChildCaps, ChildScope};
use jig_git::{CatFile, CatSizes, Confinement, LOG_FORMAT, git_err, stream_commits};
use jig_store::Store;
use jig_types::{ErrorCode, Hash, JigError};
use serde_json::json;

use crate::landfilter::check_deadline;
use crate::server::Server;
use crate::usage::{Intake, TreeCaps};
use crate::util::{Result, busy, lock};

#[cfg(test)]
mod tests;

/// Where the temporary repositories and files of these operations live, under the home.
pub(crate) const SCRATCH: &str = "git-bundle";
/// The bundles refused for going over a limit, and the ones being applied, under the home.
const REFUSED: &str = "git-refused";

/// The most of one blob held in memory on its way to the store: a bigger one goes through a file.
const SPILL: usize = 1 << 20;

/// What git or the system says when a process went over a limit, and which one.
const LIMIT_SAYS: [(&str, &str); 10] = [
    ("died of signal 25", "file_size"),
    ("File too large", "file_size"),
    ("died of signal 24", "cpu"),
    ("died of signal 9", "memory"),
    ("attempting to allocate", "memory"),
    ("Out of memory", "memory"),
    ("out of memory", "memory"),
    ("annot allocate", "memory"),
    ("unable to allocate", "memory"),
    ("mmap failed", "memory"),
];

impl Server {
    /// Runs `f` with every `git` it starts on this thread under the limits of `[intake]`, and says
    /// which limit it was when one of them ends it.
    pub(crate) fn git_capped<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let root = self.home.join(SCRATCH);
        std::fs::create_dir_all(&root)?;
        let dir = tempfile::tempdir_in(&root).map_err(|e| JigError::from(e).server_path(&root))?;
        let intake = &self.intake;
        let caps = ChildCaps {
            memory: intake.git_memory_mb.saturating_mul(1 << 20),
            cpu_s: intake.git_cpu_s,
            file: intake.git_file_mb.saturating_mul(1 << 20),
            oom_score_adj: intake.git_oom_score_adj,
        };
        let deadline = Instant::now() + Duration::from_secs(intake.import_timeout_s);
        let scope = ChildScope::new(caps, &dir.path().join("pids"), deadline)?;
        let confinement = Rc::new(Confinement {
            scope,
            tmp: dir.path().to_path_buf(),
        });
        let outcome = jig_git::confined(Rc::clone(&confinement), f);
        outcome.map_err(|e| explain(e, intake, confinement.scope.expired()))
    }
}

/// `e`, or the refusal that names the limit it came from.
fn explain(e: JigError, intake: &Intake, expired: bool) -> JigError {
    let limit = if expired {
        "time"
    } else if e.code == ErrorCode::Busy {
        return e;
    } else {
        match LIMIT_SAYS.iter().find(|(said, _)| e.message.contains(said)) {
            Some((_, limit)) => limit,
            None => return e,
        }
    };
    let what = match limit {
        "time" => format!(
            "el tiempo ({} s, [intake] import_timeout_s)",
            intake.import_timeout_s
        ),
        "cpu" => format!("la CPU ({} s, [intake] git_cpu_s)", intake.git_cpu_s),
        "file_size" => format!(
            "el tamaño de archivo ({} MiB, [intake] git_file_mb)",
            intake.git_file_mb
        ),
        _ => format!(
            "la memoria ({} MiB, [intake] git_memory_mb)",
            intake.git_memory_mb
        ),
    };
    JigError::invalid(format!("git pasó el límite de {what} y se detuvo"))
        .with_details(json!({"reason": "git_limit", "limit": limit}))
}

/// The uploads being applied, by identity.
#[derive(Default)]
pub(crate) struct Applies(Mutex<HashMap<String, u64>>);

/// One of them, until it is dropped.
pub(crate) struct ApplySlot<'a> {
    applies: &'a Applies,
    owner: String,
}

impl Applies {
    /// Takes a place for `owner`, or says it is busy (a limit of 0 is no limit).
    pub(crate) fn enter(&self, owner: &str, intake: &Intake) -> Result<ApplySlot<'_>> {
        let mut running = lock(&self.0);
        let mine = running.get(owner).copied().unwrap_or(0);
        let all: u64 = running.values().sum();
        let over = |held: u64, max: u64| max > 0 && held >= max;
        if over(mine, intake.apply_per_identity) || over(all, intake.apply_max) {
            let mut e = busy("ocupado, reintenta: ya se está aplicando otra subida");
            e.details = json!({"reason": "apply_busy"});
            return Err(e);
        }
        running.insert(owner.to_string(), mine + 1);
        Ok(ApplySlot {
            applies: self,
            owner: owner.to_string(),
        })
    }
}

impl Drop for ApplySlot<'_> {
    fn drop(&mut self) {
        let mut running = lock(&self.applies.0);
        if let Some(n) = running.get_mut(&self.owner) {
            *n -= 1;
            if *n == 0 {
                running.remove(&self.owner);
            }
        }
    }
}

/// Where the attempts to apply one bundle to one project are noted.
pub(crate) fn attempt_file(home: &Path, project: &str, hash: &str) -> PathBuf {
    home.join(REFUSED)
        .join(Hash::of(format!("{project}\0{hash}").as_bytes()).to_hex())
}

/// The refusals that say a bundle itself goes over a limit.
const OVER_A_LIMIT: [&str; 7] = [
    "git_limit",
    "too_many_entries",
    "too_many_changes_total",
    "files_per_project",
    "file_too_large",
    "unpacked_too_large",
    "path_too_long",
];
/// How many times a server may die applying a bundle before it is not tried again.
const DEATHS: u32 = 2;

/// Refuses up front a bundle that went over a limit, or that was being applied the last
/// [`DEATHS`] times the server died, less than `ttl` seconds ago.
pub(crate) fn check_refused(note: &Path, ttl: u64) -> Result<()> {
    let Some(said) = fresh(note, ttl) else {
        return Ok(());
    };
    let cause = match said.split_once(' ') {
        Some(("refused", cause)) => cause,
        Some(("running", n)) if n.parse().is_ok_and(|n: u32| n >= DEATHS) => "server_died",
        _ => return Ok(()),
    };
    Err(JigError::invalid(format!(
        "esta subida ya se rechazó hace poco ({cause}): cambia lo que se sube o espera hasta {ttl} s ([intake] refused_upload_s de jigd.toml)"
    ))
    .with_details(json!({"reason": "upload_refused", "cause": cause})))
}

fn fresh(note: &Path, ttl: u64) -> Option<String> {
    let age = std::fs::metadata(note).ok()?.modified().ok()?.elapsed();
    if age.unwrap_or_default() >= Duration::from_secs(ttl) {
        let _ = std::fs::remove_file(note);
        return None;
    }
    std::fs::read_to_string(note).ok()
}

/// Notes that the bundle is being applied: the note stays if the server dies meanwhile.
pub(crate) fn note_attempt(note: &Path, ttl: u64) -> Result<()> {
    let before = fresh(note, ttl)
        .and_then(|s| {
            s.strip_prefix("running ")
                .and_then(|n| n.parse::<u32>().ok())
        })
        .unwrap_or(0);
    if let Some(dir) = note.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(note, format!("running {}", before + 1))?;
    Ok(())
}

/// Ends the note of an attempt: kept when the bundle went over a limit, else removed.
pub(crate) fn settle_attempt<T>(note: &Path, outcome: &Result<T>) {
    let cause = match outcome {
        Err(e) if e.code == ErrorCode::Busy => return,
        Err(e) => e.details["reason"]
            .as_str()
            .filter(|r| OVER_A_LIMIT.contains(r)),
        Ok(_) => None,
    };
    match cause {
        Some(cause) => {
            if let Some(dir) = note.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(note, format!("refused {cause}"));
        }
        None => {
            let _ = std::fs::remove_file(note);
        }
    }
}

/// Removes what a server that was killed left behind. Only for a server that holds the home lock.
pub(crate) fn clean_leftovers(home: &Path) {
    let _ = std::fs::remove_dir_all(home.join(SCRATCH));
    // Where the mirrors were before they moved into each project: they are only a cache.
    let _ = std::fs::remove_dir_all(home.join("git-mirror"));
    crate::uploads::sweep_expired(home);
}

/// Refuses, before anything is stored, a history of which a file is over `[intake] git_blob_max_mb`
/// or all the different contents together are over `total` bytes. `log` and `sizes` are two `git`
/// on the repository that holds it.
pub(crate) fn check_unpacked(
    git: &dyn Fn() -> Command,
    range: &str,
    intake: &Intake,
    total: u64,
    deadline: Instant,
) -> Result<()> {
    // First: `git log` below writes every path out.
    check_trees(git, range, true, intake.tree_caps(), deadline)?;
    let per_file = intake.git_blob_max_mb.saturating_mul(1 << 20);
    let mut sizes = CatSizes::open_with(git())?;
    let mut log = git();
    log.args([
        "log",
        "--first-parent",
        "--reverse",
        "--diff-merges=first-parent",
        "--root",
        "--raw",
        "--no-renames",
        "--no-abbrev",
        "--no-mailmap",
        "--no-textconv",
        "-z",
        "--date=raw",
        LOG_FORMAT,
        range,
        "--",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    let mut child = log
        .spawn()
        .map_err(|e| git_err("log", &format!("no se pudo ejecutar git ({e})")))?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut seen: HashSet<String> = HashSet::new();
    let mut unpacked = 0u64;
    let max_changes = intake.tree_caps().max_changes();
    let read = stream_commits(stdout, max_changes, |_, raws| {
        check_deadline(Some(deadline))?;
        for raw in raws {
            if raw.status == b'D' || raw.new_mode == "160000" || seen.contains(&raw.new_sha) {
                continue;
            }
            let size = sizes.size(&raw.new_sha)?;
            if size > per_file {
                return Err(JigError::invalid(format!(
                    "{}: ocupa {size} bytes y el tope por archivo es {per_file} ([intake] git_blob_max_mb de jigd.toml)",
                    raw.path
                ))
                .with_details(json!({"reason": "file_too_large", "path": raw.path, "size": size, "max": per_file})));
            }
            unpacked = unpacked.saturating_add(size);
            if unpacked > total {
                return Err(JigError::new(
                    ErrorCode::QuotaExceeded,
                    format!(
                        "el contenido descomprimido pasa de {total} bytes (lo que queda de la cuota o [intake] import_max_mb)"
                    ),
                )
                .with_details(json!({"reason": "unpacked_too_large", "max": total})));
            }
            seen.insert(raw.new_sha);
        }
        Ok(())
    });
    if read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if !status.success() {
        return Err(git_err("log", "git no pudo leer la historia"));
    }
    Ok(())
}

/// The most levels of directories a tree may have.
const MAX_DEPTH: u32 = 128;
/// The most bytes all the paths of one tree may take together, and the trees read to count them.
const MAX_PATHS: u64 = 128 << 20;
const MAX_TREE_BYTES: u64 = 256 << 20;

/// What a tree stands for once its shared parts are written out.
#[derive(Clone, Copy, Default)]
struct Expanded {
    files: u64,
    entries: u64,
    paths: u64,
    depth: u32,
}

/// Counts trees without writing them out: each different one is read once.
struct Walk {
    cat: CatFile,
    seen: HashMap<String, Expanded>,
    caps: TreeCaps,
}

impl Walk {
    fn most_files(&self) -> u64 {
        match self.caps.files {
            0 => self.caps.per_commit,
            files => self.caps.per_commit.min(files),
        }
    }

    /// Refuses as soon as a part is over a limit: the whole can only be bigger.
    fn check(&self, tree: Expanded) -> Result<()> {
        let max = self.most_files();
        if tree.files > max && max < self.caps.per_commit {
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                format!(
                    "el repositorio trae al menos {} archivos: el tope de este servidor es {max} archivos por proyecto",
                    tree.files
                ),
            )
            .with_details(json!({"reason": "files_per_project", "files": tree.files, "max": max})));
        }
        // Also directories that hold no file: git walks them too.
        let entries = self.caps.max_changes() as u64;
        if tree.files > max || tree.entries > entries || tree.paths > MAX_PATHS {
            self.caps
                .check_commit(self.caps.per_commit.saturating_add(1))?;
        }
        if tree.depth > MAX_DEPTH {
            return Err(
                JigError::invalid(format!("el árbol tiene más de {MAX_DEPTH} niveles"))
                    .with_details(json!({"reason": "path_too_long"})),
            );
        }
        Ok(())
    }

    fn count(&mut self, id: &str, level: u32) -> Result<Expanded> {
        if let Some(known) = self.seen.get(id) {
            return Ok(*known);
        }
        if level > MAX_DEPTH {
            self.check(Expanded {
                depth: level,
                ..Expanded::default()
            })?;
        }
        let bytes = self.cat.read_tree(id)?;
        let mut tree = Expanded::default();
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let broken = || git_err("cat-file", &format!("el árbol {id} está mal formado"));
            let space = rest.iter().position(|b| *b == b' ').ok_or_else(broken)?;
            let end = rest.iter().position(|b| *b == 0).ok_or_else(broken)?;
            let (mode, name) = (&rest[..space], end.saturating_sub(space + 1) as u64);
            let sha = rest.get(end + 1..end + 21).ok_or_else(broken)?;
            tree.entries = tree.entries.saturating_add(1);
            if mode == b"40000" {
                let sha: String = sha.iter().map(|b| format!("{b:02x}")).collect();
                let sub = self.count(&sha, level + 1)?;
                tree.files = tree.files.saturating_add(sub.files);
                tree.entries = tree.entries.saturating_add(sub.entries);
                // Each path below is longer by this name and a slash.
                tree.paths = tree
                    .paths
                    .saturating_add(sub.paths)
                    .saturating_add(sub.entries.saturating_mul(name + 1))
                    .saturating_add(name);
                tree.depth = tree.depth.max(sub.depth + 1);
            } else {
                tree.files = tree.files.saturating_add(1);
                tree.paths = tree.paths.saturating_add(name);
                tree.depth = tree.depth.max(1);
            }
            self.check(tree)?;
            rest = &rest[end + 21..];
        }
        self.seen.insert(id.to_string(), tree);
        Ok(tree)
    }
}

/// Refuses a history of which the tree of some commit, written out, is over the limits of
/// entries, without asking git to write any of them out. `git` makes a `git` on the repository
/// that holds it; `history` false looks only at the tip of `range`.
pub(crate) fn check_trees(
    git: &dyn Fn() -> Command,
    range: &str,
    history: bool,
    caps: TreeCaps,
    deadline: Instant,
) -> Result<()> {
    let mut log = git();
    log.args(["log", "--first-parent", "--format=%T"]);
    if !history {
        log.arg("-1");
    }
    log.args([range, "--"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut cat = CatFile::open_with(git())?;
    cat.limit(MAX_TREE_BYTES);
    let mut walk = Walk {
        cat,
        seen: HashMap::new(),
        caps,
    };
    let mut child = log
        .spawn()
        .map_err(|e| git_err("log", &format!("no se pudo ejecutar git ({e})")))?;
    let lines = BufReader::new(child.stdout.take().expect("stdout was piped")).lines();
    let mut walked = Ok(());
    for line in lines {
        walked = line.map_err(JigError::from).and_then(|tree| {
            check_deadline(Some(deadline))?;
            walk.count(tree.trim(), 0).map(|_| ())
        });
        if walked.is_err() {
            let _ = child.kill();
            break;
        }
    }
    let status = child.wait()?;
    walked?;
    if !status.success() {
        return Err(git_err("log", "git no pudo leer la historia"));
    }
    Ok(())
}

/// Keeps what is written in memory up to [`SPILL`] bytes, then in a file of `dir`.
struct Spill<'a> {
    dir: &'a Path,
    held: Vec<u8>,
    file: Option<tempfile::NamedTempFile>,
}

impl Write for Spill<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.file.is_none() && self.held.len() + bytes.len() > SPILL {
            let mut file = tempfile::NamedTempFile::new_in(self.dir)?;
            file.write_all(&self.held)?;
            self.held = Vec::new();
            self.file = Some(file);
        }
        match &mut self.file {
            Some(file) => file.write_all(bytes)?,
            None => self.held.extend_from_slice(bytes),
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Stores the blob `sha` without holding it whole, through `dir`: its hash and its size.
pub(crate) fn store_blob(
    store: &Store,
    cat: &mut CatFile,
    sha: &str,
    dir: &Path,
) -> Result<(Hash, u64)> {
    let mut spill = Spill {
        dir,
        held: Vec::new(),
        file: None,
    };
    let size = cat.copy(sha, &mut spill)?;
    let hash = match &spill.file {
        Some(file) => store.put_file(file.path())?,
        None => store.put_bytes(&spill.held)?,
    };
    Ok((hash, size))
}
