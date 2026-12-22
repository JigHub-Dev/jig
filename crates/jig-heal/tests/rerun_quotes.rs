//! No rerun template turns a test name into a command: each one is tried in a real shell.
#![cfg(unix)]

use std::time::Instant;

use jig_heal::{FailedTest, Failure, Format, TestId, expand_rerun, unquoted_list_placeholder};

#[test]
fn quote_check_bypasses() {
    let dir = std::env::temp_dir().join(format!("q73-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let evil = dir.join("evil");
    let mark = dir.join("mark");
    std::fs::write(&evil, format!("#!/bin/sh\necho RAN > {}\n", mark.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
    let t = |n: &str| FailedTest {
        id: TestId {
            package: "p".into(),
            name: n.into(),
            target: String::new(),
        },
        locations: vec![],
        text: String::new(),
    };
    let f = Failure {
        tests: vec![t("a"), t("./evil")],
        ..Failure::default()
    };
    for tpl in [
        "true {tests}",
        "true \\'{tests}\\'",
        "true \"a'b\" {tests}",
        "cat <<E\n{tests}\nE",
        "true \"$(true {tests})\"",
        "sh -c 'true {tests}'",
        "bash -lc 'true {tests}'",
        "env sh -c 'true {tests}'",
        "echo x | xargs -I@ sh -c 'true {tests}'",
        "eval 'true {tests}'",
        "sh -c \"true '{tests}'\"",
        "true '{tests}' '{tests}' {tests}",
        "sh -c $'true {tests}'",
        "bash -c -- 'true {tests}'",
        "sh -ce 'true {tests}'",
        "bash -c -e 'true {tests}'",
        "sh -c ''\"true {tests}\"",
        "sh -c \"\"'true {tests}'",
        "bash <<< 'true {tests}'",
        "echo 'true {tests}' | sh",
        "trap 'true {tests}' EXIT",
        "# don't\ntrue {tests}",
        "true # it's\ntrue {tests}",
        "cat <<E\n'\nE\ntrue {tests}",
        "X='true {tests}'; eval \"$X\"",
        "find . -maxdepth 0 -exec sh -c 'true {tests}' \\;",
        "sh -c \"$(echo 'true {tests}')\"",
        "bash <(echo 'true {tests}')",
        ". <(echo 'true {tests}')",
        "source <(echo 'true {tests}')",
        "sh -\"c\" 'true {tests}'",
        "sh -''c 'true {tests}'",
        "sh \"-\"c 'true {tests}'",
        "e''val 'true {tests}'",
        "ev\"al\" 'true {tests}'",
        "t\"\"rap 'true {tests}' EXIT",
        "sh ${X:--c} 'true {tests}'",
        "sh $-c 'true {tests}'",
        "flock --command 'true {tests}' lk",
        "script -q --command 'true {tests}' /dev/null",
        "awk 'BEGIN{system(\"true {tests}\")}'",
        "perl -e 'system(q(true {tests}))'",
        "make -s t T='{tests}'",
        "env -S 'bash -c \"true {tests}\"'",
        "find . -maxdepth 0 -exec sh -c 'true {tests}' '{}' +",
    ] {
        let _ = std::fs::remove_file(&mark);
        let flagged = unquoted_list_placeholder(tpl).is_some();
        match expand_rerun(tpl, &f, &Format::Cargo) {
            None => {}
            Some(line) => {
                let _ = std::process::Command::new("bash")
                    .args(["-c", &line])
                    .current_dir(&dir)
                    .stdin(std::process::Stdio::null())
                    .output();
                assert!(!mark.exists(), "a name ran as a command: {flagged} {tpl:?}");
            }
        }
    }
}

/// Control characters through every parser.
#[test]
fn names_are_clean_in_every_parser() {
    use jig_heal::{Format, failing_tests, parse_failure};
    let e = "x\u{1b}]0;o\u{7}y\u{1b}[31mz\u{9b}31m\u{2028}w\u{202e}v";
    let j = "x\\n\\u001b]0;o\\u0007y\\r\\u009b31m\\u2028w\\u202ev";
    let pat =
        Format::parse(r"^BAD (?P<package>[^|]*)\|(?P<test>.*)\|(?P<file>[^:]*):(?P<line>\d+)$")
            .unwrap();
    let cases = [
        (
            Format::Cargo,
            format!(
                "test {e} ... FAILED\nerror: test failed, to rerun pass `-p {e} --test {e}`\nerror: could not compile `{e}`\n---- {e} stdout ----\nthread 'x' panicked at src/{e}.rs:1:1:\n"
            ),
        ),
        (
            Format::Go,
            format!(
                "--- FAIL: {e} (0s)\n    {e}_test.go:3: m\nFAIL\t{e}\t1s\n# {e}\n./{e}.go:1:1: x\n"
            ),
        ),
        (
            Format::Go,
            format!(
                "{{\"Action\":\"fail\",\"Package\":\"{j}\",\"Test\":\"{j}\"}}\n{{\"Action\":\"fail\",\"Package\":\"q{j}\"}}\n"
            ),
        ),
        (
            Format::Vitest,
            format!(" FAIL  {e}.ts > {e}\n   \u{276f} {e}.ts:1:1\n"),
        ),
        (
            Format::Playwright,
            format!("  1) [c] \u{203a} {e}.ts:1:1 \u{203a} {e} \n"),
        ),
        (Format::Tap, format!("not ok 1 - {e}\n  at: {e}.js:1\n")),
        (
            Format::Junit,
            format!(
                "<testcase classname=\"{e}&#10;&#27;\" name=\"{e}&#10;&#27;\" file=\"{e}\"><failure message=\"m\">x</failure></testcase>"
            ),
        ),
        (pat, format!("BAD {e}|{e}|{e}.rs:4\n")),
    ];
    let dirty = |s: &str| {
        s.chars()
            .any(|c| (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{202e}'))
    };
    for (i, (f, out)) in cases.iter().enumerate() {
        let r = parse_failure(f, out);
        let mut all: Vec<String> = r.labels();
        all.extend(r.failed_packages.clone());
        for l in r
            .extra
            .iter()
            .chain(r.tests.iter().flat_map(|t| &t.locations))
        {
            all.push(l.file.clone());
            all.push(l.package.clone());
        }
        all.extend(failing_tests(out));
        let bad: Vec<&String> = all
            .iter()
            .filter(|s| dirty(s) || s.contains('\n'))
            .collect();
        assert!(bad.is_empty(), "case {i}: {bad:?}");
    }
}

/// Time to read the largest result a runner can sign.
#[test]
fn a_result_of_2mb_is_read_in_time() {
    use jig_heal::{Format, parse_failure};
    let mut o = String::new();
    let mut i = 0;
    while o.len() < 1_900_000 {
        o.push_str(&format!("{{\"Action\":\"fail\",\"Package\":\"p{i}\"}}\n{{\"Action\":\"output\",\"Package\":\"p{i}\"}}\n"));
        i += 1;
    }
    let t = Instant::now();
    let f = parse_failure(&Format::Go, &o);
    assert!(f.failed_packages.len() <= 30);
    assert!(t.elapsed().as_secs() < 20, "{:?}", t.elapsed());
}
