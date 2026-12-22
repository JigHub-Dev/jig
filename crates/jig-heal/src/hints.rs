//! Reading a failure: the names of the tests that failed, and which change the output points to.

/// The most test names kept from one output.
const MAX_TESTS: usize = 20;
/// The longest summary line kept.
const SUMMARY_BYTES: usize = 240;

/// Weights of the kinds of key (a full path is the strongest sign, a whole crate or directory the weakest).
const W_PATH: usize = 3;
const W_MODULE: usize = 2;
const W_BROAD: usize = 1;

/// The names under which a changed path can show up in a test run's output, with their weights.
pub fn derive_keys(path: &str) -> Vec<(String, usize)> {
    let mut keys = vec![(path.to_string(), W_PATH)];
    let (stem, ext) = match path.rsplit_once('.') {
        Some((s, e)) if !e.contains('/') => (s, e),
        _ => (path, ""),
    };
    if !ext.is_empty() {
        keys.push((stem.to_string(), W_MODULE));
    }
    let parts: Vec<&str> = path.split('/').collect();
    if ext == "rs" {
        // crates/<crate>/src/<a>/<b>.rs -> <crate>::<a>::<b>; lib.rs, main.rs and mod.rs name their parent.
        if let Some(i) = parts.iter().position(|p| *p == "crates")
            && let (Some(name), Some(&"src")) = (parts.get(i + 1), parts.get(i + 2))
        {
            let krate = name.replace('-', "_");
            let mut module = vec![krate.clone()];
            for (j, part) in parts[i + 3..].iter().enumerate() {
                let last = i + 3 + j == parts.len() - 1;
                let seg = if last {
                    part.strip_suffix(".rs").unwrap_or(part)
                } else {
                    part
                };
                if last && matches!(seg, "lib" | "main" | "mod") {
                    continue;
                }
                module.push(seg.to_string());
            }
            let weight = if module.len() > 1 { W_MODULE } else { W_BROAD };
            keys.push((module.join("::"), weight));
        }
        // crates/<crate>/tests/<name>.rs prints as `tests/<name>.rs` in the run header.
        if let Some(i) = parts.iter().position(|p| *p == "tests")
            && i + 1 < parts.len()
        {
            keys.push((parts[i..].join("/"), W_MODULE));
        }
    } else if parts.len() > 1 {
        // Packages of other languages print their directory (Go: `module/internal/bids`).
        keys.push((format!("{}/", parts[..parts.len() - 1].join("/")), W_BROAD));
    }
    keys.sort();
    keys.dedup();
    keys
}

/// The names of the tests the output says failed (cargo, Go, pytest, jest), in order, without repeats.
pub fn failing_tests(output: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        let name = crate::clean_name(name.trim().trim_end_matches(':'));
        let name = name.as_str();
        if !name.is_empty() && names.len() < MAX_TESTS && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    };
    for line in output.lines() {
        let line = unprefixed(line.trim());
        if let Some(rest) = line.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            add(name);
        } else if let Some(rest) = line.strip_prefix("---- ")
            && let Some(name) = rest.strip_suffix(" stdout ----")
        {
            add(name);
        } else if let Some(rest) = line.strip_prefix("--- FAIL: ") {
            add(rest.split_whitespace().next().unwrap_or(""));
        } else if let Some(rest) = line.strip_prefix("FAILED ") {
            add(rest.split(" - ").next().unwrap_or(""));
        } else if let Some(rest) = line.strip_prefix("● ") {
            add(rest);
        }
    }
    names
}

/// Whether `line` is one a failing run prints where it reports a failure (a failed Go, cargo, pytest, jest or vitest
/// test, a failed package, a panic, a build error). Best effort and deliberately narrow: a line that only mentions
/// the word "error" (a passing test's stderr) is not one. The prefix `pnpm -r` puts before every line of a
/// workspace package (`web test: `) is ignored.
pub fn is_failure_line(line: &str) -> bool {
    let line = line.trim();
    failure_marker(line) || failure_marker(unprefixed(line))
}

