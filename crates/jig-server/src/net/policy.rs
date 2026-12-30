//! What the network layer does to a request before the server sees it, and to the answer after: the
//! scope check, the identity taken from the token (never from the arguments), and the HTTP status of
//! each error code. Pure functions, so the rules are tested without a socket.

// lang:file

use jig_types::trunk::{PRINCIPAL, TxRef};
use jig_types::{msg, tr};
use serde_json::{Value, json};

use super::auth::Principal;
use super::config::Approvers;
use super::scope::{self, Class, Where};
use crate::caller::{Caller, Person};
use crate::markers_ops::{REF_KEYS, is_ref_key};

/// A request the network layer refuses itself, before or instead of asking the server.
#[derive(Debug, Clone)]
pub(crate) struct Refusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl Refusal {
    pub(crate) fn new(status: u16, code: &'static str, message: impl Into<String>) -> Refusal {
        Refusal {
            status,
            code,
            message: message.into(),
            details: Value::Null,
        }
    }

    pub(crate) fn with_details(mut self, details: Value) -> Refusal {
        self.details = details;
        self
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Refusal {
        Refusal::new(400, "InvalidArgument", message)
    }

    /// The same refusal as [`jig_types::JigError::unknown_op`].
    pub(crate) fn unknown_op(op: &str) -> Refusal {
        let e = jig_types::JigError::unknown_op(op);
        Refusal::invalid(e.message).with_details(e.details)
    }

    /// The response object, the same shape the socket answers.
    pub(crate) fn to_response(&self, id: Value) -> Value {
        json!({
            "id": id,
            "ok": false,
            "error": {"code": self.code, "message": self.message, "details": self.details},
        })
    }
}

/// A request ready to run: identity filled in from the token, and what it touches.
#[derive(Debug)]
pub(crate) struct Prepared {
    pub request: Value,
    pub op: String,
    pub project: Option<String>,
    pub folder: Option<String>,
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Operations that act as the caller: their `agent` is the token's `sub`, whatever the arguments say.
fn acts_as_caller(op: &str) -> bool {
    matches!(
        op,
        "start"
            | "photo"
            | "sync"
            | "resolve"
            | "land"
            | "undo"
            | "restore_paths"
            | "discard"
            | "release"
            | "test_result"
            | "kit"
            | "reclaim"
            | "note"
            | "approve"
            | "reject"
            | "mark_create"
            | "mark_move"
            | "mark_delete"
            | "project_copy"
            | "project_create"
            | "import"
            | "git_import"
            | "git_bundle_apply"
            | "history_apply"
            | "push_apply"
            | "project_delete"
            | "trunk_create"
            | "trunk_close"
            | "graft"
            | "revert"
            | "cuts_resolve"
            | "verify_dismiss"
            | "verify_accept_rules"
            | "split"
            | "adopt"
            | "child"
            | "presence"
            | "notices"
            | "notice_claim"
            | "notice_close"
    )
}

/// The `agent` of an operation that acts as the caller: the token's `sub`. A person's own session
/// (the identity is that person) is shared by the agents that work for them, so what one of them
/// enters names it under the person, `<person>/<agent>`: it can name nobody else.
fn signer(who: &Principal, op: &str, args: &serde_json::Map<String, Value>) -> String {
    // `presence` is signed the same way, so that the row of an agent and what it enters match.
    let enters = matches!(op, "note" | "revert" | "presence")
        || op == "land" && !args.contains_key("folder");
    let named = args
        .get("agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|a| !matches!(*a, "" | "agent") && *a != who.sub)
        .filter(|_| enters && who.human.as_deref() == Some(who.sub.as_str()));
    match named {
        Some(a) if a.strip_prefix(&who.sub).is_some_and(|r| r.starts_with('/')) => a.to_string(),
        Some(a) => format!("{}/{a}", who.sub),
        None => who.sub.clone(),
    }
}

/// The project a folder id belongs to. The folder of a trunk other than the first is
/// `<project>~<trunk>-NN`: the scope is the project's.
fn project_of_folder(args: &Value) -> Option<&str> {
    str_arg(args, "folder")
        .and_then(|f| f.rsplit_once('-'))
        .map(|(p, _)| p.split('~').next().unwrap_or(p))
}

/// The project an operation is about: the `project` argument, or the one a folder id belongs to.
pub(crate) fn project_of(args: &Value) -> Option<String> {
    str_arg(args, "project")
        .or_else(|| project_of_folder(args))
        .map(str::to_string)
}

pub(crate) fn where_of<'a>(op: &str, project: Option<&'a str>) -> Where<'a> {
    match (op, project) {
        ("ping" | "projects", _) => Where::Any,
        // A runner names no project: each operation filters by what its token may run.
        ("runner_claim" | "runner_heartbeat" | "job_tree" | "blob_get" | "runner_result", _) => {
            Where::Any
        }
        // Nor does revoking one: the server checks the projects of that runner against the scopes.
        ("runner_revoke", _) => Where::Any,
        // An identity is not of one project: revoking its tokens reaches the whole server.
        ("token_revoke", _) => Where::Global,
        // Letting another organization's runner in is for whoever administers the server.
        // Nor may a project's own administrator say whose it is.
        ("runner_allow" | "project_group", _) => Where::Global,
        // They answer for every project whatever `project` says.
        ("health" | "leftovers", _) => Where::Global,
        (_, Some(project)) => Where::Project(project),
        (_, None) => Where::Global,
    }
}

/// Checks the scope and rewrites the arguments. The identity a client puts in `agent`, `human`,
/// `model` or `by` is replaced by what the token says: a network caller cannot claim another one.
pub(crate) fn prepare(
    approvers: Approvers,
    who: &Principal,
    route_op: &str,
    body: Value,
) -> Result<Prepared, Refusal> {
    let Some(mut request) = body.as_object().cloned() else {
        return Err(Refusal::invalid(
            msg!(es: "el cuerpo debe ser un objeto JSON", en: "the body must be a JSON object")
                .get(),
        ));
    };
    let op = request
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::invalid(msg!(es: "falta 'op'", en: "'op' is missing").get()))?
        .to_string();
    if op != route_op {
        return Err(Refusal::invalid(tr!(
                es: "la operación del cuerpo ({op}) no es la de la ruta ({route_op})",
                en: "the operation in the body ({op}) is not the route's ({route_op})"
        )));
    }
    if scope::class_of(&op).is_none() {
        return Err(Refusal::unknown_op(&op));
    }
    if scope::local_only(&op) {
        return Err(Refusal::new(
            403,
            "Forbidden",
            tr!(
                es: "la operación {op} solo se atiende por el socket local",
                en: "operation {op} is only served on the local socket"),
        )
        .with_details(json!({"reason": "local_only"})));
    }
    let mut args = match request.remove("args") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v,
        Some(_) => {
            return Err(Refusal::invalid(
                msg!(es: "'args' debe ser un objeto", en: "'args' must be an object").get(),
            ));
        }
    };
    let class = scope::class_of_request(&op, &args).ok_or_else(|| Refusal::unknown_op(&op))?;
    drop_unreadable_lookups(who, &op, class, &mut args);
    // The scope is checked against one project and operations with a folder act on the folder's:
    // they must be the same, or a token of one project would reach another's folders.
    if let (Some(named), Some(folder)) = (str_arg(&args, "project"), project_of_folder(&args))
        && named != folder
    {
        return Err(Refusal::new(
            403,
            "Forbidden",
            tr!(
                es: "la carpeta no es del proyecto {named}",
                en: "the folder does not belong to project {named}"),
        )
        .with_details(json!({"reason": "folder_project_mismatch"})));
    }
    // A folder authorizes its project only, and this one answers for all without `project`.
    if op == "runner_list" && str_arg(&args, "project").is_none() && project_of(&args).is_some() {
        return Err(Refusal::invalid(
            msg!(
                es: "'folder' no va sin 'project' en runner_list",
                en: "'folder' cannot go without 'project' in runner_list"
            )
            .get(),
        ));
    }
    if op == "cuts_report" {
        report_of_caller(who, &mut args);
    }
    // A pattern nobody can read refuses the token: it never leaves it without the limit.
    if let Some(patterns) = &who.paths
        && let Err(e) = crate::writer::valid_patterns(patterns)
    {
        return Err(Refusal::new(
            401,
            "Unauthenticated",
            tr!(
                es: "la reclamación paths del token no vale: {e}",
                en: "the token's paths claim is not valid: {e}"),
        ));
    }
    let project = project_of(&args);
    let at = where_of(&op, project.as_deref());
    if !scope::permits(&who.scopes, class, &op, at) {
        return Err(Refusal::new(
            403,
            "Forbidden",
            tr!(
                es: "el token no tiene el alcance {}",
                en: "the token does not have the {} scope", scope::needed(class, at)),
        )
        .with_details(json!({"reason": "scope", "needed": scope::needed(class, at)})));
    }
    if let Some(extra) = scope::also_needs(&op)
        && !scope::permits(&who.scopes, extra, &op, Where::Global)
    {
        let needed = scope::needed(extra, Where::Global);
        return Err(Refusal::new(
            403,
            "Forbidden",
            tr!(
                es: "el token no tiene el alcance {needed}",
                en: "the token does not have the {needed} scope"),
        )
        .with_details(json!({"reason": "scope", "needed": needed})));
    }
    // What `revert` answers (above all a preview) is the history `show` gives: it takes reading too.
    if op == "revert" && !scope::permits(&who.scopes, Class::Read, "show", at) {
        let needed = scope::needed(Class::Read, at);
        return Err(Refusal::new(
            403,
            "Forbidden",
            tr!(
                es: "el token no tiene el alcance {needed}",
                en: "the token does not have the {needed} scope"),
        )
        .with_details(json!({"reason": "scope", "needed": needed})));
    }
    let server_admin = scope::permits(&who.scopes, Class::Admin, "gc", Where::Global);
    // Whose a project is, and so whose runners work for it: only the server's administrator says it.
    let bundle_makes = matches!(
        op.as_str(),
        "git_bundle_apply" | "history_apply" | "push_apply"
    ) && args.get("new").and_then(Value::as_bool) == Some(true);
    let makes = bundle_makes
        || matches!(
            op.as_str(),
            "import" | "git_import" | "project_create" | "project_copy"
        );
    if makes || op == "project_group" {
        let named = args.get("group").is_some();
        if named && !scope::permits(&who.scopes, Class::Admin, "project_group", Where::Global) {
            let needed = scope::needed(Class::Admin, Where::Global);
            return Err(Refusal::new(
                403,
                "Forbidden",
                tr!(
                    es: "decir el grupo de un proyecto pide el alcance {needed}",
                    en: "naming a project's group requires the {needed} scope"),
            )
            .with_details(json!({"reason": "scope", "needed": needed})));
        }
    }
    let sees_group = scope::permits(&who.scopes, Class::Admin, "project_group", at);
    let map = args.as_object_mut().expect("args is an object");
    map.remove("hide_group");
    map.remove("creator_group");
    // Only the transport says who owns what is made, and what caps it.
    map.remove("quota_capped");
    map.remove("owner_caps");
    map.remove("owner_issuer");
    map.remove("owner_client");
    map.remove("source_writer");
    map.remove("server_admin");
    if makes {
        map.insert("owner_issuer".into(), json!(who.iss));
        let client = who.client_id.as_deref().unwrap_or_default();
        map.insert("owner_client".into(), json!(client));
        // Only `all:admin` lifts the quota a project starts with and what one identity may own.
        map.insert("quota_capped".into(), json!(!server_admin));
        // The project is born in the group of whoever makes it, unless one is named.
        if op != "project_copy"
            && let Some(group) = &who.group
        {
            map.insert("creator_group".into(), json!(group));
        }
    }
    // A copy is written in the source's diary only for who may write on the source.
    if op == "project_copy" {
        let from = map.get("project").and_then(Value::as_str).unwrap_or("");
        let writer = scope::writes_on(&who.scopes, from);
        map.insert("source_writer".into(), json!(writer));
    }
    // They describe a folder on the caller's own machine: only the local socket says them.
    map.remove("from_folder");
    map.remove("folder_root");
    // Who did it, for the records.
    map.remove("by_issuer");
    if matches!(op.as_str(), "runner_allow" | "project_group") || makes && map.contains_key("group")
    {
        map.insert("by_issuer".into(), json!(who.iss));
    }
    // A runner is named by issuer and `sub`; unsaid (absent, `null`, empty, not a string), the issuer
    // is the caller's: over the network nothing denies a bare `sub`.
    if op == "runner_revoke"
        && map
            .get("issuer")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        map.insert("issuer".into(), json!(who.iss));
    }
    // Who does not administer the server sees the runners of its group and projects.
    map.remove("only_group");
    map.remove("reader_scopes");
    if op == "runner_list"
        && !scope::permits(&who.scopes, Class::Read, "runner_list", Where::Global)
    {
        map.insert("reader_scopes".into(), json!(who.scopes));
    }
    if op == "runner_list" && !server_admin {
        let mine = who.group.clone().unwrap_or_default();
        map.insert("only_group".into(), json!(mine));
    }
    if matches!(op.as_str(), "show" | "project_info") && !sees_group {
        map.insert("hide_group".into(), json!(true));
    }
    // `git` rewrites the author and the committer of the Git mirror: only `git push` (local) says it.
    map.remove("git");
    // A directory of the server's disk.
    if !server_admin {
        map.remove("backup_dir");
    }
    if class == Class::Approve && approvers == Approvers::Human && who.human.is_none() {
        return Err(Refusal::new(
            403,
            "Forbidden",
            msg!(
                es: "decidir una aprobación exige una identidad con una persona autenticada (claim human)",
                en: "deciding an approval requires an identity with an authenticated person (claim human)"
            ).get(),
        )
        .with_details(json!({"reason": "human_required"})));
    }
    if op == "verify_dismiss" && who.human.is_none() {
        return Err(Refusal::new(
            403,
            "Forbidden",
            msg!(
                es: "cerrar un incidente o una sospecha exige una identidad con una persona autenticada (claim human)",
                en: "closing an incident or a suspicion requires an identity with an authenticated person (claim human)"
            ).get(),
        )
        .with_details(json!({"reason": "human_required"})));
    }
    if op == "verify_accept_rules" && who.human.is_none() {
        return Err(Refusal::new(
            403,
            "Forbidden",
            msg!(
                es: "aceptar reglas de verde exige una identidad con una persona autenticada (claim human)",
                en: "accepting green rules requires an identity with an authenticated person (claim human)"
            ).get(),
        )
        .with_details(json!({"reason": "human_required"})));
    }
    // Whose runner may work for a project of another organization is a person's decision.
    if op == "runner_allow" && who.human.is_none() {
        return Err(Refusal::new(
            403,
            "Forbidden",
            msg!(
                es: "admitir un runner exige una identidad con una persona autenticada (claim human)",
                en: "admitting a runner requires an identity with an authenticated person (claim human)"
            ).get(),
        )
        .with_details(json!({"reason": "human_required"})));
    }
    // A person answers for a revert; a preview writes nothing.
    let dry_run = map.get("dry_run").and_then(Value::as_bool) == Some(true);
    if op == "revert" {
        if !dry_run && who.human.is_none() {
            return Err(Refusal::new(
                403,
                "Forbidden",
                msg!(
                    es: "revertir exige una identidad con una persona autenticada (claim human)",
                    en: "reverting requires an identity with an authenticated person (claim human)"
                )
                .get(),
            )
            .with_details(json!({"reason": "human_required"})));
        }
        // Its author is the token's, never one the body declares.
        map.remove("author");
    }
    // The stumbles of one project: a token that does not reach the whole server sees and marks only
    // those. The server is told here, never by the body.
    map.remove("only_project");
    if matches!(op.as_str(), "cuts" | "cuts_resolve")
        && !scope::permits(&who.scopes, class, &op, Where::Global)
        && let Some(project) = &project
    {
        map.insert("only_project".into(), json!(project));
    }
    if acts_as_caller(&op) {
        let agent = signer(who, &op, map);
        map.insert("agent".into(), json!(agent));
    }
    if matches!(op.as_str(), "notices" | "notice_claim" | "notice_close") {
        // Whether the token administers the project comes from its scopes, never from the body.
        map.insert(
            "as_admin".into(),
            json!(scope::permits(&who.scopes, Class::Admin, "repair", at)),
        );
    }
    if bundle_makes || matches!(op.as_str(), "import" | "git_import" | "project_create") {
        // Without `admin` on the project, only the import roots and https may be read from.
        map.insert(
            "restricted".into(),
            json!(!scope::permits(&who.scopes, Class::Admin, "gc", at)),
        );
    }
    if matches!(
        op.as_str(),
        "import"
            | "git_import"
            | "git_push"
            | "git_bundle_apply"
            | "history_apply"
            | "push_apply"
            | "project_create"
            | "project_copy"
    ) {
        // Whatever the scope, a request from the network reads only from `[intake] import_roots`,
        // and a project it makes is born with `server_exec` off.
        map.insert("over_network".into(), json!(true));
        // `all:admin` or `all:*`, never a scope of one operation: who may name a folder of the
        // disk of a server that only hosts.
        let whole = jig_net::scope::permits(&who.scopes, &[], Where::Global);
        map.insert("server_admin".into(), json!(whole));
    }
    // What brings content in and is not above: the disk's cap asks who came by the network.
    if matches!(
        op.as_str(),
        "land"
            | "blob_put"
            | "git_bundle_put"
            | "git_bundle_apply"
            | "history_put"
            | "history_pack"
            | "history_apply"
            | "push_apply"
    ) {
        map.insert("over_network".into(), json!(true));
    }
    if matches!(op.as_str(), "mark_move" | "mark_delete") {
        // Whether the token may touch a protected marker comes from its scopes, never from the body.
        map.insert(
            "permit_protected".into(),
            json!(scope::permits(
                &who.scopes,
                Class::Admin,
                "mark_protected",
                at
            )),
        );
    }
    if matches!(op.as_str(), "approve" | "reject") {
        // The person behind the decision is the one the token authenticates, never what the body says.
        match &who.human {
            Some(human) => map.insert("human".into(), json!(human)),
            None => map.remove("human"),
        };
        map.insert(
            "by".into(),
            json!(who.human.clone().unwrap_or_else(|| who.sub.clone())),
        );
    }
    if matches!(
        op.as_str(),
        "start" | "land" | "graft" | "revert" | "git_bundle_apply" | "history_apply" | "push_apply"
    ) {
        // What the token says replaces what the caller declares: the `human` of a network identity is
        // authenticated, not declared.
        match &who.human {
            Some(human) => map.insert("human".into(), json!(human)),
            None => map.remove("human"),
        };
        if let Some(model) = &who.model {
            map.insert("model".into(), json!(model));
        }
        // The responsible of a network identity is the token's (`caller`), never a declared one.
        map.remove("responsible");
        map.remove("responsible_kind");
    }
    let folder = str_arg(&args, "folder").map(str::to_string);
    request.insert("args".into(), args);
    // Read by `record_cut`: what one who may not write on a project says is not kept in it.
    request.remove("writes_project");
    if let Some(p) = &project {
        request.insert("writes_project".into(), json!(may_write_on(who, p)));
    }
    // What the token verified, under a name only the transport writes (`Server::execute` discards any
    // `caller` a client puts in `args`).
    let mut caller = caller_of(who).to_value();
    // Organizations are told apart by issuer too.
    if who.responsible.is_some() {
        caller["issuer"] = json!(who.iss);
    }
    request.insert("caller".into(), caller);
    request.remove("runner");
    request.remove("revoker");
    request.remove("person");
    request.remove("trunk_limit");
    let limit = scope::trunk_limit(&who.scopes, &op);
    if !limit.is_empty() {
        request.insert("trunk_limit".into(), json!(limit));
    }
    request.remove("path_limit");
    if let Some(globs) = &who.paths {
        // Its paths are named back only to who may read the project.
        let show = project
            .as_deref()
            .is_some_and(|p| scope::can_read(&who.scopes, p));
        request.insert("path_limit".into(), json!({"globs": globs, "show": show}));
    }
    // The caps of the identity go beside the arguments, so that a retry with a new token that says
    // another figure is still the same request.
    request.remove("identity_caps");
    if matches!(
        op.as_str(),
        "land"
            | "graft"
            | "revert"
            | "git_push"
            | "git_bundle_apply"
            | "history_apply"
            | "push_apply"
    ) && (who.max_changes_per_hour.is_some() || who.max_files_per_change.is_some())
    {
        request.insert(
            "identity_caps".into(),
            json!({
                "iss": who.iss, "sub": who.sub,
                "max_changes_per_hour": who.max_changes_per_hour,
                "max_files_per_change": who.max_files_per_change,
            }),
        );
    }
    if matches!(
        op.as_str(),
        "verify_dismiss" | "verify_accept_rules" | "revert"
    ) && let Some(human) = &who.human
    {
        request.insert("person".into(), json!(human));
    }
    if op == "runner_revoke" {
        request.insert("revoker".into(), json!({"scopes": who.scopes}));
    }
    if class == Class::Run {
        request.insert(
            "runner".into(),
            json!({
                "sub": who.sub, "jkt": who.jkt, "scopes": who.scopes, "issuer": who.iss,
                "responsible": caller_of(who).to_value()["responsible"],
                "name": who.runner_name, "human": who.human, "group": who.group,
                "human_id": who.human_id,
            }),
        );
    }
    Ok(Prepared {
        request: Value::Object(request),
        op,
        project,
        folder,
    })
}

