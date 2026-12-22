//! Narrowing the suspects before a search (contract F7 §5): which candidates the failure points to by
//! file and line, which touched what the failing package depends on, and how independent failures
//! split into groups with disjoint suspects.

use std::collections::BTreeSet;

/// The candidate paths a failure location may be about: a path that is the location's file, ends with it
/// (the location is relative to a package or to the project) or is its tail (an absolute path in a
/// trace). A bare file name is disambiguated by the package it was reported in: the directory's last
/// component must be the package's last component. `None` when no path or more than one matches.
pub fn resolve_file(file: &str, package: &str, paths: &[&str]) -> Option<String> {
    let file = file.trim_start_matches("./");
    let hits: Vec<&&str> = paths
        .iter()
        .filter(|p| {
            **p == file
                || file.ends_with(&format!("/{p}"))
                || (file.contains('/') && p.ends_with(&format!("/{file}")))
                || (!file.contains('/') && p.rsplit('/').next() == Some(file))
        })
        .collect();
    let mut distinct: Vec<&str> = hits.iter().map(|p| **p).collect();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() > 1 && !package.is_empty() {
        let tail = package.rsplit(['/', ':']).next().unwrap_or("");
        distinct.retain(|p| {
            let dir = p.rsplit_once('/').map_or("", |(d, _)| d);
            dir.rsplit('/').next() == Some(tail)
        });
    }
    (distinct.len() == 1).then(|| distinct[0].to_string())
}

/// The candidates (1-based) that changed a path under one of `dirs` (a directory prefix: `a/b` holds
/// `a/b/x.go` and `a/b/c/y.go`).
pub fn files_touching(candidates: &[Vec<String>], dirs: &[String]) -> BTreeSet<usize> {
    let dirs: Vec<String> = dirs
        .iter()
        .map(|d| {
            d.trim()
                .trim_start_matches("./")
                .trim_end_matches('/')
                .to_string()
        })
        .filter(|d| !d.is_empty() && d != ".")
        .collect();
    candidates
        .iter()
        .enumerate()
        .filter(|(_, paths)| {
            paths.iter().any(|p| {
                dirs.iter()
                    .any(|d| p == d || p.starts_with(&format!("{d}/")))
            })
        })
        .map(|(i, _)| i + 1)
        .collect()
}

/// For each of `files` (as an output names them, maybe absolute), the last candidate that touched it.
/// `candidates` are `(change number, paths it changed)`. A file no candidate names, or names
/// ambiguously, adds nothing.
pub fn last_touching(candidates: &[(u64, Vec<String>)], files: &[String]) -> BTreeSet<u64> {
    let all: Vec<&str> = candidates
        .iter()
        .flat_map(|(_, paths)| paths.iter().map(String::as_str))
        .collect();
    files
        .iter()
        .filter_map(|file| resolve_file(file, "", &all))
        .filter_map(|path| {
            candidates
                .iter()
                .filter(|(_, paths)| paths.contains(&path))
                .map(|(tx, _)| *tx)
                .max()
        })
        .collect()
}

/// How the candidates are laid out for a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The candidates (1-based, trunk numbering) in search order: the unlikely ones first, then the
    /// ones that touched what the failure depends on, then the ones the failure points to by line.
    pub order: Vec<usize>,
    /// Prefix lengths (positions in `order`) at the boundaries of the groups, most likely group first.
    pub probes: Vec<usize>,
    /// How many candidates each group holds: `(rest, deps, lines)`.
    pub sizes: (usize, usize, usize),
}

/// Lays out `1..=n` as `rest, deps-only, lines` (each ascending). `lines` and `deps` are 1-based
/// candidate sets; a candidate in both belongs to `lines`.
pub fn layout(n: usize, lines: &BTreeSet<usize>, deps: &BTreeSet<usize>) -> Layout {
    let lines: BTreeSet<usize> = lines
        .iter()
        .copied()
        .filter(|c| (1..=n).contains(c))
        .collect();
    let deps_only: Vec<usize> = deps
        .iter()
        .copied()
        .filter(|c| (1..=n).contains(c) && !lines.contains(c))
        .collect();
    let rest: Vec<usize> = (1..=n)
        .filter(|c| !lines.contains(c) && !deps_only.contains(c))
        .collect();
    let sizes = (rest.len(), deps_only.len(), lines.len());
    let mut probes = Vec::new();
    if !lines.is_empty() {
        probes.push(n - lines.len());
    }
    if !deps_only.is_empty() {
        probes.push(rest.len());
    }
    probes.retain(|p| *p > 0 && *p < n);
    let order = rest.into_iter().chain(deps_only).chain(lines).collect();
    Layout {
        order,
        probes,
        sizes,
    }
}

