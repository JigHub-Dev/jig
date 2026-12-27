// lang:file

use jig_types::tr;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use jig_types::zone_key;
use jig_types::{Entry, EntryKind, JigError, Manifest, RelPath, Result};

/// Whether `name` is a temporary file of `apply` (`.<name>.jig-tmp.<pid>.<n>`).
///
/// A write cut short by a crash leaves one behind; it must never be photographed or landed, and the
/// scan removes it (a folder is only scanned under its lock, so no `apply` is writing one).
pub(crate) fn is_apply_temp_name(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.rsplit_once(".jig-tmp.").is_some_and(|(head, tail)| {
        head.len() > 1
            && head.starts_with('.')
            && tail
                .split_once('.')
                .is_some_and(|(pid, n)| digits(pid) && digits(n))
    })
}

/// Names of the ignore-syntax rule files read from every directory, lowest precedence first.
///
/// `.gitignore` is read purely as a file of rules; nothing about version control is consulted.
pub const RULE_FILES: [&str; 3] = [".gitignore", ".ignore", ".jigignore"];

/// The longest target a symlink of a project may have.
pub const MAX_LINK: usize = 4095;

/// Whether the symlink at `path` with `target` stays inside the project and is not in the place of
/// an ignore file. `..` may only lead the target, and never above the root; after a name no more of
/// them, since that name may itself be a link.
pub fn link_stays_inside(path: &RelPath, target: &[u8]) -> bool {
    let name = zone_key(path.file_name());
    if target.is_empty()
        || target.len() > MAX_LINK
        || target.contains(&0)
        || target.starts_with(b"/")
        || RULE_FILES.iter().any(|r| zone_key(r) == name)
    {
        return false;
    }
    let mut above = path.components().count() - 1;
    let mut named = false;
    for part in target.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." if !named && above > 0 => above -= 1,
            b".." => return false,
            _ => named = true,
        }
    }
    true
}

/// The biggest rule file. A tree with a bigger one is refused: leaving rules aside could publish
/// files they keep out, secrets among them.
pub const MAX_RULE_BYTES: u64 = 64 * 1024;
/// The most bytes of all the rule files of one tree together.
pub const MAX_TREE_RULE_BYTES: u64 = 256 * 1024;
/// The most patterns of all the rule files of one tree together: each is compiled on its own.
pub const MAX_TREE_RULE_PATTERNS: usize = 5_000;

/// What the rule files of one tree have used of its budget.
#[derive(Default)]
struct Budget {
    bytes: u64,
    patterns: usize,
}

fn over_budget(file: &str, limit: &str, max: u64, what: String) -> JigError {
    JigError::invalid(tr!(es: "{file}: {what}. Los archivos de ignorar (.gitignore, .ignore, .jigignore) no se pueden aplicar en parte: edita {file} y redúcelo (quita comentarios y líneas repetidas o generadas y agrupa con comodines, p. ej. *.log en vez de una línea por archivo)", en: "{file}: {what}. Ignore files (.gitignore, .ignore, .jigignore) cannot be applied in part: edit {file} and make it smaller (remove comments and repeated or generated lines, and group with wildcards, e.g. *.log instead of one line per file)"
    ))
    .with_details(serde_json::json!({
        "reason": "ignore_rules_over_budget",
        "path": file,
        "limit": limit,
        "max": max,
    }))
}

impl Budget {
    /// Counts `size` bytes of the rule file `file`, before they are read.
    fn charge_bytes(&mut self, file: &str, size: u64) -> Result<()> {
        if size > MAX_RULE_BYTES {
            return Err(over_budget(
                file,
                "rule_file_bytes",
                MAX_RULE_BYTES,
                tr!(es: "pasa de {MAX_RULE_BYTES} bytes, el tope de un archivo de ignorar", en: "is over {MAX_RULE_BYTES} bytes, the limit of an ignore file"),
            ));
        }
        self.bytes = self.bytes.saturating_add(size);
        if self.bytes > MAX_TREE_RULE_BYTES {
            return Err(over_budget(
                file,
                "tree_rule_bytes",
                MAX_TREE_RULE_BYTES,
                tr!(es: "con él los archivos de ignorar del árbol pasan de {MAX_TREE_RULE_BYTES} bytes en total", en: "with it the ignore files of the tree are over {MAX_TREE_RULE_BYTES} bytes in total"
                ),
            ));
        }
        Ok(())
    }

    fn charge_patterns(&mut self, file: &str, bytes: &[u8]) -> Result<()> {
        self.patterns += bytes
            .split(|b| *b == b'\n')
            .map(<[u8]>::trim_ascii)
            .filter(|l| !l.is_empty() && !l.starts_with(b"#"))
            .count();
        if self.patterns > MAX_TREE_RULE_PATTERNS {
            return Err(over_budget(
                file,
                "tree_rule_patterns",
                MAX_TREE_RULE_PATTERNS as u64,
                tr!(es: "con él los archivos de ignorar del árbol pasan de {MAX_TREE_RULE_PATTERNS} patrones en total", en: "with it the ignore files of the tree are over {MAX_TREE_RULE_PATTERNS} patterns in total"
                ),
            ));
        }
        Ok(())
    }
}