/// Whether a request would read or make a working folder, or write files of the server's disk
/// outside its store: a server that only hosts refuses it over the network, whatever the scopes, but
/// for the `import` and `git_push` of its administrator (`server_admin`, which only [`prepare`] writes).
pub(crate) fn needs_server_files(op: &str, args: &Value) -> bool {
    let has = |key: &str| args.get(key).is_some_and(|v| !v.is_null());
    if has("folder") || has("snapshot") {
        return true;
    }
    match op {
        // A working folder.
        "start" | "photo" | "sync" | "resolve" | "release" | "undo" | "restore_paths"
        | "discard" | "photos" | "status" | "split" | "adopt" | "child" | "kit" | "test_result"
        | "reclaim" | "authorship" | "reapply" | "repair" | "main_folder" => true,
        // Without the files in the request, `land` takes them from a folder.
        "land" => !has("files"),
        // A directory or a repository of the server's disk.
        "export" | "git_export" => true,
        // The copy of another server's trunk that this disk keeps.
        "history_get" | "history_drop" => true,
        // Only read, and bound to `[intake] import_roots` by the server.
        "import" | "git_push" => args.get("server_admin").and_then(Value::as_bool) != Some(true),
        _ => false,
    }
}

/// An operation of no project (`ping`, `projects`, the runners') and one that makes a project are not
/// authorized on the one their arguments name: of one the caller may not read, nothing is looked up, or
/// the refusal would tell it apart from one that does not exist.
fn drop_unreadable_lookups(who: &Principal, op: &str, class: Class, args: &mut Value) {
    let of_no_project =
        matches!(op, "ping" | "projects" | "runner_revoke" | "token_revoke") || class == Class::Run;
    if !(of_no_project || class == Class::Create)
        || project_of(args).is_some_and(|p| scope::can_read(&who.scopes, &p))
    {
        return;
    }
    if let Some(map) = args.as_object_mut() {
        map.remove("expect_project_id");
        // `@name` lists its markers when it does not exist, and `v1@12` asks for its trunks.
        for key in REF_KEYS.into_iter().chain(["trunk"]) {
            // With no project, a number is no reference: the `before` of `token_revoke` is a time.
            if !of_no_project || map.get(key).is_some_and(Value::is_string) {
                map.remove(key);
            }
        }
        // With no project there is nothing to resolve them in; a creation keeps the name it makes.
        if of_no_project {
            map.remove("project");
            map.remove("folder");
        }
    }
}

