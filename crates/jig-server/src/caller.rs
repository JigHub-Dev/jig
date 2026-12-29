//! Who the server knows is calling, as the transport verified it (P3 §3.1).
//!
//! Everything a client writes in `args` is only what it says. The transport adds a `caller` next to
//! `args` in the request: on the socket the system user the kernel reports, on the network the claims of
//! the token. `execute` hands that to the operations as `args["caller"]` after throwing away whatever
//! the client put under that name, so an operation that reads it can trust it.

// lang:file

use jig_types::{JigError, Responsible, ResponsibleKind, limits};
use jig_types::{msg, tr};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::util::{Args, Result};

/// The person behind a verified caller, as records keep it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    /// The `iss` of the token; `None` for the system user of the socket.
    pub issuer: Option<String>,
    /// What names the person there: `human_id`, else `human`; on the socket, the system user.
    pub id: String,
    /// What to show: `human` when the token says it, else `id`.
    pub name: String,
    /// The `act` claim of the token (who it delegates to), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<Value>,
}

/// The identity a transport verified for a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// Who it is: the `sub` of a token, or `local:<user>` on the socket.
    pub id: String,
    /// The authors this identity may declare on someone else's behalf (`act_as`): `*` for any, or
    /// one exact author.
    pub act_as: Vec<String>,
    /// The party answerable for this identity, from an authenticated token (P13); `None` on the
    /// socket and for tokens without the claim.
    pub responsible: Option<Responsible>,
    /// The person behind this identity; `None` for a token that names none.
    pub person: Option<Person>,
}

impl Caller {
    /// The caller of the local socket: the system user, who may declare authors when `delegates` lists it.
    pub fn local(user: &str, delegates: &[String]) -> Caller {
        Caller {
            id: format!("local:{user}"),
            act_as: if delegates.iter().any(|d| d == user) {
                vec!["*".into()]
            } else {
                Vec::new()
            },
            person: Some(Person {
                issuer: None,
                id: user.to_string(),
                name: user.to_string(),
                act: None,
            }),
            ..Caller::default()
        }
    }

    /// The `caller` member of a request.
    pub fn to_value(&self) -> Value {
        let mut v = json!({"id": self.id, "act_as": self.act_as});
        if let Some(r) = &self.responsible {
            v["responsible"] = json!(r);
        }
        if let Some(p) = &self.person {
            v["person"] = json!(p);
        }
        v
    }

    /// Whether this identity may declare `author`.
    pub fn may_act_as(&self, author: &str) -> bool {
        self.act_as.iter().any(|a| a == "*" || a == author)
    }
}

/// The verified caller of a request, if the transport gave one.
pub(crate) fn of(args: &Args<'_>) -> Option<Caller> {
    let c = args.0.get("caller")?;
    Some(Caller {
        id: c.get("id")?.as_str()?.to_string(),
        act_as: c
            .get("act_as")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str().map(str::to_string))
            .collect(),
        responsible: c
            .get("responsible")
            .and_then(|r| serde_json::from_value(r.clone()).ok()),
        person: c
            .get("person")
            .and_then(|p| serde_json::from_value(p.clone()).ok()),
    })
}

/// The party answerable for the agent that makes this request (P13). What the token says (verified)
/// replaces whatever the arguments declare; without a token, `responsible` (and `responsible_kind`,
/// `person` by default) is only what the caller says. `None` when nobody is named.
pub(crate) fn responsible_of(args: &Args<'_>) -> Result<Option<Responsible>> {
    if let Some(r) = of(args).and_then(|c| c.responsible) {
        return Ok(Some(Responsible {
            verified: true,
            ..r
        }));
    }
    let Some(id) = args
        .opt_str("responsible")?
        .map(str::trim)
        .filter(|i| !i.is_empty())
    else {
        return Ok(None);
    };
    if !Responsible::valid_id(id) {
        return Err(JigError::invalid(tr!(
                es: "responsable inválido «{id}»: 1 a {} caracteres entre letras, cifras y . _ - : @ / + (es un identificador opaco, no un nombre)",
                en: "invalid responsible “{id}”: 1 to {} characters among letters, digits and . _ - : @ / + (it is an opaque identifier, not a name)",
            Responsible::ID_MAX
        )));
    }
    let kind = match args
        .opt_str("responsible_kind")?
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        None => ResponsibleKind::Person,
        Some(k) => ResponsibleKind::parse(k).ok_or_else(|| {
            JigError::invalid(tr!(
                es: "responsible_kind «{k}»: debe ser person u org",
                en: "responsible_kind “{k}”: must be person or org"))
        })?,
    };
    Ok(Some(Responsible {
        kind,
        id: id.to_string(),
        display: None,
        verified: false,
    }))
}