fn failure_marker(t: &str) -> bool {
    t.starts_with("--- FAIL")
        || t == "FAIL"
        || t.starts_with("FAIL\t")
        || t.starts_with("FAIL ")
        || t.starts_with("FAILED ")
        || t.starts_with("panic:")
        || t.starts_with("fatal error:")
        || t.starts_with("● ")
        || t.starts_with("× ")
        || t.starts_with("error[")
        || t.starts_with("error: could not compile")
        || t.starts_with("error: test failed")
        || t.starts_with("test result: FAILED")
        || t.ends_with(" ... FAILED")
        || (t.starts_with("---- ") && t.ends_with(" stdout ----"))
        || (t.starts_with("./") && t.contains(".go:"))
}

/// `line` without the `<package> <script>: ` prefix `pnpm -r` puts on the output of each workspace package, when
/// what is left is a failure line; otherwise `line` as it is (so `--- FAIL: TestX` keeps its own colon).
fn unprefixed(line: &str) -> &str {
    let Some((prefix, rest)) = line.split_once(": ") else {
        return line;
    };
    let rest = rest.trim_start();
    let word = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '_' | '.' | '/' | '-'))
    };
    let looks_like_prefix = prefix.split(' ').count() <= 2 && prefix.split(' ').all(word);
    if looks_like_prefix && !failure_marker(line) && failure_marker(rest) {
        rest
    } else {
        line
    }
}

/// A one-line summary of a failure: the first failing test and the first assertion-looking line.
pub fn summarize(output: &str, tests: &[String]) -> String {
    let mut line = match tests {
        [] => String::new(),
        [one] => one.clone(),
        [first, more @ ..] => format!("{first} y {} más", more.len()),
    };
    let detail = output
        .lines()
        .map(str::trim)
        .find(|l| {
            l.starts_with("assertion")
                || l.starts_with("thread '")
                || l.starts_with("error:")
                || l.starts_with("panicked")
                || l.contains("AssertionError")
                || l.starts_with("Error:")
        })
        .unwrap_or("");
    if !detail.is_empty() {
        if !line.is_empty() {
            line.push_str(": ");
        }
        line.push_str(detail);
    }
    if line.is_empty() {
        // No test name and no assertion: say what the output does show of the failure, or say honestly that
        // it names none. The last line of a mixed output (`web test: Done`) is no test and no failure.
        line = if output.trim().is_empty() {
            "sin salida".to_string()
        } else {
            output
                .lines()
                .map(str::trim)
                .find(|l| is_failure_line(l))
                .map_or_else(
                    || "no se identificó ninguna prueba que fallara".to_string(),
                    |l| unprefixed(l).to_string(),
                )
        };
    }
    if line.len() > SUMMARY_BYTES {
        let mut cut = SUMMARY_BYTES;
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push('…');
    }
    line
}

/// How strongly the failure output points to each candidate (`candidates[i]` lists the paths
/// candidate `i + 1` changed); zero means no sign.
pub fn hint_scores(candidates: &[Vec<String>], output: &str) -> Vec<usize> {
    candidates
        .iter()
        .map(|paths| {
            let mut seen: Vec<(String, usize)> = Vec::new();
            for path in paths {
                for key in derive_keys(path) {
                    if output.contains(key.0.as_str()) && !seen.iter().any(|s| s.0 == key.0) {
                        seen.push(key);
                    }
                }
            }
            seen.iter().map(|s| s.1).sum()
        })
        .collect()
}

/// The candidates (1-based, in order) whose changed paths the failure output names by full path or
/// module, not only by a shared directory or crate. With several culprits at once each of them shows
/// up here, where `pick_hint` gives a single winner.
pub fn strong_suspects(candidates: &[Vec<String>], output: &str) -> Vec<usize> {
    hint_scores(candidates, output)
        .iter()
        .enumerate()
        .filter(|(_, s)| **s >= W_MODULE)
        .map(|(i, _)| i + 1)
        .collect()
}

