//! The one case `apply` cannot do on a disk that folds names: a directory of the folder's base that
//! the trunk now spells another way (`Dir` to `dir`) is the same directory on that disk, so it is
//! renamed. Only there: where names are kept apart, the two are a delete and an add. Nothing that
//! is not in the base is ever moved or removed (but Finder's `.DS_Store`, and in a folder that is nobody's
//! work, what [`Discard`] says); in doubt, a conflict.

// lang:file

use jig_types::tr;
use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use jig_types::{
    EntryKind, ErrorCode, Hash, JigError, Manifest, RelPath, Result, is_git_dir_name,
    is_jig_dir_name, name_key,
};
use unicode_normalization::UnicodeNormalization;

/// What may be removed, of what the base does not hold, from a directory that changes spelling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Discard {
    /// Nothing: a person's folder.
    #[default]
    Nothing,
    /// What the folder's ignore rules ignore: a folder where the server replays commits.
    Ignored,
    /// Everything: a folder that holds nobody's work (checks, verification, one being reassigned).
    All,
}

/// The names being changed, as sets of relative paths.
#[derive(Debug, Clone, Default)]
pub struct Respelling {
    /// Directories the folder's base holds.
    pub held_dirs: HashSet<String>,
    /// Files the folder's base holds.
    pub held_files: HashSet<String>,
    /// Directories the trunk has.
    pub wanted: HashSet<String>,
    /// What may go of what is not held.
    pub discard: Discard,
    /// Where each rename is written down while it is made, for [`finish_renames`].
    pub record: Option<PathBuf>,
}

/// Every directory of `manifest`: the parents of its paths and its empty directories.
fn dirs(manifest: &Manifest) -> HashSet<String> {
    let mut out = HashSet::new();
    for (path, entry) in &manifest.entries {
        let s = path.as_str();
        out.extend(s.match_indices('/').map(|(i, _)| s[..i].to_string()));
        if entry.kind == EntryKind::Dir {
            out.insert(s.to_string());
        }
    }
    out
}

impl Respelling {
    /// What is held under `from` is now under `to`.
    fn moved(&mut self, from: &str, to: &str) {
        for set in [&mut self.held_dirs, &mut self.held_files] {
            *set = set
                .iter()
                .map(|p| match p.strip_prefix(from) {
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{to}{rest}"),
                    _ => p.clone(),
                })
                .collect();
        }
    }

    /// From the folder's `base` to the tree `to` it is to hold.
    pub fn between(base: &Manifest, to: &Manifest) -> Respelling {
        Respelling {
            held_dirs: dirs(base),
            held_files: base
                .entries
                .keys()
                .map(|p| p.as_str().to_string())
                .collect(),
            wanted: dirs(to),
            discard: Discard::Nothing,
            record: None,
        }
    }
}

/// The name a directory has between the two steps of its rename: short, and the same for every
/// spelling of its name, so that whoever finds it can finish the rename or take it back.
fn temporary(name: &str) -> String {
    let hash = blake3::hash(name_key(name).as_bytes()).to_hex();
    format!(".jr-{}", &hash[..16])
}

/// A single name that a rename may be asked to make: nothing that leaves the folder or is reserved.
fn plain(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains('/')
        && !is_git_dir_name(name)
        && !is_jig_dir_name(name)
}

/// Before a folder is looked at: ends the rename that `record` says this machine left half done, so
/// that no file reads as deleted. It goes to the spelling `base` holds. Nothing is taken for a
/// leftover by its name alone. In a folder that is nobody's work (`discard`) what cannot be put
/// back without choosing is chosen, keeping the base's version.
pub fn finish_renames(root: &Path, record: &Path, base: &Manifest, discard: bool) -> Result<()> {
    let Ok(bytes) = std::fs::read(record) else {
        return Ok(());
    };
    if let Ok([parent, old, new]) = serde_json::from_slice::<[String; 3]>(&bytes)
        && (parent.is_empty() || parent.split('/').all(plain))
        && plain(&old)
        && plain(&new)
        && name_key(&old) == name_key(&new)
        && real_dirs(root, &parent)
    {
        let at = root.join(&parent);
        let tmp = at.join(temporary(&new));
        let cut = std::fs::symlink_metadata(&tmp).is_ok_and(|m| m.is_dir());
        let join = |n: &str| match parent.is_empty() {
            true => n.to_string(),
            false => format!("{parent}/{n}"),
        };
        // By folded name: a parent may already have its new spelling while the base has the old.
        let wanted = name_key(&join(&new));
        match dirs(base).into_iter().find(|d| name_key(d) == wanted) {
            Some(dir) => {
                if cut {
                    let name = dir.rsplit('/').next().unwrap_or(&dir);
                    let auto = discard.then(|| (base, dir.clone()));
                    finish(&tmp, &at.join(name), name, auto)?;
                }
                spell_as(root, &dir)?;
            }
            // The base of a server's folder may be behind: what was renamed goes back.
            None if cut && discard => {
                let auto = Some((base, join(&old)));
                finish(&tmp, &at.join(&old), &old, auto)?;
            }
            None if cut => return Ok(()),
            None => {}
        }
    }
    Ok(std::fs::remove_file(record)?)
}

