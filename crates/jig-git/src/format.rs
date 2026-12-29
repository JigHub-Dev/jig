//! The two kinds of Git repository (object names of SHA-1 or of SHA-256) and how jig points `git`
//! at one. Git 3 makes new repositories with SHA-256 and `reftable`, and no longer takes a bare one
//! from the directory it runs in: jig says each of the three, whatever the defaults of this `git`.

// lang:file

use std::path::Path;
use std::process::Command;

use jig_types::{Result, tr};

use crate::mirror::{git_err, run_git};

/// How a repository names its objects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObjectFormat {
    #[default]
    Sha1,
    Sha256,
}

impl ObjectFormat {
    /// The name Git knows it by.
    pub fn name(self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        }
    }

    pub fn from_name(name: &str) -> Option<ObjectFormat> {
        match name {
            "sha1" => Some(ObjectFormat::Sha1),
            "sha256" => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    /// The format of the repository a whole object name comes from.
    pub fn of_id(id: &str) -> ObjectFormat {
        match id.len() {
            64 => ObjectFormat::Sha256,
            _ => ObjectFormat::Sha1,
        }
    }

    /// The name of the tree with nothing in it.
    pub fn empty_tree(self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            ObjectFormat::Sha256 => {
                "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
            }
        }
    }

    /// The name of the content with nothing in it.
    pub fn empty_blob(self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
            ObjectFormat::Sha256 => {
                "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"
            }
        }
    }
}

/// Points `cmd`, a `git` with no arguments yet, at `dir`. A bare repository is named as such: with
/// `safe.bareRepository=explicit` git does not take it from the directory alone. Only one of this
/// user, so that the check git makes of the owner of a repository it finds is still made of
/// anybody else's.
pub fn in_repo(cmd: &mut Command, dir: &Path) {
    cmd.arg("-C").arg(dir);
    // A `.git` folder is one git takes by itself.
    let bare = dir.file_name().is_none_or(|name| name != ".git")
        && !dir.join(".git").exists()
        && dir.join("HEAD").is_file()
        && dir.join("objects").is_dir();
    if bare && jig_fs::is_mine(dir) {
        cmd.arg("--git-dir=.");
    }
}

/// Makes `cmd` the `git init` of a repository of jig's own, of `format`. Its references are kept in
/// files, which every `git` reads; the variable says it, since a `git` without `reftable` has no
/// option for it. The directory goes after.
pub fn init_args(cmd: &mut Command, format: ObjectFormat, bare: bool) {
    cmd.env("GIT_DEFAULT_REF_FORMAT", "files").args([
        "init",
        "-q",
        &format!("--object-format={}", format.name()),
    ]);
    if bare {
        cmd.arg("--bare");
    }
}

/// The format of the repository `cmd` (a `git` with no subcommand yet) runs in.
pub fn object_format(mut cmd: Command) -> Result<ObjectFormat> {
    cmd.args(["rev-parse", "--show-object-format"]);
    let said = run_git(cmd, "rev-parse")?;
    // A `git` too old to know the question has only the one.
    Ok(ObjectFormat::from_name(said.trim()).unwrap_or_default())
}

/// The format of the repository at `remote` (a URL or a path), asked with the `git` that `make`
/// prepares: its references say it, and an empty one is cloned to see.
pub fn remote_format(
    make: &dyn Fn(Option<&Path>) -> Command,
    remote: &str,
) -> Result<ObjectFormat> {
    let mut list = make(None);
    list.args(["ls-remote", "--", remote]);
    let said = run_git(list, "ls-remote")?;
    if let Some(id) = said.split_whitespace().next() {
        return Ok(ObjectFormat::of_id(id));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("jig-format-{}-{nanos}", std::process::id()));
    use jig_fs::os::DirBuilderExt as _;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(&dir).map_err(|e| {
        git_err(
            "clone",
            &tr!(es: "no se pudo crear una carpeta temporal ({e})", en: "could not make a temporary folder ({e})"),
        )
    })?;
    let mut clone = make(None);
    clone
        .args(["clone", "-q", "--bare", "--", remote])
        .arg(&dir);
    let found = run_git(clone, "clone").and_then(|_| {
        let mut ask = make(None);
        ask.arg("--git-dir").arg(&dir);
        object_format(ask)
    });
    let _ = std::fs::remove_dir_all(&dir);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With `safe.bareRepository=explicit` git only takes a repository with no working folder when
    /// it is named.
    #[test]
    fn a_bare_repository_is_named_to_git() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("r.git");
        let made = Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&bare)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("AVISO: git no está instalado; se salta la prueba");
            return;
        }
        let mut cmd = Command::new("git");
        in_repo(&mut cmd, &bare);
        let said = cmd
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.bareRepository")
            .env("GIT_CONFIG_VALUE_0", "explicit")
            .args(["rev-parse", "--git-dir"])
            .output()
            .unwrap();
        assert!(
            said.status.success(),
            "{}",
            String::from_utf8_lossy(&said.stderr)
        );
    }
}