/// Splits failures into groups that can be investigated on their own: two failures share a group when
/// their suspect sets overlap, and a failure with no known suspects (`None`) overlaps everything.
/// Returns, for each group, the indices of its failures (ascending), groups ordered by their first
/// failure.
pub fn split_groups(suspects: &[Option<BTreeSet<usize>>]) -> Vec<Vec<usize>> {
    let n = suspects.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..n {
        for j in i + 1..n {
            let overlap = match (&suspects[i], &suspects[j]) {
                (Some(a), Some(b)) => a.iter().any(|x| b.contains(x)),
                _ => true,
            };
            if overlap {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                if a != b {
                    parent[b.max(a)] = a.min(b);
                }
            }
        }
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        match roots.iter().position(|x| *x == r) {
            Some(g) => groups[g].push(i),
            None => {
                roots.push(r);
                groups.push(vec![i]);
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[usize]) -> BTreeSet<usize> {
        items.iter().copied().collect()
    }

    #[test]
    fn a_location_resolves_to_the_one_changed_file_it_names() {
        let paths = [
            "backend/internal/vin/vin.go",
            "backend/internal/bids/vin.go",
            "web/a.ts",
        ];
        // Absolute path from a trace.
        assert_eq!(
            resolve_file("/w/.verify/backend/internal/vin/vin.go", "", &paths).as_deref(),
            Some("backend/internal/vin/vin.go")
        );
        // A bare name that two changed files share needs the package.
        assert_eq!(resolve_file("vin.go", "", &paths), None);
        assert_eq!(
            resolve_file("vin.go", "github.com/x/example/internal/bids", &paths).as_deref(),
            Some("backend/internal/bids/vin.go")
        );
        assert_eq!(
            resolve_file("./web/a.ts", "", &paths).as_deref(),
            Some("web/a.ts")
        );
        assert_eq!(resolve_file("nothing.go", "", &paths), None);
    }

    #[test]
    fn a_format_failure_points_to_the_last_change_of_each_file() {
        let c = vec![
            (139, vec!["src/config.rs".to_string()]),
            (
                140,
                vec!["src/scope.rs".to_string(), "tests/v.rs".to_string()],
            ),
            (141, vec!["tests/v.rs".to_string()]),
        ];
        let files = |f: &[&str]| f.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            last_touching(&c, &files(&["/w/.verify/src/scope.rs"])),
            BTreeSet::from([140])
        );
        assert_eq!(
            last_touching(&c, &files(&["/w/tests/v.rs", "/w/src/scope.rs"])),
            BTreeSet::from([140, 141])
        );
        assert!(last_touching(&c, &files(&["/w/src/other.rs"])).is_empty());
    }

    #[test]
    fn files_touching_matches_directory_prefixes_only() {
        let c = vec![
            vec!["backend/internal/ids/ids.go".to_string()],
            vec!["backend/internal/idsx/x.go".to_string()],
            vec!["docs/a.md".to_string()],
        ];
        assert_eq!(
            files_touching(&c, &["backend/internal/ids".into()]),
            set(&[1])
        );
        assert_eq!(
            files_touching(&c, &["./docs/".into(), ".".into()]),
            set(&[3])
        );
        assert!(files_touching(&c, &[]).is_empty());
    }

    #[test]
    fn the_layout_puts_the_likely_candidates_last_and_probes_the_boundaries() {
        let l = layout(10, &set(&[7]), &set(&[3, 4, 7]));
        assert_eq!(l.order, vec![1, 2, 5, 6, 8, 9, 10, 3, 4, 7]);
        assert_eq!(l.sizes, (7, 2, 1));
        assert_eq!(l.probes, vec![9, 7]);
        let none = layout(5, &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(none.order, vec![1, 2, 3, 4, 5]);
        assert!(none.probes.is_empty());
        // Everything is a line hit: no boundary to probe.
        assert!(layout(2, &set(&[1, 2]), &BTreeSet::new()).probes.is_empty());
    }

    #[test]
    fn failures_with_overlapping_or_unknown_suspects_share_a_group() {
        let g = split_groups(&[
            Some(set(&[1, 2])),
            Some(set(&[5])),
            Some(set(&[2, 3])),
            Some(set(&[9])),
        ]);
        assert_eq!(g, vec![vec![0, 2], vec![1], vec![3]]);
        let g = split_groups(&[Some(set(&[1])), None, Some(set(&[8]))]);
        assert_eq!(g, vec![vec![0, 1, 2]], "an unknown failure may be anyone's");
        assert!(split_groups(&[]).is_empty());
    }
}
