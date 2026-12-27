//! What `jig push` does to the content of one file version: publish it, possibly with literal
//! replacements, or leave it out. Pure and deterministic: the result depends only on the destination
//! path, the bytes and the rules.
//!
//! Secrets (private keys, tokens of known shape and `name = value` credentials) are never replaced.
//! They leave the version out unless the `[scan]` in force lets them go, and then their paths are
//! named. Personal data (addresses, public IPs, home folders, working
//! notes) is only looked for when the project has push rules. Long random words are counted, never
//! blocking. Exceptions (`<project>.allow`) are per class, path and value.
// The command that calls this is not wired yet.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use jig_core::Glob;
#[cfg(test)]
use jig_core::review::{ASSIGNED, PRIVATE_KEY, TOKEN};
use jig_core::review::{entropy, homes, mails, public_ips, secrets, utf16};
use jig_scan::is_blocked_path;
use jig_types::RelPath;
use jig_types::lang::Text;
use jig_types::msg;
use regex::bytes::{Regex, RegexBuilder};

// lang:begin
// The classes of what stays behind. The Spanish one is the value: it is kept in the cache, given in
// `--json` and compared; `shown` says it in the language of the person.
pub(crate) const PRIVATE_KEY_CLASS: Text = msg!(es: "clave privada", en: "private key");
pub(crate) const TOKEN_CLASS: Text = msg!(es: "token", en: "token");
pub(crate) const ASSIGNED_CLASS: Text = msg!(es: "clave=valor", en: "key=value");
pub(crate) const EMAIL_CLASS: Text = msg!(es: "correo", en: "email address");
pub(crate) const PUBLIC_IP_CLASS: Text = msg!(es: "IP pública", en: "public IP");
pub(crate) const HOME_CLASS: Text = msg!(es: "ruta de una cuenta", en: "home folder path");
pub(crate) const WORK_NOTE_CLASS: Text =
    msg!(es: "nota interna de trabajo", en: "internal work note");
pub(crate) const ENTROPY_CLASS: Text =
    msg!(es: "cadena de mucha entropía", en: "high-entropy string");
pub(crate) const REPEATED_CUT_CLASS: Text = msg!(es: "título repetido", en: "repeated title");
pub(crate) const CUT_CLASS: Text = msg!(es: "corte", en: "cut");
pub(crate) const PERSON_CLASS: Text = msg!(es: "nombre de persona", en: "name of a person");
pub(crate) const REDACTED_CLASS: Text =
    msg!(es: "nota no disponible en el origen", en: "note not available at the origin");
pub(crate) const CONTROL_CLASS: Text = msg!(es: "caracteres de control", en: "control characters");
pub(crate) const TOO_LONG_CLASS: Text = msg!(es: "demasiado largo", en: "too long");
/// How every reason why a symlink stays here begins.
pub(crate) const LINK_CLASS: Text = msg!(es: "enlace simbólico", en: "symlink");
pub(crate) const LINK_UNSUPPORTED_CLASS: Text = msg!(es: "enlace simbólico: el destino no los admite todavía", en: "symlink: the destination does not take them yet");
pub(crate) const LINK_OUTSIDE_CLASS: Text =
    msg!(es: "enlace simbólico que sale del proyecto", en: "symlink that leaves the project");
/// May go on with the class of what keeps the target here, in parentheses.
pub(crate) const LINK_BLOCKED_CLASS: Text = msg!(es: "enlace simbólico con un destino que no puede salir", en: "symlink with a target that cannot be sent");
/// The class of a rule of `<project>.private` is this and the name of the rule.
const PRIVATE_CLASS: Text = msg!(es: "privado", en: "private");

const CLASSES: [Text; 17] = [
    PRIVATE_KEY_CLASS,
    TOKEN_CLASS,
    ASSIGNED_CLASS,
    EMAIL_CLASS,
    PUBLIC_IP_CLASS,
    HOME_CLASS,
    WORK_NOTE_CLASS,
    ENTROPY_CLASS,
    REPEATED_CUT_CLASS,
    CUT_CLASS,
    PERSON_CLASS,
    REDACTED_CLASS,
    CONTROL_CLASS,
    TOO_LONG_CLASS,
    LINK_UNSUPPORTED_CLASS,
    LINK_OUTSIDE_CLASS,
    LINK_BLOCKED_CLASS,
];

