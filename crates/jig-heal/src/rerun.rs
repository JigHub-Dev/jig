//! The command that runs only what failed (contract F7 §4): `[verify] rerun`, a template with
//! placeholders, expanded from a [`Failure`].

use std::collections::BTreeMap;

use crate::failure::{FailedTest, Failure, Format, MAX_TESTS, TestId};

/// The most commands one expansion may produce.
const MAX_COMMANDS: usize = 8;

/// Placeholders that make the template run once per distinct value.
const PER_TEST: &[&str] = &["{test}"];
const PER_PACKAGE: &[&str] = &["{package}", "{crate}", "{target}"];

/// Whether `value` may be put in a shell command as it is: no quote, space, `$`, backtick, `;`, `&`,
/// `|`, `(`, `<`, `>`, `\`, `*`, `?`, `!`, `#`, `~`, brackets or newline, and no leading `-` (it would be
/// read as an option), `@` (an argument file) or `=`, no leading `/` (a file anywhere on the machine) and
/// no `..` segment. Names the runner prints can be anything.
pub fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['-', '@', '=', '/'])
        && !value.split('/').any(|part| part == "..")
        && value.len() <= 300
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '.' | ':' | '/' | '-' | '@' | '%' | '+' | '=' | ',')
        })
}

fn test_name(t: &TestId, format: &Format) -> String {
    if format.top_level_names() {
        t.name.split('/').next().unwrap_or("").to_string()
    } else {
        t.name.clone()
    }
}

/// The first of `{tests}` and `{tests_re}` that `template` leaves outside quotes, where the shell reads
/// the `|` that joins their names as a pipe. What the configuration is checked for.
pub fn unquoted_list_placeholder(template: &str) -> Option<&'static str> {
    let mut open: Option<char> = None;
    for (i, c) in template.char_indices() {
        if open.is_none()
            && let Some(found) = ["{tests}", "{tests_re}"]
                .into_iter()
                .find(|p| template[i..].starts_with(p))
        {
            return Some(found);
        }
        match open {
            None if c == '\'' || c == '"' => open = Some(c),
            Some(quote) if c == quote => open = None,
            _ => {}
        }
    }
    None
}

/// What `template` may hold besides plain words.
const PLACEHOLDERS: [&str; 8] = [
    "{tests_re}",
    "{tests_space}",
    "{tests}",
    "{test}",
    "{packages}",
    "{package}",
    "{crate}",
    "{target}",
];

/// jig's wrapper that runs one command when the machine has room: the only `$` allowed, and only as
/// the first word.
const WRAPPER: &str = "$HOME/.jig/bin/heavy ";

/// Whether `template` runs Maven or Gradle, where one more word is one more goal or task, and puts
/// into it anything but one quoted `{tests}` as the value of their test filter.
fn adds_goals(template: &str) -> bool {
    let template = template.trim();
    let rest = template.strip_prefix(WRAPPER).unwrap_or(template);
    let tool = rest.split_whitespace().next().unwrap_or("");
    if !matches!(tool, "mvn" | "gradle" | "./gradlew") {
        return false;
    }
    let mut rest = rest.to_string();
    for flag in ["-Dtest=", "--tests ", "--tests="] {
        if let Some(found) = ['\'', '"']
            .iter()
            .map(|q| format!("{flag}{q}{{tests}}{q}"))
            .find(|found| rest.contains(found.as_str()))
        {
            rest = rest.replacen(&found, "X", 1);
            break;
        }
    }
    PLACEHOLDERS.iter().any(|p| rest.contains(p))
}