/// The candidate (1-based) whose changed paths the failure output points to most, when exactly one
/// candidate has the highest positive score.
pub fn pick_hint(candidates: &[Vec<String>], output: &str) -> Option<usize> {
    let scores = hint_scores(candidates, output);
    let best = *scores.iter().max()?;
    if best == 0 {
        return None;
    }
    let mut winners = scores.iter().enumerate().filter(|(_, s)| **s == best);
    let (index, _) = winners.next()?;
    winners.next().is_none().then_some(index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_paths_name_their_module_and_crate() {
        let keys: Vec<String> = derive_keys("crates/jig-core/src/merge.rs")
            .into_iter()
            .map(|k| k.0)
            .collect();
        assert!(keys.contains(&"jig_core::merge".to_string()), "{keys:?}");
        assert!(keys.contains(&"crates/jig-core/src/merge.rs".to_string()));
        let lib = derive_keys("crates/jig-core/src/lib.rs");
        assert!(lib.contains(&("jig_core".to_string(), W_BROAD)), "{lib:?}");
        let test = derive_keys("crates/jig-server/tests/batch.rs");
        assert!(test.iter().any(|k| k.0 == "tests/batch.rs"), "{test:?}");
    }

    #[test]
    fn strong_suspects_lists_every_change_the_output_names() {
        let paths: Vec<Vec<String>> =
            ["src/a1-0.txt", "src/a2-0.txt", "src/a40-1.txt", "docs/x.md"]
                .iter()
                .map(|p| vec![p.to_string()])
                .collect();
        let out = "test src/a2-0::broken ... FAILED\ntest src/a40-1::broken ... FAILED\n";
        assert_eq!(strong_suspects(&paths, out), vec![2, 3]);
        assert!(strong_suspects(&paths, "all fine in src/").is_empty());
    }

    #[test]
    fn test_names_come_from_the_usual_runners() {
        let out = "running 2 tests\ntest merge::tests::a ... ok\ntest merge::tests::b ... FAILED\n\nfailures:\n\n---- merge::tests::b stdout ----\nthread 'merge::tests::b' panicked at x.rs:1:1:\nboom\n--- FAIL: TestGo (0.00s)\nFAILED tests/x.py::test_y - AssertionError\n";
        assert_eq!(
            failing_tests(out),
            vec!["merge::tests::b", "TestGo", "tests/x.py::test_y"]
        );
        assert!(summarize(out, &failing_tests(out)).starts_with("merge::tests::b y 2 más"));
    }

    #[test]
    fn the_prefix_of_a_workspace_runner_does_not_hide_a_failure() {
        let out = "web test: FAIL  features/x.test.tsx > shows it\nweb test: ● Cart > adds\nweb test: --- FAIL: TestGo (0.00s)\n";
        assert!(out.lines().all(is_failure_line));
        assert_eq!(failing_tests(out), vec!["Cart > adds", "TestGo"]);
        // A passing line, even with the prefix, is no failure.
        assert!(!is_failure_line(
            "web test:  ✓ lib/format.test.ts (12 tests) 17ms"
        ));
        assert!(!is_failure_line("web test: Done"));
        assert!(!is_failure_line(
            "web test: Error: a passing test logged this"
        ));
    }

    #[test]
    fn a_summary_never_invents_a_test_from_the_last_line() {
        let passing_web = "web test:  Test Files  104 passed (104)\nweb test:       Tests  904 passed (904)\nweb test: \nweb test: Done\n";
        assert_eq!(
            summarize(passing_web, &[]),
            "no se identificó ninguna prueba que fallara"
        );
        assert_eq!(summarize("  \n", &[]), "sin salida");
        // Without a name but with a failure line, that line is the summary.
        let pkg = "ok  \tx/a\t1s\nFAIL\tx/telemetry [build failed]\nweb test: Done\n";
        assert_eq!(summarize(pkg, &[]), "FAIL\tx/telemetry [build failed]");
        let prefixed = "web test: FAIL  a.test.ts > b\nweb test: Done\n";
        assert_eq!(summarize(prefixed, &[]), "FAIL  a.test.ts > b");
    }

    #[test]
    fn the_hint_is_the_unique_best_candidate() {
        let candidates = vec![
            vec!["docs/a.md".to_string()],
            vec!["crates/jig-core/src/merge.rs".to_string()],
            vec!["crates/jig-store/src/log.rs".to_string()],
        ];
        let out = "test merge::tests::x ... FAILED\n  jig_core::merge::tests::x";
        assert_eq!(pick_hint(&candidates, out), Some(2));
        assert_eq!(pick_hint(&candidates, "nothing recognisable"), None);
        // Two candidates pointed to equally: no hint.
        let both = "jig_core::merge and jig_store::log";
        assert_eq!(pick_hint(&candidates, both), None);
    }
}
