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

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use jig_core::Glob;
use jig_core::review::{Action, Effective, Finder, Words, effective_scan, named, unreadable_scan};
use jig_scan::{RULE_FILES, TreeRules, is_blocked_path, link_stays_inside};
use jig_store::Store;
use jig_types::lang::Text;
use jig_types::{
    Change, ChangeOp, Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, RelPath, zone_key,
};
use serde_json::{Value, json};

use crate::config::ProjectConfig;
use crate::project::Project;

use crate::settings::LandSettings;
use crate::util::Result;

/// Default of `[land] max_file_bytes`.
pub(crate) const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// The rule file that says nothing of what Git already versions.
const GITIGNORE: &str = ".gitignore";
/// Bytes of a file the content rules look at.
const HEAD: usize = 4096;
/// Where a "generated" marker counts: the header of the file.
const MARKER_WINDOW: usize = 2048;
/// How many files an error or a warning list names.
const LIST_CAP: usize = 20;
/// The longest target of a symbolic link.
pub(crate) use jig_scan::MAX_LINK;
pub(crate) const BUILD_DIRS: [&str; 3] = ["node_modules", "target", ".venv"];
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

/// Why a file does not enter, how to fix it and, when it is its size, its size and the limit.
type Refused = (String, String, Option<(u64, u64)>);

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
        /// Its size and the limit, when that is why.
        over: Option<(u64, u64)>,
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

