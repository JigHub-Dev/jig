//! What a token may do: every operation belongs to a class, and a scope grants a class (or one
//! operation) on all projects or on one.
//!
//! Scope grammar, with a fixed keyword in front so that a project name can never be taken for a
//! wildcard:
//!
//! - `all:<what>`: every project, and the operations of the whole server.
//! - `project:<name>:<what>`: that one project.
//!
//! `<what>` is a class (`read`, `note`, `approve`, `land`, `run`, `create`, `runners`, `trunk`, `redact`, `admin`), one operation
//! (`log`) or `*`; `admin` grants every class. Examples: `all:read`, `project:demo:land`,
//! `project:demo:cat`, `project:all:read` (the project named `all`).
//!
//! A project name has no `:` (see `valid_project_name`), so the number of segments and the keyword
//! decide the meaning; nothing is guessed. Anything else is an unknown scope: it grants nothing and
//! `Authenticator` drops it.

/// A group of operations that a scope grants together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Reading: log, show, diff, cat, tree, blame, why, search, events, markers, board, stats, cuts…
    Read,
    /// Adding observations to a change already in the trunk.
    Note,
    /// Deciding an approval.
    Approve,
    /// The life of a working folder and entering changes (`start`… `land`, `release`).
    Land,
    /// Running verification jobs as a runner (P16); it grants nothing else.
    Run,
    /// Making new projects: empty (`project_create`), imported (`import`, `git_import`) or a copy of one
    /// that exists (P6; whoever copies also needs `read` on the source). On one project it lets the token
    /// make the project of that name.
    Create,
    /// Revoking the runners of a project (`runner_revoke`), so that nobody needs `admin` for it.
    Runners,
    /// Creating, moving and deleting markers (`mark_create`, `mark_move`, `mark_delete`; P2), and
    /// creating, closing and grafting trunks (`trunk_create`, `trunk_close`, `graft`; P1). Moving or deleting a protected marker also needs the operation `mark_protected`
    /// (`project:<name>:mark_protected`, or `admin`).
    Trunk,
    /// Withdrawing content with a tombstone (reserved for P10: no operation yet).
    #[allow(dead_code)]
    Redact,
    /// Pushing from Git, exporting, repairing, collecting garbage: whatever touches the server's own files.
    Admin,
}

impl Class {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Class::Read => "read",
            Class::Note => "note",
            Class::Approve => "approve",
            Class::Land => "land",
            Class::Run => "run",
            Class::Create => "create",
            Class::Runners => "runners",
            Class::Trunk => "trunk",
            Class::Redact => "redact",
            Class::Admin => "admin",
        }
    }
}

/// The class of an operation. `None` for a name the server does not know.
pub(crate) fn class_of(op: &str) -> Option<Class> {
    Some(match op {
        "ping" | "projects" | "folders" | "queue" | "runs" | "tests" | "board"
        | "resolver_status" | "concerns" | "log" | "show" | "diff" | "cat" | "tree" | "blame"
        | "why" | "search" | "events" | "approvals" | "approval" | "approval_policy"
        | "zone_for" | "verify_status" | "photos" | "status" | "git_mirror" | "git_index"
        | "markers" | "derivatives" | "project_info" | "project_copy" | "stats" | "cuts"
        | "cuts_report" | "trunks" | "import_status" | "usage" | "trunk_tree" | "trunk_records"
        | "trunk_blobs" => Class::Read,
        "blob_missing" | "blob_put" => Class::Land,
        "runner_list" | "notices" => Class::Read,
        "runner_claim" | "runner_heartbeat" | "job_tree" | "blob_get" | "runner_result" => {
            Class::Run
        }
        "runner_revoke" => Class::Runners,
        "runner_allow" | "project_org" => Class::Admin,
        "project_create" | "import" | "git_import" => Class::Create,
        "mark_create" | "mark_move" | "mark_delete" | "trunk_create" | "trunk_close" | "graft" => {
            Class::Trunk
        }
        "note" => Class::Note,
        "approve" | "reject" => Class::Approve,
        "start" | "photo" | "sync" | "resolve" | "land" | "revert" | "undo" | "release"
        | "test_result" | "kit" | "reclaim" | "child" | "adopt" | "split" | "authorship"
        | "cuts_resolve" | "presence" | "notice_claim" | "notice_close" => Class::Land,
        "git_push"
        | "git_export"
        | "export"
        | "verify_now"
        | "verify_cancel"
        | "verify_dismiss"
        | "verify_accept_rules"
        | "verify_forget"
        | "repair"
        | "reapply"
        | "gc"
        | "dash"
        | "project_access"
        | "project_quota"
        | "project_delete"
        | "remote_clone"
        | "project_server_exec"
        | "trust"
        // The whole server's state, identities included. Over the network only: the local socket has no
        // classes, and `GET /v1/health` says nothing but that it is up.
        | "health" => Class::Admin,
        _ => return None,
    })
}

