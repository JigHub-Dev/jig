//! What may enter the trunk: source, not what a tool can make again. The server applies it to every
//! `land` (also the ones of `git push`), and `import` and `git import` leave out what it refuses.
//!
//! Refused: what the ignore files cover, `node_modules/`, `target/` and `.venv/`, compiled binaries
//! (by their first bytes) and files over `[land] max_file_bytes`. Only warned about: `dist/`,
//! generated Go and files that say they are generated, which some projects version on purpose.
//! `[land] allow` lists the exceptions; lockfiles always enter. Settings come from the trunk's
//! `jig.toml`, never from the draft's.
//!
//! The server rules: when it does not let projects widen the filter (`[server]
//! projects_widen_filter = false`, and always with `host_only`), `allow` is ignored and
//! `max_file_bytes` can only lower the default.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use jig_core::Glob;
use jig_scan::{RULE_FILES, TreeRules, is_blocked_path};
use jig_store::Store;
use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, JigError, Manifest, RelPath, zone_key};
use serde_json::{Value, json};

use crate::settings::LandSettings;
use crate::util::Result;

/// Default of `[land] max_file_bytes`.
pub(crate) const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Bytes of a file the content rules look at.
const HEAD: usize = 4096;
/// Where a "generated" marker counts: the header of the file.
const MARKER_WINDOW: usize = 2048;
/// How many files an error or a warning list names.
const LIST_CAP: usize = 20;
/// The longest target of a symbolic link.
pub(crate) const MAX_LINK: usize = 4095;
const BUILD_DIRS: [&str; 3] = ["node_modules", "target", ".venv"];
const LOCKFILES: [&str; 18] = [
    "Cargo.lock",
    "go.sum",
    "go.work.sum",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "Gemfile.lock",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "composer.lock",
    "Podfile.lock",
    "Package.resolved",
    "flake.lock",
    "mix.lock",
];

/// What the rules say of one file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Clean,
    /// Would be refused, but `[land] allow` names it.
    Allowed(String),
    /// Enters, with a warning.
    Doubtful(String),
    /// Does not enter.
    Refused {
        why: String,
        fix: String,
    },
}

/// The rules of one project.
pub(crate) struct Filter {
    allow: Vec<Glob>,
    max_bytes: u64,
    /// Whether the project's exceptions count.
    widens: bool,
}

/// The kind of compiled program or library `head` begins like. Only those: images, fonts, documents
/// and data are not programs, however binary they are.
fn compiled_binary(head: &[u8]) -> Option<&'static str> {
    // Static libraries (`.a`, `.rlib`, `.lib`).
    if head.starts_with(b"!<arch>\n") {
        return Some("biblioteca ar");
    }
    let magic: [u8; 4] = head.get(..4)?.try_into().ok()?;
    if &magic == b"\0asm" {
        return Some("WebAssembly");
    }
    if &magic == b"\x7fELF" {
        return Some("ELF");
    }
    if matches!(
        u32::from_be_bytes(magic),
        0xfeed_face | 0xfeed_facf | 0xcefa_edfe | 0xcffa_edfe
    ) {
        return Some("Mach-O");
    }
    // A universal Mach-O shares its magic with Java classes: it names a handful of architectures.
    if matches!(u32::from_be_bytes(magic), 0xcafe_babe | 0xcafe_babf)
        && head
            .get(4..8)
            .and_then(|b| b.try_into().ok())
            .is_some_and(|b| (1..20).contains(&u32::from_be_bytes(b)))
    {
        return Some("Mach-O");
    }
    if magic.starts_with(b"MZ") {
        let at = head
            .get(0x3c..0x40)
            .and_then(|b| b.try_into().ok())
            .map(|b| u32::from_le_bytes(b) as usize)?;
        let header = at.checked_add(4).and_then(|end| head.get(at..end));
        // Text can begin with "MZ": a PE has its header there, or is binary enough to hold zeros.
        if header == Some(b"PE\0\0".as_slice())
            || (header.is_none() && head.iter().take(0x40).any(|&b| b == 0))
        {
            return Some("PE");
        }
    }
    None
}