/// Whether the token changes anything on `project`: whole or one of its trunks.
fn may_write_on(who: &Principal, project: &str) -> bool {
    let base = project.split('~').next().unwrap_or(project);
    scope::writes_on(&who.scopes, base)
        || scope::trunk_limit(&who.scopes, "land").contains_key(base)
}

/// A report of stumbles over the network: who and which person come from the token. A token that does
/// not reach the whole server reports to a project it reads: the one the request names, which then is
/// that of every event, or else each event's own if the token reads it, and otherwise the first it does.
/// An event is kept in a project only if the token may write on it.
fn report_of_caller(who: &Principal, args: &mut Value) {
    let reads =
        |p: &str| scope::permits(&who.scopes, Class::Read, "cuts_report", Where::Project(p));
    let whole = scope::permits(&who.scopes, Class::Read, "cuts_report", Where::Global);
    let named = str_arg(args, "project").map(str::to_string);
    let of_event = |e: &Value| {
        str_arg(e, "project")
            .map(|p| p.split('~').next().unwrap_or(p))
            .filter(|p| reads(p))
            .map(str::to_string)
    };
    let fallback = named.clone().or_else(|| {
        let events = args.get("events").and_then(Value::as_array);
        events
            .into_iter()
            .flatten()
            .find_map(&of_event)
            .or_else(|| {
                let mut mine: Vec<&str> = who
                    .scopes
                    .iter()
                    .filter_map(|s| s.strip_prefix("project:")?.rsplit_once(':'))
                    .map(|(p, _)| p)
                    .filter(|p| reads(p))
                    .collect();
                mine.sort_unstable();
                mine.dedup();
                (mine.len() == 1).then(|| mine[0].to_string())
            })
    });
    if let Some(events) = args.get_mut("events").and_then(Value::as_array_mut) {
        for event in events {
            let own = of_event(event);
            let Some(event) = event.as_object_mut() else {
                continue;
            };
            event.insert("agent".into(), json!(who.sub));
            match &who.human {
                Some(human) => event.insert("human".into(), json!(human)),
                None => event.remove("human"),
            };
            if !whole {
                match named.clone().or(own).or_else(|| fallback.clone()) {
                    Some(p) => event.insert("project".into(), json!(p)),
                    None => event.remove("project"),
                };
            }
            if event
                .get("project")
                .and_then(Value::as_str)
                .is_some_and(|p| !may_write_on(who, p))
            {
                event.remove("project");
            }
        }
    }
    // The scope is checked against this one.
    if !whole
        && named.is_none()
        && let (Some(p), Some(map)) = (fallback, args.as_object_mut())
    {
        map.insert("project".into(), json!(p));
    }
}

/// The identity a token verified: its `sub`, and the authors its `act_as` claim lets it declare.
fn caller_of(who: &Principal) -> Caller {
    let person = who
        .human_id
        .as_ref()
        .or(who.human.as_ref())
        .map(|id| Person {
            issuer: Some(who.iss.clone()),
            id: id.clone(),
            name: who.human.clone().unwrap_or_else(|| id.clone()),
            act: who.act.clone(),
        });
    Caller {
        person,
        id: who.sub.clone(),
        act_as: who.act_as.iter().cloned().collect(),
        responsible: who.responsible.as_ref().map(|id| jig_types::Responsible {
            kind: who
                .responsible_kind
                .as_deref()
                .and_then(jig_types::ResponsibleKind::parse)
                .unwrap_or(jig_types::ResponsibleKind::Person),
            id: id.clone(),
            display: who.responsible_display.clone(),
            verified: true,
        }),
    }
}

/// The diary of a project may name another one (a copy made from it): whoever may not read that one
/// learns that a copy was made, with its `seq` (so nothing looks lost), and not which or by whom.
pub(crate) fn redact_event(scopes: &[String], event: &mut Value) {
    // Who is uploading is for who may change the project, not for whoever reads it.
    if matches!(
        event["type"].as_str(),
        Some("upload_started" | "upload_ended")
    ) && !event["project"]
        .as_str()
        .is_some_and(|p| scope::writes_on(scopes, p))
        && let Some(fields) = event.as_object_mut()
    {
        fields.remove("sub");
        fields.remove("human");
    }
    // Who copied a project is the copy's business, not that of whoever reads the source.
    if event["type"] == "access"
        && event["op"] == "project_copy"
        && let Some(fields) = event.as_object_mut()
    {
        fields.remove("sub");
        fields.remove("human");
        fields.remove("act");
    }
    if event["type"] == "derivative_created"
        && !event["derived"]
            .as_str()
            .is_some_and(|p| scope::can_read(scopes, p))
        && let Some(fields) = event.as_object_mut()
    {
        fields.remove("derived");
        fields.remove("by");
    }
}

