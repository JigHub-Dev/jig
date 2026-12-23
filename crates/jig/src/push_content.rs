//! What `jig push` does to the content of one file version: publish it, possibly with literal
//! replacements, or leave it out. Pure and deterministic: the result depends only on the destination
//! path, the bytes and the rules.
//!
//! Secrets (private keys, tokens of known shape and `name = value` credentials) always leave the
//! version out and are never replaced. Personal data (addresses, public IPs, home folders, working
//! notes) is only looked for when the project has push rules. Long random words are counted, never
//! blocking. Exceptions (`<project>.allow`) are per class, path and value.
// The command that calls this is not wired yet.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::LazyLock;

use regex::bytes::{Regex, RegexBuilder};

const PRIVATE_KEY: &str = "clave privada";
const TOKEN: &str = "token";
const ASSIGNED: &str = "clave=valor";
const EMAIL: &str = "correo";
const PUBLIC_IP: &str = "IP pública";
const HOME: &str = "ruta de una cuenta";
const WORK_NOTE: &str = "nota interna de trabajo";
const ENTROPY: &str = "cadena de mucha entropía";
const REPEATED_CUT: &str = "título repetido";

#[derive(Debug, PartialEq, Eq)]
pub struct RulesError {
    pub file: &'static str,
    pub line: usize,
    pub msg: String,
}

impl std::fmt::Display for RulesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.msg)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome<'a> {
    Publish(Cow<'a, [u8]>),
    /// The class of the first finding; the value is never kept.
    Omit(String),
}

/// Counts per class, without any value. `entropy_paths` is for a report that stays on this machine.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Versions left out; `omitted` counts each once per class that left it out.
    pub omitted_versions: u64,
    pub replaced: BTreeMap<String, u64>,
    pub omitted: BTreeMap<String, u64>,
    pub excepted: BTreeMap<String, u64>,
    pub entropy: u64,
    pub entropy_paths: BTreeSet<String>,
}

impl Stats {
    pub fn merge(&mut self, other: Stats) {
        for (into, from) in [
            (&mut self.replaced, other.replaced),
            (&mut self.omitted, other.omitted),
            (&mut self.excepted, other.excepted),
        ] {
            for (class, n) in from {
                *into.entry(class).or_default() += n;
            }
        }
        self.omitted_versions += other.omitted_versions;
        self.entropy += other.entropy;
        self.entropy_paths.extend(other.entropy_paths);
    }
}

struct Replace {
    class: String,
    find: Regex,
    with: String,
}

struct Allow {
    class: String,
    path: regex::Regex,
    value: regex::Regex,
}

#[derive(Default)]
pub struct ContentRules {
    private: Vec<(String, Regex)>,
    allow: Vec<Allow>,
    replace: Vec<Replace>,
    cuts: Vec<(String, String)>,
    /// Whether personal data is looked for: set when any rules file has a rule. The caller sets it
    /// too when the project has a path list.
    pub strict: bool,
}

/// The rule lines of a file with their numbers.
fn rule_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.trim_end_matches('\r')))
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
}

fn compile(file: &'static str, line: usize, expr: &str) -> Result<Regex, RulesError> {
    let fail = |msg: String| RulesError { file, line, msg };
    let found = RegexBuilder::new(expr)
        .case_insensitive(true)
        .multi_line(true)
        .build()
        .map_err(|e| fail(e.to_string()))?;
    if found.is_match(b"") {
        return Err(fail("the expression matches the empty text".into()));
    }
    Ok(found)
}

