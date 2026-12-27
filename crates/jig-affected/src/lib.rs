#![forbid(unsafe_code)]
//! Which crates of this workspace need their tests after a set of changed paths (contract F4 §7).
//!
//! The project's own `affected` command for `[verify]`: a crate that changed is tested together with
//! every crate that depends on it, directly or not. Anything that can change every crate (the root
//! manifest, the lock file, the toolchain, the jig configuration, a script outside the crates) asks
//! for everything; documentation asks for nothing.

// lang:file

use jig_types::tr;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// One member crate of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// Package name.
    pub name: String,
    /// Directory relative to the workspace root, without a trailing slash.
    pub dir: String,
    /// Names of the other members it depends on (any kind of dependency).
    pub deps: BTreeSet<String>,
}

/// The workspace as far as selection needs it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Workspace {
    /// Member crates.
    pub members: Vec<Member>,
    /// Directories the workspace excludes (`exclude = [...]`): never tested by `cargo test --workspace`.
    pub excluded: Vec<String>,
    /// Files a crate pulls into its code with `include_str!` / `include_bytes!` (a doctest from a
    /// `.md`, a fixture): `(path relative to the root, crate name)`. A change to one is a change to
    /// the crate (review RB14).
    pub includes: Vec<(String, String)>,
}

/// What to test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Everything.
    All,
    /// Nothing that has tests changed.
    Nothing,
    /// These crates (sorted).
    Crates(Vec<String>),
}