/// Whether a file at `path` is left out of every history, whatever it holds: a guess for what writes
/// contents ahead of the screen.
pub(crate) fn never_lands(path: &RelPath) -> bool {
    let comps: Vec<&str> = path.components().collect();
    comps.iter().any(|c| jig_scan::is_builtin_ignored_name(c))
        || (comps[..comps.len().saturating_sub(1)].iter()).any(|c| BUILD_DIRS.contains(c))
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

    fn refusal(&self, path: &RelPath, entry: &Entry, head: &[u8]) -> Option<Refused> {
        let comps: Vec<&str> = path.components().collect();
        // A directory of the name anywhere above, or a link standing for one.
        let dirs = match entry.kind {
            EntryKind::File { .. } => &comps[..comps.len().saturating_sub(1)],
            EntryKind::Symlink | EntryKind::Dir => &comps[..],
        };
        let exception = if self.widens {
            tr!(es: "si de verdad debe versionarse, añade \"{}\" a [land] allow en jig.toml del tronco (entra primero ese cambio)", en: "if it really must be versioned, add \"{}\" to [land] allow in jig.toml on the trunk (land that change first)",
                path.as_str()
            )
        } else {
            msg!(es: "este servidor no deja que un proyecto amplíe el filtro", en: "this server does not let a project widen the filter").get().to_string()
        };
        if let Some(dir) = dirs.iter().find(|c| BUILD_DIRS.contains(c)) {
            return Some((
                tr!(es: "está en {dir}/, que se regenera", en: "it is in {dir}/, which is regenerated"),
                tr!(es: "añade {dir}/ a .jigignore; {exception}", en: "add {dir}/ to .jigignore; {exception}"),
                None,
            ));
        }
        if !matches!(entry.kind, EntryKind::File { .. }) {
            return None;
        }
        if let Some(format) = compiled_binary(head) {
            return Some((
                tr!(es: "es un binario compilado ({format})", en: "it is a compiled binary ({format})"),
                tr!(es: "bórralo o añádelo a .jigignore; {exception}", en: "delete it or add it to .jigignore; {exception}"),
                None,
            ));
        }
        (entry.size > self.max_bytes).then(|| {
            (
                tr!(es: "ocupa {} bytes y el tope es {} ([land] max_file_bytes)", en: "it is {} bytes and the limit is {} ([land] max_file_bytes)",
                    entry.size, self.max_bytes
                ),
                tr!(es: "sácalo del proyecto (o añádelo a .jigignore); {exception}", en: "move it out of the project (or add it to .jigignore); {exception}"),
                Some((entry.size, self.max_bytes)),
            )
        })
    }

    /// What the rules say of the file `path` with content `head` (its first bytes).
    pub(crate) fn classify(&self, path: &RelPath, entry: &Entry, head: &[u8]) -> Verdict {
        if LOCKFILES.contains(&path.file_name()) || entry.kind == EntryKind::Dir {
            return Verdict::Clean;
        }
        if let Some((why, fix, over)) = self.refusal(path, entry, head) {
            return if self.allows(path.as_str()) {
                Verdict::Allowed(why)
            } else {
                Verdict::Refused { why, fix, over }
            };
        }
        if self.allows(path.as_str()) {
            return Verdict::Clean;
        }
        let name = path.file_name();
        let comps: Vec<&str> = path.components().collect();
        if comps[..comps.len().saturating_sub(1)].contains(&"dist") {
            Verdict::Doubtful(msg!(es: "está en dist/, que suele ser generado", en: "it is in dist/, which is usually generated").get().into())
        } else if name.ends_with(".gen.go") || name.ends_with("_templ.go") {
            Verdict::Doubtful(msg!(es: "por su nombre es código generado", en: "by its name it is generated code").get().into())
        } else if matches!(entry.kind, EntryKind::File { .. }) && says_generated(head) {
            Verdict::Doubtful(msg!(es: "dice que es generado (DO NOT EDIT / Code generated)", en: "it says it is generated (DO NOT EDIT / Code generated)").get().into())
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

pub(crate) const LEFT_LINK: Text = msg!(
    es: "es un enlace simbólico que sale del proyecto (o que hace de archivo de ignorar)",
    en: "it is a symlink that leaves the project (or stands in for an ignore file)"
);

/// Refuses a link that [`link_stays_inside`] does not accept.
pub(crate) fn check_link(path: &RelPath, target: &[u8]) -> Result<()> {
    if link_stays_inside(path, target) {
        return Ok(());
    }
    Err(JigError::invalid(tr!(es: "{}: es un enlace simbólico que sale del proyecto (o que hace de archivo de ignorar) y no puede entrar; haz que apunte dentro del proyecto con una ruta relativa, o bórralo, y repite", en: "{}: it is a symlink that leaves the project (or stands in for an ignore file) and cannot land; point it inside the project with a relative path, or delete it, and try again",
        path.as_str()
    ))
    .with_details(json!({"reason": "unsafe_symlink", "path": path.as_str()})))
}

/// [`check_link`] for a link whose content is in the store.
fn check_stored_link(store: &Store, path: &RelPath, entry: &Entry) -> Result<()> {
    let target = store.blobs().read_range(&entry.hash, 0, MAX_LINK + 1)?;
    check_link(path, &target)
}

/// Writes in the ficha the warnings a change entered with: their code and path or field.
pub(crate) fn note_warnings(dossier: &mut jig_types::Dossier, warnings: &[Value]) {
    if warnings.is_empty() {
        return;
    }
    dossier
        .evidence
        .get_or_insert_with(Default::default)
        .warnings
        .extend(warnings.iter().filter_map(ficha_line));
}

/// The line of one warning in the ficha; never the type nor the value found.
pub(crate) fn ficha_line(warning: &Value) -> Option<String> {
    let code = warning["code"].as_str()?;
    Some(
        match (warning["path"].as_str(), warning["field"].as_str()) {
            (Some(path), _) => format!("{code}: {path}"),
            (None, Some(field)) => format!("{code}: campo:{field}"),
            (None, None) => code.to_string(),
        },
    )
}

/// What the `[scan]` in force says of the `.env` and key files a change adds or modifies, by name,
/// and of the keys written inside its files: the `BlockedPath` of a `jig.toml` that blocks them, else
/// the warnings.
pub(crate) fn secret_gate(
    project: &Project,
    cfg: &ProjectConfig,
    mine: &[Change],
    texts: &[(&str, &str)],
    people: &[&str],
) -> Result<Vec<Value>> {
    let scan = effective_scan(cfg.scan.as_ref());
    let public = scan.public_warning && project.is_public_project()?;
    let listed = |patterns: &[String], path: &str| {
        patterns
            .iter()
            .any(|p| Glob::new(p).is_ok_and(|g| g.matches_exact(path)))
    };
    let finder = Finder::new(&scan);
    let (mut blocked, mut warnings) = (Vec::new(), Vec::new());
    for change in mine {
        let entry = match &change.op {
            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => e,
            ChangeOp::Delete(_) => continue,
        };
        let path = change.path.as_str();
        let kept_out = listed(&scan.out, path)
            && !scan
                .allow
                .iter()
                .any(|x| x.class == "out" && listed(std::slice::from_ref(&x.path), path));
        if kept_out {
            blocked.push((path, "out".to_string(), None));
            continue;
        }
        if !is_blocked_path(&change.path) {
            let warned = public && !listed(&scan.public_warning_off, path);
            if (!finder.looks() && !warned) || !matches!(entry.kind, EntryKind::File { .. }) {
                continue;
            }
            let bytes = project.store.blobs().read_verified(&entry.hash)?;
            // A public project is warned of a key even when the rule is off.
            let keys = match scan.keys_content {
                Action::Off if warned => Action::Warn,
                rule => rule,
            };
            for found in finder.find(keys, Some(path), &bytes) {
                let line = Some(found.line);
                let key = found.class == "keys";
                if found.action == Action::Block {
                    let kind = if key { "key".to_string() } else { found.class };
                    blocked.push((path, kind, line));
                } else if key && warned {
                    warnings.push(public_secret(path, "key", line));
                } else {
                    warnings.push(scan_warn(path, &found.class, line));
                }
            }
            continue;
        }
        let name = zone_key(change.path.file_name());
        let env = name == ".env" || name.starts_with(".env.");
        let (class, action, kind) = if env {
            ("env", scan.env, "env")
        } else {
            ("keys", scan.keys, "key")
        };
        let allowed = scan.allow.iter().any(|a| {
            a.class == class
                && a.value.is_none()
                && Glob::new(&a.path).is_ok_and(|g| g.matches_exact(path))
        });
        if allowed {
            continue;
        }
        if action == Action::Block {
            blocked.push((path, kind.to_string(), None));
        } else if public && !listed(&scan.public_warning_off, path) {
            warnings.push(public_secret(path, kind, None));
        } else if action == Action::Warn {
            warnings.push(scan_warn(path, class, None));
        }
    }
    let mut said = Vec::new();
    for &(field, text) in texts {
        if scan.people != Action::Off
            && let Some(line) = named(text, people)
        {
            if scan.people == Action::Block {
                said.push((field, "people".to_string(), line));
            } else {
                warnings.push(text_warn(field, "people", line));
            }
        }
        for found in finder.find(scan.keys_content, None, text.as_bytes()) {
            if found.action == Action::Block {
                said.push((field, found.class, found.line));
            } else {
                warnings.push(text_warn(field, &found.class, found.line));
            }
        }
    }
    if let Some((field, class, line)) = said.first() {
        let findings: Vec<Value> = blocked
            .iter()
            .map(|(path, kind, line)| {
                json!({"path": path, "field": null, "type": kind, "line": line})
            })
            .chain(said.iter().map(|(field, kind, line)| {
                json!({"path": null, "field": field, "type": kind, "line": line})
            }))
            .collect();
        let paths: Vec<&str> = blocked.iter().map(|(path, ..)| *path).collect();
        return Err(JigError::new(
            ErrorCode::BlockedPath,
            tr!(es: "Texto bloqueado por [scan] de jig.toml (\"block\"): {field}, línea {line}: {class}. \
                 Quítalo del texto y repite el land.", en: "Text blocked by [scan] in jig.toml (\"block\"): {field}, line {line}: {class}. \
                 Remove it from the text and land again."
            ),
        )
        .with_details(json!({"reason": "scan", "paths": paths, "findings": findings})));
    }
    if !blocked.is_empty() {
        let paths: Vec<&str> = blocked.iter().map(|(path, ..)| *path).collect();
        let findings: Vec<Value> = blocked
            .iter()
            .map(|(path, kind, line)| {
                json!({"path": path, "field": null, "type": kind, "line": line})
            })
            .collect();
        let class = match blocked[0].1.as_str() {
            "key" => "keys",
            class => class,
        };
        return Err(JigError::new(
            ErrorCode::BlockedPath,
            tr!(es: "Rutas bloqueadas por [scan] de jig.toml (\"block\"): {}. Si es un falso positivo, \
                 entra primero en jig.toml:\n[[scan.allow]]\nclass = \"{class}\"\npath = \"{}\"\n\
                 reason = \"por qué puede entrar\"", en: "Paths blocked by [scan] in jig.toml (\"block\"): {}. If it is a false positive, \
                 first land this in jig.toml:\n[[scan.allow]]\nclass = \"{class}\"\npath = \"{}\"\n\
                 reason = \"why it may land\"",
                paths.join(", "),
                paths[0],
            ),
        )
        .with_details(json!({"reason": "scan", "paths": paths, "findings": findings})));
    }
    Ok(warnings)
}

fn public_secret(path: &str, kind: &str, line: Option<usize>) -> Value {
    let at = line.map_or_else(|| path.to_string(), |n| format!("{path}:{n}"));
    json!({
        "code": "public_secret",
        "path": path,
        "type": kind,
        "line": line,
        "message": tr!(es: "{at}: {kind} en un proyecto público; cualquiera puede verlo", en: "{at}: {kind} in a public project; anyone can see it"),
        "next": msg!(es: "cambia las claves; para no avisar: [scan] public_warning_off", en: "rotate the keys; to stop this warning: [scan] public_warning_off").get(),
    })
}

fn text_warn(field: &str, class: &str, line: usize) -> Value {
    json!({
        "code": "scan_warn",
        "path": null,
        "field": field,
        "type": class,
        "line": line,
        "message": tr!(es: "{field}, línea {line}: {class}", en: "{field}, line {line}: {class}"),
        "next": msg!(es: "no escribas ese dato en los textos del cambio", en: "do not write that data in the change’s texts").get(),
    })
}

fn scan_warn(path: &str, class: &str, line: Option<usize>) -> Value {
    let at = line.map_or_else(|| path.to_string(), |n| format!("{path}:{n}"));
    json!({
        "code": "scan_warn",
        "path": path,
        "field": null,
        "type": class,
        "line": line,
        "message": format!("{at}: {class}"),
        "next": msg!(es: "quítalo o declara [[scan.allow]]", en: "remove it or declare [[scan.allow]]").get(),
    })
}

fn with_size(file: &mut Value, over: Option<(u64, u64)>) {
    if let Some((bytes, max)) = over {
        file["bytes"] = json!(bytes);
        file["max_bytes"] = json!(max);
    }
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
            Verdict::Refused { why, fix, over } => {
                let mut file = json!({"path": path, "why": why, "fix": fix});
                with_size(&mut file, over);
                refused.push(file);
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
                    msg!(es: "entra por [land] allow", en: "lands through [land] allow").get()
                } else {
                    msg!(es: "si no debe versionarse, añádelo a .jigignore y bórralo", en: "if it must not be versioned, add it to .jigignore and delete it").get()
                },
            }));
        }
    }
    if refused.is_empty() {
        return Ok(warnings);
    }
    let mut message = tr!(es: "{} archivo(s) no pueden entrar en el tronco (solo entra código fuente); tu trabajo sigue en la carpeta:", en: "{} file(s) cannot land on the trunk (only source code lands); your work is still in the folder:",
        refused.len()
    );
    for r in refused.iter().take(LIST_CAP) {
        message.push_str(
            &tr!(es: "\n- {}: {}. Arreglo: {}", en: "\n- {}: {}. Fix: {}",
                r["path"].as_str().unwrap_or_default(),
                r["why"].as_str().unwrap_or_default(),
                r["fix"].as_str().unwrap_or_default()
            ),
        );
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
            msg!(es: "la importación superó su límite de tiempo ([intake] import_timeout_s)", en: "the import ran past its time limit ([intake] import_timeout_s)").get(),
        ));
    }
    Ok(())
}