impl ContentRules {
    /// The text of `<project>.private`, `.allow` and `.replace`; a missing file is an empty text.
    pub fn parse(private: &str, allow: &str, replace: &str) -> Result<ContentRules, RulesError> {
        let mut rules = ContentRules::default();
        for (line, text) in rule_lines(private) {
            let file = ".private";
            let Some((name, expr)) = text.split_once('\t') else {
                let msg = "expected name<TAB>expression".into();
                return Err(RulesError { file, line, msg });
            };
            let found = compile(file, line, expr)?;
            rules.private.push((format!("privado: {name}"), found));
        }
        for (line, text) in rule_lines(allow) {
            let file = ".allow";
            let fail = |msg: String| RulesError { file, line, msg };
            let mut parts = text.splitn(3, '\t');
            let (Some(class), Some(path), Some(value)) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(fail(
                    "expected class<TAB>path expression<TAB>value expression".into(),
                ));
            };
            rules.allow.push(Allow {
                class: class.to_string(),
                path: regex::Regex::new(path).map_err(|e| fail(e.to_string()))?,
                value: regex::Regex::new(value).map_err(|e| fail(e.to_string()))?,
            });
        }
        for (line, text) in rule_lines(replace) {
            let file = ".replace";
            let parts: Vec<&str> = text.split('\t').collect();
            match parts[..] {
                ["corte", path, title] => rules.cuts.push((path.into(), title.into())),
                [class, expr, with] => rules.replace.push(Replace {
                    class: class.into(),
                    find: compile(file, line, expr)?,
                    with: with.into(),
                }),
                _ => {
                    let msg = "expected class<TAB>expression<TAB>replacement or \
                               corte<TAB>path<TAB>title"
                        .into();
                    return Err(RulesError { file, line, msg });
                }
            }
        }
        rules.strict = [private, allow, replace]
            .iter()
            .any(|t| rule_lines(t).next().is_some());
        Ok(rules)
    }

    /// The class of the private rule that `text` breaks, for texts that are not files.
    pub fn private_class(&self, text: &str) -> Option<String> {
        self.private
            .iter()
            .find(|(_, r)| r.is_match(text.as_bytes()))
            .map(|(class, _)| class.clone())
    }

    /// `path` is the destination path, after any rename.
    pub fn apply<'a>(&self, path: &str, bytes: &'a [u8], stats: &mut Stats) -> Outcome<'a> {
        let decoded = utf16(bytes);
        let binary = decoded.is_some()
            || std::str::from_utf8(bytes).is_err()
            || (bytes.contains(&0) && ![".go", ".js", ".sql"].iter().any(|e| path.ends_with(e)));

        // Secrets are looked for before any replacement, so that no rule can hide one.
        let seen = decoded.as_deref().unwrap_or(bytes);
        let mut blocked = Vec::new();
        for (class, value) in secrets(seen) {
            self.judge(class, path, value, &mut blocked, stats);
        }
        if !blocked.is_empty() {
            return omit(blocked, stats);
        }

        let mut out = Cow::Borrowed(bytes);
        let mut replaced = BTreeMap::new();
        if !binary {
            for (at, title) in &self.cuts {
                if at != path {
                    continue;
                }
                let ends = cut_points(&out, title);
                match ends[..] {
                    [] => {}
                    [end] => {
                        out = Cow::Owned(out[..end].to_vec());
                        *replaced.entry("corte".to_string()).or_default() += 1;
                    }
                    _ => return omit(vec![REPEATED_CUT.into()], stats),
                }
            }
            if let Some(changed) = self.substitute(path, &out, &mut replaced) {
                out = Cow::Owned(changed);
            }
        }

        let seen = decoded.as_deref().unwrap_or(&out);
        for (class, rule) in &self.private {
            for m in rule.find_iter(seen) {
                self.judge(class, path, m.as_bytes(), &mut blocked, stats);
            }
        }
        if self.strict && !binary {
            for (class, value) in personal(seen) {
                self.judge(class, path, value, &mut blocked, stats);
            }
        }
        if !blocked.is_empty() {
            return omit(blocked, stats);
        }

        if !binary && !path.ends_with("go.sum") && !path.ends_with("package-lock.json") {
            let mut random = false;
            for value in random_words(seen) {
                if self.allowed(ENTROPY, path, value) {
                    *stats.excepted.entry(ENTROPY.into()).or_default() += 1;
                } else {
                    random = true;
                    stats.entropy += 1;
                }
            }
            if random {
                stats.entropy_paths.insert(path.to_string());
            }
        }
        for (class, n) in replaced {
            *stats.replaced.entry(class).or_default() += n;
        }
        Outcome::Publish(out)
    }

    fn allowed(&self, class: &str, path: &str, value: &[u8]) -> bool {
        let value = String::from_utf8_lossy(value);
        self.allow
            .iter()
            .any(|a| a.class == class && a.path.is_match(path) && a.value.is_match(&value))
    }

    fn judge(
        &self,
        class: &str,
        path: &str,
        value: &[u8],
        blocked: &mut Vec<String>,
        stats: &mut Stats,
    ) {
        if self.allowed(class, path, value) {
            *stats.excepted.entry(class.into()).or_default() += 1;
        } else if !blocked.iter().any(|b| b == class) {
            blocked.push(class.into());
        }
    }

    /// One pass: the leftmost match wins and, at the same start, the first rule. A match that an
    /// exception of the rule's class admits stays as it is.
    fn substitute(
        &self,
        path: &str,
        text: &[u8],
        counts: &mut BTreeMap<String, u64>,
    ) -> Option<Vec<u8>> {
        let mut next: Vec<Option<(usize, usize)>> = self
            .replace
            .iter()
            .map(|r| r.find.find(text).map(|m| (m.start(), m.end())))
            .collect();
        let mut out = Vec::new();
        let mut copied = 0;
        loop {
            for (rule, found) in self.replace.iter().zip(&mut next) {
                if found.is_some_and(|(start, _)| start < copied) {
                    *found = rule
                        .find
                        .find_at(text, copied)
                        .map(|m| (m.start(), m.end()));
                }
            }
            let first = next
                .iter()
                .enumerate()
                .filter_map(|(i, m)| m.map(|(start, end)| (start, i, end)))
                .min();
            let Some((start, i, end)) = first else { break };
            let rule = &self.replace[i];
            let value = &text[start..end];
            if start == end || self.allowed(&rule.class, path, value) {
                let from = end.max(start + 1);
                next[i] = (from <= text.len())
                    .then(|| rule.find.find_at(text, from))
                    .flatten()
                    .map(|m| (m.start(), m.end()));
                continue;
            }
            out.extend_from_slice(&text[copied..start]);
            out.extend_from_slice(&in_the_case_of(value, &rule.with));
            *counts.entry(rule.class.clone()).or_default() += 1;
            copied = end;
        }
        (copied > 0).then(|| {
            out.extend_from_slice(&text[copied..]);
            out
        })
    }
}

