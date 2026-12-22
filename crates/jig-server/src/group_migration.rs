//! Once at startup: `server.json` of every project and `projects/.runners/allow.json` take the names
//! `group` and `group_generation` for what was `organization` and `org_generation`. Every file is
//! written atomically and only when it has an old key, so a pass cut short is finished by the next.
//! Where a file has both names the new one wins.

use std::path::Path;

use jig_fs::{WriteOptions, write_atomic};
use serde_json::{Map, Value};

use crate::util::Result;

const RENAMED: [(&str, &str); 2] = [
    ("organization", "group"),
    ("org_generation", "group_generation"),
];

/// What one pass changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Migrated {
    /// Projects whose `server.json` was rewritten.
    pub projects: usize,
    /// Entries of `allow.json` that were renamed.
    pub exceptions: usize,
    /// Files left as they are because they are not the JSON expected.
    pub unreadable: Vec<String>,
}

type Write<'a> = dyn FnMut(&Path, &[u8], WriteOptions) -> Result<()> + 'a;

/// Renames the old keys of `map`; whether there were any.
fn rename(map: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    for (old, new) in RENAMED {
        if let Some(value) = map.remove(old) {
            map.entry(new).or_insert(value);
            changed = true;
        }
    }
    changed
}

fn read(file: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A file that cannot be written stops the start: serving it with the old names would lose the group
/// at its next save.
pub(crate) fn migrate(home: &Path) -> Result<Migrated> {
    migrate_with(home, &mut |file, bytes, options| {
        write_atomic(file, bytes, options)?;
        Ok(())
    })
}

fn migrate_with(home: &Path, write: &mut Write<'_>) -> Result<Migrated> {
    let projects = home.join("projects");
    let mut done = Migrated::default();
    for name in jig_store::list_projects(home)? {
        let file = projects.join(&name).join("server.json");
        let Some(bytes) = read(&file)? else {
            continue;
        };
        let Ok(mut settings) = serde_json::from_slice::<Map<String, Value>>(&bytes) else {
            done.unreadable.push(format!("{name}/server.json"));
            continue;
        };
        if rename(&mut settings) {
            let options = WriteOptions {
                mode: 0o600,
                durable: true,
            };
            write(&file, &serde_json::to_vec_pretty(&settings)?, options)?;
            done.projects += 1;
        }
    }
    let file = projects.join(".runners/allow.json");
    if let Some(bytes) = read(&file)? {
        match serde_json::from_slice::<Vec<Map<String, Value>>>(&bytes) {
            Ok(mut list) => {
                for entry in &mut list {
                    done.exceptions += usize::from(rename(entry));
                }
                if done.exceptions > 0 {
                    let options = WriteOptions {
                        durable: true,
                        ..WriteOptions::default()
                    };
                    write(&file, &serde_json::to_vec(&list)?, options)?;
                }
            }
            Err(_) => done.unreadable.push(".runners/allow.json".into()),
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use jig_store::Store;
    use serde_json::json;

    use super::*;

    fn home(projects: &[(&str, Value)], allow: Value) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for (name, settings) in projects {
            Store::create(home.path(), name).unwrap();
            let file = home.path().join("projects").join(name).join("server.json");
            std::fs::write(file, settings.to_string()).unwrap();
        }
        let runners = home.path().join("projects/.runners");
        std::fs::create_dir_all(&runners).unwrap();
        std::fs::write(runners.join("allow.json"), allow.to_string()).unwrap();
        home
    }

    fn settings(home: &Path, name: &str) -> Value {
        let file = home.join("projects").join(name).join("server.json");
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }

    fn allow(home: &Path) -> Value {
        let file = home.join("projects/.runners/allow.json");
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }

    #[test]
    fn old_names_become_new_ones_and_the_rest_is_kept() {
        let old = json!({"owner": "ana", "organization": "i org:a", "org_generation": 2});
        let entry = json!([{"runner": "r", "organization": null, "org_generation": 1}]);
        let home = home(&[("a", old)], entry);
        let done = migrate(home.path()).unwrap();
        assert_eq!((done.projects, done.exceptions), (1, 1));
        assert_eq!(
            settings(home.path(), "a"),
            json!({"owner": "ana", "group": "i org:a", "group_generation": 2})
        );
        assert_eq!(
            allow(home.path()),
            json!([{"runner": "r", "group": null, "group_generation": 1}])
        );
        assert_eq!(migrate(home.path()).unwrap(), Migrated::default());
    }

    #[test]
    fn new_names_are_left_alone() {
        let new = json!({"group": "g", "group_generation": 1});
        let home = home(&[("a", new.clone())], json!([{"group": "g"}]));
        assert_eq!(migrate(home.path()).unwrap(), Migrated::default());
        assert_eq!(settings(home.path(), "a"), new);
    }

    #[test]
    fn with_both_names_the_new_one_wins() {
        let both = json!({"organization": "old", "group": "new",
            "org_generation": 7, "group_generation": 8});
        let home = home(&[("a", both.clone())], json!([both]));
        migrate(home.path()).unwrap();
        let new = json!({"group": "new", "group_generation": 8});
        assert_eq!(settings(home.path(), "a"), new);
        assert_eq!(allow(home.path()), json!([new]));
    }

    #[test]
    fn a_pass_cut_short_is_finished_by_the_next() {
        let old = json!({"organization": "g"});
        let home = home(
            &[("a", old.clone()), ("b", old)],
            json!([{"organization": "g"}]),
        );
        let mut writes = 0;
        let cut = migrate_with(home.path(), &mut |file, bytes, options| {
            writes += 1;
            if writes > 1 {
                return Err(crate::util::busy("corte"));
            }
            write_atomic(file, bytes, options)?;
            Ok(())
        });
        assert!(cut.is_err());
        assert_eq!(settings(home.path(), "a"), json!({"group": "g"}));
        assert_eq!(settings(home.path(), "b"), json!({"organization": "g"}));
        let done = migrate(home.path()).unwrap();
        assert_eq!((done.projects, done.exceptions), (1, 1));
        assert_eq!(settings(home.path(), "b"), json!({"group": "g"}));
    }
}
