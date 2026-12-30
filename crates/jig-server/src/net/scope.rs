//! What a token may do: every operation belongs to a class, and a scope grants a class (or one
//! operation) on all projects or on one.
//!
//! Scope grammar, with a fixed keyword in front so that a project name can never be taken for a
//! wildcard:
//!
//! - `all:<what>`: every project, and the operations of the whole server.
//! - `project:<name>:<what>`: that one project.
//! - `project:<name>:land:<trunk>`: the class `land`, but writing only that trunk (see `trunk_limit`).
//!
//! `<what>` is a class (`read`, `note`, `approve`, `land`, `run`, `create`, `runners`, `jobs`, `tokens`, `trunk`, `redact`, `admin`), one operation
//! (`log`) or `*`; `admin` grants every class. Examples: `all:read`, `project:demo:land`,
//! `project:demo:cat`, `project:all:read` (the project named `all`).
//!
//! A project name has no `:` (see `valid_project_name`), so the number of segments and the keyword
//! decide the meaning; nothing is guessed. Anything else is an unknown scope: it grants nothing and is no
//! error. The grammar is `jig_net::scope`; the classes are this program's.

use std::collections::BTreeMap;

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
    /// Asking the project's runners to run a command of its `[tasks]`, and following or cancelling
    /// that job; it grants nothing else.
    Jobs,
    /// Revoking the tokens of an identity (`token_revoke`): whoever does it for an issuer needs no
    /// other power over the server. Only `all:tokens` reaches it.
    Tokens,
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
            Class::Jobs => "jobs",
            Class::Tokens => "tokens",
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
        | "git_bundle" | "history_base" | "push_state"
        | "markers" | "derivatives" | "project_info" | "project_copy" | "stats" | "cuts"
        | "cuts_report" | "trunks" | "import_status" | "usage" | "trunk_tree" | "trunk_records"
        | "trunk_blobs" | "trunk_history" | "freezes" | "task_list" => Class::Read,
        "job_submit" | "job_status" | "job_cancel" => Class::Jobs,
        "blob_missing" | "blob_put" => Class::Land,
        "runner_list" | "notices" => Class::Read,
        "runner_claim" | "runner_heartbeat" | "job_tree" | "blob_get" | "runner_result" => {
            Class::Run
        }
        // Many reads at once, for a program of this machine: no network answers it.
        "read_batch" => Class::Admin,
        "runner_revoke" => Class::Runners,
        "token_revoke" => Class::Tokens,
        "runner_allow" | "project_group" => Class::Admin,
        "project_create" | "import" | "git_import" => Class::Create,
        // To a project that exists; with `new` they make it (`class_of_request`).
        "git_bundle_put" | "git_bundle_apply" | "history_missing" | "history_put" | "history_pack"
        | "history_apply" | "push_apply" => Class::Land,
        "mark_create" | "mark_move" | "mark_delete" | "trunk_create" | "trunk_close" | "graft" => {
            Class::Trunk
        }
        "note" => Class::Note,
        "approve" | "reject" => Class::Approve,
        "start" | "photo" | "sync" | "resolve" | "land" | "revert" | "undo" | "restore_paths" | "discard" | "release"
        | "test_result" | "kit" | "reclaim" | "child" | "adopt" | "split" | "authorship"
        | "cuts_resolve" | "presence" | "notice_claim" | "notice_close" | "main_folder" => Class::Land,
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
        | "history_get"
        | "history_drop"
        | "leftovers"
        | "freeze_set"
        | "freeze_remove"
        | "dash"
        | "project_access"
        | "project_quota"
        | "project_delete"
        | "remote_clone"
        | "project_server_exec"
        | "push_unlink"
        | "trust"
        | "runner_revoked"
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
        (
            "git_bundle_put" | "git_bundle_apply" | "history_missing" | "history_put"
            | "history_pack" | "history_apply" | "push_apply",
            _,
        ) if args.get("new").and_then(serde_json::Value::as_bool) == Some(true) => {
            Some(Class::Create)
        }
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