/// Gives each directory on the way to `dir` the spelling `dir` has, where the disk has another, so
/// that nothing under a parent renamed before the cut reads as deleted.
fn spell_as(root: &Path, dir: &str) -> Result<()> {
    let mut at = root.to_path_buf();
    for part in dir.split('/') {
        let entries = listed(&at)?;
        if !entries.iter().any(|n| n.nfc().eq(part.nfc())) {
            let key = name_key(part);
            let other = entries.iter().find(|n| {
                name_key(n) == key
                    && std::fs::symlink_metadata(at.join(n)).is_ok_and(|m| m.is_dir())
            });
            if let Some(other) = other {
                std::fs::rename(at.join(other), at.join(part))?;
            }
        }
        at.push(part);
        if !std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
            break;
        }
    }
    Ok(())
}

/// Writes down, outside the folder, the rename about to be made.
fn note(record: &Path, parts: [&str; 3]) -> Result<()> {
    use std::io::Write as _;
    let next = record.with_extension("rename-new");
    let mut file = std::fs::File::create(&next)?;
    file.write_all(&serde_json::to_vec(&parts).map_err(io::Error::from)?)?;
    file.sync_all()?;
    std::fs::rename(next, record)?;
    // The name too, or a power cut could keep the folder's rename and lose this.
    if let Some(dir) = record.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Renames under `root`, which the disk folds, each directory of the base whose spelling the trunk
/// changed. With `dry` nothing is touched: it only says whether it can be done, which is asked
/// before anything records that it is to be done. Without it the same is asked first, so that a
/// conflict in one directory leaves the others untouched.
pub fn respell(root: &Path, names: Respelling, dry: bool) -> Result<()> {
    if !dry {
        pass(root, names.clone(), true)?;
        pass(root, names, false)?;
        return Ok(());
    }
    pass(root, names, true)
}

fn pass(root: &Path, mut names: Respelling, dry: bool) -> Result<()> {
    let new: BTreeSet<String> = names.wanted.difference(&names.held_dirs).cloned().collect();
    let mut renamed: Vec<String> = Vec::new();
    // Parents sort before what is inside them.
    for dir in &new {
        // What is inside a directory that was looked through is covered by that look.
        if dry && renamed.iter().any(|r| dir.starts_with(&format!("{r}/"))) {
            continue;
        }
        let (parent, name) = dir.rsplit_once('/').unwrap_or(("", dir));
        if !real_dirs(root, parent) {
            continue;
        }
        let at = root.join(parent);
        let entries = listed(&at)?;
        if entries.iter().any(|n| n.nfc().eq(name.nfc())) {
            // The disk has the new spelling already (a rename that was cut): the base moves too.
            let key = name_key(dir);
            let was = names
                .held_dirs
                .iter()
                .find(|d| *d != dir && !names.wanted.contains(*d) && name_key(d) == key)
                .cloned();
            if let Some(was) = was {
                names.moved(&was, dir);
            }
            continue;
        }
        let key = name_key(name);
        // In NFC, like the names of a tree: the disk may list another form.
        let join = |n: &str| {
            let n: String = n.nfc().collect();
            if parent.is_empty() {
                n
            } else {
                format!("{parent}/{n}")
            }
        };
        let Some(old) = entries.iter().find(|n| {
            name_key(n) == key && !names.wanted.contains(&join(n)) && real_dirs(root, &join(n))
        }) else {
            continue;
        };
        let old_path = join(old);
        if names.discard != Discard::All {
            let mut own = Vec::new();
            not_held(root, &old_path, &names.held_files, &mut own)?;
            if names.discard == Discard::Ignored {
                let paths: Vec<RelPath> = own.iter().filter_map(|p| RelPath::new(p).ok()).collect();
                for ignored in crate::ignored_among(root, &paths)? {
                    own.retain(|p| p != ignored.as_str());
                    if !dry {
                        std::fs::remove_file(root.join(ignored.as_str()))?;
                    }
                }
            }
            if !own.is_empty() {
                own.truncate(5);
                return Err(in_the_way(&old_path, dir, &own));
            }
        }
        renamed.push(dir.clone());
        if names.held_dirs.contains(&old_path) {
            if !dry && names.discard == Discard::All {
                remove_not_held(root, &old_path, &names.held_files)?;
            }
            let tmp = at.join(temporary(name));
            if std::fs::symlink_metadata(&tmp).is_ok() {
                if names.discard != Discard::All {
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        tr!(es: "{} no lo dejó jig y ocupa el nombre que necesita para renombrar {old_path}/: muévelo fuera o bórralo y repite", en: "jig did not leave {} there and it takes the name jig needs to rename {old_path}/: move it away or delete it and try again",
                            tmp.display()
                        ),
                    ).server_path(&tmp));
                }
                if !dry {
                    std::fs::remove_dir_all(&tmp)?;
                }
            }
            if !dry {
                if let Some(record) = &names.record {
                    let was: String = old.nfc().collect();
                    note(record, [parent, &was, name])?;
                }
                std::fs::rename(at.join(old), &tmp)?;
                std::fs::rename(&tmp, at.join(name))?;
                if let Some(record) = &names.record {
                    std::fs::remove_file(record)?;
                }
            }
            names.moved(&old_path, dir);
        } else if !dry {
            // Not the base's and nothing of anybody's in it: an empty shell in the way.
            std::fs::remove_dir_all(at.join(old))?;
        }
    }
    Ok(())
}