/// Whether several names may go into `template`. The shell is not parsed: only one command of a known
/// test runner, made of plain words, the placeholders and at most one pair of quotes around a list,
/// takes them. Anything else runs the full battery.
fn takes_a_list(template: &str) -> bool {
    let template = template.trim();
    let mut rest = template
        .strip_prefix(WRAPPER)
        .unwrap_or(template)
        .to_string();
    let quoted = ['\'', '"']
        .iter()
        .flat_map(|q| ["{tests_re}", "{tests_space}", "{tests}"].map(|p| format!("{q}{p}{q}")))
        .find(|quoted| rest.contains(quoted.as_str()));
    if let Some(quoted) = quoted {
        rest = rest.replacen(&quoted, "X", 1);
    }
    // A list joined with `|` that is still here is not quoted.
    if rest.contains("{tests}") || rest.contains("{tests_re}") {
        return false;
    }
    for p in PLACEHOLDERS {
        rest = rest.replace(p, "X");
    }
    let plain = !rest
        .chars()
        .any(|c| (c.is_control() && c != '\t') || "<>$`;&|(){}[]*?~!\\#'\"".contains(c));
    let words: Vec<&str> = rest.split_whitespace().collect();
    plain && is_test_runner(&words) && !words.iter().skip(1).any(|w| runs_text(w))
}

fn is_test_runner(words: &[&str]) -> bool {
    let at = |i: usize| words.get(i).copied().unwrap_or("");
    let js = |w: &str| matches!(w, "vitest" | "jest" | "playwright" | "mocha");
    match at(0) {
        "pytest" | "jest" | "vitest" | "mvn" | "gradle" | "./gradlew" | "ctest" | "phpunit"
        | "rspec" => true,
        "cargo" => matches!(at(1), "test" | "nextest"),
        "go" | "bun" | "deno" | "dotnet" | "swift" | "mix" => at(1) == "test",
        "npm" | "pnpm" | "yarn" => {
            matches!(at(1), "test" | "run") || js(at(1)) || (at(1) == "exec" && js(at(2)))
        }
        "npx" | "bunx" => js(at(1)),
        "node" => at(1) == "--test",
        "python" | "python3" => at(1) == "-m" && at(2) == "pytest",
        "uv" | "poetry" => at(1) == "run" && at(2) == "pytest",
        // A script of the project, which gets the names as arguments.
        "bash" | "sh" => !at(1).starts_with('-') && at(1).ends_with(".sh"),
        _ => false,
    }
}

/// An option that takes a command or a program as text.
fn runs_text(word: &str) -> bool {
    let long = [
        "--command",
        "--call",
        "--eval",
        "--exec",
        "--shell",
        "--print",
    ];
    let cluster = word.strip_prefix('-').is_some_and(|letters| {
        letters.len() <= 3
            && letters.contains('c')
            && letters.chars().all(|c| c.is_ascii_alphabetic())
    });
    cluster || word == "-e" || word == "-exec" || long.iter().any(|l| word.starts_with(l))
}

/// A word of a target: one of the flags the analyzer writes, or a plain name.
fn safe_target(word: &str) -> bool {
    matches!(
        word,
        "--lib" | "--doc" | "--bins" | "--test" | "--bin" | "--example" | "--bench"
    ) || safe_name(word)
}

/// Regex-escapes the characters a test name can hold that a regex reads specially.
fn regex_quote(name: &str) -> String {
    name.replace('.', "\\.").replace('+', "\\+")
}

/// What replaces the plural placeholders for one group of failed tests.
struct Group<'a> {
    tests: Vec<&'a FailedTest>,
    packages: Vec<String>,
}

fn fill(
    template: &str,
    g: &Group<'_>,
    one: Option<&FailedTest>,
    format: &Format,
) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    for t in &g.tests {
        let n = test_name(&t.id, format);
        if !n.is_empty() && !names.contains(&n) {
            names.push(n);
        }
    }
    if names.iter().any(|n| !safe_name(n)) || g.packages.iter().any(|p| !safe_name(p)) {
        return None;
    }
    if adds_goals(template) {
        return None;
    }
    let lists = ["{tests}", "{tests_re}", "{tests_space}"]
        .iter()
        .any(|p| template.contains(p));
    if names.len() > 1 && lists && !takes_a_list(template) {
        return None;
    }
    let mut out = template.to_string();
    let first = one.or(g.tests.first().copied());
    let (package, target) =
        first.map_or(("", ""), |t| (t.id.package.as_str(), t.id.target.as_str()));
    let package = if package.is_empty() {
        g.packages.first().map_or("", String::as_str)
    } else {
        package
    };
    if !package.is_empty() && !safe_name(package) {
        return None;
    }
    // `target` is a few words (`--test batch`): each must be safe.
    if !target.split_whitespace().all(safe_target) {
        return None;
    }
    let single = one.map(|t| test_name(&t.id, format)).unwrap_or_default();
    if one.is_some() && !safe_name(&single) {
        return None;
    }
    let re = format!(
        "^({})$",
        names
            .iter()
            .map(|n| regex_quote(n))
            .collect::<Vec<_>>()
            .join("|")
    );
    out = out
        .replace("{tests_re}", &re)
        .replace("{tests_space}", &names.join(" "))
        .replace("{tests}", &names.join("|"))
        .replace("{packages}", &g.packages.join(" "))
        .replace("{test}", &single)
        .replace("{package}", package)
        .replace("{crate}", package)
        .replace("{target}", target);
    Some(out)
}