fn omit<'a>(classes: Vec<String>, stats: &mut Stats) -> Outcome<'a> {
    stats.omitted_versions += 1;
    for class in &classes {
        *stats.omitted.entry(class.clone()).or_default() += 1;
    }
    Outcome::Omit(classes.into_iter().next().unwrap_or_default())
}

/// `with` in the case of what it replaces: all capitals, first letter capital, or as written.
fn in_the_case_of<'a>(found: &[u8], with: &'a str) -> Cow<'a, [u8]> {
    let found = String::from_utf8_lossy(found);
    let capitals = found.chars().any(char::is_uppercase) && !found.chars().any(char::is_lowercase);
    if capitals && found.chars().count() > 1 {
        return Cow::Owned(with.to_uppercase().into_bytes());
    }
    let mut rest = with.chars();
    match rest.next() {
        Some(first) if found.starts_with(char::is_uppercase) => Cow::Owned(
            first
                .to_uppercase()
                .chain(rest)
                .collect::<String>()
                .into_bytes(),
        ),
        _ => Cow::Borrowed(with.as_bytes()),
    }
}

fn utf16(bytes: &[u8]) -> Option<Vec<u8>> {
    let big = match bytes {
        [0xff, 0xfe, ..] => false,
        [0xfe, 0xff, ..] => true,
        _ => return None,
    };
    let rest = &bytes[2..];
    let unit = if big {
        u16::from_be_bytes
    } else {
        u16::from_le_bytes
    };
    let units = rest.as_chunks::<2>().0.iter().map(|pair| unit(*pair));
    let text: String = char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    Some(text.into_bytes())
}