impl Selection {
    /// The words the `affected` protocol prints: `ALL`, `NONE` or `-p name -p name …`.
    pub fn words(&self) -> String {
        match self {
            Selection::All => "ALL".to_string(),
            Selection::Nothing => "NONE".to_string(),
            Selection::Crates(names) => names
                .iter()
                .map(|n| format!("-p {n}"))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

fn strings(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Reads the workspace rooted at `root` (its `Cargo.toml` and the member manifests).
pub fn read_workspace(root: &Path) -> Result<Workspace, String> {
    let text = std::fs::read_to_string(root.join("Cargo.toml")).map_err(
        |e| tr!(es: "no se pudo leer Cargo.toml: {e}", en: "could not read Cargo.toml: {e}"),
    )?;
    let manifest: toml::Value = toml::from_str(&text)
        .map_err(|e| tr!(es: "Cargo.toml inválido: {e}", en: "invalid Cargo.toml: {e}"))?;
    let workspace = manifest.get("workspace").ok_or(
        tr!(es: "Cargo.toml no declara [workspace]", en: "Cargo.toml does not declare [workspace]"),
    )?;
    let dirs = strings(workspace.get("members"));
    let excluded = strings(workspace.get("exclude"));
    let mut found: Vec<(String, String, BTreeSet<String>)> = Vec::new();
    for dir in dirs {
        let path = root.join(&dir).join("Cargo.toml");
        let text = std::fs::read_to_string(&path).map_err(
            |e| tr!(es: "no se pudo leer {}: {e}", en: "could not read {}: {e}", path.display()),
        )?;
        let m: toml::Value =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = m
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .ok_or_else(|| tr!(es: "{} no tiene [package] name", en: "{} has no [package] name", path.display()))?
            .to_string();
        let mut deps = BTreeSet::new();
        collect_deps(&m, &mut deps);
        found.push((name, dir.trim_end_matches('/').to_string(), deps));
    }
    // Edges Cargo does not know: a crate whose tests run another crate's binary (`jig` runs `jigd`).
    // Declared in the root manifest: `[workspace.metadata.jig-affected.implicit]  jig = ["jig-server"]`.
    let implicit = workspace
        .get("metadata")
        .and_then(|m| m.get("jig-affected"))
        .and_then(|m| m.get("implicit"))
        .and_then(toml::Value::as_table);
    let names: BTreeSet<String> = found.iter().map(|(n, _, _)| n.clone()).collect();
    let members = found
        .into_iter()
        .map(|(name, dir, mut deps)| {
            deps.extend(strings(implicit.and_then(|t| t.get(&name))));
            Member {
                deps: deps.into_iter().filter(|d| names.contains(d)).collect(),
                name,
                dir,
            }
        })
        .collect();
    let members: Vec<Member> = members;
    let mut includes = Vec::new();
    for m in &members {
        collect_includes(root, &m.dir, &m.name, &mut includes);
    }
    Ok(Workspace {
        members,
        excluded,
        includes,
    })
}

/// Every dependency table a manifest can have: the three kinds at the top level and under
/// `[target.<cfg>.*]`, by the real package name (`package = "..."` renames the key).
fn collect_deps(manifest: &toml::Value, deps: &mut BTreeSet<String>) {
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut add = |table: &toml::Value| {
        if let Some(t) = table.as_table() {
            for (key, spec) in t {
                let real = spec
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(key);
                deps.insert(real.to_string());
                // The alias too: a path dependency is matched by whichever name the workspace uses.
                deps.insert(key.clone());
            }
        }
    };
    for kind in kinds {
        if let Some(t) = manifest.get(kind) {
            add(t);
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for spec in targets.values() {
            for kind in kinds {
                if let Some(t) = spec.get(kind) {
                    add(t);
                }
            }
        }
    }
}

/// The files the `.rs` sources of crate `dir` include, relative to the workspace root.
fn collect_includes(root: &Path, dir: &str, name: &str, out: &mut Vec<(String, String)>) {
    fn walk(at: &Path, files: &mut Vec<std::path::PathBuf>, depth: usize) {
        let Ok(entries) = std::fs::read_dir(at) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            let n = e.file_name();
            let n = n.to_string_lossy();
            if p.is_dir() {
                if depth < 10 && n != "target" && !n.starts_with('.') {
                    walk(&p, files, depth + 1);
                }
            } else if n.ends_with(".rs") {
                files.push(p);
            }
        }
    }
    let base = root.join(dir);
    let mut files = Vec::new();
    walk(&base, &mut files, 0);
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for marker in ["include_str!(", "include_bytes!("] {
            for (at, _) in text.match_indices(marker) {
                let rest = &text[at + marker.len()..];
                let Some(open) = rest.find('"') else { continue };
                let Some(len) = rest[open + 1..].find('"') else {
                    continue;
                };
                let literal = &rest[open + 1..open + 1 + len];
                let target = file.parent().unwrap_or(&base).join(literal);
                if let Some(rel) = normalize(root, &target) {
                    out.push((rel, name.to_string()));
                }
            }
        }
    }
}

/// `target` relative to `root` with `.` and `..` resolved by name (the file may not exist).
fn normalize(root: &Path, target: &Path) -> Option<String> {
    let rel = target.strip_prefix(root).ok()?;
    let mut parts: Vec<String> = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            _ => {}
        }
    }
    Some(parts.join("/"))
}

/// Documentation nobody includes in code: `docs/` and loose `.md` files outside every crate. A `.md`
/// inside a crate belongs to the crate (its README may be its crate documentation), and one a crate
/// includes belongs to that crate (see [`Workspace::includes`]).
fn is_documentation(ws: &Workspace, path: &str) -> bool {
    let doc = path.starts_with("docs/") || path.ends_with(".md");
    let in_crate = ws
        .members
        .iter()
        .any(|m| path.starts_with(&format!("{}/", m.dir)));
    doc && !in_crate && !ws.includes.iter().any(|(p, _)| p == path)
}

/// The crates to test for these changed paths.
pub fn select(ws: &Workspace, changed: &[String]) -> Selection {
    let mut touched: BTreeSet<String> = BTreeSet::new();
    for path in changed {
        if let Some((_, owner)) = ws.includes.iter().find(|(p, _)| p == path) {
            touched.insert(owner.clone());
            continue;
        }
        if is_documentation(ws, path)
            || ws
                .excluded
                .iter()
                .any(|e| path == e || path.starts_with(&format!("{e}/")))
        {
            continue;
        }
        let owner = ws
            .members
            .iter()
            .filter(|m| path.starts_with(&format!("{}/", m.dir)))
            .max_by_key(|m| m.dir.len());
        match owner {
            Some(m) => {
                touched.insert(m.name.clone());
            }
            // The root manifest, the lock file, the toolchain, jig.toml, a script: anything may change.
            None => return Selection::All,
        }
    }
    if touched.is_empty() {
        return Selection::Nothing;
    }
    // Reverse closure: whoever depends, however far, on a touched crate.
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for m in &ws.members {
        for d in &m.deps {
            dependents
                .entry(d.as_str())
                .or_default()
                .push(m.name.as_str());
        }
    }
    let mut result = touched.clone();
    let mut queue: Vec<String> = touched.into_iter().collect();
    while let Some(name) = queue.pop() {
        for dep in dependents.get(name.as_str()).into_iter().flatten() {
            if result.insert((*dep).to_string()) {
                queue.push((*dep).to_string());
            }
        }
    }
    if result.len() == ws.members.len() {
        return Selection::All;
    }
    Selection::Crates(result.into_iter().collect())
}

/// The changed paths of a `JIG_CHANGED` file (`A|M|D<TAB>path`, or a bare path per line).
pub fn parse_changed(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.is_empty() {
                return None;
            }
            Some(match line.split_once('\t') {
                Some((_, path)) => path.to_string(),
                None => line.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> Workspace {
        let m = |name: &str, deps: &[&str]| Member {
            name: name.to_string(),
            dir: format!("crates/{name}"),
            deps: deps.iter().map(|d| d.to_string()).collect(),
        };
        Workspace {
            members: vec![
                m("types", &[]),
                m("fs", &[]),
                m("store", &["types", "fs"]),
                m("core", &["types"]),
                m("server", &["store", "core"]),
                m("cli", &["fs"]),
            ],
            excluded: vec!["lab".into(), "tools".into()],
            includes: vec![("docs/SPEC.md".into(), "core".into())],
        }
    }

    /// A workspace on disk: `crates/a` (library) and `crates/b` with the manifest given.
    fn disk(b_manifest: &str, a_source: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let w = |rel: &str, text: &str| {
            let p = root.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        w(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
        );
        w("crates/a/Cargo.toml", "[package]\nname = \"real-a\"\n");
        w("crates/a/src/lib.rs", a_source);
        w("crates/b/Cargo.toml", b_manifest);
        w("crates/b/src/lib.rs", "");
        root
    }

    /// Review RB14: every kind of dependency counts, and when in doubt more runs, never fewer.
    #[test]
    fn target_specific_and_renamed_dependencies_are_dependencies() {
        for manifest in [
            "[package]\nname = \"b\"\n[target.'cfg(unix)'.dependencies]\nreal-a = { path = \"../a\" }\n",
            "[package]\nname = \"b\"\n[dependencies]\nalias = { package = \"real-a\", path = \"../a\" }\n",
            "[package]\nname = \"b\"\n[target.'cfg(windows)'.dev-dependencies]\nreal-a = { path = \"../a\" }\n",
            "[package]\nname = \"b\"\n[target.x.build-dependencies]\nreal-a = { path = \"../a\" }\n",
        ] {
            let root = disk(manifest, "");
            let ws = read_workspace(root.path()).unwrap();
            let got = select(&ws, &paths(&["crates/a/src/lib.rs"]));
            assert_eq!(got, Selection::All, "b depends on a: {manifest}");
        }
    }

    #[test]
    fn a_markdown_inside_a_crate_or_included_by_one_is_not_documentation() {
        let root = disk(
            "[package]\nname = \"b\"\n",
            "#![doc = include_str!(\"../../../docs/GUIDE.md\")]\n",
        );
        let ws = read_workspace(root.path()).unwrap();
        assert!(
            ws.includes
                .iter()
                .any(|(p, c)| p == "docs/GUIDE.md" && c == "real-a")
        );
        assert_eq!(
            select(&ws, &paths(&["docs/GUIDE.md"])),
            Selection::Crates(vec!["real-a".into()])
        );
        assert_eq!(
            select(&ws, &paths(&["crates/b/README.md"])),
            Selection::Crates(vec!["b".into()])
        );
        assert_eq!(select(&ws, &paths(&["docs/OTHER.md"])), Selection::Nothing);
    }

    #[test]
    fn a_document_a_crate_includes_selects_that_crate_and_its_dependents() {
        assert_eq!(
            select(&ws(), &paths(&["docs/SPEC.md"])).words(),
            "-p core -p server"
        );
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_crate_and_everything_that_depends_on_it() {
        let got = select(&ws(), &paths(&["crates/core/src/a.rs"]));
        assert_eq!(got, Selection::Crates(vec!["core".into(), "server".into()]));
        assert_eq!(got.words(), "-p core -p server");
        let leaf = select(&ws(), &paths(&["crates/cli/src/main.rs"]));
        assert_eq!(leaf.words(), "-p cli");
    }

    #[test]
    fn a_foundation_crate_selects_everything_that_stands_on_it() {
        assert_eq!(
            select(&ws(), &paths(&["crates/types/src/lib.rs"])),
            Selection::Crates(vec![
                "core".into(),
                "server".into(),
                "store".into(),
                "types".into()
            ])
        );
        // `fs` is below store, server and cli: all but `types` and `core`... core does not use fs.
        let fs = select(&ws(), &paths(&["crates/fs/x.rs"]));
        assert_eq!(fs.words(), "-p cli -p fs -p server -p store");
    }

    #[test]
    fn documentation_and_excluded_directories_ask_for_nothing() {
        assert_eq!(
            select(
                &ws(),
                &paths(&["docs/F4.md", "README.md", "lab/x.rs", "tools/a/b.rs"])
            ),
            Selection::Nothing
        );
        assert_eq!(select(&ws(), &[]), Selection::Nothing);
    }

    #[test]
    fn global_files_and_unknown_places_ask_for_everything() {
        for p in [
            "Cargo.toml",
            "Cargo.lock",
            "jig.toml",
            "rust-toolchain.toml",
            "scripts/x.sh",
        ] {
            assert_eq!(select(&ws(), &paths(&[p])), Selection::All, "{p}");
        }
        assert_eq!(
            select(
                &ws(),
                &paths(&["docs/a.md", "crates/core/a.rs", "Cargo.lock"])
            ),
            Selection::All
        );
    }

    #[test]
    fn touching_every_crate_is_everything() {
        let all = select(
            &ws(),
            &paths(&["crates/types/a.rs", "crates/fs/a.rs", "crates/cli/a.rs"]),
        );
        assert_eq!(all, Selection::All);
    }

    #[test]
    fn the_changed_file_format_is_read_with_or_without_the_operation() {
        assert_eq!(
            parse_changed("M\ta/b.rs\nA\tc.rs\n\nplain.rs\n"),
            paths(&["a/b.rs", "c.rs", "plain.rs"])
        );
    }

    #[test]
    fn this_workspace_reads_and_maps_its_own_crates() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ws = read_workspace(&root).unwrap();
        let names: Vec<&str> = ws.members.iter().map(|m| m.name.as_str()).collect();
        for expected in [
            "jig-types",
            "jig-core",
            "jig-server",
            "jig-heal",
            "jig-affected",
        ] {
            assert!(names.contains(&expected), "{names:?}");
        }
        let heal = select(&ws, &paths(&["crates/jig-heal/src/lib.rs"]));
        match heal {
            Selection::Crates(list) => {
                assert!(
                    list.contains(&"jig-heal".to_string())
                        && list.contains(&"jig-server".to_string())
                );
                assert!(!list.contains(&"jig-types".to_string()), "{list:?}");
            }
            other => panic!("{other:?}"),
        }
        // The client's tests run the server and the simulations run both: they follow `jig-server`.
        match select(&ws, &paths(&["crates/jig-server/src/lib.rs"])) {
            Selection::Crates(list) => {
                assert!(
                    list.contains(&"jig".to_string()) && list.contains(&"jig-sim".to_string()),
                    "{list:?}"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}
