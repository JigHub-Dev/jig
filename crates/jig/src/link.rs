// lang:file
//! The link `jig start --link <dir>` leaves for a person: it leads to the working folder it started.
//! Each one is recorded under `<home>/links/`, outside the folder, so that `release` can take it away
//! and a link left pointing at nothing can be explained.

use std::io::IsTerminal as _;
use std::path::{Component, Path, PathBuf};

use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::style;

/// Links are for people: no agent declared, and a terminal to read the output.
pub fn for_people() -> bool {
    std::env::var_os("JIG_AGENT").is_none_or(|a| a.is_empty()) && std::io::stdout().is_terminal()
}

struct Record {
    file: PathBuf,
    link: PathBuf,
    target: PathBuf,
    /// The command that makes the link and its folder again.
    again: String,
}

fn records(home: &Path) -> Vec<Record> {
    let all = std::fs::read_dir(home.join("links"));
    all.into_iter()
        .flatten()
        .flatten()
        .filter_map(|one| {
            let file = one.path();
            let v: Value = serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
            Some(Record {
                link: PathBuf::from(v["link"].as_str()?),
                target: PathBuf::from(v["target"].as_str()?),
                again: v["again"].as_str()?.to_string(),
                file,
            })
        })
        .collect()
}

/// Whether `r.link` is still the link jig made: never a file, a directory or a link moved elsewhere.
fn ours(r: &Record) -> bool {
    std::fs::read_link(&r.link).is_ok_and(|to| to == r.target)
}

/// `name` from where the person's shell says they are, with `..` taken off that spelling: from inside
/// a link, `../x` is beside the link, where `cd ../x` goes.
fn as_the_shell_reads(name: &str) -> std::io::Result<PathBuf> {
    let real = std::env::current_dir()?;
    let mut at = std::env::var_os("PWD")
        .map(PathBuf::from)
        .filter(|p| jig_fs::canonicalize(p).is_ok_and(|p| p == real))
        .unwrap_or(real);
    for part in Path::new(name).components() {
        match part {
            Component::ParentDir => {
                at.pop();
            }
            Component::CurDir => {}
            other => at.push(other),
        }
    }
    Ok(at)
}

/// Where `jig start --link <dir>` will leave its link, and `dir` as written: refused for agents and
/// scripts, over anything that is already there and without a directory to put it in.
pub fn place(dir: &str) -> Result<(PathBuf, String), String> {
    if !for_people() {
        return Err(msg!(es: "--link es para personas en una terminal (sin JIG_AGENT)", en: "--link is for people in a terminal (without JIG_AGENT)").get().into());
    }
    let name = dir.trim_end_matches('/');
    let path = as_the_shell_reads(name).map_err(|e| e.to_string())?;
    let shown = crate::term::line(name);
    if path.symlink_metadata().is_ok() {
        return Err(
            tr!(es: "{shown} ya existe: no se ha creado nada", en: "{shown} already exists: nothing was created"),
        );
    }
    if !path.parent().is_some_and(Path::is_dir) {
        return Err(tr!(
            es: "no existe la carpeta donde dejar {shown}: no se ha creado nada", en: "the folder to put {shown} in does not exist: nothing was created"
        ));
    }
    Ok((path, name.to_string()))
}

/// Makes `link` lead to the folder `target`; `again` is what would make both anew.
pub fn make(home: &Path, link: &Path, target: &Path, again: &str) -> std::io::Result<()> {
    let target = jig_fs::canonicalize(target)?;
    jig_fs::os::link_folder(&target, link)?;
    let dir = home.join("links");
    std::fs::create_dir_all(&dir)?;
    let name = jig_types::Hash::of(link.as_os_str().as_encoded_bytes()).to_hex();
    let record = json!({"link": link, "target": target, "again": again});
    std::fs::write(dir.join(name), record.to_string())
}

/// Takes away the links that lead to the released folder `id` of the clone at `home`; returns the
/// ones removed.
pub fn drop_to(home: &Path, id: &str) -> Vec<PathBuf> {
    let mut gone = Vec::new();
    let released = |r: &Record| r.target.file_name().is_some_and(|n| n == id);
    for r in records(home).into_iter().filter(released) {
        if ours(&r) && jig_fs::os::unlink_folder(&r.link).is_ok() {
            gone.push(r.link.clone());
        }
        let _ = std::fs::remove_file(&r.file);
    }
    gone
}

/// A word of a shell line.
pub(crate) fn quoted(path: &Path) -> String {
    let text = crate::term::line(&path.to_string_lossy());
    let plain = text
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+@".contains(c));
    if plain {
        text
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// What to say of a link whose folder is gone, when the person stands in it (`at`, as their shell
/// names where they are) or, with `beside`, when it is in that directory.
pub fn broken(base: &Path, at: Option<&Path>, beside: Option<&Path>) -> Option<String> {
    let clones = std::fs::read_dir(base.join("remotes"));
    let clones = clones.into_iter().flatten().flatten().map(|c| c.path());
    let mut all = std::iter::once(base.to_path_buf())
        .chain(clones)
        .flat_map(|home| records(&home));
    let r = all.find(|r| {
        (at.is_some_and(|at| at.starts_with(&r.link))
            || beside.is_some_and(|d| r.link.parent() == Some(d)))
            && ours(r)
            && !r.target.join(".jig").join("folder.json").is_file()
    })?;
    let (parent, name) = (r.link.parent()?, Path::new(r.link.file_name()?));
    let word = msg!(es: "Enlace roto", en: "Broken link").get();
    let said = style::head(
        style::bad(word),
        &tr!(
            es: "{}: la carpeta de jig a la que apunta ({}) ya no existe", en: "{}: the jig folder it points to ({}) no longer exists",
            quoted(&r.link),
            quoted(&r.target),
        ),
    ) + &style::next(&format!(
        "cd {} && rm {} && {}",
        quoted(parent),
        quoted(name),
        crate::term::line(&r.again),
    ));
    Some(said.trim_end().to_string())
}