/// What an anonymous reader (no token) may ask of a public project, and what each costs. A token
/// without the scope of a public project may ask exactly the same.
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
        "show" if flag("diff") && flag("all") => 60,
        "show" if flag("diff") => 3,
        "projects" | "show" | "tree" | "derivatives" | "markers" => 1,
        // A text search reads every record: what it costs a member.
        "log"
            if ["text", "task"]
                .iter()
                .any(|k| args.get(k).is_some_and(|v| !v.is_null())) =>
        {
            20
        }
        "log" => 2,
        "cat" if flag("inline") || flag("no_copy") => 4,
        "cat" => 1,
        "diff" if flag("all") => 60,
        "diff" => 3,
        "why" => 4,
        "blame" => 8,
        // What a clone downloads; each answer is a page of at most 2 MiB.
        "trunk_tree" | "trunk_records" | "trunk_blobs" | "trunk_history" => 4,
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
        "approval" if given("diff") && given("all") => 60,
        "approval" if given("diff") => 3,
        "log" if given("text") => 20,
        "log" if crate::dossier::logq::wants_query(&crate::util::Args(args)) => 10,
        "search" | "stats" => 10,
        "git_bundle" if given("offset") => 4,
        "git_bundle" => 10,
        "trunk_records" | "trunk_tree" | "trunk_blobs" | "trunk_history" => 4,
        "diff" | "why" | "blame" => anonymous_cost(op, args).unwrap_or(0),
        "show" if given("diff") => anonymous_cost(op, args).unwrap_or(0),
        "cat" if given("inline") || given("offset") || given("no_copy") => 4,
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
        "dash"
            | "remote_clone"
            | "export"
            | "git_export"
            | "trust"
            | "runner_revoked"
            | "main_folder"
    )
}

/// Whether `scopes` allow `op` (of class `class`) on `project`.
pub(crate) fn permits(scopes: &[String], class: Class, op: &str, at: Where<'_>) -> bool {
    // Exact: `Server::canonical_scopes` has written each name as stored.
    jig_net::scope::permits_exact(scopes, &[class.name(), op], at)
        || matches!((class, at), (Class::Land, Where::Project(p))
            if !jig_net::scope::trunks_of_exact(scopes, p).is_empty())
}

/// By project, the only trunks a request for `op` may write, for the projects whose `scopes` name
/// trunks one by one and grant nothing wider. The append point of the trunk asks, whatever `op` is.
pub(crate) fn trunk_limit<'a>(scopes: &'a [String], op: &str) -> BTreeMap<&'a str, Vec<&'a str>> {
    // `project:<p>:approve` is the class that decides approvals: it widens nothing here.
    let what = if op == "approve" { "land" } else { op };
    let mut limit = BTreeMap::new();
    for (project, trunk) in jig_net::scope::trunk_scopes(scopes) {
        let at = Where::Project(project);
        if !jig_net::scope::permits_exact(scopes, &[Class::Land.name(), what], at) {
            limit.entry(project).or_insert_with(Vec::new).push(trunk);
        }
    }
    limit
}

/// Where a request acts, for matching the place of a scope.
pub(crate) use jig_net::scope::At as Where;

/// Whether `scopes` allow reading `project`.
pub(crate) fn can_read(scopes: &[String], project: &str) -> bool {
    permits(scopes, Class::Read, "projects", Where::Project(project))
}