fn says_generated(head: &[u8]) -> bool {
    let window = &head[..head.len().min(MARKER_WINDOW)];
    [b"DO NOT EDIT".as_slice(), b"Code generated".as_slice()]
        .iter()
        .any(|marker| window.windows(marker.len()).any(|w| w == *marker))
}

impl Filter {
    /// `widens`: whether this server lets the project accept more than the default.
    pub(crate) fn new(settings: &LandSettings, widens: bool) -> Filter {
        let max_bytes = settings.max_file_bytes.unwrap_or(DEFAULT_MAX_FILE_BYTES);
        Filter {
            // `validate` refused a bad pattern when it entered.
            allow: settings
                .allow
                .iter()
                .filter(|_| widens)
                .filter_map(|p| Glob::new(p).ok())
                .collect(),
            max_bytes: if widens {
                max_bytes
            } else {
                max_bytes.min(DEFAULT_MAX_FILE_BYTES)
            },
            widens,
        }
    }

    fn allows(&self, path: &str) -> bool {
        self.allow.iter().any(|g| g.matches_exact(path))
    }

    fn refusal(&self, path: &RelPath, entry: &Entry, head: &[u8]) -> Option<(String, String)> {
        let comps: Vec<&str> = path.components().collect();
        // A directory of the name anywhere above, or a link standing for one.
        let dirs = match entry.kind {
            EntryKind::File { .. } => &comps[..comps.len().saturating_sub(1)],
            EntryKind::Symlink | EntryKind::Dir => &comps[..],
        };
        let exception = if self.widens {
            format!(
                "si de verdad debe versionarse, añade \"{}\" a [land] allow en jig.toml del tronco (entra primero ese cambio)",
                path.as_str()
            )
        } else {
            "este servidor no deja que un proyecto amplíe el filtro".to_string()
        };
        if let Some(dir) = dirs.iter().find(|c| BUILD_DIRS.contains(c)) {
            return Some((
                format!("está en {dir}/, que se regenera"),
                format!("añade {dir}/ a .jigignore; {exception}"),
            ));
        }
        if !matches!(entry.kind, EntryKind::File { .. }) {
            return None;
        }
        if let Some(format) = compiled_binary(head) {
            return Some((
                format!("es un binario compilado ({format})"),
                format!("bórralo o añádelo a .jigignore; {exception}"),
            ));
        }
        (entry.size > self.max_bytes).then(|| {
            (
                format!(
                    "ocupa {} bytes y el tope es {} ([land] max_file_bytes)",
                    entry.size, self.max_bytes
                ),
                format!("sácalo del proyecto (o añádelo a .jigignore); {exception}"),
            )
        })
    }

    /// What the rules say of the file `path` with content `head` (its first bytes).
    pub(crate) fn classify(&self, path: &RelPath, entry: &Entry, head: &[u8]) -> Verdict {
        if LOCKFILES.contains(&path.file_name()) || entry.kind == EntryKind::Dir {
            return Verdict::Clean;
        }
        if let Some((why, fix)) = self.refusal(path, entry, head) {
            return if self.allows(path.as_str()) {
                Verdict::Allowed(why)
            } else {
                Verdict::Refused { why, fix }
            };
        }
        if self.allows(path.as_str()) {
            return Verdict::Clean;
        }
        let name = path.file_name();
        let comps: Vec<&str> = path.components().collect();
        if comps[..comps.len().saturating_sub(1)].contains(&"dist") {
            Verdict::Doubtful("está en dist/, que suele ser generado".into())
        } else if name.ends_with(".gen.go") || name.ends_with("_templ.go") {
            Verdict::Doubtful("por su nombre es código generado".into())
        } else if matches!(entry.kind, EntryKind::File { .. }) && says_generated(head) {
            Verdict::Doubtful("dice que es generado (DO NOT EDIT / Code generated)".into())
        } else {
            Verdict::Clean
        }
    }

    pub(crate) fn check(&self, store: &Store, path: &RelPath, entry: &Entry) -> Result<Verdict> {
        let head = match entry.kind {
            EntryKind::File { .. } => store.blobs().read_range(&entry.hash, 0, HEAD)?,
            EntryKind::Symlink | EntryKind::Dir => Vec::new(),
        };
        Ok(self.classify(path, entry, &head))
    }
}

