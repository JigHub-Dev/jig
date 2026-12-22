//! `sequence` rule: numbered files such as migrations (contract F2 §A.3.3).

use std::collections::{BTreeMap, BTreeSet};

use jig_types::{Entry, Manifest, RelPath};

use crate::glob::Glob;

/// What to do when two different migrations end up with the same number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDuplicate {
    /// Rename the folder's migration to the next free number.
    Renumber,
    /// Report a conflict on the folder's paths.
    Reject,
    /// Do nothing.
    Allow,
}

/// A declared set of numbered files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceRule {
    /// Which paths belong to the set.
    pub globs: Vec<Glob>,
    /// How duplicates are handled.
    pub on_duplicate: OnDuplicate,
}

/// A path the server renamed to give its migration a free number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renumbered {
    /// The folder's original path.
    pub from: RelPath,
    /// The path after renumbering.
    pub to: RelPath,
}

/// Result of [`apply`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SequenceOutcome {
    /// Renames done in the merged tree.
    pub renumbered: Vec<Renumbered>,
    /// Paths of the folder whose number is taken (`on_duplicate = "reject"`).
    pub rejected: Vec<RelPath>,
}

/// A numbered file name split into its parts.
struct Parts<'a> {
    dir: &'a str,
    number: &'a str,
    rest: &'a str,
}

impl Parts<'_> {
    /// The migration's name without number or extensions: `_add_users` for `0042_add_users.up.sql`.
    fn stem(&self) -> &str {
        self.rest.split('.').next().unwrap_or("")
    }
}

fn split(path: &str) -> Option<Parts<'_>> {
    let (dir, name) = match path.rfind('/') {
        Some(i) => (&path[..i + 1], &path[i + 1..]),
        None => ("", path),
    };
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0).then(|| Parts {
        dir,
        number: &name[..digits],
        rest: &name[digits..],
    })
}

fn rule_of(rules: &[SequenceRule], path: &str) -> Option<usize> {
    split(path)?;
    rules
        .iter()
        .position(|r| r.globs.iter().any(|g| g.matches(path)))
}

type Key = (String, String, String);

fn key_of(parts: &Parts<'_>) -> Key {
    (
        parts.dir.to_string(),
        parts.number.to_string(),
        parts.stem().to_string(),
    )
}

/// A migration the folder added (all its files: `.up` and `.down` are one).
struct Group {
    number: String,
    paths: Vec<RelPath>,
    duplicated: bool,
}

/// Renumbers the folder's new migrations of one directory so the trunk's keep their numbers and
/// the folder's go after them with the order they had (review RA1): every new migration whose
/// number is at or above the lowest clashing one moves, to consecutive numbers starting past
/// everything else in the merged tree. A migration that depends on an earlier one of the folder
/// (`0043_b` after `0042_a`) therefore still runs after it, and two migrations that shared a number
/// keep sharing one. Migrations below the first clash keep their number.
fn renumber_dir(
    rules: &[SequenceRule],
    rule: usize,
    dir: &str,
    groups: Vec<Group>,
    merged: &mut BTreeMap<RelPath, Entry>,
    out: &mut SequenceOutcome,
) {
    let value = |g: &Group| g.number.parse::<u128>().ok();
    let lowest_clash = groups
        .iter()
        .filter(|g| g.duplicated)
        .map(value)
        .min()
        .flatten();
    let (shifted, _below): (Vec<Group>, Vec<Group>) = match lowest_clash {
        Some(lowest) => groups
            .into_iter()
            .partition(|g| value(g).is_some_and(|v| v >= lowest)),
        // A number too long to compare: do not guess, reject what clashes.
        None => {
            for g in groups.into_iter().filter(|g| g.duplicated) {
                out.rejected.extend(g.paths);
            }
            return;
        }
    };
    let moving: BTreeSet<&RelPath> = shifted.iter().flat_map(|g| g.paths.iter()).collect();
    let highest = merged
        .keys()
        .filter(|p| !moving.contains(p))
        .filter(|p| rule_of(rules, p.as_str()) == Some(rule))
        .filter_map(|p| split(p.as_str()))
        .filter(|parts| parts.dir == dir)
        .filter_map(|parts| parts.number.parse::<u128>().ok())
        .max()
        .unwrap_or(0);
    let mut numbers: Vec<u128> = shifted.iter().filter_map(value).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let mut renamed: Vec<(RelPath, RelPath)> = Vec::new();
    let mut ok = true;
    for g in &shifted {
        let Some(v) = value(g) else { continue };
        let rank = numbers.binary_search(&v).unwrap_or(0) as u128;
        let width = g.number.len();
        let new_number = format!("{:0width$}", highest + 1 + rank);
        for p in &g.paths {
            let to = split(p.as_str())
                .map(|parts| format!("{}{}{}", parts.dir, new_number, parts.rest))
                .and_then(|to| RelPath::new(&to).ok());
            match to {
                Some(to) if !merged.contains_key(&to) => renamed.push((p.clone(), to)),
                _ => ok = false,
            }
        }
    }
    if !ok {
        for g in shifted {
            out.rejected.extend(g.paths);
        }
        return;
    }
    for (from, to) in renamed {
        if let Some(entry) = merged.remove(&from) {
            merged.insert(to.clone(), entry);
        }
        out.renumbered.push(Renumbered { from, to });
    }
}

