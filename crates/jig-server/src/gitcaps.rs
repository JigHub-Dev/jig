//! What bounds the work jigd does over Git content somebody else wrote: the limits of every `git`
//! it starts for a request (`jig_git::confined`), how many uploads are applied at once, the sizes a
//! history unpacks to, and the temporary files a killed server leaves.

use jig_types::tr;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Condvar, Mutex};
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

// lang:begin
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
        "time" => {
            tr!(es: "el tiempo ({} s, [intake] import_timeout_s)", en: "the time ({} s, [intake] import_timeout_s)", intake.import_timeout_s)
        }
        "cpu" => {
            tr!(es: "la CPU ({} s, [intake] git_cpu_s)", en: "the CPU ({} s, [intake] git_cpu_s)", intake.git_cpu_s)
        }
        "file_size" => {
            tr!(es: "el tamaño de archivo ({} MiB, [intake] git_file_mb)", en: "the file size ({} MiB, [intake] git_file_mb)", intake.git_file_mb)
        }
        _ => {
            tr!(es: "la memoria ({} MiB, [intake] git_memory_mb)", en: "the memory ({} MiB, [intake] git_memory_mb)", intake.git_memory_mb)
        }
    };
    JigError::invalid(tr!(es: "git se detuvo porque pasó un tope: {what}. Quien administra el servidor puede subirlo en jigd.toml", en: "git was stopped because it went over a limit: {what}. Whoever runs the server can raise it in jigd.toml"))
        .with_details(json!({"reason": "git_limit", "limit": limit}))
}
// lang:end

/// The longest an apply waits for its turn before it is told to come back (`apply_busy`). Short: an
/// apply takes minutes, a proxy cuts a request held that long, and `jig` asks again by itself.
const TURN_WAIT: Duration = Duration::from_secs(5);
/// The most applies waiting at once: each holds a thread and a place among the requests in flight,
/// which the rest of the server needs.
const TURN_QUEUE: u64 = 8;

// lang:begin
/// What an apply that cannot start yet is told: `jig` asks again by itself.
pub(crate) fn apply_busy() -> JigError {
    let mut e = busy(
        tr!(es: "ocupado, reintenta: ya se está aplicando otra subida", en: "busy, retry: another upload is being applied"),
    );
    e.details = json!({"reason": "apply_busy"});
    e
}
// lang:end

/// The uploads being applied, by identity, and those waiting for their turn.
pub(crate) struct Applies {
    running: Mutex<Running>,
    freed: Condvar,
    pub(crate) wait: Duration,
}

#[derive(Default)]
struct Running {
    by_owner: HashMap<String, u64>,
    waiting: u64,
    #[cfg(test)]
    peak: u64,
}

impl Default for Applies {
    fn default() -> Applies {
        Applies {
            running: Mutex::default(),
            freed: Condvar::new(),
            wait: TURN_WAIT,
        }
    }
}

/// One of them, until it is dropped.
pub(crate) struct ApplySlot<'a> {
    applies: &'a Applies,
    owner: String,
}

impl Applies {
    /// Takes a place for `owner`, waiting for one when there is none (a limit of 0 is no limit);
    /// says it is busy when the wait is over or too many are waiting already.
    pub(crate) fn enter(&self, owner: &str, intake: &Intake) -> Result<ApplySlot<'_>> {
        let over = |held: u64, max: u64| max > 0 && held >= max;
        let full = |r: &mut Running| {
            over(
                r.by_owner.get(owner).copied().unwrap_or(0),
                intake.apply_per_identity,
            ) || over(r.by_owner.values().sum(), intake.apply_max)
        };
        let mut running = lock(&self.running);
        if full(&mut running) && running.waiting < TURN_QUEUE {
            running.waiting += 1;
            running = self
                .freed
                .wait_timeout_while(running, self.wait, full)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            running.waiting -= 1;
        }
        if full(&mut running) {
            return Err(apply_busy());
        }
        *running.by_owner.entry(owner.to_string()).or_insert(0) += 1;
        #[cfg(test)]
        {
            running.peak = running.peak.max(running.by_owner.values().sum());
        }
        Ok(ApplySlot {
            applies: self,
            owner: owner.to_string(),
        })
    }

    /// The most that were ever being applied at once.
    #[cfg(test)]
    pub(crate) fn peak(&self) -> u64 {
        lock(&self.running).peak
    }
}

