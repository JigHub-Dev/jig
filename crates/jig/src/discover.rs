// lang:file
//! Finding the working folder and the jig home.

use std::path::{Path, PathBuf};

use jig_types::tr;
use serde_json::Value;

/// What `.jig/folder.json` says about the folder `jig` runs in.
#[derive(Debug, Clone)]
pub struct FolderInfo {
    /// The folder's root directory.
    pub root: PathBuf,
    /// Folder id.
    pub folder: String,
    /// Project name.
    pub project: String,
    /// The server socket: the one of `home`, whatever the marker says.
    pub socket: PathBuf,
    /// The jig home: the marker's when it is one of the user's (see [`member`]).
    pub home: PathBuf,
    /// The home the marker names: data of the tree, not to be used as it is.
    pub marker_home: PathBuf,
    /// The marker names a home that is neither `~/.jig`, nor `JIG_HOME`, nor one of their `remotes/`.
    pub refused: bool,
    /// The trunk the folder is tied to (P1); `None` for `principal`, and for folders that predate trunks.
    pub trunk: Option<String>,
    /// The agent a sub-agent's folder belongs to (P14): the folder tells who works in it.
    pub agent: Option<String>,
    /// The id of the folder a sub-agent's folder was made from.
    pub parent: Option<String>,
}

/// Walks up from `start` to the first directory that has `.jig/folder.json`.
pub fn find_folder(start: &Path) -> Option<FolderInfo> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let marker = d.join(".jig").join("folder.json");
        if let Ok(raw) = std::fs::read(&marker)
            && let Ok(v) = serde_json::from_slice::<Value>(&raw)
        {
            let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
            if let (Some(folder), Some(project), Some(named)) =
                (text("folder"), text("project"), text("home"))
            {
                let marker_home = PathBuf::from(named);
                // A marker can come with a downloaded tree: it only picks among the user's own homes.
                let accepted = [explicit_home(None), user_home()]
                    .iter()
                    .flatten()
                    .find_map(|base| member(&marker_home, base));
                let refused = accepted.is_none();
                let home = accepted.or_else(|| default_home(None)).unwrap_or_default();
                return Some(FolderInfo {
                    root: d.to_path_buf(),
                    folder,
                    project,
                    socket: jig_fs::socket_path(&home),
                    home,
                    marker_home,
                    refused,
                    trunk: text("trunk").filter(|t| t != "principal"),
                    agent: text("agent"),
                    parent: text("parent_folder"),
                });
            }
        }
        dir = d.parent();
    }
    None
}

/// Whether the folder at `root` is the main folder of its project.
pub fn is_main(root: &Path) -> bool {
    std::fs::read(root.join(".jig").join("folder.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .is_some_and(|v| v["main"] == true)
}

/// `named` when it is the home `base` or that of one of its servers, spelled from `base`.
pub fn member(named: &Path, base: &Path) -> Option<PathBuf> {
    // A relative path would mean another home in every directory it is read from.
    if !named.is_absolute() {
        return None;
    }
    let real = |p: &Path| jig_fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if named == base || real(named) == real(base) {
        return Some(base.to_path_buf());
    }
    // `file_name` is `None` for a path that ends in `..`.
    let (name, parent) = (named.file_name()?, named.parent()?);
    let remotes = base.join("remotes");
    let inside = remotes.join(name);
    // A link there could lead anywhere: a clone's home is a directory of its own.
    ((parent == remotes || real(parent) == real(&remotes))
        && !inside.is_symlink()
        && jig_fs::canonicalize(&inside)
            .map_or(true, |p| p.parent() == Some(real(&remotes).as_path())))
    .then_some(inside)
}

pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".jig"))
}

/// `--home` with a leading `~` that no shell expanded (launchd, a quoted argument).
fn expand(path: &str) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some("") => Some(""),
        Some(rest) => rest.strip_prefix('/'),
        None => None,
    };
    match (rest, std::env::var_os("HOME").filter(|h| !h.is_empty())) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// The home the caller asked for: `--home`, else a non-empty `JIG_HOME`.
pub fn explicit_home(flag: Option<&str>) -> Option<PathBuf> {
    if let Some(h) = flag {
        return Some(expand(h));
    }
    std::env::var_os("JIG_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Whether `home` is one of the user's: `~/.jig`, `JIG_HOME`, or the home of a server's clones
/// inside one of them. A `jigd` runs the commands of the projects in its home, so no other is started
/// or talked to.
pub fn known_home(home: &Path) -> bool {
    [explicit_home(None), user_home()]
        .iter()
        .flatten()
        .any(|base| {
            // Also through a link that leads to one of them.
            home == base
                || member(home, base).is_some()
                || jig_fs::canonicalize(home).is_ok_and(|real| member(&real, base).is_some())
        })
}

/// Why `home`, which is not one of [`known_home`], is not used.
pub fn unknown_home(home: &Path) -> String {
    let path = crate::term::line(&home.to_string_lossy());
    let plain = path
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-:+@".contains(c));
    let word = if plain {
        path.clone()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    };
    tr!(es: "{path} no es ~/.jig, JIG_HOME ni uno de sus remotes/: jig no arranca ni usa ahí un jigd, porque ejecutaría los comandos de sus proyectos. Si es un hogar tuyo: JIG_HOME={word} jig …  (no basta --home).", en: "{path} is not ~/.jig, JIG_HOME or one of their remotes/: jig does not start or use a jigd there, because it would run the commands of its projects. If it is a home of yours: JIG_HOME={word} jig …  (--home is not enough)."
    )
}

/// `--home` for any command: it only names one of the user's homes.
pub fn check_home_flag(flag: Option<&str>) -> Result<(), String> {
    match flag.map(expand) {
        Some(home) if !known_home(&home) => Err(unknown_home(&home)),
        _ => Ok(()),
    }
}

/// The jig home: `--home`, `JIG_HOME`, or `~/.jig`.
pub fn default_home(flag: Option<&str>) -> Option<PathBuf> {
    explicit_home(flag).or_else(user_home)
}

/// Reads the `KEY=value` lines of a folder's `.jig/env`.
pub fn read_env(root: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(root.join(".jig").join("env")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[cfg(test)]
mod member_tests {
    use super::member;

    #[test]
    fn a_link_under_remotes_is_not_a_home_of_its_own() {
        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let remotes = base.path().join("remotes");
        std::fs::create_dir_all(remotes.join("host:1")).unwrap();
        jig_fs::os::symlink(outside.path(), remotes.join("link")).unwrap();
        for name in ["host:1", "not-yet"] {
            let inside = remotes.join(name);
            assert_eq!(member(&inside, base.path()), Some(inside.clone()));
        }
        assert_eq!(member(&remotes.join("link"), base.path()), None);
        // `remotes/..` is the home itself, and is answered as the home is spelled.
        assert_eq!(
            member(&remotes.join(".."), base.path()),
            Some(base.path().to_path_buf())
        );
    }
}