/// Refuses a link that does not stay inside the project, or one in the place of an ignore file.
/// `..` may only lead the target, and never above the root; after a name no more of them, since
/// that name may itself be a link.
pub(crate) fn check_link(path: &RelPath, target: &[u8]) -> Result<()> {
    let refuse = || {
        JigError::invalid(format!(
            "{}: es un enlace simbólico que sale del proyecto (o que hace de archivo de ignorar) y no puede entrar; haz que apunte dentro del proyecto con una ruta relativa, o bórralo, y repite",
            path.as_str()
        ))
        .with_details(json!({"reason": "unsafe_symlink", "path": path.as_str()}))
    };
    let name = path.file_name();
    if target.is_empty()
        || target.len() > MAX_LINK
        || target.contains(&0)
        || target.starts_with(b"/")
        || RULE_FILES.iter().any(|r| zone_key(r) == zone_key(name))
    {
        return Err(refuse());
    }
    let mut above = path.components().count() - 1;
    let mut named = false;
    for part in target.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." if !named && above > 0 => above -= 1,
            b".." => return Err(refuse()),
            _ => named = true,
        }
    }
    Ok(())
}

/// [`check_link`] for a link whose content is in the store.
fn check_stored_link(store: &Store, path: &RelPath, entry: &Entry) -> Result<()> {
    let target = store.blobs().read_range(&entry.hash, 0, MAX_LINK + 1)?;
    check_link(path, &target)
}

/// Screens what a `land` adds or modifies: the error names every refused file, why and how to fix
/// it; the result are the warnings (exceptions used and doubtful files).
pub(crate) fn screen(
    store: &Store,
    settings: &LandSettings,
    widens: bool,
    changes: &[Change],
) -> Result<Vec<Value>> {
    let filter = Filter::new(settings, widens);
    let mut warnings = Vec::new();
    let mut refused = Vec::new();
    for c in changes {
        let entry = match &c.op {
            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => e,
            ChangeOp::Delete(_) => continue,
        };
        let path = c.path.as_str();
        // No exception of `[land]` covers this one.
        if entry.kind == EntryKind::Symlink {
            check_stored_link(store, &c.path, entry)?;
        }
        let (code, why) = match filter.check(store, &c.path, entry)? {
            Verdict::Clean => continue,
            Verdict::Refused { why, fix } => {
                refused.push(json!({"path": path, "why": why, "fix": fix}));
                continue;
            }
            Verdict::Allowed(why) => ("allowed_path", why),
            Verdict::Doubtful(why) => ("doubtful_file", why),
        };
        if warnings.len() < LIST_CAP {
            warnings.push(json!({
                "code": code,
                "path": path,
                "message": format!("{path}: {why}"),
                "next": if code == "allowed_path" {
                    "entra por [land] allow"
                } else {
                    "si no debe versionarse, añádelo a .jigignore y bórralo"
                },
            }));
        }
    }
    if refused.is_empty() {
        return Ok(warnings);
    }
    let mut message = format!(
        "{} archivo(s) no pueden entrar en el tronco (solo entra código fuente); tu trabajo sigue en la carpeta:",
        refused.len()
    );
    for r in refused.iter().take(LIST_CAP) {
        message.push_str(&format!(
            "\n- {}: {}. Arreglo: {}",
            r["path"].as_str().unwrap_or_default(),
            r["why"].as_str().unwrap_or_default(),
            r["fix"].as_str().unwrap_or_default()
        ));
    }
    refused.truncate(LIST_CAP);
    Err(JigError::invalid(message).with_details(json!({"reason": "not_source", "files": refused})))
}

fn offered_entry(f: &Offered, hash: Hash, size: u64) -> Entry {
    let kind = if f.link {
        EntryKind::Symlink
    } else {
        EntryKind::File { executable: false }
    };
    Entry {
        mode: None,
        kind,
        hash,
        size,
    }
}

/// Refuses once the import is past `deadline`.
pub(crate) fn check_deadline(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(JigError::invalid(
            "la importación superó su límite de tiempo ([intake] import_timeout_s)",
        ));
    }
    Ok(())
}