/// The filter of an import: nothing is refused, what does not qualify is left out and reported.
/// Why a file the security rules block is left out of an upload.
pub(crate) const SECRET: &str = SECRET_TEXT.es;
const SECRET_TEXT: Text = msg!(
    es: "lo bloquean las reglas de seguridad (secretos)",
    en: "blocked by the security rules (secrets)"
);
/// Why a secret jig already has is not brought up to date.
pub(crate) const KEPT_SECRET: &str = KEPT_SECRET_TEXT.es;
const KEPT_SECRET_TEXT: Text =
    msg!(es: "no se actualizó: parece un secreto", en: "not updated: it looks like a secret");
const IGNORED: Text = msg!(
    es: "lo cubre un archivo de ignorar del proyecto",
    en: "an ignore file of the project covers it"
);

/// [`SECRET`] and [`KEPT_SECRET`], which are compared in Spanish, as the person reads them.
pub(crate) fn said(why: &str) -> &str {
    match why {
        SECRET => SECRET_TEXT.get(),
        KEPT_SECRET => KEPT_SECRET_TEXT.get(),
        _ => why,
    }
}

/// One file left out.
struct Left {
    why: String,
    /// The first commit of an upload it was seen in.
    commit: Option<String>,
    secret: bool,
    over: Option<(u64, u64)>,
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

/// Whether `scan` keeps the secret-named `path` out: the class of its name blocks and no
/// `[[scan.allow]]` without a value admits it.
pub(crate) fn keeps_name(scan: &Effective, path: &str) -> bool {
    let name = zone_key(path.rsplit('/').next().unwrap_or(path));
    let (class, action) = match name == ".env" || name.starts_with(".env.") {
        true => ("env", scan.env),
        false => ("keys", scan.keys),
    };
    action == Action::Block
        && !scan.allow.iter().any(|a| {
            a.class == class
                && a.value.is_none()
                && Glob::new(&a.path).is_ok_and(|g| g.matches_exact(path))
        })
}

/// The `[scan]` of the `jig.toml` that arrives with an upload to a destination that has none of its
/// own: what it blocks stays out too, over the destination's default. `None` is one that cannot be
/// read, which holds back every secret.
pub(crate) fn arriving_scan(config: Option<&ProjectConfig>) -> Effective {
    let valid = |c: &&ProjectConfig| c.scan.as_ref().is_none_or(|s| s.validate().is_ok());
    match config.filter(valid) {
        Some(c) => effective_scan(c.scan.as_ref()),
        None => Effective {
            keys_content: Action::Block,
            ..unreadable_scan()
        },
    }
}

/// What looking inside one version of an upload says.
#[derive(Default)]
pub(crate) struct Looked {
    /// Why it stays out; the value is never named.
    pub(crate) why: Option<String>,
    pub(crate) warnings: Vec<Value>,
}

/// Looks in `bytes` by `finder`, as a `land` does: what blocks keeps the version out, what warns is
/// said, and a `public` destination is warned of a key even when the rule is off.
pub(crate) fn look_at(
    finder: &Finder<'_>,
    scan: &Effective,
    public: bool,
    path: &str,
    bytes: &[u8],
) -> Looked {
    let public = public
        && scan.public_warning
        && !(scan.public_warning_off.iter())
            .any(|p| Glob::new(p).is_ok_and(|g| g.matches_exact(path)));
    let keys = match scan.keys_content {
        Action::Off if public => Action::Warn,
        rule => rule,
    };
    let mut looked = Looked::default();
    for found in finder.find(keys, Some(path), bytes) {
        let (class, line) = (&found.class, found.line);
        if found.action == Action::Block {
            looked.why.get_or_insert_with(|| {
                tr!(es: "{class} en la línea {line}: lo bloquea [scan] (\"block\"); para que vaya: [[scan.allow]] class = \"{class}\", path = \"{path}\", reason = \"…\" en su jig.toml", en: "{class} on line {line}: [scan] (\"block\") blocks it; to let it through: [[scan.allow]] class = \"{class}\", path = \"{path}\", reason = \"…\" in its jig.toml"
                )
            });
        } else if public && class == "keys" {
            (looked.warnings).push(public_secret(path, "key", Some(line)));
        } else {
            looked.warnings.push(scan_warn(path, class, Some(line)));
        }
    }
    looked
}

/// [`look_at`] the content of a version in the store; not of links nor of secret names, which go
/// by their name.
pub(crate) fn look_inside(
    store: &Store,
    scan: &Effective,
    public: bool,
    path: &RelPath,
    link: bool,
    hash: &Hash,
) -> Result<Looked> {
    let finder = Finder::new(scan);
    if (!finder.looks() && !public) || link || is_blocked_path(path) {
        return Ok(Looked::default());
    }
    let bytes = store.blobs().read_verified(hash)?;
    Ok(look_at(&finder, scan, public, path.as_str(), &bytes))
}

/// The warnings of an upload, one for each file and class.
#[derive(Default)]
pub(crate) struct Warned(BTreeMap<String, Value>);

impl Warned {
    pub(crate) fn add(&mut self, warnings: Vec<Value>) {
        for w in warnings {
            let text = |key: &str| w[key].as_str().unwrap_or("").to_string();
            let at = format!("{}\n{}", text("path"), text("type"));
            self.0.entry(at).or_insert(w);
        }
    }