/// Whether a holder of `scopes` may know that `project` (as stored) exists: it reads it, or one of
/// its scopes names it.
pub(crate) fn knows(scopes: &[String], project: &str) -> bool {
    let base = project.split('~').next().unwrap_or(project);
    can_read(scopes, base)
        || scopes.iter().any(|s| {
            (s.strip_prefix("project:"))
                .and_then(|rest| rest.strip_prefix(base))
                .is_some_and(|rest| rest.starts_with(':'))
        })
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
    use jig_net::scope::is_valid;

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

    /// Reads a public project answers to who has no scope on it. Each one is filtered: the server gets
    /// `public_view` and `finish_anonymous` takes out what belongs to the swarm or is private.
    const FILTERED_FOR_OUTSIDERS: &[&str] = &[
        "projects",
        "log",
        "show",
        "diff",
        "cat",
        "tree",
        "blame",
        "why",
        "markers",
        "derivatives",
        "trunk_tree",
        "trunk_records",
        "trunk_blobs",
        "trunk_history",
    ];
    /// Reads whose answer needs no filter to reach an outsider. None today.
    const PUBLIC_SAFE: &[&str] = &[];
    /// Reads that take a scope on the project.
    const REFUSED_FOR_OUTSIDERS: &[&str] = &[
        "ping",
        "folders",
        "queue",
        "runs",
        "tests",
        "board",
        "resolver_status",
        "concerns",
        "search",
        "events",
        "approvals",
        "approval",
        "approval_policy",
        "zone_for",
        "verify_status",
        "photos",
        "status",
        "git_mirror",
        "git_index",
        "project_info",
        "project_copy",
        "stats",
        "cuts",
        "cuts_report",
        "trunks",
        "import_status",
        "usage",
        "runner_list",
        "notices",
        "task_list",
        "freezes",
        "git_bundle",
        "history_base",
        "push_state",
    ];

    /// A new read has to be put in one of the three lists before it enters.
    #[test]
    fn every_read_is_classified_for_outsiders() {
        let lists = [FILTERED_FOR_OUTSIDERS, PUBLIC_SAFE, REFUSED_FOR_OUTSIDERS];
        for op in crate::server::OPERATIONS {
            let listed = lists.iter().filter(|l| l.contains(op)).count();
            let read = class_of(op) == Some(Class::Read);
            assert_eq!(
                listed,
                usize::from(read),
                "lectura sin clasificar para quien no tiene alcance: {op}"
            );
            let open = FILTERED_FOR_OUTSIDERS.contains(op) || PUBLIC_SAFE.contains(op);
            assert_eq!(
                anonymous_cost(op, &serde_json::json!({})).is_some(),
                open,
                "{op}"
            );
        }
        for op in lists.concat() {
            assert!(crate::server::OPERATIONS.contains(&op), "{op}");
        }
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
    fn a_bundle_needs_land_on_its_project_and_create_to_make_one() {
        for op in ["git_bundle_put", "git_bundle_apply"] {
            let there = serde_json::json!({"project": "demo"});
            assert_eq!(class_of_request(op, &there), Some(Class::Land));
            let new = serde_json::json!({"project": "demo", "new": true});
            assert_eq!(class_of_request(op, &new), Some(Class::Create));
        }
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

    #[test]
    fn asking_for_a_job_needs_jobs_and_jobs_gives_nothing_else() {
        let jobs = s(&["project:demo:jobs"]);
        let demo = Where::Project("demo");
        for op in ["job_submit", "job_status", "job_cancel"] {
            assert_eq!(class_of(op), Some(Class::Jobs));
            assert!(permits(&jobs, Class::Jobs, op, demo));
            assert!(!permits(&jobs, Class::Jobs, op, Where::Project("other")));
            for less in ["project:demo:read", "project:demo:land", "project:demo:run"] {
                assert!(!permits(&s(&[less]), Class::Jobs, op, demo), "{less}");
            }
        }
        for class in [Class::Read, Class::Land, Class::Run, Class::Admin] {
            assert!(!permits(&jobs, class, "x", demo), "{class:?}");
        }
        assert_eq!(class_of("task_list"), Some(Class::Read));
        let args = serde_json::json!({});
        assert_eq!(anonymous_cost("task_list", &args), None);
        assert_eq!(anonymous_cost("job_status", &args), None);
    }

    #[test]
    fn a_trunk_scope_lands_on_its_trunks_only() {
        let one = s(&["project:demo:land:v1", "project:demo:land:propuesta/ana-1"]);
        let at = Where::Project("demo");
        assert!(permits(&one, Class::Land, "land", at));
        assert!(!permits(&one, Class::Land, "land", Where::Project("other")));
        assert!(!permits(&one, Class::Land, "blob_put", Where::Global));
        assert!(!permits(&one, Class::Trunk, "graft", at));
        assert!(!permits(&one, Class::Read, "log", at));
        for op in [
            "land",
            "revert",
            "graft",
            "approve",
            "trunk_close",
            "a_new_one",
        ] {
            let limit = trunk_limit(&one, op);
            assert_eq!(limit["demo"], ["v1", "propuesta/ana-1"], "{op}");
        }
        for whole in [
            "project:demo:land",
            "all:land",
            "project:demo:admin",
            "all:*",
        ] {
            let both = s(&["project:demo:land:v1", whole]);
            assert!(trunk_limit(&both, "land").is_empty(), "{whole}");
        }
        // Neither the class `trunk` (graft) nor `approve` lifts the limit.
        for (class, op) in [("trunk", "graft"), ("approve", "approve")] {
            let other = s(&["project:demo:land:v1", &format!("project:demo:{class}")]);
            assert_eq!(trunk_limit(&other, op)["demo"], ["v1"], "{op}");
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
            "project:demo:land:",
            "project:demo:land:v1:x",
            "project:demo:land:V1",
            "project:demo:land:a..b",
            "project:demo:read:v1",
            "all:land:v1",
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
