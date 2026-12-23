use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use jig_fs::{FileKind, clone_dir, clone_entry, lstat};
use jig_types::{ErrorCode, JigError, RelPath, Result, is_git_dir_name};

/// Creates `dest` as a copy-on-write clone of the folder `template`, leaving out the `exclude` paths.
///
/// On macOS directories are cloned with one `clonefile` call each; on Linux a clone is made file by file
/// (reflink where the filesystem allows it, a plain copy otherwise). Directories are cloned whole; only directories that contain an excluded
/// path are created and filled entry by entry, so nothing excluded is ever cloned and then removed.
/// A top-level `.jig` and any `.git` at any depth are never cloned (a pre-pass finds them, so the
/// directories that hold one are created entry by entry), and sockets, FIFOs and devices are skipped. `dest` must not
/// exist (`Conflict`); on failure the partial `dest` is removed. On macOS there is no copy fallback: both
/// paths must be on the same APFS volume, otherwise the call fails.
pub fn clone_tree(template: &Path, dest: &Path, exclude: &[RelPath]) -> Result<()> {
    let st = lstat(template)?;
    if st.kind != FileKind::Dir {
        return Err(JigError::invalid(format!(
            "template {} is not a directory",
            template.display()
        ))
        .server_path(template));
    }
    if std::fs::symlink_metadata(dest).is_ok() {
        return Err(JigError::new(
            ErrorCode::Conflict,
            format!("{} already exists", dest.display()),
        )
        .server_path(dest));
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir(dest).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            JigError::new(
                ErrorCode::Conflict,
                format!("{} already exists", dest.display()),
            )
            .server_path(dest)
        } else {
            e.into()
        }
    })?;
    let excluded: HashSet<&str> = exclude.iter().map(RelPath::as_str).collect();
    let mut ancestors: HashSet<String> = HashSet::new();
    for path in exclude {
        let mut dir = path.parent();
        while let Some(d) = dir {
            dir = d.parent();
            ancestors.insert(d.as_str().to_string());
        }
    }
    find_git_holders(template, "", &excluded, &mut ancestors)?;
    let plan = Plan {
        excluded,
        ancestors,
    };
    let result = std::fs::set_permissions(dest, std::fs::Permissions::from_mode(st.mode))
        .map_err(JigError::from)
        .and_then(|()| plan.clone_children(template, dest, ""));
    if result.is_err() {
        let _ = std::fs::remove_dir_all(dest);
    }
    result
}

/// Adds to `holders` every directory (as a path relative to the template) that contains a `.git`
/// entry at any depth, together with all its ancestors. Symbolic links are not followed; excluded
/// paths and `.git` itself are not entered.
fn find_git_holders(
    dir: &Path,
    prefix: &str,
    excluded: &HashSet<&str>,
    holders: &mut HashSet<String>,
) -> Result<bool> {
    let mut holds = false;
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_git_dir_name(name_str) {
            holds = true;
            continue;
        }
        if prefix.is_empty() && name_str == ".jig" {
            continue;
        }
        let rel = if prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{prefix}/{name_str}")
        };
        if excluded.contains(rel.as_str()) || !item.file_type()?.is_dir() {
            continue;
        }
        if find_git_holders(&item.path(), &rel, excluded, holders)? {
            holds = true;
        }
    }
    if holds && !prefix.is_empty() {
        holders.insert(prefix.to_string());
    }
    Ok(holds)
}

struct Plan<'a> {
    excluded: HashSet<&'a str>,
    ancestors: HashSet<String>,
}

impl Plan<'_> {
    fn clone_children(&self, src: &Path, dst: &Path, prefix: &str) -> Result<()> {
        for item in std::fs::read_dir(src)? {
            let item = item?;
            let name = item.file_name();
            let name_str = name.to_str();
            if (prefix.is_empty() && name_str == Some(".jig"))
                || name_str.is_some_and(is_git_dir_name)
            {
                continue;
            }
            let rel = name_str.map(|n| {
                if prefix.is_empty() {
                    n.to_string()
                } else {
                    format!("{prefix}/{n}")
                }
            });
            if rel.as_deref().is_some_and(|r| self.excluded.contains(r)) {
                continue;
            }
            let from = item.path();
            let to = dst.join(&name);
            let st = lstat(&from)?;
            match st.kind {
                FileKind::Dir if rel.as_deref().is_some_and(|r| self.ancestors.contains(r)) => {
                    std::fs::create_dir(&to)?;
                    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(st.mode))?;
                    self.clone_children(&from, &to, rel.as_deref().unwrap_or_default())?;
                }
                FileKind::Dir => {
                    clone_dir(&from, &to)?;
                }
                FileKind::File | FileKind::Symlink => {
                    clone_entry(&from, &to)?;
                }
                FileKind::Other => {}
            }
        }
        Ok(())
    }
}
