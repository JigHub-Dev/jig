//! The grammar of scopes, and whether a token's scopes grant something. Each program decides what it asks
//! for; nothing here knows the operations.
//!
//! - `all:<what>`: every project, and the server as a whole.
//! - `project:<name>:<what>`: that one project.
//!
//! `<what>` is a class or an operation (lowercase letters and `_`), or `*`; `admin` grants everything. A
//! project name has no `:`, so the number of segments and the keyword decide the meaning. A scope that is
//! not of this grammar grants nothing, and is no error: it may be somebody else's.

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

/// Whether `scope` is written in the grammar.
pub fn is_valid(scope: &str) -> bool {
    parse(scope).is_some()
}

/// Whether some scope of `scopes` grants at `at` one of `whats` (the names a program accepts for what it
/// is about to do, such as its class and its operation). `*` and `admin` grant any.
pub fn permits(scopes: &[String], whats: &[&str], at: At<'_>) -> bool {
    scopes.iter().any(|scope| {
        let Some((place, what)) = parse(scope) else {
            return false;
        };
        let place_ok = match (at, place) {
            (At::Any, _) | (_, Place::All) => true,
            (At::Project(project), Place::Project(name)) => name == project,
            (At::Global, Place::Project(_)) => false,
        };
        place_ok && (what == "*" || what == "admin" || whats.contains(&what))
    })
}