/// The filter of an import: nothing is refused, what does not qualify is left out and reported.
/// Why a file the security rules block is left out of an upload.
pub(crate) const SECRET: &str = "lo bloquean las reglas de seguridad (secretos)";
/// Why a secret jig already has is not brought up to date.
pub(crate) const KEPT_SECRET: &str = "no se actualizó: parece un secreto";
const IGNORED: &str = "lo cubre un archivo de ignorar del proyecto";

/// One file left out.
struct Left {
    why: String,
    /// The first commit of an upload it was seen in.
    commit: Option<String>,
    secret: bool,
    /// jig has a version of it, which stays.
    kept: bool,
}

/// One file of a history somebody is about to upload: its first bytes, and all of them when it is
/// a rule file.
pub(crate) struct Offered {
    pub(crate) path: RelPath,
    pub(crate) size: u64,
    pub(crate) link: bool,
    pub(crate) commit: String,
    pub(crate) head: Vec<u8>,
    /// The commit removed it: the rest says nothing.
    pub(crate) deleted: bool,
}

pub(crate) struct ImportScreen {
    filter: Filter,
    rules: Option<TreeRules>,
    excluded: BTreeMap<String, Left>,
    /// The commit being swept, when the list names it.
    pub(crate) commit: Option<String>,
    /// Also leaves out what the security rules block, as a `land` refuses it.
    pub(crate) secrets: bool,
    /// How many of the files left out the report names.
    pub(crate) listed: usize,
    /// When the import that sweeps must have ended.
    pub(crate) deadline: Option<Instant>,
}

impl ImportScreen {
    pub(crate) fn new(settings: &LandSettings, widens: bool) -> ImportScreen {
        ImportScreen {
            filter: Filter::new(settings, widens),
            rules: None,
            excluded: BTreeMap::new(),
            commit: None,
            secrets: false,
            listed: LIST_CAP,
            deadline: None,
        }
    }

    /// Takes out of `manifest` the files among `paths` (the ones one commit touched) that do not
    /// qualify, by the rules of the tree itself.
    pub(crate) fn sweep(
        &mut self,
        store: &Store,
        manifest: &mut Manifest,
        paths: &[RelPath],
    ) -> Result<()> {
        if self.rules.is_none() || paths.iter().any(|p| RULE_FILES.contains(&p.file_name())) {
            self.rules = Some(TreeRules::of_tree(manifest, |entry| {
                store.read(&entry.hash)
            })?);
        }
        for path in paths {
            check_deadline(self.deadline)?;
            let Some(entry) = manifest.get(path).copied() else {
                continue;
            };
            jig_types::check_path_bounds(path.as_str())?;
            let ignored = self.rules.as_mut().is_some_and(|r| r.is_ignored(path));
            let link = match entry.kind {
                EntryKind::Symlink => match check_stored_link(store, path, &entry) {
                    Ok(()) => None,
                    Err(e) if e.details["reason"] == "unsafe_symlink" => Some(e.message),
                    Err(e) => return Err(e),
                },
                _ => None,
            };
            let why = if let Some(why) = link {
                why
            } else if ignored {
                IGNORED.to_string()
            } else {
                match self.filter.check(store, path, &entry)? {
                    Verdict::Refused { why, .. } => why,
                    _ => continue,
                }
            };
            manifest.entries.remove(path);
            self.leave(path, why, false);
        }
        Ok(())
    }

    /// Why `path` was left out, if it was.
    pub(crate) fn why(&self, path: &str) -> Option<&str> {
        self.excluded.get(path).map(|left| left.why.as_str())
    }

    fn leave(&mut self, path: &RelPath, why: String, secret: bool) {
        let commit = self.commit.clone();
        let left = self.excluded.entry(path.as_str().to_string());
        left.or_insert(Left {
            why,
            commit,
            secret,
            kept: false,
        });
    }

    /// The file left out at `path` is one jig already has: it is named as kept.
    pub(crate) fn keep(&mut self, path: &str) {
        if let Some(left) = self.excluded.get_mut(path) {
            left.kept = true;
            if left.secret {
                left.why = KEPT_SECRET.to_string();
            }
        }
    }

    /// Whether `path` is left out before its content is even read: a secret, when `secrets`.
    pub(crate) fn blocks(&mut self, path: &RelPath) -> bool {
        let blocked = self.secrets && is_blocked_path(path);
        if blocked {
            self.leave(path, SECRET.to_string(), true);
        }
        blocked
    }

