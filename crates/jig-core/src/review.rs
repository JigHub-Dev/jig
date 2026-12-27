//! `[scan]` of `jig.toml` (jig 309): what a change may not carry, and the one rule that says what is in
//! force in a project. Client and server both ask [`effective_scan`].

// lang:file

use jig_types::{msg, tr};
use serde::{Deserialize, Serialize};

use crate::Glob;
pub use crate::find::{Finder, Finding, Words, named};
pub use crate::personal::{homes, mails, public_ips};
pub use crate::secrets::{ASSIGNED, PRIVATE_KEY, TOKEN, entropy, secrets, utf16};

/// The classes of the factory; a `[[scan.pattern]]` cannot take one of these names.
pub const CLASSES: [&str; 7] = ["env", "keys", "email", "ip", "home", "people", "out"];

/// What a finding does.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// Nothing is looked for.
    #[default]
    Off,
    /// The change enters and the answer says it.
    Warn,
    /// The change does not enter.
    Block,
}

/// One `[[scan.pattern]]`: a pattern of the project that may be published.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PatternSetting {
    /// Its class in warnings and exceptions.
    pub name: String,
    /// The expression.
    pub regex: String,
    /// What a match does.
    pub action: Action,
}

/// One `[[scan.allow]]`: a permanent exception.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AllowSetting {
    /// A factory class or the name of a pattern.
    pub class: String,
    /// Path pattern.
    pub path: String,
    /// Expression over the value found; every value when absent.
    pub value: Option<String>,
    /// Why it is not a finding.
    pub reason: String,
}

/// The `[scan]` table as written. What is not written is `None`, so that a section that only turns the
/// public warning off can be told from one that states rules.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanSection {
    /// `.env` and `.env.*`.
    pub env: Option<Action>,
    /// Key files and keys written inside files and texts.
    pub keys: Option<Action>,
    /// E-mail addresses.
    pub email: Option<Action>,
    /// Public IP addresses.
    pub ip: Option<Action>,
    /// Home folders of the machine.
    pub home: Option<Action>,
    /// Names of the people of the change.
    pub people: Option<Action>,
    /// Paths that do not enter.
    pub out: Option<Vec<String>>,
    /// The project's own patterns.
    pub pattern: Option<Vec<PatternSetting>>,
    /// Exceptions.
    pub allow: Option<Vec<AllowSetting>>,
    /// The warning of a `.env` or a key in a public project. Not written, it is on only where `env`
    /// or `keys` is `warn` or `block`.
    pub public_warning: Option<bool>,
    /// Paths without that warning.
    pub public_warning_off: Vec<String>,
}

impl ScanSection {
    /// Whether it states any rule; the two keys of the public warning are not rules.
    pub fn has_rules(&self) -> bool {
        [
            self.env,
            self.keys,
            self.email,
            self.ip,
            self.home,
            self.people,
        ]
        .iter()
        .any(Option::is_some)
            || self.out.is_some()
            || self.pattern.is_some()
            || self.allow.is_some()
    }

    /// Checks patterns, expressions and exceptions; the message names what is wrong.
    pub fn validate(&self) -> Result<(), String> {
        for path in self.out.iter().flatten() {
            glob("[scan] out", path)?;
        }
        for path in &self.public_warning_off {
            glob("[scan] public_warning_off", path)?;
        }
        let mut names: Vec<&str> = Vec::new();
        for (i, p) in self.pattern.iter().flatten().enumerate() {
            let at = tr!(es: "[[scan.pattern]] n.º {}", en: "[[scan.pattern]] #{}", i + 1);
            if p.name.trim().is_empty() || p.name.contains(':') {
                return Err(
                    tr!(es: "{at}: name no puede estar vacío ni llevar ':'", en: "{at}: name cannot be empty or contain ':'"),
                );
            }
            if CLASSES.contains(&p.name.as_str()) {
                return Err(
                    tr!(es: "{at}: name '{}' ya es una clase de jig", en: "{at}: name '{}' is already a jig class", p.name),
                );
            }
            if names.contains(&p.name.as_str()) {
                return Err(
                    tr!(es: "{at}: name '{}' está repetido", en: "{at}: name '{}' is repeated", p.name),
                );
            }
            names.push(&p.name);
            if expression(&format!("{at}: regex"), &p.regex)?.is_match("") {
                return Err(
                    tr!(es: "{at}: regex casa con el texto vacío", en: "{at}: regex matches the empty text"),
                );
            }
        }
        for (i, a) in self.allow.iter().flatten().enumerate() {
            let at = tr!(es: "[[scan.allow]] n.º {}", en: "[[scan.allow]] #{}", i + 1);
            let class = a.class.as_str();
            if !CLASSES.contains(&class) && !names.contains(&class) {
                return Err(
                    tr!(es: "{at}: la class '{class}' no existe ({} o el name de un [[scan.pattern]])", en: "{at}: class '{class}' does not exist ({} or the name of a [[scan.pattern]])",
                        CLASSES.join(", ")
                    ),
                );
            }
            glob(&format!("{at}: path"), &a.path)?;
            if let Some(value) = &a.value {
                expression(&format!("{at}: value"), value)?;
            }
            if a.reason.trim().is_empty() {
                return Err(
                    tr!(es: "{at}: reason no puede estar vacío", en: "{at}: reason cannot be empty"),
                );
            }
        }
        Ok(())
    }
}