/// Signs what the server does by itself (the verifier's reversions, approval and trunk events), so
/// no caller may go by it.
const DAEMON_AGENT: &str = "jigd";

/// Characters that do not show, so that they cannot tell two names apart.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// The `/` parts of a name as they read: compatibility forms (fullwidth and the like) folded,
/// without spaces or invisible characters, in lower case.
fn read_parts(name: &str) -> Vec<String> {
    let folded: String = name.nfkc().collect();
    folded
        .split('/')
        .map(|part| {
            part.chars()
                .filter(|c| !c.is_whitespace() && !c.is_control() && !invisible(*c))
                .flat_map(char::to_lowercase)
                .collect()
        })
        .collect()
}

/// Whether `name`, or one of its `/` parts, reads as the daemon's own.
pub(crate) fn names_the_daemon(name: &str) -> bool {
    read_parts(name).iter().any(|part| part == DAEMON_AGENT)
}

/// Whether `name` could pass for more than a name where records are shown: a line break, a terminal
/// escape or the mark that introduces a person.
fn imitates_a_record(name: &str) -> bool {
    name.chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || read_parts(name).join("/").contains("(persona:")
}

/// The refusal of a request that enters with the daemon's name as `argument`.
pub(crate) fn reserved_name(argument: &str) -> JigError {
    JigError::invalid(tr!(
            es: "el nombre de agente «{DAEMON_AGENT}» está reservado para el servidor: usa otro",
            en: "the agent name “{DAEMON_AGENT}” is reserved for the server: use another"
    ))
    .with_details(json!({"reason": "reserved_agent_name", "argument": argument}))
}

/// Every request, whichever door it came through, is refused here if a name it enters with is the
/// daemon's or could pass for more than a name.
pub(crate) fn refuse_reserved_names(op: &str, args: &Args<'_>) -> Result<()> {
    // In these, `agent` and `by` narrow or group what is read; they do not say who is calling.
    let filters = matches!(op, "log" | "search" | "stats" | "cuts");
    let declared = ["agent", "agent_path", "agent_parent", "as", "by"]
        .into_iter()
        // `as` is an agent only in `land`; elsewhere it names a project.
        .filter(|key| !filters && (*key != "as" || op == "land"))
        .map(|key| (key, args.0[key].as_str()));
    // What the transport verified: the `sub` of a token and what an issuer calls a runner.
    let verified = [
        ("caller", args.0["caller"]["id"].as_str()),
        ("runner", args.0["runner"]["sub"].as_str()),
        ("runner", args.0["runner"]["name"].as_str()),
    ];
    for (key, name) in declared.chain(verified) {
        if name.is_some_and(names_the_daemon) {
            return Err(reserved_name(key));
        }
        if name.is_some_and(imitates_a_record) {
            return Err(JigError::invalid(
                msg!(
                    es: "nombre inválido: una sola línea, sin caracteres de control ni «(persona:»",
                    en: "invalid name: a single line, without control characters or “(persona:”"
                )
                .get(),
            )
            .with_details(json!({"reason": "invalid_agent_name", "argument": key})));
        }
    }
    Ok(())
}