/// Resolves duplicate numbers in `merged` (contract F2 §A.3.3).
pub fn apply(
    rules: &[SequenceRule],
    base: &Manifest,
    mine: &Manifest,
    theirs: &Manifest,
    merged: &mut BTreeMap<RelPath, Entry>,
) -> SequenceOutcome {
    let mut out = SequenceOutcome::default();
    if rules.is_empty() {
        return out;
    }
    // Migrations the folder added and migrations the trunk added, per rule.
    let mut mine_groups: BTreeMap<(usize, Key), Vec<RelPath>> = BTreeMap::new();
    let mut theirs_keys: BTreeSet<(usize, Key)> = BTreeSet::new();
    for (path, entry) in &mine.entries {
        if base.get(path).is_some() || theirs.get(path).is_some() {
            continue;
        }
        if merged.get(path) != Some(entry) {
            continue;
        }
        if let (Some(rule), Some(parts)) = (rule_of(rules, path.as_str()), split(path.as_str())) {
            mine_groups
                .entry((rule, key_of(&parts)))
                .or_default()
                .push(path.clone());
        }
    }
    if mine_groups.is_empty() {
        return out;
    }
    for path in theirs.entries.keys() {
        if base.get(path).is_some() {
            continue;
        }
        if let (Some(rule), Some(parts)) = (rule_of(rules, path.as_str()), split(path.as_str())) {
            theirs_keys.insert((rule, key_of(&parts)));
        }
    }
    // The folder's new migrations of each (rule, directory), in the order they had.
    let mut by_dir: BTreeMap<(usize, String), Vec<Group>> = BTreeMap::new();
    for ((rule, (dir, number, stem)), paths) in mine_groups {
        let duplicated = theirs_keys
            .range((rule, (dir.clone(), number.clone(), String::new()))..)
            .take_while(|(r, (d, n, _))| *r == rule && *d == dir && *n == number)
            .any(|(_, (_, _, other))| *other != stem);
        by_dir.entry((rule, dir)).or_default().push(Group {
            number,
            paths,
            duplicated,
        });
    }
    for ((rule, dir), groups) in by_dir {
        if !groups.iter().any(|g| g.duplicated) {
            continue;
        }
        match rules[rule].on_duplicate {
            OnDuplicate::Allow => {}
            OnDuplicate::Reject => {
                for g in groups.into_iter().filter(|g| g.duplicated) {
                    out.rejected.extend(g.paths);
                }
            }
            OnDuplicate::Renumber => {
                renumber_dir(rules, rule, &dir, groups, merged, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_types::{EntryKind, Hash};

    fn entry(n: u8) -> Entry {
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: Hash([n; 32]),
            size: 1,
        }
    }

    fn man(paths: &[(&str, u8)]) -> Manifest {
        let mut m = Manifest::new();
        for (p, n) in paths {
            m.entries.insert(RelPath::new(p).unwrap(), entry(*n));
        }
        m
    }

    fn rules(on: OnDuplicate) -> Vec<SequenceRule> {
        vec![SequenceRule {
            globs: vec![Glob::new("db/*.sql").unwrap()],
            on_duplicate: on,
        }]
    }

    fn merged_of(mine: &Manifest, theirs: &Manifest, base: &Manifest) -> BTreeMap<RelPath, Entry> {
        let mut out = mine.entries.clone();
        for (p, e) in &theirs.entries {
            if base.get(p).is_none() {
                out.insert(p.clone(), *e);
            }
        }
        out
    }

    #[test]
    fn duplicate_number_renumbers_the_folders_migration() {
        let base = man(&[("db/0041_a.sql", 1)]);
        let mine = man(&[("db/0041_a.sql", 1), ("db/0042_mine.sql", 2)]);
        let theirs = man(&[("db/0041_a.sql", 1), ("db/0042_theirs.sql", 3)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        let out = apply(
            &rules(OnDuplicate::Renumber),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert_eq!(out.renumbered.len(), 1);
        assert_eq!(out.renumbered[0].from.as_str(), "db/0042_mine.sql");
        assert_eq!(out.renumbered[0].to.as_str(), "db/0043_mine.sql");
        assert!(merged.contains_key(&RelPath::new("db/0043_mine.sql").unwrap()));
        assert!(!merged.contains_key(&RelPath::new("db/0042_mine.sql").unwrap()));
        assert!(merged.contains_key(&RelPath::new("db/0042_theirs.sql").unwrap()));
    }

    #[test]
    fn up_and_down_files_are_one_migration() {
        let base = man(&[]);
        let mine = man(&[("db/0001_x.up.sql", 1), ("db/0001_x.down.sql", 2)]);
        let theirs = man(&[("db/0001_y.up.sql", 3)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        let out = apply(
            &rules(OnDuplicate::Renumber),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert_eq!(out.renumbered.len(), 2);
        assert!(merged.contains_key(&RelPath::new("db/0002_x.up.sql").unwrap()));
        assert!(merged.contains_key(&RelPath::new("db/0002_x.down.sql").unwrap()));
    }

    #[test]
    fn distinct_numbers_and_same_migration_do_nothing() {
        let base = man(&[]);
        let mine = man(&[("db/0002_a.sql", 1)]);
        let theirs = man(&[("db/0003_b.sql", 2)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        let out = apply(
            &rules(OnDuplicate::Renumber),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert!(out.renumbered.is_empty() && out.rejected.is_empty());
        // Same stem and number under the up/down naming is the same migration.
        let mine = man(&[("db/0005_a.up.sql", 1)]);
        let theirs = man(&[("db/0005_a.down.sql", 2)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        let out = apply(
            &rules(OnDuplicate::Renumber),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert!(out.renumbered.is_empty());
    }

    fn names(merged: &BTreeMap<RelPath, Entry>) -> Vec<String> {
        merged.keys().map(|p| p.as_str().to_string()).collect()
    }

    #[test]
    fn several_new_migrations_keep_their_relative_order_after_the_trunks() {
        // Review RA1: 0042_a clashes, 0043_b (which depends on a) does not; both must move together.
        let base = man(&[("db/0041_a.sql", 1)]);
        let mine = man(&[
            ("db/0041_a.sql", 1),
            ("db/0042_a.sql", 2),
            ("db/0043_b.sql", 3),
        ]);
        let theirs = man(&[("db/0041_a.sql", 1), ("db/0042_x.sql", 4)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        let out = apply(
            &rules(OnDuplicate::Renumber),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert_eq!(
            names(&merged),
            [
                "db/0041_a.sql",
                "db/0042_x.sql",
                "db/0043_a.sql",
                "db/0044_b.sql"
            ]
        );
        assert_eq!(out.renumbered.len(), 2);
        assert_eq!(merged[&RelPath::new("db/0043_a.sql").unwrap()], entry(2));
        assert_eq!(merged[&RelPath::new("db/0044_b.sql").unwrap()], entry(3));
    }

    #[test]
    fn migrations_below_the_first_clash_stay_and_equal_numbers_stay_equal() {
        let base = man(&[("db/0041_a.sql", 1)]);
        let mine = man(&[
            ("db/0041_a.sql", 1),
            ("db/0042_a.sql", 2),
            ("db/0043_b.sql", 3),
            ("db/0043_c.sql", 4),
        ]);
        let theirs = man(&[("db/0041_a.sql", 1), ("db/0043_x.sql", 5)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        apply(
            &rules(OnDuplicate::Renumber),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert_eq!(
            names(&merged),
            [
                "db/0041_a.sql",
                "db/0042_a.sql",
                "db/0043_x.sql",
                "db/0044_b.sql",
                "db/0044_c.sql"
            ]
        );
    }

    #[test]
    fn reject_and_allow() {
        let base = man(&[]);
        let mine = man(&[("db/0001_a.sql", 1)]);
        let theirs = man(&[("db/0001_b.sql", 2)]);
        let mut merged = merged_of(&mine, &theirs, &base);
        let out = apply(
            &rules(OnDuplicate::Reject),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert_eq!(out.rejected.len(), 1);
        assert_eq!(merged.len(), 2);
        let out = apply(
            &rules(OnDuplicate::Allow),
            &base,
            &mine,
            &theirs,
            &mut merged,
        );
        assert!(out.rejected.is_empty() && out.renumbered.is_empty());
    }
}