/// Expands `template` for `failure`: one shell line that runs only what failed and exits non-zero
/// when any of the runs does. `None` when the template cannot be filled safely (no failed test or
/// package to name, an unsafe name, an incomplete analysis, too many commands): the caller then
/// runs the full battery.
pub fn expand_rerun(template: &str, failure: &Failure, format: &Format) -> Option<String> {
    if failure.overflow || failure.is_empty() || failure.tests.len() > MAX_TESTS {
        return None;
    }
    let wants_tests = ["{tests}", "{tests_re}", "{tests_space}", "{test}"]
        .iter()
        .any(|p| template.contains(p));
    if wants_tests && failure.tests.is_empty() {
        return None;
    }
    let mut packages: Vec<String> = Vec::new();
    for t in &failure.tests {
        if !t.id.package.is_empty() && !packages.contains(&t.id.package) {
            packages.push(t.id.package.clone());
        }
    }
    for p in &failure.failed_packages {
        if !packages.contains(p) {
            packages.push(p.clone());
        }
    }
    if template.contains("{packages}") && packages.is_empty() {
        return None;
    }
    let per_test = PER_TEST.iter().any(|p| template.contains(p));
    let per_package = PER_PACKAGE.iter().any(|p| template.contains(p));
    let all = Group {
        tests: failure.tests.iter().collect(),
        packages: packages.clone(),
    };
    let mut commands: Vec<String> = Vec::new();
    if per_test {
        for t in &failure.tests {
            let g = Group {
                tests: vec![t],
                packages: vec![t.id.package.clone()]
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect(),
            };
            commands.push(fill(template, &g, Some(t), format)?);
        }
    } else if per_package {
        let mut groups: BTreeMap<(String, String), Vec<&FailedTest>> = BTreeMap::new();
        for t in &failure.tests {
            groups
                .entry((t.id.package.clone(), t.id.target.clone()))
                .or_default()
                .push(t);
        }
        for p in &failure.failed_packages {
            groups.entry((p.clone(), String::new())).or_default();
        }
        for ((package, _), tests) in groups {
            if package.is_empty() {
                return None;
            }
            let g = Group {
                tests: tests.clone(),
                packages: vec![package],
            };
            commands.push(fill(template, &g, tests.first().copied(), format)?);
        }
    } else {
        commands.push(fill(template, &all, None, format)?);
    }
    commands.dedup();
    if commands.is_empty() || commands.len() > MAX_COMMANDS {
        return None;
    }
    if commands.len() == 1 {
        return commands.pop();
    }
    let mut line = String::from("rc=0");
    for c in &commands {
        line.push_str(&format!("; ( {c} ) || rc=$?"));
    }
    line.push_str("; exit $rc");
    Some(line)
}