/// The short text arguments, their limit and how a refusal names them.
const SHORT_FIELDS: [(&str, jig_types::lang::Text, usize); 12] = [
    (
        "task",
        msg!(es: "la tarea", en: "the task"),
        limits::TASK_MAX,
    ),
    (
        "record_task",
        msg!(es: "la tarea", en: "the task"),
        limits::TASK_MAX,
    ),
    (
        "subtask",
        msg!(es: "la subtarea", en: "the subtask"),
        limits::TASK_MAX,
    ),
    (
        "motive",
        msg!(es: "el motivo", en: "the reason"),
        limits::REASON_MAX,
    ),
    (
        "reason",
        msg!(es: "el motivo", en: "the reason"),
        limits::REASON_MAX,
    ),
    (
        "purpose",
        msg!(es: "el propósito", en: "the purpose"),
        limits::REASON_MAX,
    ),
    (
        "note",
        msg!(es: "la nota", en: "the note"),
        limits::REASON_MAX,
    ),
    (
        "review_reason",
        msg!(es: "el motivo de la revisión", en: "the review reason"),
        limits::REASON_MAX,
    ),
    (
        "author",
        msg!(es: "el autor", en: "the author"),
        limits::PERSON_MAX,
    ),
    (
        "human",
        msg!(es: "el nombre de la persona", en: "the person's name"),
        limits::PERSON_MAX,
    ),
    (
        "model",
        msg!(es: "el modelo", en: "the model"),
        limits::LABEL_MAX,
    ),
    (
        "session",
        msg!(es: "la sesión", en: "the session"),
        limits::LABEL_MAX,
    ),
];

/// The free texts a person or an agent writes: they keep line breaks and tabs.
const TEXT_FIELDS: [&str; 9] = [
    "task",
    "record_task",
    "subtask",
    "motive",
    "reason",
    "purpose",
    "review_reason",
    "note",
    "notes",
];

/// Refuses a text the request enters with that carries control characters.
fn refuse_control_characters(op: &str, args: &Args<'_>) -> Result<()> {
    let refuse = |key: &str, value: &Value, lines: bool| match value.as_str() {
        Some(text) if limits::has_control(text, lines) => Err(JigError::invalid(
            tr!(es: "'{key}' lleva caracteres de control", en: "'{key}' has control characters"
            ),
        )
        .with_details(json!({"reason": "control_characters", "field": key}))),
        _ => Ok(()),
    };
    for key in TEXT_FIELDS {
        refuse(key, &args.0[key], true)?;
    }
    // Elsewhere `text` narrows what is read.
    if op == "note" {
        refuse("text", &args.0["text"], true)?;
    }
    for key in ["human", "model", "session"] {
        refuse(key, &args.0[key], false)?;
    }
    for group in args.0["groups"].as_array().into_iter().flatten() {
        refuse("task", &group["task"], true)?;
        refuse("motive", &group["motive"], true)?;
    }
    Ok(())
}

/// Every request is refused here if a short field it enters with is over its limit or a text
/// carries control characters.
pub(crate) fn refuse_long_fields(op: &str, args: &Args<'_>) -> Result<()> {
    // Their arguments narrow what is read; nothing of them is recorded.
    if matches!(op, "log" | "search" | "stats" | "cuts") {
        return Ok(());
    }
    refuse_control_characters(op, args)?;
    // `as` is an agent only in `land`; `by` is one in the marker operations, and elsewhere it is
    // cut to `BY_MAX`.
    let agents = [
        ("agent", true),
        ("agent_path", true),
        ("agent_parent", true),
        ("as", op == "land"),
        ("by", op.starts_with("mark_")),
    ];
    for (key, applies) in agents {
        if applies && let Some(name) = args.0[key].as_str() {
            limits::check_agent(key, name)?;
        }
    }
    for (key, what, max) in SHORT_FIELDS {
        if let Some(text) = args.0[key].as_str() {
            limits::check(key, what.get(), text, max)?;
        }
    }
    // `split` names a task and a motive per group.
    for group in args.0["groups"].as_array().into_iter().flatten() {
        if let Some(task) = group["task"].as_str() {
            limits::check(
                "task",
                msg!(es: "la tarea", en: "the task").get(),
                task,
                limits::TASK_MAX,
            )?;
        }
        if let Some(motive) = group["motive"].as_str() {
            limits::check(
                "motive",
                msg!(es: "el motivo", en: "the reason").get(),
                motive,
                limits::REASON_MAX,
            )?;
        }
    }
    Ok(())
}

/// A declared author as the record keeps it: one line, no control characters, not empty.
pub(crate) fn clean_author(text: &str) -> Result<String> {
    let author = text.trim();
    limits::check(
        "author",
        msg!(es: "el autor", en: "the author").get(),
        author,
        limits::PERSON_MAX,
    )?;
    if author.is_empty() || author.chars().any(char::is_control) {
        return Err(JigError::invalid(tr!(
                es: "autor inválido: una línea de 1 a {} caracteres, sin saltos ni caracteres de control (por ejemplo «Ana Pérez <ana@ejemplo.com>»)",
                en: "invalid author: one line of 1 to {} characters, without line breaks or control characters (for example “Jane Doe <jane@example.com>”)",
            limits::PERSON_MAX
        )));
    }
    Ok(author.to_string())
}