/// The class of one request. `child` enters and releases folders, but its `list` and `find` actions only
/// look, so a token that reads may ask them.
pub(crate) fn class_of_request(op: &str, args: &serde_json::Value) -> Option<Class> {
    let action = args.get("action").and_then(serde_json::Value::as_str);
    match (op, action) {
        ("child", Some("list" | "find")) => Some(Class::Read),
        // Rebuilding an index is work of the server, not a look at it.
        ("search", _) if args.get("reindex").and_then(serde_json::Value::as_bool) == Some(true) => {
            Some(Class::Admin)
        }
        _ => class_of(op),
    }
}

/// Whether a request only looks.
pub(crate) fn only_reads(op: &str, args: &serde_json::Value) -> bool {
    matches!(class_of_request(op, args), Some(Class::Read))
}

/// Operations that also need a scope on the whole server besides the one of the project they name:
/// `project_copy` reads one project and makes another, so it asks for `all:create` too;
/// `project_quota` and `project_server_exec` ask for `all:admin`, so whoever administers one project
/// cannot raise its limit nor let it run commands on the server.
pub(crate) fn also_needs(op: &str) -> Option<Class> {
    match op {
        "project_copy" => Some(Class::Create),
        "project_quota" | "project_server_exec" => Some(Class::Admin),
        _ => None,
    }
}

/// What an anonymous reader (no token) may ask of a public project, and what each costs.
///
/// A closed list of reads of the trunk at a fixed `@N`. Left out on purpose: everything about working
/// folders, approvals, review notes, zones, `events` (they carry folders and who works on what),
/// `search` and any heavy read without a bound, `project_info` (it names projects the reader may not
/// see) and everything that changes state. Cost units are what the rate limit spends.
///
/// P4.7 (the index of the Git mirror, for `git clone` without an account): add its read operation
/// here when it exists, as one more entry with its cost. `trunks` (P1) the same.
pub(crate) fn anonymous_cost(op: &str, args: &serde_json::Value) -> Option<u32> {
    let flag = |key: &str| args.get(key).and_then(serde_json::Value::as_bool) == Some(true);
    Some(match op {
        "projects" | "show" | "tree" | "derivatives" | "markers" => 1,
        "log" => 2,
        "cat" if flag("inline") => 4,
        "cat" => 1,
        "diff" if flag("all") => 60,
        "diff" => 3,
        "why" => 4,
        "blame" => 8,
        _ => return None,
    })
}

/// What a read with a token costs of its person's budget; 0 for what is cheap to serve. The answer's
/// size is charged besides.
pub(crate) fn read_cost(op: &str, args: &serde_json::Value) -> u32 {
    let given = |key: &str| args.get(key).is_some_and(|v| !v.is_null() && v != false);
    let range = args.get("tx").and_then(serde_json::Value::as_str);
    match op {
        "diff" if given("all") || range.is_some_and(|t| t.contains("..")) => 60,
        "log" if given("text") => 20,
        "log" if crate::dossier::logq::wants_query(&crate::util::Args(args)) => 10,
        "search" | "stats" => 10,
        "trunk_records" | "trunk_tree" | "trunk_blobs" => 4,
        "diff" | "why" | "blame" => anonymous_cost(op, args).unwrap_or(0),
        "cat" if given("inline") || given("offset") => 4,
        _ => 0,
    }
}

