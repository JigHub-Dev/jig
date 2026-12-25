// Which code decides what `jig push` sends, and the name it gets. Shared by `build.rs`, which makes
// `JIG_PUSH_FILTER` with it, and by the tests of the walk.

use std::hash::{DefaultHasher, Hasher as _};
use std::path::Path;

/// Crates whose rules the filter uses, each one whole, so that a new file of theirs counts too.
const CRATES: [&str; 3] = ["../jig-core/src", "../jig-scan/src", "../jig-types/src"];
/// Besides: how a tree is written in what goes out, and the tables of the toolchain.
const FILES: [&str; 2] = ["../jig-store/src/mlist.rs", "../../rust-toolchain.toml"];
/// The lock of the workspace, of which only the dependencies of the filter count.
const LOCK: &str = "../../Cargo.lock";
/// The packages that decide what matches: by the start of their names.
const DEPENDENCIES: [&str; 7] = [
    "aho-corasick",
    "caseless",
    "globset",
    "ignore",
    "regex",
    "toml",
    "unicode-",
];

fn under(root: &Path, dir: &str, found: &mut Vec<String>) {
    let entries = std::fs::read_dir(root.join(dir)).unwrap_or_else(|e| panic!("{dir}: {e}"));
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{dir}/{name}");
        if entry.path().is_dir() {
            under(root, &path, found);
        } else if name.ends_with(".rs") {
            found.push(path);
        }
    }
}

/// Every source the name is made of, as `(path from the crate, text)`: all of `src/push_*.rs`, the
/// crates and files above.
fn sources(root: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    under(root, "src", &mut files);
    files.retain(|path| path.starts_with("src/push_"));
    for dir in CRATES {
        under(root, dir, &mut files);
    }
    files.extend(FILES.map(String::from));
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let text =
                std::fs::read_to_string(root.join(&path)).unwrap_or_else(|e| panic!("{path}: {e}"));
            (path, text)
        })
        .collect()
}

/// `name version` of each package of a `Cargo.lock` that the filter matches with. The versions of
/// jig's own packages are not among them: a new release with the same filter keeps its name.
fn dependencies(lock: &str) -> String {
    let field = |package: &str, key: &str| {
        (package.lines())
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(" = \""))
            .map(|rest| rest.trim_end_matches('"').to_string())
    };
    lock.split("[[package]]")
        .filter_map(|package| Some((field(package, "name")?, field(package, "version")?)))
        .filter(|(name, _)| DEPENDENCIES.iter().any(|d| name.starts_with(d)))
        .map(|(name, version)| format!("{name} {version}\n"))
        .collect()
}

fn print(sources: &[(String, String)], dependencies: &str) -> String {
    let mut hasher = DefaultHasher::new();
    let pairs = sources
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()));
    for (path, text) in pairs.chain([("Cargo.lock", dependencies)]) {
        for part in [path, text] {
            hasher.write_usize(part.len());
            hasher.write(part.as_bytes());
        }
    }
    format!("{:016x}", hasher.finish())
}