/// The declared author a `land` keeps, and who was verified to declare it. A copy only checks the
/// form of the name: its server says who may declare whom, with the session of the copy. Whoever
/// reaches a copy over the network is judged by the copy too.
pub(crate) fn land_author(args: &Args<'_>, copy: bool) -> Result<(Option<String>, Option<String>)> {
    if copy && !crate::writer::Writer::current().over_the_network() {
        let author = args.opt_str("author")?.map(clean_author).transpose()?;
        return Ok((author, None));
    }
    Ok(delegated_author(args)?.unzip())
}

/// The author a `land` declares on someone else's behalf, with who the server verified entered it.
/// `None` when the request declares none (the caller is the author). `Forbidden` when the caller may not.
pub(crate) fn delegated_author(args: &Args<'_>) -> Result<Option<(String, String)>> {
    let Some(text) = args.opt_str("author")? else {
        return Ok(None);
    };
    let author = clean_author(text)?;
    let caller = of(args).ok_or_else(|| {
        JigError::forbidden(
            msg!(
                es: "declarar el autor de un cambio exige una identidad verificada con permiso act_as",
                en: "declaring the author of a change requires a verified identity with act_as permission"
            ).get(),
            "act_as",
            msg!(
                es: "entra por el socket local con un usuario de [delegates] allow, o con un token con la reclamación act_as",
                en: "come in through the local socket as a user in [delegates] allow, or with a token carrying the act_as claim"
            ).get(),
        )
    })?;
    if !caller.may_act_as(&author) {
        return Err(JigError::forbidden(
            tr!(
                    es: "{} no tiene permiso para declarar al autor «{author}» (act_as)",
                    en: "{} may not declare the author “{author}” (act_as)",
                caller.id
            ),
            "act_as",
            msg!(
                es: "pide que añadan al usuario a [delegates] allow en jigd.toml, o un token con act_as para ese autor",
                en: "ask for the user to be added to [delegates] allow in jigd.toml, or for a token with act_as for that author"
            ).get(),
        ));
    }
    Ok(Some((author, caller.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_callers_act_as_only_when_listed() {
        let listed = Caller::local("ana", &["ana".into()]);
        assert_eq!(listed.id, "local:ana");
        assert!(listed.may_act_as("Cualquiera <x@y>"));
        assert!(!Caller::local("bob", &["ana".into()]).may_act_as("x"));
    }

    #[test]
    fn a_token_may_name_one_author_or_all() {
        let one = Caller {
            id: "svc".into(),
            act_as: vec!["Ana <a@b>".into()],
            ..Caller::default()
        };
        assert!(one.may_act_as("Ana <a@b>"));
        assert!(!one.may_act_as("Otra <o@b>"));
    }

    const DAEMON_VARIANTS: [&str; 10] = [
        "jigd",
        "JIGD",
        "  jigd \t",
        "jigd\n",
        "ｊｉｇｄ",
        "ＪＩＧＤ\u{3000}",
        "ji\u{200b}gd",
        "jigd/x",
        "s1/jigd",
        "s1／ｊｉｇｄ",
    ];

    #[test]
    fn every_spelling_of_the_daemons_name_reads_as_it() {
        for name in DAEMON_VARIANTS {
            assert!(names_the_daemon(name), "{name:?}");
        }
        assert!(names_the_daemon("git/jigd"));
        for name in [
            "jigdev",
            "jig",
            "git",
            "jig-04",
            "spiffe://acme/ci/git",
            "claude-3f9a2c/jigd-b81e",
            "local:jigd",
        ] {
            assert!(!names_the_daemon(name), "{name:?}");
        }
    }

    #[test]
    fn no_request_may_enter_with_a_name_that_imitates_a_person() {
        for name in [
            "agente (persona: ana)",
            "agente (Per sona : ana)",
            "a\nb",
            "a\rb",
            "a\u{1b}[2Jb",
            "a\u{2028}b",
        ] {
            for key in ["agent", "agent_path", "by"] {
                let args = json!({ key: name });
                let error = refuse_reserved_names("note", &Args(&args)).unwrap_err();
                assert_eq!(error.details["reason"], "invalid_agent_name", "{name:?}");
            }
        }
        let args = json!({"agent": "persona/revisor (beta)"});
        assert!(refuse_reserved_names("note", &Args(&args)).is_ok());
    }

    #[test]
    fn no_request_may_enter_with_a_reserved_name() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = crate::server::Server::open(home.path(), work.path()).unwrap();
        let refused = |request: Value, key: &str| {
            let reply = server.handle_value(request.clone());
            assert_eq!(
                reply["error"]["code"], "InvalidArgument",
                "{request} {reply}"
            );
            assert_eq!(
                reply["error"]["details"]["reason"], "reserved_agent_name",
                "{request} {reply}"
            );
            assert_eq!(
                reply["error"]["details"]["argument"], key,
                "{request} {reply}"
            );
        };
        for name in DAEMON_VARIANTS {
            for (op, key) in [
                ("start", "agent"),
                ("land", "agent"),
                ("land", "as"),
                ("revert", "agent"),
                ("child", "agent_path"),
                ("child", "agent_parent"),
                ("presence", "agent"),
                ("notices", "agent"),
                ("approve", "by"),
                ("mark_move", "by"),
            ] {
                let args = json!({"project": "demo", key: name});
                refused(json!({"id": "", "op": op, "args": args}), key);
            }
            let args = json!({"project": "demo"});
            refused(
                json!({"id": "", "op": "start", "args": args, "caller": {"id": name, "act_as": []}}),
                "caller",
            );
            for runner in [
                json!({"sub": name}),
                json!({"sub": "runner:mini", "name": name}),
            ] {
                refused(
                    json!({"id": "", "op": "runner_claim", "args": args, "runner": runner}),
                    "runner",
                );
            }
        }
        // A longer name is another name, and filtering what is read is not calling oneself anything.
        for (op, args) in [
            ("start", json!({"project": "demo", "agent": "jigdev"})),
            ("start", json!({"project": "demo", "agent": "git"})),
            (
                "start",
                json!({"project": "demo", "agent": "spiffe://acme/jig"}),
            ),
            ("log", json!({"project": "demo", "agent": "jigd"})),
        ] {
            let reply = server.handle_value(json!({"id": "", "op": op, "args": args}));
            assert_eq!(reply["error"]["code"], "NotFound", "{reply}");
        }
    }

    #[test]
    fn authors_are_one_clean_line() {
        assert_eq!(
            clean_author("  Ana Pérez <ana@e.com> ").unwrap(),
            "Ana Pérez <ana@e.com>"
        );
        assert!(clean_author("").is_err());
        assert!(clean_author("a\nJig-Human: b").is_err());
        assert!(clean_author(&"x".repeat(limits::PERSON_MAX + 1)).is_err());
    }

    #[test]
    fn the_caller_of_the_request_is_read_from_args() {
        let v = json!({"author": "Ana", "caller": {"id": "local:u", "act_as": ["*"]}});
        let got = delegated_author(&Args(&v)).unwrap().unwrap();
        assert_eq!(got, ("Ana".to_string(), "local:u".to_string()));
        let none = json!({"author": "Ana"});
        assert_eq!(responsible_of(&Args(&json!({}))).unwrap(), None);
        let declared = responsible_of(&Args(&json!({"responsible": "r1"})))
            .unwrap()
            .unwrap();
        assert_eq!(
            (declared.id.as_str(), declared.kind, declared.verified),
            ("r1", ResponsibleKind::Person, false)
        );
        assert!(responsible_of(&Args(&json!({"responsible": "a b"}))).is_err());
        assert!(
            responsible_of(&Args(&json!({"responsible": "r", "responsible_kind": "x"}))).is_err()
        );
        let both = json!({"responsible": "falso", "caller": {"id": "t", "act_as": [], "responsible": {"kind": "org", "id": "acme", "verified": true}}});
        let got = responsible_of(&Args(&both)).unwrap().unwrap();
        assert_eq!(
            (got.id.as_str(), got.kind, got.verified),
            ("acme", ResponsibleKind::Org, true)
        );
        let e = delegated_author(&Args(&none)).unwrap_err();
        assert_eq!(e.code, jig_types::ErrorCode::Forbidden);
        assert_eq!(delegated_author(&Args(&json!({}))).unwrap(), None);
    }
}