    /// What an upload of `files`, oldest first, would leave out.
    pub(crate) fn preview(&mut self, files: &[Offered], has: &Manifest) -> Result<()> {
        // What jig would hold as the commits go by.
        let mut held: HashSet<&str> = HashSet::new();
        held.extend(has.entries.keys().map(RelPath::as_str));
        let mut rule_files = Manifest::new();
        let mut contents = HashMap::new();
        for f in files {
            if RULE_FILES.contains(&f.path.file_name()) && !f.link {
                let hash = Hash::of(&f.head);
                contents.insert(hash, f.head.as_slice());
                rule_files.insert(f.path.clone(), offered_entry(f, hash, f.head.len() as u64));
            }
        }
        let mut rules = TreeRules::of_tree(&rule_files, |entry| {
            Ok(contents
                .get(&entry.hash)
                .map_or_else(Vec::new, |c| c.to_vec()))
        })?;
        for f in files {
            let path = f.path.as_str();
            if f.deleted {
                held.remove(path);
                continue;
            }
            self.commit = Some(f.commit.clone());
            let out = if self.blocks(&f.path) {
                true
            } else if rules.is_ignored(&f.path) {
                self.leave(&f.path, IGNORED.to_string(), false);
                true
            } else {
                let entry = offered_entry(f, Hash::of(&f.head), f.size);
                match self.filter.classify(&f.path, &entry, &f.head) {
                    Verdict::Refused { why, .. } => {
                        self.leave(&f.path, why, false);
                        true
                    }
                    _ => false,
                }
            };
            if !out {
                held.insert(path);
            } else if held.contains(path) {
                self.keep(path);
            }
        }
        Ok(())
    }

    /// How many were left out, and the first of them with the reason.
    pub(crate) fn report(&self) -> (usize, Vec<Value>) {
        self.named(false)
    }

    /// The files left out of which jig keeps the version it has.
    pub(crate) fn kept(&self) -> Vec<Value> {
        self.named(true).1
    }

