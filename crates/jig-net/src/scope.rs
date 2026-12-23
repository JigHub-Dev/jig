//! The grammar of scopes, and whether a token's scopes grant something. Each program decides what it asks
//! for; nothing here knows the operations.
//!
//! - `all:<what>`: every project, and the server as a whole.
//! - `project:<name>:<what>`: that one project.
//! - `project:<name>:land:<trunk>`: `land` on one trunk of that project. `<trunk>` is a trunk name
//!   (`jig_types::trunk::valid_name`), which never has a `:`.
//!
//! `<what>` is a class or an operation (lowercase letters and `_`), or `*`; `admin` grants everything. A
//! project or trunk name has no `:`, so the number of segments and the keywords decide the meaning. A scope
//! that is not of this grammar grants nothing, and is no error: it may be somebody else's.

/// What a request acts on, for matching the place of a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At<'a> {
    /// One project: `all:…` and `project:<name>:…` grant it.
    Project(&'a str),
    /// The whole server: only `all:…` grants it.
    Global,
    /// An operation that names no project and is answered per project: any scope allows it, and what it
    /// answers is filtered to what the scopes reach.
    Any,
}

/// The place a scope grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place<'a> {
    All,
    Project(&'a str),
}

/// The same rule the store applies to a project name: 1-128 letters, digits, `-`, `_` or `.`, not
/// starting with `.`. In particular it has no `:` and cannot be `*`.
fn valid_project_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_what(what: &str) -> bool {
    what == "*" || (!what.is_empty() && what.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}

/// Reads a scope of the grammar. `None` for anything else.
fn parse(scope: &str) -> Option<(Place<'_>, &str)> {
    let mut parts = scope.split(':');
    let (place, what) = match (parts.next()?, parts.next()?, parts.next(), parts.next()) {
        ("all", what, None, None) => (Place::All, what),
        ("project", name, Some(what), None) if valid_project_name(name) => {
            (Place::Project(name), what)
        }
        _ => return None,
    };
    valid_what(what).then_some((place, what))
}

/// Reads `project:<name>:land:<trunk>` as `(name, trunk)`.
fn parse_trunk(scope: &str) -> Option<(&str, &str)> {
    let (name, trunk) = scope.strip_prefix("project:")?.split_once(":land:")?;
    (valid_project_name(name) && jig_types::trunk::valid_name(trunk).is_ok())
        .then_some((name, trunk))
}

/// Whether `scope` is written in the grammar.
pub fn is_valid(scope: &str) -> bool {
    parse(scope).is_some() || parse_trunk(scope).is_some()
}

/// The `(project, trunk)` that `scopes` name one by one.
pub fn trunk_scopes(scopes: &[String]) -> impl Iterator<Item = (&str, &str)> {
    scopes.iter().filter_map(|s| parse_trunk(s))
}

/// The trunks of `project` that `scopes` name one by one. [`permits`] never counts these scopes, so a
/// program that does not ask for them here grants nothing by them. The project's name ignores ASCII
/// case; the trunk's does not.
pub fn trunks_of<'a>(scopes: &'a [String], project: &str) -> Vec<&'a str> {
    trunks_where(scopes, |name| name.eq_ignore_ascii_case(project))
}

/// [`trunks_of`] for a program that has already written each name as it is stored.
pub fn trunks_of_exact<'a>(scopes: &'a [String], project: &str) -> Vec<&'a str> {
    trunks_where(scopes, |name| name == project)
}

fn trunks_where(scopes: &[String], same: impl Fn(&str) -> bool) -> Vec<&str> {
    scopes
        .iter()
        .filter_map(|s| parse_trunk(s))
        .filter(|(name, _)| same(name))
        .map(|(_, trunk)| trunk)
        .collect()
}

/// Whether some scope of `scopes` grants at `at` one of `whats` (the names a program accepts for what it
/// is about to do, such as its class and its operation). `*` and `admin` grant any. A project's name
/// ignores ASCII case, and only that: no Unicode folding.
pub fn permits(scopes: &[String], whats: &[&str], at: At<'_>) -> bool {
    granted(scopes, whats, at, |a, b| a.eq_ignore_ascii_case(b))
}

/// [`permits`] for a program that has already written each name as it is stored: it may still hold
/// two projects that differ only in case, and each scope reaches its own.
pub fn permits_exact(scopes: &[String], whats: &[&str], at: At<'_>) -> bool {
    granted(scopes, whats, at, |a, b| a == b)
}

fn granted(scopes: &[String], whats: &[&str], at: At<'_>, same: fn(&str, &str) -> bool) -> bool {
    scopes.iter().any(|scope| {
        let Some((place, what)) = parse(scope) else {
            return false;
        };
        let place_ok = match (at, place) {
            (At::Any, _) | (_, Place::All) => true,
            (At::Project(project), Place::Project(name)) => same(name, project),
            (At::Global, Place::Project(_)) => false,
        };
        place_ok && (what == "*" || what == "admin" || whats.contains(&what))
    })
}

#[cfg(test)]
mod case_tests {
    use super::*;

    #[test]
    fn a_project_name_ignores_ascii_case_and_nothing_else() {
        let mine = [
            "project:a.foo:read".to_string(),
            "project:A.Foo:land:v2".to_string(),
        ];
        for same in ["a.foo", "A.Foo", "a.FOO"] {
            assert!(permits(&mine, &["read"], At::Project(same)), "{same}");
            assert_eq!(trunks_of(&mine, same), ["v2"], "{same}");
        }
        for other in [
            "b.foo",
            "B.Foo",
            "b.FOO",
            "a.fo",
            "a.fooo",
            "aa.foo",
            "a-foo",
            "a.fo\u{f6}",
        ] {
            assert!(!permits(&mine, &["read"], At::Project(other)), "{other}");
            assert!(trunks_of(&mine, other).is_empty(), "{other}");
        }
        // The Kelvin sign folds to "k" in Unicode, not here.
        let k = ["project:k:read".to_string()];
        assert!(permits(&k, &["read"], At::Project("K")));
        assert!(!permits(&k, &["read"], At::Project("\u{212a}")));
        assert!(!permits_exact(&mine, &["read"], At::Project("A.Foo")));
        assert!(trunks_of_exact(&mine, "a.foo").is_empty());
    }
}