/// Of a copy whose origin the caller may not read, only that it is one: no name, no id, no `@N`.
pub(crate) fn hide_private_origin(
    op: &str,
    who: &Principal,
    is_public: &dyn Fn(&str) -> bool,
    response: &mut Value,
) {
    let hide = |origin: &mut Value| {
        let named = origin["project"].as_str();
        if named.is_some_and(|p| !scope::can_read(&who.scopes, p) && !is_public(p)) {
            *origin = json!({"private": true, "text": PRIVATE_ORIGIN.get()});
            return true;
        }
        false
    };
    let Some(result) = response.get_mut("result") else {
        return;
    };
    match op {
        "project_info" => {
            if result.get_mut("origin").is_some_and(hide) {
                result["derived_from"] = result["origin"].clone();
            }
        }
        "projects" => {
            if let Some(map) = result.get_mut("origins").and_then(Value::as_object_mut) {
                for origin in map.values_mut() {
                    hide(origin);
                }
            }
        }
        _ => {}
    }
}

const PRIVATE_ORIGIN: jig_types::lang::Text =
    msg!(es: "copia de un proyecto privado", en: "copy of a private project");

/// Removes from an answer what a network caller must not learn or see: the server's own paths, and
/// projects its token cannot read.
pub(crate) fn finish(prepared: &Prepared, who: &Principal, response: &mut Value) {
    let Some(result) = response.get_mut("result") else {
        return;
    };
    match prepared.op.as_str() {
        "ping" => {
            if let Some(map) = result.as_object_mut() {
                map.remove("home");
                map.remove("pid");
                if let Some(list) = map.get_mut("projects").and_then(Value::as_array_mut) {
                    list.retain(|p| p.as_str().is_some_and(|p| scope::can_read(&who.scopes, p)));
                }
            }
        }
        "projects" => {
            // The public ones are everybody's: a token sees them besides those it reads.
            let public = result["public"].as_array().cloned().unwrap_or_default();
            if let Some(list) = result.get_mut("projects").and_then(Value::as_array_mut) {
                list.retain(|p| {
                    let readable = p.as_str().is_some_and(|p| scope::can_read(&who.scopes, p));
                    readable || public.contains(p)
                });
            }
            if let Some(map) = result.get_mut("origins").and_then(Value::as_object_mut) {
                map.retain(|name, _| scope::can_read(&who.scopes, name));
            }
            if let Some(map) = result.get_mut("diaries").and_then(Value::as_object_mut) {
                map.retain(|name, _| scope::can_read(&who.scopes, name));
            }
            // The id of a public project is part of what anybody is told about it.
            if let Some(map) = result.get_mut("ids").and_then(Value::as_object_mut) {
                map.retain(|name, _| {
                    scope::can_read(&who.scopes, name)
                        || public.iter().any(|p| p.as_str() == Some(name))
                });
            }
        }
        "events" => {
            if let Some(list) = result.get_mut("events").and_then(Value::as_array_mut) {
                for event in list {
                    redact_event(&who.scopes, event);
                }
            }
        }
        "derivatives" => {
            if let Some(list) = result.get_mut("derivatives").and_then(Value::as_array_mut) {
                list.retain(|d| {
                    d["project"]
                        .as_str()
                        .is_some_and(|p| scope::can_read(&who.scopes, p))
                });
            }
        }
        "runner_list" => {
            // How a runner was penalised is the administrator's business.
            let admin = scope::permits(&who.scopes, Class::Admin, "gc", Where::Global);
            let everything = scope::permits(&who.scopes, Class::Read, "runner_list", Where::Global);
            if let Some(list) = result.get_mut("runners").and_then(Value::as_array_mut) {
                list.retain(|r| {
                    let projects = r["projects"].as_array();
                    everything
                        || projects
                            .into_iter()
                            .flatten()
                            .any(|p| p.as_str().is_some_and(|p| scope::can_read(&who.scopes, p)))
                });
                for runner in list {
                    let foreign = runner["job"]["project"]
                        .as_str()
                        .is_some_and(|p| !scope::can_read(&who.scopes, p));
                    if foreign {
                        runner["job"] = Value::Null;
                    }
                    if !admin && let Some(map) = runner.as_object_mut() {
                        map.remove("overdue");
                        map.remove("cooldown_until_ms");
                    }
                    if let Some(projects) = runner.get_mut("projects").and_then(Value::as_array_mut)
                    {
                        projects.retain(|p| {
                            p.as_str().is_some_and(|p| scope::can_read(&who.scopes, p))
                        });
                    }
                }
            }
        }
        // Where the working folder, or the Git mirror, is on the server's disk.
        "reapply" | "git_mirror" => {
            if let Some(map) = result.as_object_mut() {
                map.remove("path");
            }
        }
        // Where the backup is on the server's disk, also named in `next`.
        "project_delete" => {
            if let Some(backup) = result.get_mut("backup").and_then(Value::as_object_mut) {
                backup.remove("path");
                result["next"] = json!(
                    msg!(
                        es: "el nombre queda libre; la copia la recupera quien administra el servidor",
                        en: "the name is free now; the server administrator can recover the copy"
                    ).get()
                );
            }
        }
        "project_info" => {
            for key in ["derivatives", "shares_store_with"] {
                if let Some(list) = result.get_mut(key).and_then(Value::as_array_mut) {
                    list.retain(|p| p.as_str().is_some_and(|p| scope::can_read(&who.scopes, p)));
                }
            }
        }
        _ => {}
    }
}

/// Whether a request is about a trunk other than the first one: by `trunk`, by `v1@12` in any
/// reference (a `diff` across trunks too) or by the name of an instance (`proyecto~v1`).
fn names_another_trunk(op: &str, args: &Value) -> bool {
    let other = |trunk: &str| !trunk.is_empty() && trunk != PRINCIPAL;
    args.get("trunk")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|t| other(t.trim())))
        || str_arg(args, "project").is_some_and(|p| p.contains('~'))
        || REF_KEYS
            .into_iter()
            .filter(|key| is_ref_key(op, key))
            .filter_map(|key| args.get(key).and_then(Value::as_str))
            .flat_map(|text| text.split(".."))
            .filter_map(|part| TxRef::parse(part).and_then(|r| r.trunk))
            .any(|trunk| other(&trunk))
}

/// A request without a token, ready to run: only a read of a public project gets this far.
///
/// `Err` with status 401 means "answer as if there were no such thing": the operation is not on the
/// anonymous list, or the project is not public, or it does not exist. All three look the same, so a
/// stranger learns nothing about which projects exist.
pub(crate) fn prepare_anonymous(
    route_op: &str,
    body: Value,
    is_public: &dyn Fn(&str) -> bool,
) -> Result<(Prepared, u32), Refusal> {
    let denied = || {
        Refusal::new(
            401,
            "Unauthenticated",
            msg!(es: "no autenticado", en: "not authenticated").get(),
        )
    };
    let Some(mut request) = body.as_object().cloned() else {
        return Err(Refusal::invalid(
            msg!(es: "el cuerpo debe ser un objeto JSON", en: "the body must be a JSON object")
                .get(),
        ));
    };
    let op = request
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::invalid(msg!(es: "falta 'op'", en: "'op' is missing").get()))?
        .to_string();
    if op != route_op {
        return Err(Refusal::invalid(tr!(
                es: "la operación del cuerpo ({op}) no es la de la ruta ({route_op})",
                en: "the operation in the body ({op}) is not the route's ({route_op})"
        )));
    }
    let mut args = match request.remove("args") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v,
        Some(_) => {
            return Err(Refusal::invalid(
                msg!(es: "'args' debe ser un objeto", en: "'args' must be an object").get(),
            ));
        }
    };
    // As in `prepare`: local-only, and the server's refusal of them names its own paths.
    if let Some(map) = args.as_object_mut() {
        map.remove("from_folder");
        map.remove("folder_root");
    }
    let cost = scope::anonymous_cost(&op, &args).ok_or_else(denied)?;
    // Who is asking is the server's to say: nothing the body claims about it goes on.
    for key in ["caller", "person", "runner", "revoker"] {
        request.remove(key);
    }
    // Only the first trunk is public: asking for another is asking for something that is not there.
    if names_another_trunk(&op, &args) {
        return Err(denied());
    }
    // What belongs to a working folder is never public, even when the project is.
    if ["folder", "snapshot"]
        .iter()
        .any(|k| args.get(k).is_some_and(|v| !v.is_null()))
    {
        return Err(denied());
    }
    // The list is of no project: whatever it names is not looked up (`drop_unreadable_lookups`).
    if op == "projects"
        && let Some(map) = args.as_object_mut()
    {
        for key in REF_KEYS
            .into_iter()
            .chain(["expect_project_id", "trunk", "project"])
        {
            map.remove(key);
        }
    }
    let project = str_arg(&args, "project").map(str::to_string);
    match (op.as_str(), &project) {
        ("projects", _) => {}
        (_, Some(p)) if is_public(p) => {}
        _ => return Err(denied()),
    }
    // What only the server can leave out (the `[export] private` paths, what travels as bytes, the
    // filters by person) and the turns of the copies, counted apart from the members'.
    args["public_view"] = json!(true);
    request.insert("args".into(), args);
    // A stranger writes on nothing.
    request.insert("writes_project".into(), json!(false));
    Ok((
        Prepared {
            request: Value::Object(request),
            op,
            project,
            folder: None,
        },
        cost,
    ))
}

/// Keys that never leave in an anonymous answer, wherever they appear: who works where, review notes
/// and approvals (whoever decided or entered somebody else's change), who set a marker, the agent
/// tree, the server's own file paths and the working state of a resolver.
const NOT_PUBLIC: [&str; 19] = [
    // Other trunks are not public, so neither are their names.
    "born_from",
    "grafted_from",
    "grafted_to",
    "graft",
    "folder",
    "folders",
    "parent_folder",
    "post_notes",
    "approvals",
    "approved_by",
    "origin",
    "blob",
    "resolver",
    "repair",
    "concerns",
    "approval",
    "merged_by",
    "created_by",
    "by",
];

