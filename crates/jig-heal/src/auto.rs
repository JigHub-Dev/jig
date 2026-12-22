//! What a project gets without configuring `failure_format` or `rerun`: the analyzer is recognized
//! from the output of a failing run, and the command that runs only what failed is derived from the
//! battery's own command when that is a plain test runner. Anything not understood gives `None`, and
//! the verifier runs the full battery as before.

use crate::failure::{Failure, Format, parse_failure};
use crate::rerun::{expand_rerun, safe_name};

/// The analyzer `output` belongs to, when exactly one recognizes it and names something that failed.
pub fn detect(output: &str) -> Option<Format> {
    let line = |f: &dyn Fn(&str) -> bool| output.lines().any(|l| f(l.trim_start()));
    let mut found: Vec<Format> = Vec::new();
    if output.contains("short test summary info") {
        found.push(Format::Pytest);
    }
    if line(&|l| l.starts_with("--- FAIL: ")) {
        found.push(Format::Go);
    }
    if output.contains("test result: FAILED") {
        found.push(Format::Cargo);
    }
    if (output.contains("Test Suites:") || output.contains(" Test Files "))
        && line(&|l| l.starts_with("FAIL "))
    {
        found.push(Format::Vitest);
    }
    let format = found.pop()?;
    let alone = found.is_empty() && !parse_failure(&format, output).is_empty();
    alone.then_some(format)
}

/// Whether a narrow run failed only because the tree does not have what it was asked to run (a test
/// that a later change adds): that says nothing against the tree.
pub fn nothing_to_run(format: &Format, output: &str) -> bool {
    let said: &[&str] = match format {
        Format::Pytest => &[
            "ERROR: not found:",
            "ERROR: file or directory not found",
            "no tests ran",
        ],
        Format::Vitest => &["No tests found", "No test files found"],
        Format::Cargo => &["did not match any packages", "no test target named"],
        Format::Go => &[": directory not found", "no Go files in"],
        _ => &[],
    };
    said.iter().any(|s| output.contains(s)) && parse_failure(format, output).tests.is_empty()
}

/// A word the shell takes literally.
fn plain(word: &str) -> bool {
    word.chars()
        .all(|c| c.is_ascii_alphanumeric() || "_.:/-@%+=,".contains(c))
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    })
}

/// How the options of a runner are kept in the narrow command.
struct Options {
    /// Kept as they are.
    keep: &'static [&'static str],
    /// Kept with the word that follows.
    keep_pair: &'static [&'static str],
    /// Left out: they choose what runs.
    drop: &'static [&'static str],
    /// Left out with the word that follows.
    drop_pair: &'static [&'static str],
}

const PYTEST: Options = Options {
    keep: &[
        "-q",
        "-qq",
        "-v",
        "-vv",
        "-x",
        "-s",
        "-l",
        "-ra",
        "-rf",
        "--strict-markers",
        "--strict-config",
        "--disable-warnings",
        "--no-header",
    ],
    keep_pair: &["-p", "-n", "-c", "-o", "-W", "--rootdir", "--confcutdir"],
    drop: &["--cov", "--no-cov"],
    drop_pair: &["-k", "-m", "--deselect", "--ignore"],
};

const GO: Options = Options {
    keep: &["-v", "-race", "-short", "-failfast"],
    keep_pair: &["-count", "-p", "-timeout", "-tags", "-parallel", "-mod"],
    drop: &["-cover"],
    drop_pair: &["-run", "-coverprofile"],
};

const CARGO: Options = Options {
    keep: &[
        "--locked",
        "--offline",
        "--frozen",
        "--release",
        "--all-features",
        "--no-default-features",
        "-q",
        "--quiet",
        "--no-fail-fast",
    ],
    keep_pair: &[
        "-F",
        "--features",
        "-j",
        "--jobs",
        "--profile",
        "--target",
        "--manifest-path",
        "--color",
    ],
    drop: &[
        "--workspace",
        "--all",
        "--all-targets",
        "--lib",
        "--tests",
        "--bins",
        "--doc",
    ],
    drop_pair: &["-p", "--package", "--exclude", "--test", "--bin"],
};

const JS: Options = Options {
    keep: &["--ci", "--silent", "--runInBand", "-i", "--passWithNoTests"],
    keep_pair: &[
        "-c",
        "--config",
        "-w",
        "--maxWorkers",
        "--project",
        "--environment",
    ],
    drop: &["--coverage"],
    drop_pair: &["-t", "--testNamePattern"],
};