fn glob(at: &str, pattern: &str) -> Result<(), String> {
    Glob::new(pattern)
        .map(drop)
        .map_err(|e| format!("{at}: {e}"))
}

/// An expression of `[scan]`: what both this `regex` and RE2 read the same way, so a client in Go agrees.
fn expression(at: &str, text: &str) -> Result<regex::Regex, String> {
    let found = regex::Regex::new(text).map_err(|e| format!("{at}: {e}"))?;
    match beyond_re2(text) {
        Some(what) => Err(tr!(es: "{at}: {what} no es de RE2", en: "{at}: {what} is not RE2")),
        None => Ok(found),
    }
}

/// The first syntax of a valid expression that only Rust's `regex` has: set operations and nested
/// classes, the flags `x`, `R` and `u`, and the word edges `\<`, `\>`, `\b{...}`.
fn beyond_re2(text: &str) -> Option<&'static str> {
    let mut in_class = false;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        if c == '\\' {
            let next = &rest[1..];
            if next.starts_with(['<', '>']) || next.starts_with("b{") || next.starts_with("B{") {
                return Some(msg!(es: "el borde de palabra (\\<, \\>, \\b{...})", en: "word boundaries (\\<, \\>, \\b{...})").get());
            }
            taken += next.chars().next().map_or(0, char::len_utf8);
        } else if in_class {
            if rest.starts_with("[:") {
                taken = rest.find(":]").map_or(taken, |at| at + 2);
            } else if c == '[' || ["&&", "--", "~~"].iter().any(|op| rest.starts_with(op)) {
                return Some(msg!(es: "una clase anidada o una operación entre clases", en: "a nested class or an operation between classes").get());
            } else if c == ']' {
                in_class = false;
            }
        } else if c == '[' {
            in_class = true;
            // A `]` right at the start is a literal.
            taken += usize::from(rest[1..].starts_with('^'));
            taken += usize::from(rest[taken..].starts_with(']'));
        } else if let Some(group) = rest.strip_prefix("(?") {
            let flags = group.split([')', ':', '<', 'P']).next().unwrap_or_default();
            if flags.contains(['x', 'R', 'u']) {
                return Some(msg!(es: "la marca x, R o u", en: "the x, R or u flag").get());
            }
        }
        rest = &rest[taken..];
    }
    None
}

/// The `[scan]` of the text of a `jig.toml`, validated; `None` when it has no such table.
pub fn parse_scan(jig_toml: &str) -> Result<Option<ScanSection>, String> {
    #[derive(Deserialize)]
    struct Only {
        scan: Option<ScanSection>,
    }
    let found: Only = toml::from_str(jig_toml).map_err(|e| e.to_string())?;
    if let Some(section) = &found.scan {
        section.validate()?;
    }
    Ok(found.scan)
}

/// Where the rules in force come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Source {
    /// The `[scan]` of the trunk.
    #[serde(rename = "jig.toml")]
    Project,
    /// No rule is written: nothing is stopped.
    #[serde(rename = "none")]
    None,
}

/// What is in force in a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Effective {
    /// Where it comes from.
    pub source: Source,
    /// `.env` files.
    pub env: Action,
    /// Key files, by name.
    pub keys: Action,
    /// Keys written inside files and texts.
    pub keys_content: Action,
    /// E-mail addresses.
    pub email: Action,
    /// Public IP addresses.
    pub ip: Action,
    /// Home folders.
    pub home: Action,
    /// Names of people.
    pub people: Action,
    /// Paths that do not enter.
    pub out: Vec<String>,
    /// The project's own patterns.
    pub pattern: Vec<PatternSetting>,
    /// Exceptions.
    pub allow: Vec<AllowSetting>,
    /// Whether a public project is warned of a `.env` or a key that enters.
    pub public_warning: bool,
    /// Paths without that warning.
    pub public_warning_off: Vec<String>,
}

/// The `[scan]` of the trunk when it states any rule, whole (what it does not say is off); else
/// nothing is stopped. The public warning keys apply either way.
pub fn effective_scan(section: Option<&ScanSection>) -> Effective {
    let written = section.cloned().unwrap_or_default();
    let mut found = Effective {
        source: Source::None,
        env: Action::Off,
        keys: Action::Off,
        keys_content: Action::Off,
        email: Action::Off,
        ip: Action::Off,
        home: Action::Off,
        people: Action::Off,
        out: Vec::new(),
        pattern: Vec::new(),
        allow: Vec::new(),
        public_warning: written.public_warning.unwrap_or_else(|| {
            [written.env, written.keys]
                .iter()
                .any(|rule| rule.is_some_and(|a| a != Action::Off))
        }),
        public_warning_off: written.public_warning_off.clone(),
    };
    if written.has_rules() {
        found.source = Source::Project;
        found.env = written.env.unwrap_or_default();
        found.keys = written.keys.unwrap_or_default();
        found.keys_content = found.keys;
        found.email = written.email.unwrap_or_default();
        found.ip = written.ip.unwrap_or_default();
        found.home = written.home.unwrap_or_default();
        found.people = written.people.unwrap_or_default();
        found.out = written.out.unwrap_or_default();
        found.pattern = written.pattern.unwrap_or_default();
        found.allow = written.allow.unwrap_or_default();
    }
    found
}

/// What applies while a `[scan]` cannot be read: `.env` and key files are stopped by name.
pub fn unreadable_scan() -> Effective {
    Effective {
        env: Action::Block,
        keys: Action::Block,
        public_warning: true,
        ..effective_scan(None)
    }
}