/// What stays of `show`'s `server_saw`: how the change sits in the history. The rest is how it was
/// verified (command lines, receipts, warnings, the green), which may name paths and runners.
const PUBLIC_SERVER_SAW: [&str; 3] = ["reverted_by", "batch_size", "batch_id"];

fn strip_private(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|k, _| !NOT_PUBLIC.contains(&k.as_str()));
            if let Some(saw) = map.get_mut("server_saw").and_then(Value::as_object_mut) {
                saw.retain(|k, _| PUBLIC_SERVER_SAW.contains(&k.as_str()));
            }
            if let Some(Value::String(agent)) = map.get_mut("agent") {
                agent.truncate(crate::redact::root_agent(agent).len());
            }
            // Of who answers for the agent, the name it shows.
            if let Some(who) = map.get_mut("responsible").and_then(Value::as_object_mut) {
                who.retain(|k, _| k == "display");
            }
            map.values_mut().for_each(strip_private);
        }
        Value::Array(list) => list.iter_mut().for_each(strip_private),
        _ => {}
    }
}

/// Takes the e-mail addresses out of the history in an answer. Contents of files are left as they are.
fn redact_history(op: &str, result: &mut Value) {
    match op {
        // The reason a marker was set or moved.
        "markers" => crate::redact::value(result, &[]),
        "show" | "log" | "why" | "blame" => {
            // `why --line` quotes the line of the file.
            let quoted = result.pointer("/line/text").cloned();
            // `show --diff` carries contents of files; only its label is history.
            let diff = result.as_object_mut().and_then(|o| o.remove("diff"));
            crate::redact::value(result, &["path", "renamed_from"]);
            if let Some(text) = quoted {
                result["line"]["text"] = text;
            }
            if let Some(mut diff) = diff {
                if let Some(label) = diff.get_mut("label") {
                    crate::redact::value(label, &[]);
                }
                result["diff"] = diff;
            }
        }
        "diff" => {
            if let Some(label) = result.get_mut("label") {
                crate::redact::value(label, &[]);
            }
        }
        _ => {}
    }
}

/// What an anonymous reader sees of an answer: the public projects only, and none of the private keys.
pub(crate) fn finish_anonymous(
    prepared: &Prepared,
    is_public: &dyn Fn(&str) -> bool,
    response: &mut Value,
) {
    let Some(result) = response.get_mut("result") else {
        return;
    };
    // Who verified a change names people.
    if let Some(shown) = result.as_object_mut() {
        shown.remove("verification");
        if matches!(prepared.op.as_str(), "show" | "project_info") {
            shown.remove("group");
        }
    }
    match prepared.op.as_str() {
        "projects" => {
            let names: Vec<Value> = result
                .get("projects")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|p| p.as_str().is_some_and(is_public))
                .cloned()
                .collect();
            let mut ids = result.get("ids").and_then(Value::as_object).cloned();
            if let Some(ids) = &mut ids {
                ids.retain(|name, _| is_public(name));
            }
            *result = json!({"projects": names});
            if let Some(ids) = ids {
                result["ids"] = Value::Object(ids);
            }
        }
        "derivatives" => {
            let list: Vec<Value> = result
                .get("derivatives")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|d| d["project"].as_str().filter(|p| is_public(p)))
                .map(|p| json!({"project": p}))
                .collect();
            result["derivatives"] = json!(list);
        }
        _ => strip_private(result),
    }
    redact_history(&prepared.op, result);
    // So that `jig show` and `jig mark` say a field is hidden instead of leaving it blank.
    if matches!(prepared.op.as_str(), "show" | "markers")
        && let Some(shown) = result.as_object_mut()
    {
        shown.insert("public_view".into(), json!(true));
    }
}

pub(crate) use jig_net::serve::status_of;

/// Whether `value` names a change that exists for good: a number, `@N`, or a range with both ends.
fn explicit_tx(value: &Value) -> bool {
    let number = |s: &str| {
        let s = s.trim().trim_start_matches('@');
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    };
    match value {
        Value::Number(n) => n.is_u64(),
        Value::String(s) => match s.split_once("..") {
            Some((from, to)) => number(from) && number(to),
            None => number(s),
        },
        _ => false,
    }
}