    /// Adds them to the `warnings` of an answer, if there are any.
    pub(crate) fn tell(&self, response: &mut Value) {
        if self.0.is_empty() {
            return;
        }
        let mut all = response["warnings"].as_array().cloned().unwrap_or_default();
        all.extend(self.0.values().take(LIST_CAP).cloned());
        response["warnings"] = Value::Array(all);
    }
}

/// The rules of `tree` for files Git versions: its `.ignore` and `.jigignore`.
pub(crate) fn rules_without_gitignore(
    tree: &Manifest,
    read: impl FnMut(&Entry) -> Result<Vec<u8>>,
) -> Result<TreeRules> {
    let mut own = Manifest::new();
    for (path, entry) in &tree.entries {
        let name = path.file_name();
        if name != GITIGNORE && RULE_FILES.contains(&name) {
            own.insert(path.clone(), *entry);
        }
    }
    TreeRules::of_tree(&own, read)
}

pub(crate) struct ImportScreen {
    filter: Filter,
    rules: Option<TreeRules>,
    excluded: BTreeMap<String, Left>,
    /// The commit being swept, when the list names it.
    pub(crate) commit: Option<String>,
    /// Also leaves out what the security rules block, as a `land` refuses it.
    pub(crate) secrets: bool,
    /// The `[scan]` that says which secret names `secrets` leaves out; without one, all of them.
    pub(crate) scan: Option<Effective>,
    /// The [`arriving_scan`] of a destination without a `jig.toml`.
    pub(crate) arriving: Option<Effective>,
    /// What [`Self::arriving`] warns of in what is taken.
    pub(crate) warned: Warned,
    /// For a preview: the rules of the destination's own `jig.toml`, which refuse an upload.
    pub(crate) refusing: Option<Effective>,
    /// For a preview: the files [`Self::refusing`] would refuse the upload for, each with why.
    refused: BTreeMap<String, String>,
    /// How many of the files left out the report names.
    pub(crate) listed: usize,
    /// The files are the ones Git versions, making a new project: what `.gitignore` covers was
    /// added on purpose and arrives too. `.ignore` and `.jigignore` still count.
    pub(crate) versioned: bool,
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
            scan: None,
            arriving: None,
            warned: Warned::default(),
            refusing: None,
            refused: BTreeMap::new(),
            listed: LIST_CAP,
            versioned: false,
            deadline: None,
        }
    }

    /// Whether the filter would leave out a file that holds `content`: a compiled program, or more
    /// than a file may weigh. A guess for what writes ahead of the screen: an exception by name may
    /// still take it in.
    pub(crate) fn leaves_out(&self, content: &[u8]) -> bool {
        compiled_binary(content).is_some() || content.len() as u64 > self.filter.max_bytes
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
            // All of them first: folders read every one, so they must fit their budget.
            let mut rules = TreeRules::of_tree(manifest, |entry| store.read(&entry.hash))?;
            if self.versioned {
                rules = rules_without_gitignore(manifest, |entry| store.read(&entry.hash))?;
            }
            self.rules = Some(rules);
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
                    Err(e) if e.details["reason"] == "unsafe_symlink" => {
                        Some(LEFT_LINK.get().to_string())
                    }
                    Err(e) => return Err(e),
                },
                _ => None,
            };
            let mut over = None;
            let why = if let Some(why) = link {
                why
            } else if ignored {
                IGNORED.get().to_string()
            } else {
                match self.filter.check(store, path, &entry)? {
                    Verdict::Refused {
                        why, over: size, ..
                    } => {
                        over = size;
                        why
                    }
                    _ => {
                        let link = entry.kind == EntryKind::Symlink;
                        if let Some(scan) = &self.arriving {
                            let looked = look_inside(store, scan, false, path, link, &entry.hash)?;
                            match looked.why {
                                Some(why) => {
                                    manifest.entries.remove(path);
                                    self.leave(path, why, true);
                                }
                                None => self.warned.add(looked.warnings),
                            }
                        }
                        continue;
                    }
                }
            };
            manifest.entries.remove(path);
            self.leave(path, why, false);
            self.sized(path, over);
        }
        Ok(())
    }

    /// For a directory that becomes a project: takes out the `.env` and key files that `scan` blocks
    /// by name, and answers those that enter.
    pub(crate) fn sweep_names(&mut self, scan: &Effective, manifest: &mut Manifest) -> Vec<String> {
        let named: Vec<RelPath> = (manifest.entries.iter())
            .filter(|(path, entry)| entry.kind != EntryKind::Dir && is_blocked_path(path))
            .map(|(path, _)| path.clone())
            .collect();
        let mut entered = Vec::new();
        for path in named {
            if keeps_name(scan, path.as_str()) {
                manifest.entries.remove(&path);
                let why = msg!(es: "lo bloquea [scan] de jig.toml (\"block\")", en: "blocked by [scan] in jig.toml (\"block\")").get().to_string();
                self.leave(&path, why, true);
            } else {
                entered.push(path.as_str().to_string());
            }
        }
        entered
    }

    /// Why `path` was left out, if it was.
    pub(crate) fn why(&self, path: &str) -> Option<&str> {
        self.excluded.get(path).map(|left| said(&left.why))
    }

    fn leave(&mut self, path: &RelPath, why: String, secret: bool) {
        let commit = self.commit.clone();
        let left = self.excluded.entry(path.as_str().to_string());
        left.or_insert(Left {
            why,
            commit,
            secret,
            over: None,
            kept: false,
        });
    }

    /// The file left out at `path` is one jig already has: it is named as kept.
    pub(crate) fn keep(&mut self, path: &str) {
        if let Some(left) = self.excluded.get_mut(path) {
            left.kept = true;
            if left.secret && left.why == SECRET {
                left.why = KEPT_SECRET.to_string();
            }
        }
    }

    /// Whether `path` is left out before its content is even read: a secret, when `secrets`.
    pub(crate) fn blocks(&mut self, path: &RelPath) -> bool {
        let blocked = self.secrets
            && is_blocked_path(path)
            && ((self.scan.as_ref()).is_none_or(|scan| keeps_name(scan, path.as_str()))
                || (self.arriving.as_ref()).is_some_and(|scan| keeps_name(scan, path.as_str())));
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
            let name = f.path.file_name();
            if RULE_FILES.contains(&name) && !(self.versioned && name == GITIGNORE) && !f.link {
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
                self.leave(&f.path, IGNORED.get().to_string(), false);
                true
            } else {
                let entry = offered_entry(f, Hash::of(&f.head), f.size);
                match self.filter.classify(&f.path, &entry, &f.head) {
                    Verdict::Refused { why, over, .. } => {
                        self.leave(&f.path, why, false);
                        self.sized(&f.path, over);
                        true
                    }
                    _ => self.preview_inside(f),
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

    /// For a preview: looks in a file sent whole as the upload will. Whether it would be left out.
    fn preview_inside(&mut self, f: &Offered) -> bool {
        let path = f.path.as_str();
        let listed = |patterns: &[String]| {
            (patterns.iter()).any(|p| Glob::new(p).is_ok_and(|g| g.matches_exact(path)))
        };
        let whole = !f.link && f.head.len() as u64 == f.size && !is_blocked_path(&f.path);
        let inside = |scan: &Effective| {
            let found = whole.then(|| look_at(&Finder::new(scan), scan, false, path, &f.head));
            found.unwrap_or_default()
        };
        if let Some(scan) = &self.refusing {
            let out = listed(&scan.out)
                && !(scan.allow.iter())
                    .any(|a| a.class == "out" && listed(std::slice::from_ref(&a.path)));
            let why = match out {
                true => Some(
                    msg!(es: "lo bloquea [scan] out", en: "blocked by [scan] out")
                        .get()
                        .to_string(),
                ),
                false => inside(scan).why,
            };
            if let Some(why) = why {
                self.refused.insert(path.to_string(), why);
            }
        }
        let Some(looked) = self.arriving.as_ref().map(inside) else {
            return false;
        };
        match looked.why {
            Some(why) => {
                self.leave(&f.path, why, true);
                true
            }
            None => false,
        }
    }

    fn sized(&mut self, path: &RelPath, over: Option<(u64, u64)>) {
        if let Some(left) = self.excluded.get_mut(path.as_str()) {
            left.over = over;
        }
    }

    /// The files a preview says the upload would be refused for.
    pub(crate) fn refused(&self) -> Vec<Value> {
        (self.refused.iter().take(self.listed))
            .map(|(path, why)| json!({"path": path, "why": said(why)}))
            .collect()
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
                let mut entry = json!({"path": path, "why": said(&left.why)});
                with_size(&mut entry, left.over);
                if left.secret {
                    entry["secret"] = json!(true);
                }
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

    #[test]
    fn a_secret_name_is_kept_out_only_by_a_class_that_blocks() {
        let born = effective_scan(None);
        let unread = unreadable_scan();
        for path in [".env", "a/.env.local", "k/id_rsa", "x/.aws/credentials"] {
            assert!(keeps_name(&unread, path), "{path}");
            assert!(!keeps_name(&born, path), "{path}");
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

/// The private words of the person of this machine, from `private/words` of their jig home. The
/// daemon of a copy has its own home inside it, under `remotes`.
pub(crate) fn private_words(home: &std::path::Path) -> Words {
    let person = match home.parent() {
        Some(parent) if parent.file_name().is_some_and(|n| n == "remotes") => parent.parent(),
        _ => Some(home),
    };
    person
        .and_then(|home| std::fs::read_to_string(home.join("private").join("words")).ok())
        .map(|text| Words::parse(&text))
        .unwrap_or_default()
}

/// Looks for the private words in what a folder's `land` adds, modifies or says. The refusal and
/// the warnings give the line of the list, never the word.
pub(crate) fn private_gate(
    project: &Project,
    words: &Words,
    mine: &[Change],
    texts: &[(&str, &str)],
) -> Result<Vec<Value>> {
    if words.is_empty() {
        return Ok(Vec::new());
    }
    // (path, field, line of the list, line of the text)
    let mut found: Vec<(Option<&str>, Option<&str>, usize, usize)> = Vec::new();
    for change in mine {
        let entry = match &change.op {
            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => e,
            ChangeOp::Delete(_) => continue,
        };
        if !matches!(entry.kind, EntryKind::File { .. }) {
            continue;
        }
        let bytes = project.store.blobs().read_verified(&entry.hash)?;
        if let Some((listed, line)) = words.find(&bytes) {
            found.push((Some(change.path.as_str()), None, listed, line));
        }
    }
    for &(field, text) in texts {
        if let Some((listed, line)) = words.find(text.as_bytes()) {
            found.push((None, Some(field), listed, line));
        }
    }
    let said = |path: Option<&str>, field: Option<&str>, listed: usize, line: usize| {
        let at = path.or(field).unwrap_or_default();
        format!("{at}, línea {line}: palabra privada, línea {listed} de tu lista")
    };
    if words.action() == Action::Block && !found.is_empty() {
        let (path, field, listed, line) = found[0];
        let findings: Vec<Value> = found
            .iter()
            .map(|(path, field, _, line)| {
                json!({"path": path, "field": field, "type": "private", "line": line})
            })
            .collect();
        return Err(JigError::new(
            ErrorCode::BlockedPath,
            format!(
                "{}. Quítala y repite el land (la lista está en private/words de tu carpeta de jig).",
                said(path, field, listed, line)
            ),
        )
        .with_details(json!({"reason": "scan", "findings": findings})));
    }
    Ok(found
        .into_iter()
        .map(|(path, field, listed, line)| {
            json!({
                "code": "scan_warn",
                "path": path,
                "field": field,
                "type": "private",
                "line": line,
                "message": said(path, field, listed, line),
                "next": "quita la palabra",
            })
        })
        .collect())
}