fn listed(dir: &Path) -> io::Result<Vec<String>> {
    Ok(std::fs::read_dir(dir)?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect())
}

/// Removes the files under `rel` that are not in `held`, and the directories that leaves empty.
fn remove_not_held(root: &Path, rel: &str, held: &HashSet<String>) -> io::Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let path = format!("{rel}/{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            remove_not_held(root, &path, held)?;
            // Fails, rightly, while something held is inside.
            let _ = std::fs::remove_dir(entry.path());
        } else if !held.contains(&path.nfc().collect::<String>()) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The files under `rel` that are not in `held`.
fn not_held(
    root: &Path,
    rel: &str,
    held: &HashSet<String>,
    out: &mut Vec<String>,
) -> io::Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{rel}/{name}");
        if entry.file_type()?.is_dir() {
            not_held(root, &path, held, out)?;
        } else if name != ".DS_Store" && !held.contains(&path.nfc().collect::<String>()) {
            out.push(path);
        }
    }
    Ok(())
}

fn in_the_way(old: &str, new: &str, files: &[String]) -> JigError {
    JigError::new(
        ErrorCode::Conflict,
        tr!(es: "el tronco tiene {new}/ y esta carpeta {old}/, que en este disco son el mismo directorio, con archivos tuyos que no son del tronco ({}): muévelos fuera o bórralos y vuelve a hacer jig sync. No se ha tocado nada", en: "the trunk has {new}/ and this folder has {old}/, which are the same directory on this disk, with files of yours that are not in the trunk ({}): move them away or delete them and run jig sync again. Nothing was touched",
            files.join(", ")
        ),
    )
    .with_details(serde_json::json!({"reason": "respelled_directory", "directory": old, "trunk": new, "files": files}))
}

/// Ends a rename that was cut: `tmp` becomes `target`, or, if something took that name meanwhile,
/// its content goes into it. A file on both sides is a conflict and both stay, unless `auto` (the
/// base, and the path the content had) says to choose: the base's version, or else what is there.
fn finish(tmp: &Path, target: &Path, shown: &str, auto: Option<(&Manifest, String)>) -> Result<()> {
    let Ok(there) = std::fs::symlink_metadata(target) else {
        return Ok(std::fs::rename(tmp, target)?);
    };
    // Never through a link that took the name.
    if !there.is_dir() {
        if auto.is_none() {
            return Err(two_versions(shown, tmp, target));
        }
        std::fs::remove_file(target)?;
        return Ok(std::fs::rename(tmp, target)?);
    }
    for entry in std::fs::read_dir(tmp)? {
        let entry = entry?;
        let (from, to) = (entry.path(), target.join(entry.file_name()));
        let name = entry
            .file_name()
            .to_string_lossy()
            .nfc()
            .collect::<String>();
        let auto = auto.as_ref().map(|(b, at)| (*b, format!("{at}/{name}")));
        match std::fs::symlink_metadata(&to) {
            Err(_) => std::fs::rename(&from, &to)?,
            Ok(there) if there.is_dir() && entry.file_type()?.is_dir() => {
                finish(&from, &to, shown, auto)?;
            }
            Ok(_) if name == ".DS_Store" => std::fs::remove_file(&from)?,
            Ok(there) => match auto {
                None => return Err(two_versions(shown, &from, &to)),
                Some((base, path)) => {
                    let held = RelPath::new(&path).ok().and_then(|p| base.get(&p).copied());
                    if there.is_file()
                        && entry.file_type()?.is_file()
                        && held.is_some_and(|e| {
                            std::fs::read(&from).is_ok_and(|b| Hash::of(&b) == e.hash)
                        })
                    {
                        std::fs::rename(&from, &to)?;
                    } else if entry.file_type()?.is_dir() {
                        std::fs::remove_dir_all(&from)?;
                    } else {
                        std::fs::remove_file(&from)?;
                    }
                }
            },
        }
    }
    Ok(std::fs::remove_dir(tmp)?)
}

fn two_versions(shown: &str, a: &Path, b: &Path) -> JigError {
    JigError::new(
        ErrorCode::Conflict,
        tr!(es: "un renombrado de {shown}/ quedó a medias y hay dos versiones: {} y {}; deja una y repite", en: "a rename of {shown}/ was left halfway and there are two versions: {} and {}; keep one and try again",
            a.display(),
            b.display()
        ),
    ).server_path(a).server_path(b)
}

/// Whether `rel` and every directory on the way to it is a real directory (`""` is the root).
fn real_dirs(root: &Path, rel: &str) -> bool {
    let mut at = root.to_path_buf();
    rel.split('/').filter(|p| !p.is_empty()).all(|part| {
        at.push(part);
        std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir())
    })
}