/// Where the content ends for each line that is exactly `title`: before the line end that precedes it.
fn cut_points(text: &[u8], title: &str) -> Vec<usize> {
    let mut at = 0usize;
    let mut ends = Vec::new();
    for line in text.split_inclusive(|b| *b == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        if body.strip_suffix(b"\r").unwrap_or(body) == title.as_bytes() {
            ends.push(at.saturating_sub(1));
        }
        at += line.len();
    }
    ends
}

fn fixed(expr: &str) -> Regex {
    Regex::new(expr).expect("a fixed expression compiles")
}

static KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| fixed(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"));
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?-u:\b)(?:ghp_[A-Za-z0-9]{36}|gh[ousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{60,}",
        r"|glpat-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|sk_live_[A-Za-z0-9]{20,}",
        r"|sk-ant-[A-Za-z0-9_-]{30,}|sk-proj-[A-Za-z0-9_-]{30,}|npm_[A-Za-z0-9]{36}",
        r"|xox[abprs]-[A-Za-z0-9-]{20,}|AIza[0-9A-Za-z_-]{35}|re_[A-Za-z0-9]{8}_[A-Za-z0-9]{20,}",
        r"|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})(?-u:\b)",
    ))
});
const SECRET_NAME: &str =
    r"(?:password|passwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credential)";
/// A quoted value given to a name that says it is a credential.
static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    fixed(&format!(
        r#"(?i){SECRET_NAME}[\w.-]*["']?[ \t]*(?::=|=>|=|:)[ \t]*["']([^"'\s]{{8,}})["']"#
    ))
});
/// The same without quotes, only as a whole line of a settings file.
static BARE: LazyLock<Regex> = LazyLock::new(|| {
    fixed(&format!(
        r#"(?im)^[ \t]*(?:export[ \t]+|-[ \t]+)?[\w.-]*{SECRET_NAME}[\w.-]*[ \t]*[=:][ \t]*([^\s"'#(){{}}\[\];,<>$&|]{{8,}})[ \t\r]*(?:#.*)?$"#
    ))
});

/// A value that could be a credential and is not a placeholder, a name or a type.
fn looks_secret(value: &[u8]) -> bool {
    value.iter().any(u8::is_ascii_digit)
        && value.iter().any(u8::is_ascii_alphabetic)
        // Routes, URNs and addresses of a service name a place, not a credential.
        && !matches!(value.first(), Some(b'$' | b'{' | b'<' | b'%' | b'/'))
        && !value.starts_with(b"urn:")
        && !(value.starts_with(b"http") && !value.contains(&b'@'))
        && entropy(value) >= 3.0
}

fn secrets(text: &[u8]) -> impl Iterator<Item = (&'static str, &[u8])> {
    let keys = KEY_BLOCK
        .find_iter(text)
        .map(|m| (PRIVATE_KEY, m.as_bytes()));
    let tokens = TOKENS.find_iter(text).map(|m| (TOKEN, m.as_bytes()));
    let assigned = [&QUOTED, &BARE]
        .into_iter()
        .flat_map(move |r| r.captures_iter(text))
        .filter_map(|c| c.get(1))
        .map(|m| m.as_bytes())
        .filter(|v| looks_secret(v))
        .map(|v| (ASSIGNED, v));
    keys.chain(tokens).chain(assigned)
}

static MAIL: LazyLock<Regex> =
    LazyLock::new(|| fixed(r"[A-Za-z0-9._%+-]+@([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,})"));