impl Drop for ApplySlot<'_> {
    fn drop(&mut self) {
        let mut running = lock(&self.applies.running);
        if let Some(n) = running.by_owner.get_mut(&self.owner) {
            *n -= 1;
            if *n == 0 {
                running.by_owner.remove(&self.owner);
            }
        }
        drop(running);
        // All of them: who may go depends on whose place was freed.
        self.applies.freed.notify_all();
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

// lang:begin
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
    Err(JigError::invalid(tr!(es: "esta subida ya se rechazó hace poco ({cause}): cambia lo que se sube o espera hasta {ttl} s ([intake] refused_upload_s de jigd.toml)", en: "this upload was already refused a little while ago ({cause}): change what is uploaded or wait up to {ttl} s ([intake] refused_upload_s in jigd.toml)"))
    .with_details(json!({"reason": "upload_refused", "cause": cause})))
}
// lang:end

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

// lang:begin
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
    let mut child = log.spawn().map_err(|e| {
        git_err(
            "log",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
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
                return Err(JigError::invalid(tr!(es: "{}: ocupa {size} bytes y el tope por archivo es {per_file} ([intake] git_blob_max_mb de jigd.toml)", en: "{}: it is {size} bytes and the limit per file is {per_file} ([intake] git_blob_max_mb in jigd.toml)", raw.path))
                .with_details(json!({"reason": "file_too_large", "path": raw.path, "size": size, "max": per_file})));
            }
            unpacked = unpacked.saturating_add(size);
            if unpacked > total {
                return Err(JigError::new(
                    ErrorCode::QuotaExceeded,
                    tr!(es: "el contenido descomprimido pasa de {total} bytes (lo que queda de la cuota o [intake] import_max_mb)", en: "the decompressed content is over {total} bytes (what is left of the quota or [intake] import_max_mb)"),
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
        return Err(git_err(
            "log",
            &tr!(es: "git no pudo leer la historia", en: "git could not read the history"),
        ));
    }
    Ok(())
}
// lang:end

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

    // lang:begin
    /// Refuses as soon as a part is over a limit: the whole can only be bigger.
    fn check(&self, tree: Expanded) -> Result<()> {
        let max = self.most_files();
        if tree.files > max && max < self.caps.per_commit {
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                tr!(es: "el repositorio trae al menos {} archivos: el tope de este servidor es {max} archivos por proyecto", en: "the repository has at least {} files: the limit of this server is {max} files per project", tree.files),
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
                JigError::invalid(tr!(es: "el árbol tiene más de {MAX_DEPTH} niveles", en: "the tree has more than {MAX_DEPTH} levels"))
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
        // A tree names its entries with as many bytes as its repository's object format has.
        let width = id.len() / 2;
        let mut tree = Expanded::default();
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let broken = || {
                git_err(
                    "cat-file",
                    &tr!(es: "el árbol {id} está mal formado", en: "tree {id} is malformed"),
                )
            };
            let space = rest.iter().position(|b| *b == b' ').ok_or_else(broken)?;
            let end = rest.iter().position(|b| *b == 0).ok_or_else(broken)?;
            let (mode, name) = (&rest[..space], end.saturating_sub(space + 1) as u64);
            let sha = rest.get(end + 1..end + 1 + width).ok_or_else(broken)?;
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
            rest = &rest[end + 1 + width..];
        }
        self.seen.insert(id.to_string(), tree);
        Ok(tree)
    }
    // lang:end
}

// lang:begin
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
    let mut child = log.spawn().map_err(|e| {
        git_err(
            "log",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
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
        return Err(git_err(
            "log",
            &tr!(es: "git no pudo leer la historia", en: "git could not read the history"),
        ));
    }
    Ok(())
}
// lang:end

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