/// A class as a person reads it. One jig does not know (a name from a rules file) stays as it is.
pub(crate) fn shown(class: &str) -> String {
    if let Some(known) = CLASSES.iter().find(|known| known.es == class) {
        return known.get().to_string();
    }
    let of_rule = class.strip_prefix(PRIVATE_CLASS.es);
    if let Some(name) = of_rule.and_then(|rest| rest.strip_prefix(": ")) {
        return format!("{}: {name}", PRIVATE_CLASS.get());
    }
    let target = class
        .strip_prefix(LINK_BLOCKED_CLASS.es)
        .and_then(|rest| rest.strip_prefix(" ("))
        .and_then(|rest| rest.strip_suffix(')'));
    match target {
        Some(inner) => format!("{} ({})", LINK_BLOCKED_CLASS.get(), shown(inner)),
        None => class.to_string(),
    }
}
// lang:end

const EMAIL: &str = EMAIL_CLASS.es;
const PUBLIC_IP: &str = PUBLIC_IP_CLASS.es;
const HOME: &str = HOME_CLASS.es;
const WORK_NOTE: &str = WORK_NOTE_CLASS.es;
const ENTROPY: &str = ENTROPY_CLASS.es;
const REPEATED_CUT: &str = REPEATED_CUT_CLASS.es;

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
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    /// Versions left out; `omitted` counts each once per class that left it out.
    pub omitted_versions: u64,
    pub replaced: BTreeMap<String, u64>,
    pub omitted: BTreeMap<String, u64>,
    pub excepted: BTreeMap<String, u64>,
    pub entropy: u64,
    pub entropy_paths: BTreeSet<String>,
    /// The paths published with a key inside.
    #[serde(default)]
    pub secret_paths: BTreeSet<String>,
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
    /// Whether a version with a key inside leaves: `[scan]` says `off` or `warn`.
    pub keys_pass: bool,
    /// `[[scan.allow]]` of `keys`: where, and which value (all of the file without one).
    pub admitted: Vec<(Glob, Option<regex::Regex>)>,
    /// Whether `.env` files, and key files, leave by their name; `[[scan.allow]]` of either
    /// class without a value lets its own (`true` for `env`).
    pub lets_env: bool,
    pub lets_keys: bool,
    pub admitted_names: Vec<(bool, Glob)>,
}

/// Whether the security rules block `path`, as they would in a `land`.
pub(crate) fn is_secret(path: &str) -> bool {
    RelPath::new(path).is_ok_and(|p| is_blocked_path(&p))
}

/// The rule lines of a file with their numbers.
fn rule_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.trim_end_matches('\r')))
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
}

// lang:begin
fn compile(file: &'static str, line: usize, expr: &str) -> Result<Regex, RulesError> {
    let fail = |msg: String| RulesError { file, line, msg };
    let found = RegexBuilder::new(expr)
        .case_insensitive(true)
        .multi_line(true)
        .build()
        .map_err(|e| fail(e.to_string()))?;
    if found.is_match(b"") {
        let msg = msg!(es: "la expresión casa con el texto vacío", en: "the expression matches the empty text");
        return Err(fail(msg.get().into()));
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
                let msg = msg!(es: "se esperaba nombre<TAB>expresión", en: "expected name<TAB>expression");
                let msg = msg.get().into();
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
                let msg = msg!(es: "se esperaba clase<TAB>expresión de ruta<TAB>expresión de valor", en: "expected class<TAB>path expression<TAB>value expression");
                return Err(fail(msg.get().into()));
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
                    let msg = msg!(es: "se esperaba clase<TAB>expresión<TAB>reemplazo o corte<TAB>ruta<TAB>título", en: "expected class<TAB>expression<TAB>replacement or corte<TAB>path<TAB>title");
                    let msg = msg.get().into();
                    return Err(RulesError { file, line, msg });
                }
            }
        }
        rules.strict = [private, allow, replace]
            .iter()
            .any(|t| rule_lines(t).next().is_some());
        Ok(rules)
    }

    // lang:end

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
        // A file that leaves by its name is not looked into, and is named.
        let named = is_secret(path) && self.takes(path);
        let mut keyed = named;
        for (class, value) in secrets(seen) {
            if self.admits(path, value) {
                *stats.excepted.entry(class.into()).or_default() += 1;
            } else if self.keys_pass || named {
                keyed = true;
            } else {
                self.judge(class, path, value, &mut blocked, stats);
            }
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
        if keyed {
            stats.secret_paths.insert(path.to_string());
        }
        Outcome::Publish(out)
    }

    /// Whether a file named like a secret goes out.
    pub fn takes(&self, path: &str) -> bool {
        let name = jig_types::zone_key(path.rsplit('/').next().unwrap_or(path));
        let env = name == ".env" || name.starts_with(".env.");
        let lets = if env { self.lets_env } else { self.lets_keys };
        lets || (self.admitted_names.iter())
            .any(|(of_env, at)| *of_env == env && at.matches_exact(path))
    }

    fn admits(&self, path: &str, value: &[u8]) -> bool {
        let value = String::from_utf8_lossy(value);
        self.admitted.iter().any(|(at, only)| {
            at.matches_exact(path) && only.as_ref().is_none_or(|only| only.is_match(&value))
        })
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

static NOTES: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        "docs",
        r"-noche|(?-u:\b)HECHO @[0-9]|(?-u:\b)BACKLOG(:| «)"
    ))
});

