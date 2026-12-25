use crate::review::{Action, ScanSection, Source, effective_scan, parse_scan};

fn section(toml: &str) -> ScanSection {
    parse_scan(toml)
        .expect("valid")
        .expect("there is a section")
}

#[test]
fn no_section_is_no_section() {
    assert!(parse_scan("").unwrap().is_none());
    assert!(parse_scan("[land]\nallow = []\n").unwrap().is_none());
}

#[test]
fn every_field_is_read() {
    let s = section(
        r#"
        [scan]
        env = "block"
        keys = "warn"
        email = "off"
        ip = "block"
        home = "warn"
        people = "block"
        out = ["docs/internal/**"]
        public_warning = false
        public_warning_off = ["tests/**"]

        [[scan.pattern]]
        name = "ticket"
        regex = "ACME-[0-9]+"
        action = "warn"

        [[scan.allow]]
        class = "ticket"
        path = "tests/**"
        value = "ACME-0"
        reason = "made up"
        "#,
    );
    let e = effective_scan(Some(&s));
    assert_eq!(e.source, Source::Project);
    assert_eq!(
        (e.env, e.keys, e.keys_content),
        (Action::Block, Action::Warn, Action::Warn)
    );
    assert_eq!(
        (e.email, e.ip, e.home, e.people),
        (Action::Off, Action::Block, Action::Warn, Action::Block)
    );
    assert_eq!(e.out, ["docs/internal/**"]);
    assert_eq!(e.pattern[0].name, "ticket");
    assert_eq!(e.allow[0].reason, "made up");
    assert!(!e.public_warning);
    assert_eq!(e.public_warning_off, ["tests/**"]);
}

#[test]
fn without_rules_nothing_is_stopped_nor_warned() {
    let none = effective_scan(None);
    assert_eq!(none.source, Source::None);
    assert_eq!(
        (none.env, none.keys, none.keys_content),
        (Action::Off, Action::Off, Action::Off)
    );
    assert!(!none.public_warning);
}

#[test]
fn the_section_wins_whole() {
    let s = section("[scan]\nenv = \"off\"\n");
    let e = effective_scan(Some(&s));
    assert_eq!(e.source, Source::Project);
    assert_eq!((e.env, e.keys), (Action::Off, Action::Off));
    assert!(!e.public_warning);
}

#[test]
fn the_public_warning_is_on_only_when_the_section_asks() {
    for (toml, warns) in [
        ("[scan]\n", false),
        ("[scan]\nemail = \"block\"\n", false),
        ("[scan]\nenv = \"warn\"\n", true),
        ("[scan]\nkeys = \"block\"\n", true),
        ("[scan]\nkeys = \"block\"\npublic_warning = false\n", false),
        ("[scan]\npublic_warning = true\n", true),
        ("[scan]\npublic_warning_off = [\".env\"]\n", false),
    ] {
        let s = section(toml);
        assert_eq!(effective_scan(Some(&s)).public_warning, warns, "{toml}");
    }
}

#[test]
fn an_expression_stays_within_re2() {
    let pattern = |regex: &str| {
        format!("[[scan.pattern]]\nname = \"a\"\nregex = '{regex}'\naction = \"warn\"\n")
    };
    for fine in [
        r"(?i)ab\z",
        r"(?P<n>a)(?<m>b)",
        r"[[:alpha:]_-]+",
        r"[]a-z]x",
        r"[^]&]x",
        r"\[a&&b\]",
        r"a--b&&c",
        r"\bword\b",
        r"[\[\]]x",
    ] {
        parse_scan(&pattern(fine)).expect(fine);
    }
    for rust_only in [
        r"[a-z&&[^x]]",
        r"[\w--_]",
        r"[[a]b]",
        r"(?x) a b",
        r"(?i-u)a",
        r"\<a",
        r"\b{start}a",
        r"(a)\1",
        r"a(?=b)",
    ] {
        let error = parse_scan(&pattern(rust_only)).expect_err(rust_only);
        assert!(error.contains("regex"), "{rust_only} -> {error}");
    }
}

#[test]
fn a_bad_section_says_what_is_wrong() {
    let allow = |class: &str, path: &str, more: &str| {
        format!("[[scan.allow]]\nclass = \"{class}\"\npath = \"{path}\"\n{more}\n")
    };
    let pattern = |name: &str, regex: &str| {
        format!("[[scan.pattern]]\nname = \"{name}\"\nregex = '{regex}'\naction = \"warn\"\n")
    };
    for (toml, said) in [
        ("[scan]\nenv = \"yes\"\n".to_string(), "block"),
        ("[scan]\nenvv = \"off\"\n".to_string(), "envv"),
        ("[scan]\nout = [\"a//b\"]\n".to_string(), "out"),
        (
            "[scan]\npublic_warning_off = [\"/a\"]\n".to_string(),
            "public_warning_off",
        ),
        (pattern("", "x"), "name"),
        (pattern("a:b", "x"), "name"),
        (pattern("keys", "x"), "keys"),
        (pattern("a", "("), "regex"),
        (pattern("a", "x*"), "regex"),
        (
            format!("{}{}", pattern("a", "x"), pattern("a", "y")),
            "repetido",
        ),
        (
            "[[scan.pattern]]\nname = \"a\"\nregex = \"x\"\n".to_string(),
            "action",
        ),
        (allow("nope", "a", "reason = \"r\""), "nope"),
        (allow("keys", "a", "reason = \"  \""), "reason"),
        (allow("keys", "a", ""), "reason"),
        (allow("keys", "/a", "reason = \"r\""), "path"),
        (allow("keys", "a", "reason = \"r\"\nvalue = \"(\""), "value"),
    ] {
        let error = parse_scan(&toml).expect_err(&toml);
        assert!(error.contains(said), "{toml} -> {error}");
    }
}
