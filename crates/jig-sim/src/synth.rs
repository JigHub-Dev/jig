//! The synthetic project, the temporary sandbox and tree comparison helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jig_types::Hash;
use tempfile::TempDir;

use crate::rng::Rng;

/// Private zones in the synthetic project (one per possible agent).
pub const ZONES: usize = 50;
/// Files of the shared pool, edited by every agent.
pub const SHARED_FILES: usize = 20;

/// A temporary directory tree for one simulation: jig home, folders root, project source, scratch.
#[derive(Debug)]
pub struct Sandbox {
    root: TempDir,
}

impl Sandbox {
    /// Creates the sandbox with its subdirectories.
    pub fn new() -> Sandbox {
        let root = tempfile::Builder::new()
            .prefix("sim")
            .tempdir()
            .expect("create sandbox");
        for sub in ["home", "work", "src", "scratch", "user"] {
            std::fs::create_dir(root.path().join(sub)).expect("create sandbox directory");
        }
        Sandbox { root }
    }

    /// `JIG_HOME`.
    pub fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    /// The folders root passed to `jigd --work`.
    pub fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// Where the project to import is generated.
    pub fn src(&self) -> PathBuf {
        self.root.path().join("src")
    }

    /// Scratch space (exports, logs).
    pub fn scratch(&self) -> PathBuf {
        self.root.path().join("scratch")
    }

    /// A stand-in for the user's home directory, given to child processes as `HOME`.
    pub fn user_home(&self) -> PathBuf {
        self.root.path().join("user")
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Sandbox::new()
    }
}

/// The path of shared pool file `i`.
pub fn shared_path(i: usize) -> String {
    format!("shared/pool/s{i:02}.txt")
}

/// The directory of agent `agent`'s private zone.
pub fn zone_dir(agent: usize) -> String {
    format!("zones/z{agent:02}")
}

/// Whether a synthetic path is ignored by the project's rules (and so never enters the trunk).
pub fn is_ignored(rel: &str) -> bool {
    rel == ".ignore"
        // The agent kit jig installs in every folder (contract F6 §1.1).
        || rel == "AGENTS.md"
        || rel == "AGENTS.jig.md"
        || rel.starts_with(".claude/")
        || rel
            .split('/')
            .any(|c| c == ".jig" || c == "build" || c == "node_modules")
        || rel.ends_with(".log")
}

fn body(path: &str, salt: u64) -> Vec<u8> {
    let seed = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut rng = Rng::new(seed ^ salt);
    let mut text = format!("// {path}\n");
    for line in 0..6 {
        text.push_str(&format!(
            "line {line}: {:016x}{:016x}\n",
            rng.next_u64(),
            rng.next_u64()
        ));
    }
    text.into_bytes()
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("file has a parent")).expect("create directory");
    std::fs::write(path, bytes).expect("write file");
}

/// Generates the synthetic project in `dir` and returns the paths that belong to the trunk.
///
/// 500 tracked files in nested directories (400 in private zones, 20 in the shared pool, 77 library
/// files, `jig.toml`, `.gitignore`, `README.md`) plus a few ignored files (`*.log`, `build/`,
/// `node_modules/`).
pub fn generate(dir: &Path) -> BTreeSet<String> {
    let mut tracked = BTreeSet::new();
    let mut add = |rel: String, bytes: Vec<u8>| {
        put(dir, &rel, &bytes);
        tracked.insert(rel);
    };
    add(
        "jig.toml".into(),
        b"[commands]\ncheck = \"test -f jig.toml\"\ntest = \"true\"\n\n[resources]\nport_base = 30000\n"
            .to_vec(),
    );
    add(
        ".gitignore".into(),
        b"*.log\nbuild/\nnode_modules/\n".to_vec(),
    );
    add("README.md".into(), b"# Synthetic project\n".to_vec());
    for zone in 0..ZONES {
        for d in 0..4 {
            for f in 0..2 {
                let rel = format!("{}/d{d}/f{f}.txt", zone_dir(zone));
                let bytes = body(&rel, 0);
                add(rel, bytes);
            }
        }
    }
    for i in 0..SHARED_FILES {
        let rel = shared_path(i);
        let bytes = body(&rel, 0);
        add(rel, bytes);
    }
    for m in 0..7 {
        for p in 0..11 {
            let rel = format!("lib/m{m}/p{p}/mod.txt");
            let bytes = body(&rel, 0);
            add(rel, bytes);
        }
    }
    put(dir, "build/out.bin", b"compiled output\n");
    put(dir, "app.log", b"log line\n");
    put(dir, "node_modules/dep/index.js", b"module.exports = 1;\n");
    put(dir, "zones/z00/d0/trace.log", b"trace\n");
    tracked
}

/// Content for an edit: unique per `(agent, cycle, edit, nonce)`.
pub fn edit_body(path: &str, agent: usize, cycle: usize, edit: usize, nonce: u64) -> Vec<u8> {
    let mut bytes = body(path, nonce);
    bytes.extend_from_slice(
        format!("agent={agent} cycle={cycle} edit={edit} nonce={nonce:016x}\n").as_bytes(),
    );
    bytes
}

/// Every file under `root/rel_dir` (relative to `root`), skipping nothing; empty when absent.
pub fn list_files(root: &Path, rel_dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![rel_dir.to_string()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let rel = format!("{dir}/{}", entry.file_name().to_string_lossy());
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(rel),
                Ok(t) if t.is_file() => out.push(rel),
                _ => {}
            }
        }
    }
    out.sort();
    out
}

/// The content hashes of every non-ignored file under `root`, by relative path.
pub fn tree_hashes(root: &Path, ignored: &dyn Fn(&str) -> bool) -> BTreeMap<String, Hash> {
    let mut out = BTreeMap::new();
    let mut stack = vec![String::new()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            if ignored(&rel) {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(rel),
                Ok(t) if t.is_file() => {
                    if let Ok(bytes) = std::fs::read(entry.path()) {
                        out.insert(rel, Hash::of(&bytes));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Describes the first differences between two trees (empty when equal).
pub fn diff_trees(left: &BTreeMap<String, Hash>, right: &BTreeMap<String, Hash>) -> Vec<String> {
    let mut out = Vec::new();
    for (path, hash) in left {
        match right.get(path) {
            None => out.push(format!("only in the folder: {path}")),
            Some(h) if h != hash => out.push(format!("content differs: {path}")),
            Some(_) => {}
        }
    }
    for path in right.keys().filter(|p| !left.contains_key(*p)) {
        out.push(format!("only in the trunk: {path}"));
    }
    out.truncate(10);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_five_hundred_tracked_files() {
        let sandbox = Sandbox::new();
        let tracked = generate(&sandbox.src());
        assert_eq!(tracked.len(), 500);
        assert!(tracked.iter().all(|p| !is_ignored(p)));
        let on_disk = tree_hashes(&sandbox.src(), &is_ignored);
        assert_eq!(on_disk.len(), 500);
        assert!(sandbox.src().join("build/out.bin").is_file());
        assert!(is_ignored("zones/z00/d0/trace.log"));
    }

    #[test]
    fn edit_bodies_are_unique() {
        let a = edit_body("a.txt", 1, 2, 3, 4);
        assert_ne!(a, edit_body("a.txt", 1, 2, 3, 5));
        assert_ne!(a, edit_body("a.txt", 2, 2, 3, 4));
    }
}