fn personal(text: &[u8]) -> impl Iterator<Item = (&'static str, &[u8])> {
    let mail = mails(text).map(|m| (EMAIL, m));
    let ips = public_ips(text).map(|m| (PUBLIC_IP, m));
    let homes = homes(text).map(|m| (HOME, m));
    let notes = NOTES.find_iter(text).map(|m| (WORK_NOTE, m.as_bytes()));
    mail.chain(ips).chain(homes).chain(notes)
}

static LONG: LazyLock<Regex> = LazyLock::new(|| fixed(r"[A-Za-z0-9+/_=-]{32,}"));
static DIGESTS: LazyLock<Regex> =
    LazyLock::new(|| fixed(r"sha256:[0-9a-f]{64}|h1:[A-Za-z0-9+/=]{44}"));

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
    fn every_class_is_shown_in_the_language_in_force_and_kept_in_spanish() {
        use jig_types::lang::{Lang, enter};
        let pairs = [
            (PRIVATE_KEY, "private key"),
            (TOKEN, "token"),
            (ASSIGNED, "key=value"),
            (EMAIL, "email address"),
            (PUBLIC_IP, "public IP"),
            (HOME, "home folder path"),
            (WORK_NOTE, "internal work note"),
            (ENTROPY, "high-entropy string"),
            (REPEATED_CUT, "repeated title"),
            ("corte", "cut"),
            ("nombre de persona", "name of a person"),
            (
                "nota no disponible en el origen",
                "note not available at the origin",
            ),
            ("caracteres de control", "control characters"),
            ("demasiado largo", "too long"),
            (
                "enlace simbólico: el destino no los admite todavía",
                "symlink: the destination does not take them yet",
            ),
            (
                "enlace simbólico que sale del proyecto",
                "symlink that leaves the project",
            ),
            (
                "enlace simbólico con un destino que no puede salir",
                "symlink with a target that cannot be sent",
            ),
            (
                "enlace simbólico con un destino que no puede salir (privado: nombre)",
                "symlink with a target that cannot be sent (private: nombre)",
            ),
            ("privado: nombre", "private: nombre"),
            ("casa", "casa"),
        ];
        for (kept, english) in pairs {
            assert_eq!(shown(kept), kept);
            let _english = enter(Some(Lang::En));
            assert_eq!(shown(kept), english);
        }
        for known in CLASSES {
            assert!(
                pairs.iter().any(|(kept, _)| *kept == known.es),
                "{}",
                known.es
            );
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

    #[test]
    fn keys_leave_only_when_scan_lets_them_and_their_paths_are_named() {
        let body = format!("key = {KEY}\n");
        let mut rules = ContentRules::parse("", "", "").unwrap();
        let mut stats = Stats::default();
        assert!(matches!(
            rules.apply("a.txt", body.as_bytes(), &mut stats),
            Outcome::Omit(_)
        ));
        assert!(stats.secret_paths.is_empty());

        rules.admitted = vec![(Glob::new("tests/**").unwrap(), None)];
        assert!(matches!(
            rules.apply("tests/a.txt", body.as_bytes(), &mut stats),
            Outcome::Publish(_)
        ));
        assert!(stats.secret_paths.is_empty());

        rules.keys_pass = true;
        assert!(matches!(
            rules.apply("a.txt", body.as_bytes(), &mut stats),
            Outcome::Publish(_)
        ));
        assert_eq!(stats.secret_paths, BTreeSet::from(["a.txt".to_string()]));
    }
}