/// Whether `scopes` let their holder change something on `project`.
pub(crate) fn writes_on(scopes: &[String], project: &str) -> bool {
    let at = Where::Project(project);
    [
        Class::Land,
        Class::Note,
        Class::Approve,
        Class::Trunk,
        Class::Admin,
    ]
    .into_iter()
    .any(|class| permits(scopes, class, "", at))
}

/// Operations that are never served over the network, whatever the scope: they hand out a local
/// credential or open a local listener, or they take a path of the server's disk to write into (and,
/// for the Git mirror, a push address that can run commands).
pub(crate) fn local_only(op: &str) -> bool {
    matches!(
        op,
        "dash" | "remote_clone" | "export" | "git_export" | "trust"
    )
}

/// What an operation is about, for matching the place of a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Where<'a> {
    /// One project: `all:…` and `project:<name>:…` grant it.
    Project(&'a str),
    /// The whole server: only `all:…` grants it.
    Global,
    /// An operation that names no project and is answered per project (`ping`, `projects`): any scope
    /// allows it, and the response is filtered to what the scope reads.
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

/// `<what>`: `*` or the name of a class or an operation (lowercase letters and `_`).
fn valid_what(what: &str) -> bool {
    what == "*" || (!what.is_empty() && what.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}

/// Reads a scope of the current grammar. `None` for anything else.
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

/// Whether `scope` is written in the current grammar.
pub(crate) fn is_valid(scope: &str) -> bool {
    parse(scope).is_some()
}

fn grants(scope: &str, class: Class, op: &str, at: Where<'_>) -> bool {
    let Some((place, what)) = parse(scope) else {
        return false;
    };
    let place_ok = match (at, place) {
        (Where::Any, _) => true,
        (_, Place::All) => true,
        (Where::Project(project), Place::Project(name)) => name == project,
        (Where::Global, Place::Project(_)) => false,
    };
    if !place_ok {
        return false;
    }
    what == "*" || what == "admin" || what == class.name() || what == op
}

/// Whether `scopes` allow `op` (of class `class`) on `project`.
pub(crate) fn permits(scopes: &[String], class: Class, op: &str, at: Where<'_>) -> bool {
    scopes.iter().any(|s| grants(s, class, op, at))
}

/// Whether `scopes` allow reading `project`.
pub(crate) fn can_read(scopes: &[String], project: &str) -> bool {
    permits(scopes, Class::Read, "projects", Where::Project(project))
}

/// The scope a refusal tells the caller it lacked.
pub(crate) fn needed(class: Class, at: Where<'_>) -> String {
    match at {
        Where::Project(project) => format!("project:{project}:{}", class.name()),
        _ => format!("all:{}", class.name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn every_operation_has_a_class() {
        for op in crate::server::OPERATIONS {
            assert!(
                class_of(op).is_some(),
                "operación sin clase de alcance: {op}"
            );
        }
        assert!(class_of("nope").is_none());
    }

    #[test]
    fn scopes_grant_classes_per_project() {
        let read = s(&["all:read"]);
        assert!(permits(&read, Class::Read, "log", Where::Project("demo")));
        assert!(!permits(&read, Class::Land, "land", Where::Project("demo")));
        let one = s(&["project:demo:land", "all:read"]);
        assert!(permits(&one, Class::Land, "land", Where::Project("demo")));
        // A `land` that carries its files is the same operation and the same class.
        let inline = serde_json::json!({"project": "demo", "files": []});
        assert_eq!(class_of_request("land", &inline), Some(Class::Land));
        assert!(!permits(&one, Class::Land, "land", Where::Project("other")));
        assert!(permits(&one, Class::Read, "cat", Where::Project("other")));
        let cat = s(&["project:demo:cat"]);
        assert!(permits(&cat, Class::Read, "cat", Where::Project("demo")));
        assert!(!permits(&cat, Class::Read, "log", Where::Project("demo")));
        assert!(permits(
            &s(&["all:admin"]),
            Class::Redact,
            "x",
            Where::Project("demo")
        ));
        assert!(!permits(
            &s(&["project:jigx:read"]),
            Class::Read,
            "log",
            Where::Project("demo")
        ));
        assert!(!permits(
            &s(&[]),
            Class::Read,
            "log",
            Where::Project("demo")
        ));
        assert!(!permits(&s(&["read"]), Class::Read, "log", Where::Global));
        // A scope of one project never reaches the server as a whole.
        assert!(!permits(
            &s(&["project:demo:*"]),
            Class::Admin,
            "health",
            Where::Global
        ));
        assert_eq!(class_of("health"), Some(Class::Admin));
        assert!(!permits(
            &s(&["all:read"]),
            Class::Admin,
            "health",
            Where::Global
        ));
        assert!(permits(
            &s(&["all:admin"]),
            Class::Admin,
            "health",
            Where::Global
        ));
        assert!(permits(
            &s(&["project:demo:read"]),
            Class::Read,
            "ping",
            Where::Any
        ));
    }

    #[test]
    fn deleting_a_project_needs_admin_and_looking_at_children_only_read() {
        assert_eq!(class_of("project_delete"), Some(Class::Admin));
        assert_eq!(class_of("project_create"), Some(Class::Create));
        for action in ["list", "find"] {
            let args = serde_json::json!({"action": action});
            assert_eq!(class_of_request("child", &args), Some(Class::Read));
        }
        for args in [
            serde_json::json!({}),
            serde_json::json!({"action": "finish"}),
        ] {
            assert_eq!(class_of_request("child", &args), Some(Class::Land));
        }
    }

    /// A project may be called `jig`, `all`, `project`... and a scope of that project reaches only it.
    #[test]
    fn a_project_named_like_a_keyword_is_one_project() {
        for name in ["jig", "all", "project", "read", "admin"] {
            let mine = s(&[&format!("project:{name}:read")]);
            assert!(
                permits(&mine, Class::Read, "log", Where::Project(name)),
                "{name}"
            );
            for other in ["demo", "jig", "all", "project"] {
                if other != name {
                    assert!(
                        !permits(&mine, Class::Read, "log", Where::Project(other)),
                        "{name} -> {other}"
                    );
                }
            }
            assert!(
                !permits(&mine, Class::Admin, "health", Where::Global),
                "{name}"
            );
        }
        // `project:all:read` is the project `all`, not every project.
        assert!(!permits(
            &s(&["project:all:read"]),
            Class::Read,
            "log",
            Where::Project("demo")
        ));
        assert!(!permits(
            &s(&["project:*:read"]),
            Class::Read,
            "log",
            Where::Project("demo")
        ));
        assert!(!permits(
            &s(&["project:*:read"]),
            Class::Read,
            "log",
            Where::Project("*")
        ));
    }

    #[test]
    fn malformed_scopes_grant_nothing() {
        for bad in [
            "all",
            "all:",
            "jig:read",
            "*:read",
            "read",
            "",
            "all:read:x",
            "all:Read",
            "all: read",
            "project:demo",
            "project:demo:",
            "project::read",
            "project:de mo:read",
            "project:.hidden:read",
            "project:a:b:c",
            "project:demo:read:extra",
            "ALL:read",
            "project:a/b:read",
            "all:*:*",
        ] {
            assert!(!is_valid(bad), "{bad:?}");
            assert!(
                !permits(&s(&[bad]), Class::Read, "log", Where::Project("demo")),
                "{bad:?}"
            );
        }
        assert!(is_valid("all:*") && is_valid("project:demo:*") && is_valid("project:all:land"));
        assert_eq!(
            needed(Class::Land, Where::Project("jig")),
            "project:jig:land"
        );
        assert_eq!(needed(Class::Read, Where::Global), "all:read");
    }
}