/// The options of `args` the narrow command keeps (the paths and filters are left out), or `None`
/// for an option not known: it could take the next word as its value.
fn kept<'a>(args: &[&'a str], options: &Options) -> Option<Vec<&'a str>> {
    let mut out = Vec::new();
    let mut words = args.iter().copied();
    while let Some(w) = words.next() {
        if !w.starts_with('-') {
            continue;
        }
        if options.keep.contains(&w) {
            out.push(w);
        } else if options.keep_pair.contains(&w) {
            out.push(w);
            out.push(words.next()?);
        } else if options.drop_pair.contains(&w) {
            words.next()?;
        } else if options.drop.contains(&w) || w.starts_with("--cov=") {
        } else if w.contains('=') || w.starts_with("--tb") {
            out.push(w);
        } else {
            return None;
        }
    }
    Some(out)
}

/// The command that runs only what `failure` names, derived from `command` (the battery that
/// failed). `None` unless `command` is one plain invocation of the runner that `format` reads.
pub fn auto_rerun(command: &str, failure: &Failure, format: &Format) -> Option<String> {
    let command = command.trim();
    let (wrapper, rest) = match command.strip_prefix("$HOME/.jig/bin/heavy ") {
        Some(rest) => ("$HOME/.jig/bin/heavy ", rest),
        None => ("", command),
    };
    let words: Vec<&str> = rest.split_whitespace().collect();
    if rest.contains('\n') || !words.iter().all(|w| plain(w)) {
        return None;
    }
    let env = words.iter().take_while(|w| assignment(w)).count();
    let (env, words) = words.split_at(env);
    let at = |i: usize| words.get(i).copied().unwrap_or("");
    let template = match format {
        Format::Pytest => {
            let start = match (at(0), at(1), at(2)) {
                ("pytest", ..) => 1,
                ("python" | "python3", "-m", "pytest") => 3,
                ("uv" | "poetry", "run", "pytest") => 3,
                _ => return None,
            };
            let mut t = words[..start].to_vec();
            t.extend(kept(&words[start..], &PYTEST)?);
            t.push("{tests_space}");
            t.join(" ")
        }
        Format::Go => {
            if (at(0), at(1)) != ("go", "test") {
                return None;
            }
            let mut t = words[..2].to_vec();
            t.extend(kept(&words[2..], &GO)?);
            t.extend(["{packages}", "-run", "'{tests_re}'"]);
            t.join(" ")
        }
        Format::Cargo => {
            if (at(0), at(1)) != ("cargo", "test") {
                return None;
            }
            let args = &words[2..];
            let split = args.iter().position(|w| *w == "--").unwrap_or(args.len());
            let mut t = words[..2].to_vec();
            t.extend(kept(&args[..split], &CARGO)?);
            t.extend(["-p", "{crate}", "{target}", "--"]);
            let mut harness = args.iter().skip(split + 1);
            while let Some(w) = harness.next() {
                if *w == "--test-threads" {
                    t.extend([*w, *harness.next()?]);
                } else if w.starts_with('-') {
                    t.push(w);
                }
            }
            t.push("{tests_space}");
            t.join(" ")
        }
        Format::Vitest => {
            let runner = |w: &str| matches!(w, "jest" | "vitest");
            let mut start = match (at(0), at(1), at(2)) {
                (a, ..) if runner(a) => 1,
                ("npx" | "bunx" | "pnpm" | "yarn", b, _) if runner(b) => 2,
                ("pnpm", "exec", c) if runner(c) => 3,
                _ => return None,
            };
            let vitest = words[start - 1] == "vitest";
            if vitest && at(start) == "run" {
                start += 1;
            }
            let mut t = words[..start].to_vec();
            if vitest && t.last() != Some(&"run") {
                t.push("run");
            }
            t.extend(kept(&words[start..], &JS)?);
            t.push("{packages}");
            t.join(" ")
        }
        _ => return None,
    };
    let mut narrowed = failure.clone();
    match format {
        // The file alone runs every case of a parametrized test.
        Format::Pytest => {
            for t in &mut narrowed.tests {
                if let Some(i) = t.id.name.find('[') {
                    t.id.name.truncate(i);
                }
            }
            for file in std::mem::take(&mut narrowed.failed_packages) {
                if !safe_name(&file) {
                    return None;
                }
                let mut whole = narrowed.tests.first()?.clone();
                whole.id.name = file;
                narrowed.tests.push(whole);
            }
        }
        // Test names of these runners have spaces: the failed files run whole.
        Format::Vitest => {
            let files: Vec<String> = narrowed
                .tests
                .iter()
                .map(|t| t.id.package.clone())
                .filter(|p| !p.is_empty())
                .collect();
            narrowed.failed_packages.extend(files);
            narrowed.failed_packages.sort();
            narrowed.failed_packages.dedup();
            narrowed.tests.clear();
        }
        _ => {}
    }
    let line = expand_rerun(&format!("{wrapper}{template}"), &narrowed, format)?;
    if env.is_empty() {
        Some(line)
    } else {
        Some(format!("export {}; {line}", env.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PYTEST_RED: &str = "\
=================================== FAILURES ===================================
_________________________________ test_second __________________________________

    def test_second():
>       assert second('ABCDE') == 'B'
E       TypeError

toolz/itertoolz.py:381: TypeError
=========================== short test summary info ============================
FAILED toolz/tests/test_itertoolz.py::test_second - TypeError: 'str' object
FAILED toolz/tests/test_a.py::test_p[1 - 2] - assert 0
1 failed, 180 passed in 0.50s
";

    fn narrow(command: &str, format: Format, output: &str) -> Option<String> {
        auto_rerun(command, &parse_failure(&format, output), &format)
    }

    #[test]
    fn pytest_is_recognized_and_reruns_only_the_failed_ids() {
        assert!(matches!(detect(PYTEST_RED), Some(Format::Pytest)));
        assert_eq!(
            narrow(
                "python -m pytest -q -p no:cacheprovider toolz",
                Format::Pytest,
                PYTEST_RED
            )
            .as_deref(),
            Some(
                "python -m pytest -q -p no:cacheprovider toolz/tests/test_itertoolz.py::test_second toolz/tests/test_a.py::test_p"
            )
        );
        assert_eq!(
            narrow("PYTHONPATH=. pytest -k x", Format::Pytest, PYTEST_RED).as_deref(),
            Some(
                "export PYTHONPATH=.; pytest toolz/tests/test_itertoolz.py::test_second toolz/tests/test_a.py::test_p"
            )
        );
    }

    #[test]
    fn a_command_that_is_not_one_plain_runner_is_never_narrowed() {
        for command in [
            "sh probar.sh",
            "pytest && ruff check",
            "pytest -k 'a b'",
            "pytest --unknown value",
            "make test",
            "npm test",
        ] {
            assert_eq!(
                narrow(command, Format::Pytest, PYTEST_RED),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn go_and_cargo_keep_their_flags_and_name_the_package() {
        let go = "--- FAIL: TestX (0.00s)\n    x_test.go:3: no\nFAIL\nFAIL\texample.com/p\t0.1s\n";
        assert!(matches!(detect(go), Some(Format::Go)));
        assert_eq!(
            narrow("go test -race -p 3 ./...", Format::Go, go).as_deref(),
            Some("go test -race -p 3 example.com/p -run '^(TestX)$'")
        );
        let cargo = "test a::b ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed\n\
                     error: test failed, to rerun pass `-p demo --lib`\n";
        assert!(matches!(detect(cargo), Some(Format::Cargo)));
        let line = narrow(
            "cargo test --workspace -j 3 -- --test-threads=3",
            Format::Cargo,
            cargo,
        );
        assert!(
            line.as_deref()
                .is_some_and(|l| l.starts_with("cargo test -j 3 -p demo") && l.ends_with("a::b")),
            "{line:?}"
        );
    }

    #[test]
    fn jest_and_vitest_rerun_the_failed_files() {
        let jest = "FAIL src/a.test.js\n  ● math › adds\n\nTest Suites: 1 failed, 1 total\n";
        assert!(matches!(detect(jest), Some(Format::Vitest)));
        assert_eq!(
            narrow("npx jest --ci", Format::Vitest, jest).as_deref(),
            Some("npx jest --ci src/a.test.js")
        );
        let vitest = " FAIL  src/b.test.ts > sum > adds\n Test Files  1 failed (1)\n";
        assert_eq!(
            narrow("npx vitest", Format::Vitest, vitest).as_deref(),
            Some("npx vitest run src/b.test.ts")
        );
    }

    #[test]
    fn an_unknown_or_mixed_output_is_not_recognized() {
        assert!(detect("boom\nexit 1\n").is_none());
        let mixed = "--- FAIL: TestX\nFAIL\tp\ntest result: FAILED.\ntest a ... FAILED\n";
        assert!(detect(mixed).is_none());
    }

    #[test]
    fn a_test_the_tree_does_not_have_is_not_a_failure() {
        let missing = "ERROR: not found: /x/t.py::test_new\n(no name)\n\n1 error in 0.01s\n";
        assert!(nothing_to_run(&Format::Pytest, missing));
        assert!(!nothing_to_run(&Format::Pytest, PYTEST_RED));
    }
}