/// A failure restricted to the given tests (keeps their packages, drops the rest).
pub fn restrict(failure: &Failure, keep: &dyn Fn(&FailedTest) -> bool) -> Failure {
    Failure {
        tests: failure.tests.iter().filter(|t| keep(t)).cloned().collect(),
        extra: Vec::new(),
        failed_packages: Vec::new(),
        overflow: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::{FailedTest, Failure, Format, TestId};

    fn test(package: &str, name: &str, target: &str) -> FailedTest {
        FailedTest {
            id: TestId {
                package: package.into(),
                name: name.into(),
                target: target.into(),
            },
            locations: Vec::new(),
            text: String::new(),
        }
    }

    fn failure(tests: Vec<FailedTest>) -> Failure {
        Failure {
            tests,
            ..Failure::default()
        }
    }

    #[test]
    fn go_runs_the_packages_once_with_the_top_level_tests() {
        let f = failure(vec![
            test("p/a", "TestX/sub", ""),
            test("p/b", "TestY", ""),
            test("p/a", "TestX", ""),
        ]);
        let line = expand_rerun("go test {packages} -run '{tests}'", &f, &Format::Go).unwrap();
        assert_eq!(line, "go test p/a p/b -run 'TestX|TestY'");
        let re = expand_rerun("go test {packages} -run '{tests_re}'", &f, &Format::Go).unwrap();
        assert_eq!(re, "go test p/a p/b -run '^(TestX|TestY)$'");
    }

    #[test]
    fn cargo_runs_one_command_per_crate_and_target_and_fails_if_any_fails() {
        let f = failure(vec![
            test("jig-core", "merge::tests::b", "--lib"),
            test("jig-server", "one_broken", "--test batch"),
            test("jig-core", "merge::tests::c", "--lib"),
        ]);
        let line = expand_rerun(
            "cargo test -p {crate} {target} -- {tests_space}",
            &f,
            &Format::Cargo,
        )
        .unwrap();
        assert_eq!(
            line,
            "rc=0; ( cargo test -p jig-core --lib -- merge::tests::b merge::tests::c ) || rc=$?; ( cargo test -p jig-server --test batch -- one_broken ) || rc=$?; exit $rc"
        );
        let one = expand_rerun("cargo test -p {crate} {test}", &f, &Format::Cargo).unwrap();
        assert!(one.matches("cargo test").count() == 3, "{one}");
    }

    #[test]
    fn several_names_go_only_into_a_known_test_runner() {
        let f = failure(vec![test("p", "a", ""), test("p", "tmp/x", "")]);
        for bad in [
            "true '{tests}'",
            "make T='{tests}'",
            "cargo test {tests}",
            "cargo run -- '{tests}'",
            "bash <(echo 'true {tests}')",
            ". <(echo 'true {tests}')",
            "sh -\"c\" 'true {tests}'",
            "sh -''c 'true {tests}'",
            "e''val 'true {tests}'",
            "t\"\"rap 'true {tests}' EXIT",
            "sh ${X:--c} 'true {tests}'",
            "bash -c '{tests}'",
            "script --command '{tests}'",
            "awk 'BEGIN{system(\"{tests}\")}'",
            "perl -e '{tests}'",
            "node --test -e '{tests}'",
            "npx -c '{tests}'",
            "npx concurrently '{tests}'",
            "pnpm -c exec vitest '{tests}'",
            "go test -exec '{tests}'",
            "cargo test -- '{tests}' | tee log",
            "cargo test -- '{tests}' '{tests}'",
            "$HOME/bin/heavy cargo test -- '{tests}'",
        ] {
            assert!(expand_rerun(bad, &f, &Format::Cargo).is_none(), "{bad}");
        }
        for good in [
            "cargo test -- '{tests}'",
            "npx vitest run -t \"{tests_re}\"",
            "python3 -m pytest -k '{tests}'",
            "$HOME/.jig/bin/heavy bash scripts/jig/go-test.sh {packages} -run '{tests_re}'",
            "$HOME/.jig/bin/heavy cargo test -p {crate} {target} -j 3 -- --test-threads=3 {tests_space}",
            "go test {packages} -run '{tests_re}' -p 3 -count=1",
        ] {
            assert!(expand_rerun(good, &f, &Format::Cargo).is_some(), "{good}");
        }
    }

    #[test]
    fn a_name_or_a_template_never_adds_a_file_a_goal_or_a_task() {
        for name in ["/tmp/outside.js", "../outside.js", "a/../../x"] {
            let f = failure(vec![test("p", name, "")]);
            let line = expand_rerun("node --test {tests_space}", &f, &Format::Cargo);
            assert!(line.is_none(), "{name}: {line:?}");
        }
        for names in [vec!["deploy"], vec!["ATest", "publish"]] {
            let f = failure(names.iter().map(|n| test("p", n, "")).collect());
            for bad in [
                "mvn test {tests_space}",
                "gradle test {tests_space}",
                "./gradlew test --tests {tests}",
                "$HOME/.jig/bin/heavy mvn test -Dtest='{tests}' {tests_space}",
                "mvn test -Dtest='{tests}' {packages}",
                "gradle {package}",
                "mvn {test}",
            ] {
                let line = expand_rerun(bad, &f, &Format::Cargo);
                assert!(line.is_none(), "{bad}: {line:?}");
            }
            for good in [
                "mvn test -Dtest='{tests}'",
                "gradle test --tests '{tests}'",
                "./gradlew test --tests=\"{tests}\"",
            ] {
                assert!(expand_rerun(good, &f, &Format::Cargo).is_some(), "{good}");
            }
        }
    }

    /// Names and files come from whoever proposes the change.
    #[test]
    fn a_name_that_is_an_option_or_more_than_a_word_runs_the_full_battery() {
        let templates = [
            "cargo test -p {crate} {target} -- {tests_space}",
            "npx jest -t '{tests_re}'",
            "pytest -k '{tests}'",
            "npx vitest run {packages} -t '{tests_re}'",
        ];
        let bad = [
            "--testPathPattern=nada",
            "-k nada",
            "-knada",
            "--config=x.js",
            "-c",
            "--",
            "a b",
            "a*",
            "a?",
            "a[0]",
            "a{1}",
            "$x",
            "a'b",
            "a\"b",
            "a\\b",
            "a`b",
            "a;b",
            "a&b",
            "a|b",
            "a<b",
            "a>b",
            "a(b)",
            "a!",
            "#a",
            "~a",
            "a\tb",
            "a\u{1}b",
            "a\nb",
        ];
        for template in templates {
            assert!(
                expand_rerun(template, &failure(vec![test("p", "a", "")]), &Format::Cargo)
                    .is_some(),
                "{template}"
            );
            for name in bad {
                for f in [
                    failure(vec![test("p", name, "")]),
                    failure(vec![test("p", "a", ""), test("p", name, "")]),
                    // The same as a file or package.
                    failure(vec![test(name, "a", "")]),
                ] {
                    let line = expand_rerun(template, &f, &Format::Cargo);
                    let names_it = template.contains("{crate}") || template.contains("{packages}");
                    let in_package = f.tests[0].id.package == name;
                    assert!(
                        line.is_none() || (in_package && !names_it),
                        "{template}: {name:?}: {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_name_that_would_be_read_as_an_option_is_not_used() {
        let f = failure(vec![test("-exec=/tmp/x", "TestX", "")]);
        assert!(expand_rerun("go test {packages}", &f, &Format::Go).is_none());
        let f = failure(vec![test("p", "--config=x", "")]);
        assert!(expand_rerun("run {tests}", &f, &Format::Go).is_none());
        let f = failure(vec![test("p", "t", "--test --config=x")]);
        assert!(expand_rerun("cargo test {target}", &f, &Format::Cargo).is_none());
    }

    #[test]
    fn an_unsafe_name_or_a_missing_piece_falls_back_to_the_full_battery() {
        let f = failure(vec![test("p", "Test$(rm -rf)", "")]);
        assert!(expand_rerun("go test {packages} -run {tests}", &f, &Format::Go).is_none());
        let f = failure(vec![test("", "T", "")]);
        assert!(
            expand_rerun("go test {packages}", &f, &Format::Go).is_none(),
            "no package"
        );
        assert!(expand_rerun("run {tests}", &Failure::default(), &Format::Go).is_none());
        let mut flood = failure((0..5).map(|i| test("p", &format!("T{i}"), "")).collect());
        flood.overflow = true;
        assert!(expand_rerun("run {tests}", &flood, &Format::Go).is_none());
        // A build failure names the package only.
        let build = Failure {
            failed_packages: vec!["p/bids".into()],
            ..Failure::default()
        };
        assert_eq!(
            expand_rerun("go test {packages}", &build, &Format::Go).unwrap(),
            "go test p/bids"
        );
        assert!(expand_rerun("go test -run {tests}", &build, &Format::Go).is_none());
    }
}