    fn named(&self, kept: bool) -> (usize, Vec<Value>) {
        let wanted = || self.excluded.iter().filter(|(_, left)| left.kept == kept);
        let list = wanted()
            .take(self.listed)
            .map(|(path, left)| {
                let mut entry = json!({"path": path, "why": left.why});
                if let Some(commit) = &left.commit {
                    entry["commit"] = json!(commit);
                    entry["exposed_in_git"] = json!(left.secret);
                }
                entry
            })
            .collect();
        (wanted().count(), list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_types::Hash;

    fn entry(size: u64) -> Entry {
        Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(b"x"),
            size,
            mode: None,
        }
    }

    fn verdict(settings: &LandSettings, path: &str, size: u64, head: &[u8]) -> Verdict {
        Filter::new(settings, true).classify(&RelPath::new(path).unwrap(), &entry(size), head)
    }

    fn refused(v: Verdict) -> bool {
        matches!(v, Verdict::Refused { .. })
    }

    #[test]
    fn refuses_the_clear_cases_and_only_warns_about_the_doubtful_ones() {
        let d = LandSettings::default();
        for path in [
            "node_modules/a/i.js",
            "crates/x/target/debug/x",
            "py/.venv/bin/a",
        ] {
            assert!(refused(verdict(&d, path, 1, b"x")), "{path}");
        }
        for head in [
            b"\x7fELF\x02\x01".as_slice(),
            b"\xcf\xfa\xed\xfe\x07",
            b"\xca\xfe\xba\xbe\0\0\0\x02",
        ] {
            assert!(refused(verdict(&d, "tool", 100, head)), "{head:?}");
        }
        let mut pe = vec![0u8; 0x90];
        pe[..2].copy_from_slice(b"MZ");
        pe[0x3c] = 0x80;
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        assert!(refused(verdict(&d, "a.exe", 0x90, &pe)));
        // Text that begins with the same letters is not a program, nor is a Java class a Mach-O.
        let text = format!("MZ is a postcode {}", "-".repeat(100));
        assert_eq!(verdict(&d, "a.md", 100, text.as_bytes()), Verdict::Clean);
        assert_eq!(
            verdict(&d, "A.class", 9, b"\xca\xfe\xba\xbe\0\0\0\x34"),
            Verdict::Clean
        );
        assert!(refused(verdict(
            &d,
            "big.csv",
            DEFAULT_MAX_FILE_BYTES + 1,
            b"a,b"
        )));
        // A file called target is a file.
        assert_eq!(verdict(&d, "docs/target", 1, b"x"), Verdict::Clean);
        for (path, head) in [
            ("web/dist/app.js", b"x".as_slice()),
            ("api/api.gen.go", b"x"),
            ("v/page_templ.go", b"x"),
            ("m.go", b"// Code generated by sqlc. DO NOT EDIT.\n"),
        ] {
            assert!(
                matches!(verdict(&d, path, 1, head), Verdict::Doubtful(_)),
                "{path}"
            );
        }
        assert_eq!(
            verdict(&d, "Cargo.lock", DEFAULT_MAX_FILE_BYTES * 2, b"x"),
            Verdict::Clean
        );
    }

    #[test]
    fn only_programs_and_libraries_are_binaries() {
        let d = LandSettings::default();
        for (path, head) in [
            ("a.png", b"\x89PNG\r\n\x1a\n\0\0".as_slice()),
            ("a.jpg", b"\xff\xd8\xff\xe0\0\x10JFIF\0"),
            ("a.gif", b"GIF89a\x01\0\x01\0"),
            ("a.webp", b"RIFF\x10\0\0\0WEBPVP8 "),
            ("a.svg", b"<svg/>"),
            ("a.ico", b"\0\0\x01\0\x01\0"),
            ("a.woff2", b"wOF2\0\x01\0\0"),
            ("a.ttf", b"\0\x01\0\0\0\x0f"),
            ("a.pdf", b"%PDF-1.7\n\0"),
            ("a.bin", b"\0\0\0\0datos"),
        ] {
            assert_eq!(verdict(&d, path, 1000, head), Verdict::Clean, "{path}");
        }
        for head in [b"!<arch>\nfoo.o/".as_slice(), b"\0asm\x01\0\0\0"] {
            assert!(refused(verdict(&d, "lib", 100, head)), "{head:?}");
        }
    }

    #[test]
    fn the_exceptions_and_the_limit_are_the_projects() {
        let s = LandSettings {
            allow: vec!["vendor/bin/*".into(), "web/dist/**".into()],
            max_file_bytes: Some(10),
            ..LandSettings::default()
        };
        assert!(matches!(
            verdict(&s, "vendor/bin/tool", 4, b"\x7fELF"),
            Verdict::Allowed(_)
        ));
        assert_eq!(verdict(&s, "web/dist/a.js", 4, b"x"), Verdict::Clean);
        assert!(refused(verdict(&s, "src/a.rs", 11, b"x")));
    }

    #[test]
    fn a_server_that_does_not_let_projects_widen_only_takes_their_restrictions() {
        let verdict = |s: &LandSettings, path: &str, size: u64, head: &[u8]| {
            Filter::new(s, false).classify(&RelPath::new(path).unwrap(), &entry(size), head)
        };
        let wide = LandSettings {
            allow: vec!["**".into()],
            max_file_bytes: Some(DEFAULT_MAX_FILE_BYTES * 10),
            ..LandSettings::default()
        };
        assert!(refused(verdict(&wide, "tool", 4, b"\x7fELF")));
        assert!(refused(verdict(&wide, "node_modules/a.js", 4, b"x")));
        assert!(refused(verdict(
            &wide,
            "big.csv",
            DEFAULT_MAX_FILE_BYTES + 1,
            b"a"
        )));
        let narrow = LandSettings {
            max_file_bytes: Some(10),
            ..LandSettings::default()
        };
        assert!(refused(verdict(&narrow, "a.rs", 11, b"x")));
    }
}

#[cfg(test)]
mod deadline_tests {
    use std::time::{Duration, Instant};

    use super::check_deadline;

    #[test]
    fn a_passed_deadline_stops_the_walk() {
        check_deadline(None).unwrap();
        check_deadline(Some(Instant::now() + Duration::from_secs(60))).unwrap();
        let e = check_deadline(Some(Instant::now())).unwrap_err();
        assert!(e.message.contains("límite de tiempo"), "{e:?}");
    }
}