static SAFE_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?i)(?:(^|\.)(example|test|invalid|localhost)(\.[a-z]{2,})?$",
        r"|(^|\.)(ejemplo\.com|example\.(com|org|net))$|\.(service|zip|rev)$)",
    ))
});
static IPV4: LazyLock<Regex> = LazyLock::new(|| fixed(r"[0-9]{1,3}(?:\.[0-9]{1,3}){3}"));
static HOMES: LazyLock<Regex> = LazyLock::new(|| fixed(r"/(?:Users|home)/[A-Za-z][\w.-]+"));
static NOTES: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        "docs",
        r"-noche|(?-u:\b)HECHO @[0-9]|(?-u:\b)BACKLOG(:| «)"
    ))
});

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn public(address: &[u8]) -> bool {
    let Some(ip) = std::str::from_utf8(address)
        .ok()
        .and_then(|a| a.parse::<Ipv4Addr>().ok())
    else {
        return false;
    };
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

fn personal(text: &[u8]) -> impl Iterator<Item = (&'static str, &[u8])> {
    let mail = MAIL
        .captures_iter(text)
        .filter(|c| !SAFE_DOMAIN.is_match(&c[1]))
        .filter_map(|c| c.get(0))
        .map(|m| (EMAIL, m.as_bytes()));
    let ips = IPV4
        .find_iter(text)
        .filter(move |m| {
            let joined = |b: Option<&u8>| b.is_some_and(|b| word(*b) || *b == b'.');
            !joined(text[..m.start()].last()) && !joined(text.get(m.end())) && public(m.as_bytes())
        })
        .map(|m| (PUBLIC_IP, m.as_bytes()));
    let homes = HOMES
        .find_iter(text)
        .filter(move |m| {
            !text[..m.start()]
                .last()
                .is_some_and(|b| word(*b) || b"}./-".contains(b))
        })
        .map(|m| (HOME, m.as_bytes()));
    let notes = NOTES.find_iter(text).map(|m| (WORK_NOTE, m.as_bytes()));
    mail.chain(ips).chain(homes).chain(notes)
}

static LONG: LazyLock<Regex> = LazyLock::new(|| fixed(r"[A-Za-z0-9+/_=-]{32,}"));
static DIGESTS: LazyLock<Regex> =
    LazyLock::new(|| fixed(r"sha256:[0-9a-f]{64}|h1:[A-Za-z0-9+/=]{44}"));

fn entropy(value: &[u8]) -> f64 {
    let mut seen = [0u32; 256];
    for b in value {
        seen[usize::from(*b)] += 1;
    }
    let len = value.len() as f64;
    seen.iter()
        .filter(|n| **n > 0)
        .map(|n| {
            let p = f64::from(*n) / len;
            -p * p.log2()
        })
        .sum()
}

fn random_words(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    // Digests are blanked by skipping the words that overlap one.
    let digests: Vec<(usize, usize)> = DIGESTS
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect();
    LONG.find_iter(text)
        .filter(move |m| {
            let v = m.as_bytes();
            !digests.iter().any(|(s, e)| m.start() < *e && *s < m.end())
                && v.iter().any(u8::is_ascii_digit)
                && v.iter().any(u8::is_ascii_lowercase)
                && v.iter().any(u8::is_ascii_uppercase)
                && v.iter().filter(|b| **b == b'/').count() < 3
                && entropy(v) > 4.5
        })
        .map(|m| m.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every sentinel is split so that this file passes its own filter.
    const KEY: &str = concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345");
    const IP: &str = concat!("203.0", ".99.7");
    const PUBLIC: &str = concat!("8.8", ".4.4");
    const HOUSE: &str = concat!("/Us", "ers/marta/x");
    const NOTE: &str = concat!("HECHO ", "@3");
    const MAIL_TO: &str = concat!("marta", "@", "correo.net");

    fn text(out: Outcome) -> String {
        match out {
            Outcome::Publish(b) => String::from_utf8(b.into_owned()).unwrap(),
            Outcome::Omit(class) => panic!("left out: {class}"),
        }
    }

    #[test]
    fn without_rule_files_only_the_fixed_filters_apply() {
        let rules = ContentRules::parse("", "", "").unwrap();
        let mut stats = Stats::default();
        let plain = format!("{MAIL_TO} {PUBLIC} {HOUSE} {NOTE} {IP}");
        assert_eq!(
            text(rules.apply("a.md", plain.as_bytes(), &mut stats)),
            plain
        );
        let pem = concat!("-----BEGIN RSA ", "PRIVATE KEY-----\nxx\n");
        let jwt = concat!(
            "eyJ",
            "hbGciOiJIUzI1NiJ9.",
            "eyJ",
            "zdWIiOiIxMjM0In0.c2lnbmF0dXJl"
        );
        let quoted = concat!("let api_key = \"", "q8Zr41mTx0Lp\";");
        let bare = concat!("export DB_PASSWORD=", "q8Zr41mTx0Lp");
        for (body, class) in [
            (KEY, TOKEN),
            (pem, PRIVATE_KEY),
            (jwt, TOKEN),
            (quoted, ASSIGNED),
            (bare, ASSIGNED),
        ] {
            assert_eq!(
                rules.apply("a.env", body.as_bytes(), &mut stats),
                Outcome::Omit(class.into()),
                "{class}"
            );
        }
        assert_eq!(stats.omitted[TOKEN], 2);
        assert_eq!(stats.omitted[ASSIGNED], 2);
    }

    #[test]
    fn code_that_only_names_a_credential_passes() {
        let rules = ContentRules::parse("", "", "").unwrap();
        let mut stats = Stats::default();
        for body in [
            "let token = self.next_token();",
            "pub secret_key: Option<String>,",
            "password = \"changeme\"",
            "API_KEY=${API_KEY}",
            "token: token_kind,",
            "const tokenRoute = \"/api/v1/token-uses\"",
            "PasswordTransport = \"urn:oasis:names:tc:2.0:ac\"",
            "token_url = \"https://id.example.com/oauth2/token\"",
        ] {
            assert_eq!(text(rules.apply("a.rs", body.as_bytes(), &mut stats)), body);
        }
    }

    #[test]
    fn replacements_are_counted_and_nothing_replaced_leaks() {
        let replace = format!(
            "IP\t{}\t192.0.2.1\ncasa\t/Users/[a-z]+\t/srv/dev\nnombre\tmar(ta)?\tana\n",
            IP.replace('.', r"\.")
        );
        let rules = ContentRules::parse("", "", &replace).unwrap();
        let mut stats = Stats::default();
        let body = format!("Marta {IP} {IP} {HOUSE}");
        let out = text(rules.apply("a.md", body.as_bytes(), &mut stats));
        assert_eq!(out, "Ana 192.0.2.1 192.0.2.1 /srv/dev/x");
        assert_eq!(stats.replaced["IP"], 2);
        assert_eq!(stats.replaced["casa"], 1);
        assert_eq!(stats.replaced["nombre"], 1);
    }

    #[test]
    fn a_replacement_takes_the_case_of_what_it_replaces() {
        let rules = ContentRules::parse("", "", "nombre\tmarta\tana ruiz\n").unwrap();
        let mut stats = Stats::default();
        let out = text(rules.apply("a.md", b"MARTA Marta marta", &mut stats));
        assert_eq!(out, "ANA RUIZ Ana ruiz ana ruiz");
    }

    #[test]
    fn what_an_exception_admits_is_not_replaced() {
        let allow = "nombre\t_test\\.go$\t^marta$\n";
        let rules = ContentRules::parse("", allow, "nombre\tmarta\tana\n").unwrap();
        let mut stats = Stats::default();
        assert_eq!(
            text(rules.apply("a_test.go", b"marta", &mut stats)),
            "marta"
        );
        assert_eq!(text(rules.apply("a.go", b"marta", &mut stats)), "ana");
        assert_eq!(stats.replaced["nombre"], 1);
    }

    #[test]
    fn a_replacement_never_hides_a_secret_and_personal_data_blocks_under_rules() {
        let rules = ContentRules::parse("", "", "x\tghp_\tzz\n").unwrap();
        let mut stats = Stats::default();
        assert_eq!(
            rules.apply("a.md", KEY.as_bytes(), &mut stats),
            Outcome::Omit(TOKEN.into())
        );
        for (body, class) in [(MAIL_TO, EMAIL), (PUBLIC, PUBLIC_IP), (HOUSE, HOME)] {
            assert_eq!(
                rules.apply("a.md", body.as_bytes(), &mut stats),
                Outcome::Omit(class.into())
            );
        }
        assert!(stats.replaced.is_empty());
        assert_eq!(stats.omitted_versions, 4);
        let both = format!("{MAIL_TO} {PUBLIC}");
        rules.apply("a.md", both.as_bytes(), &mut stats);
        assert_eq!((stats.omitted[EMAIL], stats.omitted[PUBLIC_IP]), (2, 2));
        assert_eq!(stats.omitted_versions, 5);
    }

    #[test]
    fn the_private_list_and_the_exceptions_work_by_class_and_path() {
        let allow = "correo\t_test\\.go$\t.\ntoken\t_test\\.go$\t^ghp_\n";
        let rules = ContentRules::parse("nombre\tzacar[ií]as\n", allow, "").unwrap();
        let mut stats = Stats::default();
        let body = format!("{MAIL_TO} {KEY}");
        assert_eq!(
            text(rules.apply("a_test.go", body.as_bytes(), &mut stats)),
            body
        );
        assert_eq!(stats.excepted[EMAIL], 1);
        assert_eq!(stats.excepted[TOKEN], 1);
        assert_eq!(
            rules.apply("a.go", body.as_bytes(), &mut stats),
            Outcome::Omit(TOKEN.into())
        );
        assert_eq!(
            rules.apply("a_test.go", "ZACARÍAS".as_bytes(), &mut stats),
            Outcome::Omit("privado: nombre".into())
        );
        assert_eq!(
            rules.private_class("de zacarias").as_deref(),
            Some("privado: nombre")
        );
    }

    #[test]
    fn exceptions_apply_to_private_matches_by_class_and_path() {
        let allow = "privado: nombre\t^docs/\t^zacarias$\n";
        let rules = ContentRules::parse("nombre\tzacarias\n", allow, "").unwrap();
        let mut stats = Stats::default();
        assert_eq!(
            text(rules.apply("docs/a.md", b"zacarias", &mut stats)),
            "zacarias"
        );
        assert_eq!(stats.excepted["privado: nombre"], 1);
        assert_eq!(
            rules.apply("src/a.md", b"zacarias", &mut stats),
            Outcome::Omit("privado: nombre".into())
        );
    }

    #[test]
    fn a_cut_keeps_what_is_above_the_title_once() {
        let rules = ContentRules::parse("", "", "corte\tdocs/API.md\t## Notas\n").unwrap();
        let mut stats = Stats::default();
        let out = text(rules.apply("docs/API.md", b"a\n\n## Notas\nb\n", &mut stats));
        assert_eq!(out, "a\n");
        assert_eq!(
            rules.apply("docs/API.md", b"## Notas\n## Notas\n", &mut stats),
            Outcome::Omit(REPEATED_CUT.into())
        );
    }

    #[test]
    fn random_words_are_counted_and_do_not_block() {
        let rules = ContentRules::parse("", "", "").unwrap();
        let mut stats = Stats::default();
        let body = concat!("aB3dE5fG7hJ9kL1mN2pQ4rS6tU8vW0xY", "zAcDeFgH");
        assert_eq!(text(rules.apply("a.rs", body.as_bytes(), &mut stats)), body);
        assert_eq!(stats.entropy, 1);
        assert!(stats.entropy_paths.contains("a.rs"));
    }

    #[test]
    fn expressions_that_need_looking_around_are_refused_with_their_line() {
        for bad in ["x\ta(?=b)\tc\n", "x\t(a)\\1\tc\n", "x\ta*\tc\n"] {
            let e = ContentRules::parse("", "", &format!("# why\n{bad}"))
                .err()
                .unwrap();
            assert_eq!((e.file, e.line), (".replace", 2));
        }
    }
}