/// Whether the answer to this request never changes (a past `@N` is immutable), so a cache may keep it.
/// `show` is not one: the verification and the organization it answers with can change.
pub(crate) fn immutable(prepared: &Prepared) -> bool {
    if !matches!(prepared.op.as_str(), "cat" | "diff" | "tree" | "blame") {
        return false;
    }
    let Some(args) = prepared.request.get("args") else {
        return false;
    };
    if args.get("folder").is_some_and(|f| !f.is_null()) {
        return false;
    }
    args.get("tx").is_some_and(explicit_tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(scopes: &[&str], human: Option<&str>) -> Principal {
        Principal {
            issuer: "t".into(),
            iss: "https://t.test".into(),
            sub: "agent-a".into(),
            human: human.map(str::to_string),
            model: None,
            responsible: None,
            responsible_kind: None,
            responsible_display: None,
            group: None,
            max_changes_per_hour: None,
            max_files_per_change: None,
            runner_name: None,
            human_id: None,
            act_as: None,
            act: None,
            paths: None,
            jti: "j".into(),
            client_id: None,
            jkt: None,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            exp: 0,
            iat: 0,
        }
    }

    fn body(op: &str, args: Value) -> Value {
        json!({"id": "1", "op": op, "args": args})
    }

    #[test]
    fn a_public_answer_drops_every_private_field_wherever_it_is() {
        let prepared = Prepared {
            request: json!({}),
            op: "show".into(),
            project: Some("demo".into()),
            folder: None,
        };
        let mut response = json!({"ok": true, "result": {
            "tx": 2, "agent": "sesion/hija", "folder": "demo-01",
            "merged_by": "local:operador", "human": "Ana <ana@ejemplo.com>",
            "verification": {"runner": "corredor-x"},
            "group": "grupo-x",
            "post_notes": [{"person": {"id": "persona-x"}}],
            "server_saw": {
                "check": {"command": "/srv/secreto/check"}, "zones": [{"command": "zona-x"}],
                "agent_test": {"receipt": "recibo-x"}, "approved_by": "jefa",
                "approval": {"decision": {"by": "jefa", "human": "Jefa"}},
                "merged_by": "local:operador", "warnings": ["aviso-x"],
                "origin": {"agent_path": "sesion/hija"}, "resolver": {"r": "resolutor-x"},
                "repair": {"r": "reparador-x"}, "verified": {"scope": "verde-x"},
                "batch_size": 2
            },
            "links": {"out": [{"tx": 1, "agent": "sesion/hija"}]},
            "responsible": {"kind": "org", "id": "id-secreto", "display": "Acme", "verified": true},
            "marker": {"created_by": "creador-x", "history": [{"by": "movedor-x"}]}
        }});
        finish_anonymous(&prepared, &|_| true, &mut response);
        let text = response.to_string();
        for private in [
            "hija",
            "demo-01",
            "operador",
            "@ejemplo",
            "corredor-x",
            "grupo-x",
            "persona-x",
            "secreto",
            "zona-x",
            "recibo-x",
            "jefa",
            "Jefa",
            "aviso-x",
            "resolutor-x",
            "reparador-x",
            "verde-x",
            "creador-x",
            "movedor-x",
            "id-secreto",
        ] {
            assert!(!text.contains(private), "{private}: {text}");
        }
        assert_eq!(response["result"]["agent"], "sesion");
        assert_eq!(
            response["result"]["responsible"],
            json!({"display": "Acme"})
        );
        assert_eq!(response["result"]["public_view"], true);
        assert_eq!(response["result"]["server_saw"], json!({"batch_size": 2}));
    }

    #[test]
    fn the_caps_sent_to_the_server_are_the_tokens_never_the_bodys() {
        let mut capped = who(&["all:admin"], Some("ana"));
        capped.max_files_per_change = Some(3);
        let forged = || {
            let mut b = body("land", json!({"project": "a"}));
            b["identity_caps"] = json!({"max_files_per_change": 999});
            b
        };
        let ask = |who: &Principal| prepare(Approvers::Human, who, "land", forged()).unwrap();
        assert_eq!(
            ask(&capped).request["identity_caps"]["max_files_per_change"],
            3
        );
        let free = ask(&who(&["all:admin"], Some("ana")));
        assert!(free.request.get("identity_caps").is_none());
    }

    #[test]
    fn a_delete_over_the_network_does_not_say_where_the_backup_is() {
        let admin = who(&["all:admin"], None);
        let args = json!({"project": "a", "confirm": "a"});
        let prepared = prepare(
            Approvers::Human,
            &admin,
            "project_delete",
            body("project_delete", args),
        )
        .unwrap();
        let mut response = json!({"ok": true, "result": {
            "backup": {"path": "/x/copia", "bytes": 1, "expires_ms": null},
            "next": "jig restore /x/copia <hogar nuevo>",
        }});
        finish(&prepared, &admin, &mut response);
        assert_eq!(
            response["result"]["backup"],
            json!({"bytes": 1, "expires_ms": null})
        );
        assert!(!response.to_string().contains("/x/copia"), "{response}");
    }

    #[test]
    fn usage_of_every_deleted_project_asks_to_read_them_all() {
        let one = who(&["project:a:read"], None);
        let ask = |args: Value| prepare(Approvers::Human, &one, "usage", body("usage", args));
        assert!(ask(json!({"project": "a"})).is_ok());
        for args in [json!({}), json!({"prefix": "a"}), json!({"project": "b"})] {
            assert_eq!(ask(args).unwrap_err().status, 403);
        }
    }

    #[test]
    fn closing_a_suspicion_needs_a_person_and_records_the_tokens() {
        let body = || {
            let mut b = body(
                "verify_dismiss",
                json!({"project": "a", "held": 2, "reason": "r", "agent": "otro", "person": "otra"}),
            );
            b["person"] = json!("otra");
            b
        };
        let ask = |who: &Principal| prepare(Approvers::Human, who, "verify_dismiss", body());
        let refused = ask(&who(&["all:admin"], None)).unwrap_err();
        assert_eq!(refused.status, 403);
        let passed = ask(&who(&["all:admin"], Some("ana"))).unwrap();
        assert_eq!(passed.request["args"]["agent"], "agent-a");
        assert_eq!(passed.request["person"], "ana");
    }

    #[test]
    fn accepting_green_rules_needs_a_person_who_administers() {
        let op = "verify_accept_rules";
        let body = || body(op, json!({"project": "a", "tx": 2, "reason": "r"}));
        let ask = |who: &Principal| prepare(Approvers::Human, who, op, body());
        // An agent's token has no person behind it, whatever it may administer.
        let refused = ask(&who(&["all:admin"], None)).unwrap_err();
        assert_eq!(refused.status, 403);
        assert!(ask(&who(&["project:a:land"], Some("ana"))).is_err());
        let passed = ask(&who(&["project:a:admin"], Some("ana"))).unwrap();
        assert_eq!(passed.request["person"], "ana");
    }

    #[test]
    fn admitting_a_runner_needs_a_person() {
        let op = "runner_allow";
        let ask = |who: &Principal| {
            let args = json!({"project": "a", "id": "runner:x"});
            prepare(Approvers::Human, who, op, body(op, args))
        };
        let refused = ask(&who(&["all:admin"], None)).unwrap_err();
        assert_eq!(refused.status, 403);
        assert!(ask(&who(&["all:admin"], Some("ana"))).is_ok());
    }

    /// The identity of a web service: what it may do stays inside the projects it names.
    #[test]
    fn a_web_token_cannot_administer_another_project() {
        let web = who(
            &[
                "project:a:read",
                "project:a:land",
                "project:a:runners",
                "project:new:create",
            ],
            None,
        );
        let ask = |op: &str, args: Value| prepare(Approvers::Human, &web, op, body(op, args));
        for op in [
            "project_delete",
            "project_access",
            "project_quota",
            "gc",
            "leftovers",
            "export",
            "git_push",
            "verify_cancel",
        ] {
            for project in ["a", "b"] {
                let e = ask(op, json!({"project": project})).unwrap_err();
                assert_eq!(e.status, 403, "{op} {project}");
            }
        }
        for op in ["import", "git_import", "project_create"] {
            for project in ["a", "b"] {
                let e = ask(op, json!({"project": project})).unwrap_err();
                assert_eq!(e.status, 403, "{op} {project}");
            }
        }
        // It creates the project its scope names, restricted and owned by its `sub`.
        let made = ask(
            "git_import",
            json!({"project": "new", "restricted": false, "agent": "root"}),
        )
        .unwrap();
        assert_eq!(made.request["args"]["restricted"], true);
        assert_eq!(made.request["args"]["agent"], "agent-a");
        // Revoking goes on to the server, which gets the scopes from the token, never from the body.
        let mut forged = body("runner_revoke", json!({"id": "runner:x"}));
        forged["revoker"] = json!({"scopes": ["all:admin"]});
        let revoke = prepare(Approvers::Human, &web, "runner_revoke", forged).unwrap();
        assert_eq!(revoke.request["revoker"]["scopes"], json!(web.scopes));
        let none = who(&["project:a:read"], None);
        let op = "runner_revoke";
        let e = prepare(
            Approvers::Human,
            &none,
            op,
            body(op, json!({"id": "runner:x"})),
        )
        .unwrap_err();
        assert_eq!(e.details["needed"], "all:runners");
    }

    #[test]
    fn a_token_of_one_project_reaches_no_folder_of_another() {
        let a = who(&["project:a:read", "project:a:land"], None);
        for op in ["diff", "status", "photos", "land", "release", "split"] {
            let args = json!({"project": "a", "folder": "b-01"});
            let e = prepare(Approvers::Human, &a, op, body(op, args)).unwrap_err();
            assert_eq!(e.status, 403, "{op}");
        }
        for folder in ["a-01", "a~v1-01"] {
            let args = json!({"project": "a", "folder": folder});
            assert!(prepare(Approvers::Human, &a, "diff", body("diff", args)).is_ok());
        }
        // Naming its own project does not open what answers for the whole server.
        let args = json!({"project": "a"});
        let e = prepare(Approvers::Human, &a, "health", body("health", args)).unwrap_err();
        assert_eq!(e.status, 403);
    }

    #[test]
    fn the_stumbles_of_a_token_of_one_project_are_those_of_that_project() {
        let a = who(&["project:a:read", "project:a:land"], Some("ana"));
        let go = |who: &Principal, op: &str, args: Value| {
            prepare(Approvers::Human, who, op, body(op, args))
        };
        for op in ["cuts", "cuts_resolve"] {
            let r = go(&a, op, json!({"project": "a", "only_project": "b"})).unwrap();
            assert_eq!(r.request["args"]["only_project"], "a", "{op}");
            assert_eq!(go(&a, op, json!({})).unwrap_err().status, 403, "{op}");
            assert_eq!(go(&a, op, json!({"project": "b"})).unwrap_err().status, 403);
        }
        // With the whole server nothing is narrowed, whatever the body says.
        let all = who(&["all:read"], None);
        let r = go(&all, "cuts", json!({"only_project": "b"})).unwrap();
        assert!(r.request["args"].get("only_project").is_none());
        // A report: the person and the agent are the token's, and the project one it reads.
        let forged = json!({"op": "land", "project": "b", "agent": "otro", "human": "eva"});
        for args in [
            json!({"project": "a", "events": [forged.clone()]}),
            json!({"events": [forged.clone()]}),
        ] {
            let r = go(&a, "cuts_report", args).unwrap();
            let event = &r.request["args"]["events"][0];
            assert_eq!(
                (&event["project"], &event["agent"], &event["human"]),
                (&json!("a"), &json!("agent-a"), &json!("ana"))
            );
        }
        let e = go(
            &a,
            "cuts_report",
            json!({"project": "b", "events": [forged]}),
        );
        assert_eq!(e.unwrap_err().status, 403);
    }

    #[test]
    fn what_needs_a_folder_or_the_disk_of_the_server() {
        for op in [
            "start",
            "sync",
            "release",
            "status",
            "child",
            "authorship",
            "export",
        ] {
            assert!(needs_server_files(op, &json!({"project": "a"})), "{op}");
        }
        assert!(needs_server_files("land", &json!({"motive": "m"})));
        assert!(needs_server_files("diff", &json!({"folder": "a-01"})));
        assert!(needs_server_files("graft", &json!({"folder": "a-01"})));
        for (op, args) in [
            ("land", json!({"project": "a", "files": []})),
            ("graft", json!({"project": "a"})),
            ("revert", json!({"project": "a", "tx": 2})),
            ("diff", json!({"project": "a", "folder": null})),
            ("trunk_tree", json!({"project": "a"})),
            ("blob_put", json!({"project": "a"})),
        ] {
            assert!(!needs_server_files(op, &args), "{op}");
        }
    }

    #[test]
    fn what_only_the_server_may_say_is_dropped() {
        let p = who(&["all:land", "all:read"], None);
        let land = json!({"folder": "d-01", "git": {"author": "x"}});
        let r = prepare(Approvers::Human, &p, "land", body("land", land)).unwrap();
        assert!(r.request["args"].get("git").is_none());
        let health = json!({"backup_dir": "/etc"});
        // Only `all:admin` asks for `health`, so only it may name a directory of the server's disk.
        let e = prepare(Approvers::Human, &p, "health", body("health", health)).unwrap_err();
        assert_eq!(e.status, 403);
        for op in ["split", "adopt", "child"] {
            let args = json!({"folder": "d-01", "agent": "otro"});
            let r = prepare(Approvers::Human, &p, op, body(op, args)).unwrap();
            assert_eq!(r.request["args"]["agent"], "agent-a", "{op}");
        }
    }

    #[test]
    fn route_and_body_must_agree_and_scope_is_checked() {
        let p = who(&["all:read"], None);
        assert!(
            prepare(
                Approvers::Human,
                &p,
                "log",
                body("log", json!({"project": "d"}))
            )
            .is_ok()
        );
        let e = prepare(
            Approvers::Human,
            &p,
            "log",
            body("show", json!({"project": "d"})),
        )
        .unwrap_err();
        assert_eq!(e.status, 400);
        let e = prepare(
            Approvers::Human,
            &p,
            "land",
            body("land", json!({"folder": "d-01"})),
        )
        .unwrap_err();
        assert_eq!((e.status, e.code), (403, "Forbidden"));
        let e = prepare(Approvers::Human, &p, "dash", body("dash", json!({}))).unwrap_err();
        assert_eq!(e.details["reason"], "local_only");
    }

    #[test]
    fn the_verified_caller_comes_from_the_token_and_never_from_the_client() {
        let mut p = who(&["all:land"], None);
        p.act_as = Some("Ana <ana@e.com>".into());
        let mut b = body(
            "land",
            json!({"folder": "d-01", "caller": {"id": "root", "act_as": ["*"]}}),
        );
        b["caller"] = json!({"id": "root", "act_as": ["*"]});
        let r = prepare(Approvers::Human, &p, "land", b).unwrap();
        assert_eq!(
            r.request["caller"],
            json!({"id": "agent-a", "act_as": ["Ana <ana@e.com>"]})
        );
        let plain = who(&["all:land"], None);
        let r = prepare(
            Approvers::Human,
            &plain,
            "land",
            body("land", json!({"folder": "d-01"})),
        )
        .unwrap();
        assert_eq!(r.request["caller"], json!({"id": "agent-a", "act_as": []}));
    }

    #[test]
    fn a_persons_session_signs_what_their_agent_enters_under_their_name() {
        let sent = |p: &Principal, op: &str, args: Value| {
            let r = prepare(Approvers::Human, p, op, body(op, args)).unwrap();
            r.request["args"]["agent"].clone()
        };
        let land =
            |p: &Principal, name: &str| sent(p, "land", json!({"project": "d", "agent": name}));
        // A person's own session: the identity is that person.
        let person = who(&["all:land"], Some("agent-a"));
        assert_eq!(land(&person, "robot"), json!("agent-a/robot"));
        assert_eq!(land(&person, "boss"), json!("agent-a/boss"));
        assert_eq!(land(&person, "agent-a/sub"), json!("agent-a/sub"));
        assert_eq!(land(&person, "agent-ab"), json!("agent-a/agent-ab"));
        for unnamed in ["", "agent", "agent-a"] {
            assert_eq!(land(&person, unnamed), json!("agent-a"));
        }
        // A folder of the server is already somebody's: its name stays the token's.
        let folder = json!({"folder": "d-01", "agent": "robot"});
        assert_eq!(sent(&person, "land", folder), json!("agent-a"));
        // The identity of an agent, with a person behind it or without, names nothing else.
        for other in [who(&["all:land"], Some("ana")), who(&["all:land"], None)] {
            assert_eq!(land(&other, "robot"), json!("agent-a"));
        }
    }

    #[test]
    fn a_graft_over_the_network_cannot_name_another_person() {
        let p = who(&["all:trunk", "all:land"], Some("ana"));
        let args = json!({"project": "d", "source": "x@1", "human": "boss", "motive": "m"});
        let r = prepare(Approvers::Human, &p, "graft", body("graft", args)).unwrap();
        assert_eq!(r.request["args"]["human"], "ana");
        let anon = who(&["all:trunk", "all:land"], None);
        let args = json!({"project": "d", "source": "x@1", "human": "boss", "motive": "m"});
        let r = prepare(Approvers::Human, &anon, "graft", body("graft", args)).unwrap();
        assert!(r.request["args"].get("human").is_none());
    }

    #[test]
    fn a_revert_over_the_network_takes_the_person_from_the_token_and_asks_for_land() {
        let p = who(&["project:d:land", "project:d:read"], Some("ana"));
        let args = json!({"project": "d", "tx": 2, "human": "boss", "agent": "x", "motive": "m"});
        let r = prepare(Approvers::Human, &p, "revert", body("revert", args.clone())).unwrap();
        assert_eq!(r.request["args"]["human"], "ana");
        assert_eq!(r.request["args"]["agent"], "agent-a");
        assert_eq!(r.request["person"], "ana");
        let blind = who(&["project:d:land"], Some("ana"));
        for dry in [true, false] {
            let mut args = args.clone();
            args["dry_run"] = json!(dry);
            let e = prepare(Approvers::Human, &blind, "revert", body("revert", args)).unwrap_err();
            assert_eq!(e.details["needed"], "project:d:read");
        }
        let anon = who(&["project:d:land", "project:d:read"], None);
        let ask = |args: Value| prepare(Approvers::Human, &anon, "revert", body("revert", args));
        let refused = ask(args.clone()).unwrap_err();
        assert_eq!(refused.details["reason"], "human_required");
        let preview = json!({"project": "d", "tx": 2, "dry_run": true, "author": "x"});
        let r = ask(preview).unwrap();
        assert!(r.request["args"].get("author").is_none());
        assert!(r.request.get("person").is_none());
        let reader = who(&["project:d:trunk", "project:d:read"], None);
        let e = prepare(Approvers::Human, &reader, "revert", body("revert", args)).unwrap_err();
        assert_eq!(e.details["needed"], "project:d:land");
    }

    #[test]
    fn the_person_of_a_token_needs_human_id_or_human() {
        let note = |p: &Principal| {
            let args = json!({"project": "d", "tx": 2, "text": "x"});
            prepare(Approvers::Human, p, "note", body("note", args)).unwrap()
        };
        let mut p = who(&["project:d:note"], None);
        assert!(note(&p).request["caller"].get("person").is_none());
        p.human_id = Some("u-7".into());
        p.act = Some(json!({"sub": "agent-y"}));
        assert_eq!(
            note(&p).request["caller"]["person"],
            json!({"issuer": "https://t.test", "id": "u-7", "name": "u-7", "act": {"sub": "agent-y"}})
        );
    }

    #[test]
    fn a_note_over_the_network_takes_the_person_from_the_token() {
        let forged = json!({"id": "boss", "name": "boss", "issuer": null});
        for args in [
            json!({"project": "d", "tx": 2, "text": "x", "human": "boss", "agent": "y",
                   "person": forged, "caller": {"id": "root", "person": forged}}),
            json!({"project": "d", "tx": 2, "resolve": "N1", "human": "boss", "agent": "y"}),
        ] {
            let note = |p: &Principal| {
                let mut b = body("note", args.clone());
                b["caller"] = json!({"id": "root", "person": forged});
                prepare(Approvers::Human, p, "note", b)
            };
            let mut p = who(&["project:d:note"], Some("ana"));
            let r = note(&p).unwrap();
            assert_eq!(
                r.request["caller"]["person"],
                json!({"issuer": "https://t.test", "id": "ana", "name": "ana"})
            );
            assert_eq!(r.request["args"]["agent"], "agent-a");
            p.human_id = Some("u-7".into());
            assert_eq!(
                note(&p).unwrap().request["caller"]["person"],
                json!({"issuer": "https://t.test", "id": "u-7", "name": "ana"})
            );
            let anon = who(&["project:d:note"], None);
            assert!(
                note(&anon).unwrap().request["caller"]
                    .get("person")
                    .is_none()
            );
            let reader = who(&["project:d:read"], Some("ana"));
            assert_eq!(
                note(&reader).unwrap_err().details["needed"],
                "project:d:note"
            );
        }
    }

    #[test]
    fn identity_comes_from_the_token() {
        let p = who(&["all:land"], Some("ana"));
        let args =
            json!({"folder": "d-01", "agent": "someone-else", "human": "boss", "motive": "m"});
        let r = prepare(Approvers::Human, &p, "land", body("land", args)).unwrap();
        assert_eq!(r.request["args"]["agent"], "agent-a");
        assert_eq!(r.request["args"]["human"], "ana");
        assert_eq!(r.project.as_deref(), Some("d"));
        let anon = who(&["all:land"], None);
        let args = json!({"folder": "d-01", "human": "boss", "motive": "m"});
        let r = prepare(Approvers::Human, &anon, "land", body("land", args)).unwrap();
        assert!(r.request["args"].get("human").is_none());
        // A read keeps its filters: `agent` there selects, it does not identify.
        let reader = who(&["all:read"], None);
        let r = prepare(
            Approvers::Human,
            &reader,
            "log",
            body("log", json!({"project": "d", "agent": "x"})),
        )
        .unwrap();
        assert_eq!(r.request["args"]["agent"], "x");
    }

    #[test]
    fn approvals_need_a_person_unless_the_server_says_any() {
        let agent = who(&["all:approve"], None);
        let args = json!({"project": "d", "id": "A1", "by": "boss"});
        let e = prepare(
            Approvers::Human,
            &agent,
            "approve",
            body("approve", args.clone()),
        )
        .unwrap_err();
        assert_eq!(e.details["reason"], "human_required");
        let r = prepare(
            Approvers::Any,
            &agent,
            "approve",
            body("approve", args.clone()),
        )
        .unwrap();
        assert_eq!(r.request["args"]["by"], "agent-a");
        assert_eq!(r.request["args"]["agent"], "agent-a");
        let person = who(&["all:approve"], Some("ana"));
        let r = prepare(Approvers::Human, &person, "reject", body("reject", args)).unwrap();
        assert_eq!(r.request["args"]["by"], "ana");
        // Reading is not deciding.
        let reader = who(&["all:read"], Some("ana"));
        let e = prepare(
            Approvers::Human,
            &reader,
            "approve",
            body("approve", json!({"project": "d"})),
        )
        .unwrap_err();
        assert_eq!(e.details["reason"], "scope");
    }

    #[test]
    fn trunk_operations_need_the_trunk_scope_and_a_trunk_folder_belongs_to_its_project() {
        let creator = who(&["project:d:trunk"], None);
        let args = json!({"project": "d", "name": "v1", "purpose": "p", "agent": "falso"});
        let r = prepare(
            Approvers::Human,
            &creator,
            "trunk_create",
            body("trunk_create", args.clone()),
        )
        .unwrap();
        assert_eq!(r.request["args"]["agent"], "agent-a");
        let reader = who(&["all:read"], None);
        let e = prepare(
            Approvers::Human,
            &reader,
            "trunk_create",
            body("trunk_create", args),
        )
        .unwrap_err();
        assert_eq!(e.details["needed"], "project:d:trunk");
        assert!(
            prepare(
                Approvers::Human,
                &reader,
                "trunks",
                body("trunks", json!({"project": "d"}))
            )
            .is_ok()
        );
        // The folder of a trunk other than the first is `d~v1-03`: the project is still `d`.
        let lander = who(&["project:d:trunk", "project:d:land"], None);
        let r = prepare(
            Approvers::Human,
            &lander,
            "graft",
            body(
                "graft",
                json!({"folder": "d~v1-03", "source": "v1@2", "motive": "m"}),
            ),
        )
        .unwrap();
        assert_eq!(r.project.as_deref(), Some("d"));
    }

    #[test]
    fn marker_operations_need_the_trunk_scope_and_protection_comes_from_the_token() {
        let args = || json!({"project": "d", "name": "prod", "tx": 3, "reason": "r", "permit_protected": true, "agent": "falso"});
        let reader = who(&["all:read"], None);
        let e = prepare(
            Approvers::Human,
            &reader,
            "mark_move",
            body("mark_move", args()),
        )
        .unwrap_err();
        assert_eq!(e.details["needed"], "project:d:trunk");
        // `trunk` moves markers, but a body cannot claim the permission for protected ones.
        let trunk = who(&["project:d:trunk"], None);
        let r = prepare(
            Approvers::Human,
            &trunk,
            "mark_move",
            body("mark_move", args()),
        )
        .unwrap();
        assert_eq!(r.request["args"]["permit_protected"], false);
        assert_eq!(r.request["args"]["agent"], "agent-a");
        // `mark_protected` (alone or inside `admin`) is the permission.
        for scope in ["project:d:mark_protected", "project:d:admin", "all:*"] {
            let p = who(&["project:d:trunk", scope], None);
            let r = prepare(
                Approvers::Human,
                &p,
                "mark_delete",
                body("mark_delete", args()),
            )
            .unwrap();
            assert_eq!(r.request["args"]["permit_protected"], true, "{scope}");
        }
        // Another project's permission is not this one's.
        let other = who(&["project:d:trunk", "project:x:mark_protected"], None);
        let r = prepare(
            Approvers::Human,
            &other,
            "mark_move",
            body("mark_move", args()),
        )
        .unwrap();
        assert_eq!(r.request["args"]["permit_protected"], false);
        // Reading the markers is `read`.
        assert!(
            prepare(
                Approvers::Human,
                &reader,
                "markers",
                body("markers", json!({"project": "d"}))
            )
            .is_ok()
        );
    }

    #[test]
    fn immutable_reads_are_the_ones_of_a_fixed_change() {
        let p = who(&["all:read"], None);
        let at = |args| prepare(Approvers::Human, &p, "cat", body("cat", args)).unwrap();
        assert!(immutable(&at(
            json!({"project": "d", "path": "a", "tx": 3})
        )));
        assert!(immutable(&at(
            json!({"project": "d", "path": "a", "tx": "@3"})
        )));
        assert!(!immutable(&at(
            json!({"project": "d", "path": "a", "tx": "tip"})
        )));
        assert!(!immutable(&at(json!({"project": "d", "path": "a"}))));
        let d = |tx| {
            let r = prepare(
                Approvers::Human,
                &p,
                "diff",
                body("diff", json!({"project": "d", "tx": tx})),
            )
            .unwrap();
            immutable(&r)
        };
        assert!(d("@2..@5"));
        assert!(!d("@2.."));
    }

    #[test]
    fn a_network_request_cannot_say_where_a_folder_is() {
        let p = who(&["project:demo:read"], None);
        let args = json!({"project": "demo", "from_folder": "demo-01", "folder_root": "/x"});
        let r = prepare(Approvers::Human, &p, "log", body("log", args.clone())).unwrap();
        let public = |name: &str| name == "demo";
        let (anonymous, _) = prepare_anonymous("log", body("log", args), &public).unwrap();
        for request in [r.request, anonymous.request] {
            assert!(request["args"].get("from_folder").is_none(), "{request}");
            assert!(request["args"].get("folder_root").is_none(), "{request}");
        }
    }

    #[test]
    fn show_of_a_fixed_change_is_not_immutable() {
        let p = who(&["all:read"], None);
        let args = json!({"project": "d", "tx": 3});
        let r = prepare(Approvers::Human, &p, "show", body("show", args)).unwrap();
        assert!(!immutable(&r));
    }

    #[test]
    fn answers_do_not_leak_paths_or_projects() {
        let p = who(&["project:demo:read"], None);
        let r = prepare(Approvers::Human, &p, "ping", body("ping", json!({}))).unwrap();
        let mut resp =
            json!({"ok": true, "result": {"pid": 1, "home": "/x", "projects": ["demo", "other"]}});
        finish(&r, &p, &mut resp);
        assert_eq!(resp["result"], json!({"projects": ["demo"]}));
    }

    #[test]
    fn only_the_servers_administrator_says_whose_a_project_is() {
        let narrow = who(&["project:demo:admin", "all:create"], None);
        for (op, args) in [
            ("project_group", json!({"project": "demo", "group": "g"})),
            ("project_group", json!({"project": "demo"})),
            ("project_create", json!({"project": "demo", "group": "g"})),
            (
                "import",
                json!({"project": "demo", "dir": "/x", "group": "g"}),
            ),
            (
                "git_import",
                json!({"project": "demo", "repo": "https://x", "group": "g"}),
            ),
            (
                "project_copy",
                json!({"project": "demo", "as": "d2", "group": "g"}),
            ),
        ] {
            let refused = prepare(Approvers::Human, &narrow, op, body(op, args));
            assert_eq!(refused.err().map(|r| r.status), Some(403), "{op}");
        }
        let admin = who(&["all:admin"], None);
        let args = json!({"project": "demo", "group": "g"});
        let ok = prepare(
            Approvers::Human,
            &admin,
            "project_create",
            body("project_create", args),
        )
        .unwrap();
        assert_eq!(ok.request["args"]["by_issuer"], "https://t.test");
    }

    #[test]
    fn a_revocation_over_the_network_always_names_an_issuer() {
        let admin = who(&["all:runners"], None);
        for issuer in [
            None,
            Some(Value::Null),
            Some(json!(7)),
            Some(json!([])),
            Some(json!("")),
        ] {
            let mut args = json!({"id": "runner:mini"});
            if let Some(issuer) = &issuer {
                args["issuer"] = issuer.clone();
            }
            let request = body("runner_revoke", args);
            let made = prepare(Approvers::Human, &admin, "runner_revoke", request).unwrap();
            assert_eq!(
                made.request["args"]["issuer"], "https://t.test",
                "{issuer:?}"
            );
        }
    }

    #[test]
    fn the_group_is_the_claim_of_the_token_and_nothing_composes_it() {
        let groups = |group: Option<&str>| {
            let mut who = who(&["all:run", "all:create"], None);
            who.responsible = Some("acme".into());
            who.responsible_kind = Some("org".into());
            who.group = group.map(str::to_string);
            // What a client says of its own group counts for nothing.
            let made = json!({"project": "demo", "creator_group": "forged"});
            let made = body("project_create", made);
            let made = prepare(Approvers::Human, &who, "project_create", made).unwrap();
            let claim = body("runner_claim", json!({}));
            let claim = prepare(Approvers::Human, &who, "runner_claim", claim).unwrap();
            [
                made.request["args"]["creator_group"].clone(),
                claim.request["runner"]["group"].clone(),
            ]
        };
        assert_eq!(groups(Some("anything at all")), ["anything at all"; 2]);
        assert_eq!(groups(None), [Value::Null, Value::Null]);
    }

    #[test]
    fn runner_list_shows_only_what_the_token_may_read() {
        let answer = json!({"ok": true, "result": {"runners": [
            {"id": "mine", "projects": ["demo", "otro"], "job": {"project": "otro", "job_id": "j1"}},
            {"id": "theirs", "projects": ["otro"], "job": null},
        ], "queued": 0}});
        let prepared = |who: &Principal| {
            prepare(
                Approvers::Human,
                who,
                "runner_list",
                body("runner_list", json!({"project": "demo"})),
            )
            .unwrap()
        };
        let reader = who(&["project:demo:read"], None);
        let mut seen = answer.clone();
        finish(&prepared(&reader), &reader, &mut seen);
        let runners = seen["result"]["runners"].as_array().unwrap();
        assert_eq!(runners.len(), 1, "{seen}");
        assert_eq!(runners[0]["id"], "mine");
        assert_eq!(runners[0]["projects"], json!(["demo"]));
        assert!(runners[0]["job"].is_null(), "{seen}");
        assert!(!seen.to_string().contains("otro"), "{seen}");
        let everyone = who(&["all:read"], None);
        let mut seen = answer.clone();
        finish(&prepared(&everyone), &everyone, &mut seen);
        assert_eq!(seen["result"]["runners"].as_array().unwrap().len(), 2);
        assert_eq!(seen["result"]["runners"][0]["job"]["project"], "otro");
    }

    #[test]
    fn runner_list_counts_the_queue_by_what_the_token_reads() {
        let prepared = |scopes: &[&str]| {
            let args = json!({"project": "demo", "reader_scopes": ["all:read"]});
            let who = who(scopes, None);
            let asked = body("runner_list", args);
            prepare(Approvers::Human, &who, "runner_list", asked).unwrap()
        };
        let one = prepared(&["project:demo:read"]);
        assert_eq!(
            one.request["args"]["reader_scopes"],
            json!(["project:demo:read"])
        );
        assert!(prepared(&["all:read"]).request["args"]["reader_scopes"].is_null());
    }

    #[test]
    fn reapply_says_nothing_of_the_servers_disk() {
        let admin = who(&["all:admin"], Some("ana"));
        let args = json!({"project": "demo", "tx": 2});
        let prepared = prepare(Approvers::Human, &admin, "reapply", body("reapply", args)).unwrap();
        let mut seen =
            json!({"ok": true, "result": {"folder": "demo-01", "path": "/srv/work/demo-01"}});
        finish(&prepared, &admin, &mut seen);
        assert_eq!(seen["result"], json!({"folder": "demo-01"}));
    }
}
