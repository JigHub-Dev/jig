//! Whatever an output names, a line built from it holds nothing a shell reads.

use jig_heal::{Format, expand_rerun, parse_failure};

#[test]
fn fuzz_runner_output_into_rerun() {
    let atoms = [
        "a",
        "Z",
        "0",
        "_",
        ".",
        ":",
        "/",
        "-",
        "@",
        "%",
        "+",
        "=",
        ",",
        " ",
        "$",
        "`",
        "'",
        "\"",
        ";",
        "&",
        "|",
        "(",
        ")",
        "<",
        ">",
        "\\",
        "*",
        "?",
        "!",
        "#",
        "~",
        "{",
        "}",
        "[",
        "]",
        "\t",
        "é",
        "\u{2028}",
        "\r",
        "{test}",
        "{packages}",
        "--",
        "$(x)",
        "\\n",
        "\\u001b",
    ];
    let mut s: u64 = 0x9e3779b97f4a7c15;
    let mut next = move |n: usize| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % n as u64) as usize
    };
    let templates = [
        "cargo test -p {crate} {target} -- {tests_space}",
        "go test {packages} -run {test}",
        "go test {packages} -run '{tests_re}'",
        "run {packages} {tests_space}",
        "run {package} {test}",
    ];
    let (mut tried, mut built) = (0u64, 0u64);
    for _ in 0..20_000 {
        let mut word = |max: usize| {
            let mut w = String::new();
            for _ in 0..1 + next(max) {
                w.push_str(if next(3) == 0 {
                    atoms[next(atoms.len())]
                } else {
                    atoms[next(13)]
                });
            }
            w
        };
        let (n, p, t) = (word(8), word(6), word(5));
        let (n2, p2) = (word(8), word(6));
        let outputs = [
            (
                Format::Cargo,
                format!(
                    "test {n} ... FAILED\nerror: test failed, to rerun pass `-p {p} --test {t}`\ntest {n2} ... FAILED\nerror: test failed, to rerun pass `-p {p2} --lib`\nerror: could not compile `{p}`\n"
                ),
            ),
            (
                Format::Go,
                format!("--- FAIL: {n} (0s)\nFAIL\t{p}\t1s\n--- FAIL: {n2} (0s)\nFAIL\t{p2}\t1s\n"),
            ),
            (
                Format::Go,
                format!("{{\"Action\":\"fail\",\"Package\":\"{p}\",\"Test\":\"{n}\"}}\n"),
            ),
            (
                Format::Vitest,
                format!(" FAIL  {p} > {n}\n FAIL  {p2} > {n2}\n"),
            ),
            (
                Format::Playwright,
                format!("  1) [chromium] > {p}:1:1 > {n}\n  1) {p2}:1:1 \u{203a} {n2} ----\n"),
            ),
            (Format::Tap, format!("not ok 1 - {n}\nnot ok 2 - {n2}\n")),
            (
                Format::Junit,
                format!("<testcase classname=\"{p}\" name=\"{n}\"><failure/></testcase>"),
            ),
        ];
        for (fmt, out) in &outputs {
            let f = parse_failure(fmt, out);
            for tpl in templates {
                tried += 1;
                let Some(line) = expand_rerun(tpl, &f, fmt) else {
                    continue;
                };
                built += 1;
                let mut l = line.clone();
                if l.starts_with("rc=0") {
                    l = l
                        .replace("rc=0; ( ", "")
                        .replace(" ) || rc=$?; ( ", " NEXT ")
                        .replace(" ) || rc=$?; exit $rc", "");
                }
                if tpl.contains("'{tests_re}'") {
                    l = l
                        .replace("'^(", "")
                        .replace(")$'", "")
                        .replace("\\.", ".")
                        .replace("\\+", "+")
                        .replace('|', ",");
                }
                assert!(
                    l.chars()
                        .all(|c| c.is_ascii_alphanumeric() || " _.:/-@%+=,".contains(c)),
                    "UNSAFE template={tpl} line={line:?} out={out:?}"
                );
            }
        }
    }
    eprintln!("FUZZ tried={tried} built={built}");
}