/// Adds the rules of `file` (shown as `shown`) to `builder`. Only a regular file is read, never
/// through a link: it could name `/dev/zero`, whose line without end takes all the memory.
fn add_rule_file(
    builder: &mut GitignoreBuilder,
    file: &Path,
    shown: &str,
    budget: &mut Budget,
) -> Result<()> {
    let Some(size) = std::fs::symlink_metadata(file)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
    else {
        return Ok(());
    };
    if size > MAX_RULE_BYTES {
        return budget.charge_bytes(shown, size);
    }
    let Ok(opened) = std::fs::File::open(file) else {
        return Ok(());
    };
    let mut bytes = Vec::new();
    // One byte more than the limit tells a file that grew.
    if opened
        .take(MAX_RULE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok(());
    }
    budget.charge_bytes(shown, bytes.len() as u64)?;
    budget.charge_patterns(shown, &bytes)?;
    for (i, raw) in bytes.split(|b| *b == b'\n').enumerate() {
        let Ok(line) = std::str::from_utf8(raw) else {
            continue;
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = if i == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        // A malformed line is skipped.
        let _ = builder.add_line(Some(file.to_path_buf()), line);
    }
    Ok(())
}

/// Whether a file or directory name is ignored by the built-in rules, at any depth: `.jig`,
/// `.DS_Store`, a directory (or file) named `.git` (never scanned, imported or cloned: its
/// configuration can hold tokens) and the temporary files `apply` leaves behind when interrupted.
pub fn is_builtin_ignored_name(name: &str) -> bool {
    jig_types::is_jig_dir_name(name)
        || name == ".DS_Store"
        || jig_types::is_git_dir_name(name)
        || is_apply_temp_name(name)
        || is_rename_temp_name(name)
}

/// A directory between the two steps of `respell`: `.jr-` and sixteen hex digits.
fn is_rename_temp_name(name: &str) -> bool {
    name.strip_prefix(".jr-")
        .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether a file name matches a security-blocked pattern (compared case-insensitively): `.env`,
/// `.env.*` except `.env.example`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.keystore`, the SSH private
/// keys `id_rsa`, `id_ed25519` and `id_ecdsa`, and the credential files `.npmrc`, `.netrc`, `.pgpass`.
pub fn is_blocked_name(name: &str) -> bool {
    let n = jig_types::zone_key(name);
    n == ".env"
        || (n.starts_with(".env.") && n != ".env.example")
        || [".pem", ".key", ".p12", ".pfx", ".keystore"]
            .iter()
            .any(|ext| n.ends_with(ext))
        || [
            "id_rsa",
            "id_ed25519",
            "id_ecdsa",
            ".npmrc",
            ".netrc",
            ".pgpass",
        ]
        .contains(&n.as_str())
}

/// What a refusal by name says while the project's `[scan]` cannot be read: the files and what to
/// do, never their content.
pub fn blocked_message(paths: &[&str]) -> String {
    tr!(es: "Rutas bloqueadas por seguridad y no ignoradas: {}. El jig.toml del proyecto no se puede leer, \
         así que no se sabe qué admite su [scan]. Corrige jig.toml (entra primero, con esos archivos \
         apartados) o ignóralas en .gitignore, .ignore o .jigignore.", en: "Paths blocked for security and not ignored: {}. The project's jig.toml cannot be read, \
         so what its [scan] allows is unknown. Fix jig.toml (land it first, with those files \
         set aside) or ignore them in .gitignore, .ignore or .jigignore.",
        paths.join(", ")
    )
}

/// Whether a path is security-blocked: its file name is (see [`is_blocked_name`]) or it is
/// `credentials` directly inside a directory named `.aws`.
pub fn is_blocked_path(path: &RelPath) -> bool {
    if is_blocked_name(path.file_name()) {
        return true;
    }
    let comps: Vec<&str> = path.components().collect();
    comps.len() >= 2
        && jig_types::zone_key(comps[comps.len() - 1]) == "credentials"
        && jig_types::zone_key(comps[comps.len() - 2]) == ".aws"
}

/// Evaluates the rule files of a folder for single paths, with the same semantics as the walker used
/// by the scan: outer directories first, deeper rule files override, an ignored directory hides
/// everything below it.
pub(crate) struct RuleSet {
    root: PathBuf,
    levels: HashMap<String, Gitignore>,
    generated: crate::generated::Generated,
    budget: Budget,
}

impl RuleSet {
    pub(crate) fn new(root: &Path) -> RuleSet {
        RuleSet {
            root: root.to_path_buf(),
            levels: HashMap::new(),
            generated: crate::generated::Generated::load(root),
            budget: Budget::default(),
        }
    }

    pub(crate) fn without_generated(root: &Path) -> RuleSet {
        RuleSet {
            generated: Default::default(),
            ..RuleSet::new(root)
        }
    }

    fn level(&mut self, dir_rel: &str) -> Result<&Gitignore> {
        if !self.levels.contains_key(dir_rel) {
            let dir = if dir_rel.is_empty() {
                self.root.clone()
            } else {
                self.root.join(dir_rel)
            };
            let mut builder = GitignoreBuilder::new(&dir);
            for name in RULE_FILES {
                let shown = if dir_rel.is_empty() {
                    name.to_string()
                } else {
                    format!("{dir_rel}/{name}")
                };
                add_rule_file(&mut builder, &dir.join(name), &shown, &mut self.budget)?;
            }
            let built = builder.build().unwrap_or_else(|_| Gitignore::empty());
            self.levels.insert(dir_rel.to_string(), built);
        }
        Ok(&self.levels[dir_rel])
    }

    /// Whether the rule files ignore the entry at `rel`, whose directories they do not ignore: what
    /// the walk of a scan asks of each entry.
    pub(crate) fn ignores_entry(&mut self, rel: &Path, is_dir: bool) -> Result<bool> {
        let comps: Vec<std::path::Component<'_>> = rel.components().collect();
        let mut ignored = false;
        for i in 0..comps.len() {
            let dir: PathBuf = comps[..i].iter().collect();
            let sub: PathBuf = comps[i..].iter().collect();
            let m = self.level(&dir.to_string_lossy())?.matched(&sub, is_dir);
            if m.is_ignore() {
                ignored = true;
            } else if m.is_whitelist() {
                ignored = false;
            }
        }
        Ok(ignored)
    }

    /// Whether `rel` (a file, or a directory when `is_dir`) is ignored by built-ins or rule files.
    pub(crate) fn is_ignored(&mut self, rel: &RelPath, is_dir: bool) -> Result<bool> {
        let comps: Vec<&str> = rel.components().collect();
        if comps.iter().any(|c| is_builtin_ignored_name(c)) || self.generated.covers(rel.as_str()) {
            return Ok(true);
        }
        for j in 0..comps.len() {
            let dir_flag = j + 1 < comps.len() || is_dir;
            let mut verdict = None;
            for i in 0..=j {
                let dir_rel = comps[..i].join("/");
                let sub = comps[i..=j].join("/");
                let m = self.level(&dir_rel)?.matched(&sub, dir_flag);
                if m.is_ignore() {
                    verdict = Some(true);
                } else if m.is_whitelist() {
                    verdict = Some(false);
                }
            }
            if verdict == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The rules of a tree that is not on disk: the same semantics as a folder's, from the contents of
/// its rule files.
pub struct TreeRules(RuleSet);

impl TreeRules {
    /// The rules of the rule files of `tree`, their contents read with `read`. Sizes are judged
    /// before anything is read.
    pub fn of_tree(
        tree: &Manifest,
        mut read: impl FnMut(&Entry) -> Result<Vec<u8>>,
    ) -> Result<TreeRules> {
        let mut budget = Budget::default();
        let mut files = Vec::new();
        for (path, entry) in &tree.entries {
            if RULE_FILES.contains(&path.file_name())
                && matches!(entry.kind, EntryKind::File { .. })
            {
                budget.charge_bytes(path.as_str(), entry.size)?;
                files.push((path.clone(), read(entry)?));
            }
        }
        TreeRules::new(files)
    }

    /// `files` are the rule files of the tree (`.gitignore`, `.ignore`, `.jigignore`) and their bytes.
    pub fn new(files: impl IntoIterator<Item = (RelPath, Vec<u8>)>) -> Result<TreeRules> {
        // A root nothing exists under: a directory without rules of its own reads none from disk.
        let root = PathBuf::from("/dev/null/jig-tree");
        let mut by_dir: HashMap<String, Vec<(usize, Vec<u8>)>> = HashMap::new();
        let mut budget = Budget::default();
        for (path, bytes) in files {
            let Some(rank) = RULE_FILES.iter().position(|n| *n == path.file_name()) else {
                continue;
            };
            budget.charge_bytes(path.as_str(), bytes.len() as u64)?;
            budget.charge_patterns(path.as_str(), &bytes)?;
            let dir = path.as_str().rsplit_once('/').map_or("", |(d, _)| d);
            by_dir
                .entry(dir.to_string())
                .or_default()
                .push((rank, bytes));
        }
        let mut levels = HashMap::new();
        for (dir, mut files) in by_dir {
            files.sort_by_key(|(rank, _)| *rank);
            let mut builder = GitignoreBuilder::new(root.join(&dir));
            for (_, bytes) in files {
                for line in String::from_utf8_lossy(&bytes).lines() {
                    let _ = builder.add_line(None, line);
                }
            }
            levels.insert(dir, builder.build().unwrap_or_else(|_| Gitignore::empty()));
        }
        Ok(TreeRules(RuleSet {
            root,
            levels,
            generated: Default::default(),
            budget,
        }))
    }

    /// Whether the file `rel` is ignored.
    pub fn is_ignored(&mut self, rel: &RelPath) -> bool {
        // Every level is already built or has no files: nothing is left that could be over the
        // budget, and an error would count as ignored, never as free to publish.
        self.0.is_ignored(rel, false).unwrap_or(true)
    }
}
