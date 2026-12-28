// lang:file
//! `jig mark`: names for a change of the trunk (petition P2). `jig mark create|move|delete|list|show`.

use jig_types::lang::Text;
use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::{App, err, style};

/// Usage of the command.
pub const USAGE: Text = msg!(
    es: "uso: jig mark create <nombre> @N (--fixed | --moving) \"motivo\"\n     jig mark move <nombre> @N \"motivo\" [--allow-protected]\n     jig mark delete <nombre> \"motivo\" [--allow-protected]\n     jig mark list\n     jig mark show <nombre>",
    en: "usage: jig mark create <name> @N (--fixed | --moving) \"reason\"\n     jig mark move <name> @N \"reason\" [--allow-protected]\n     jig mark delete <name> \"reason\" [--allow-protected]\n     jig mark list\n     jig mark show <name>"
);

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum MarkCmd {
    /// `jig mark create <name> @N --fixed|--moving "reason"`.
    Create {
        name: String,
        tx: String,
        fixed: bool,
        reason: String,
    },
    /// `jig mark move <name> @N "reason"`.
    Move {
        name: String,
        tx: String,
        reason: String,
        allow_protected: bool,
    },
    /// `jig mark delete <name> "reason"`.
    Delete {
        name: String,
        reason: String,
        allow_protected: bool,
    },
    /// `jig mark list`.
    List,
    /// `jig mark show <name>`.
    Show { name: String },
}

/// The flags only `jig mark` uses.
#[derive(Debug, Default)]
pub struct Flags {
    pub fixed: bool,
    pub moving: bool,
    pub allow_protected: bool,
}

/// Whether `s` is a reference to a change: `@N` or `@name`.
fn reference(s: &str) -> bool {
    s.strip_prefix('@')
        .is_some_and(|t| !t.is_empty() && !t.contains(".."))
}

/// Parses `jig mark <sub> ...`.
pub fn parse(rest: &[String], flags: &Flags) -> Result<MarkCmd, String> {
    let usage = || USAGE.get().to_string();
    let name = |n: &String| n.trim_start_matches('@').to_string();
    match rest {
        [sub, n, tx, reason @ ..] if sub == "create" && reference(tx) && !reason.is_empty() => {
            match (flags.fixed, flags.moving) {
                (true, false) | (false, true) => Ok(MarkCmd::Create {
                    name: name(n),
                    tx: tx.clone(),
                    fixed: flags.fixed,
                    reason: reason.join(" "),
                }),
                _ => Err(tr!(
                    es: "jig mark create pide --fixed (una versión que no se mueve) o --moving (un puntero que se mueve): elige uno\n{}",
                    en: "jig mark create needs --fixed (a version that does not move) or --moving (a pointer that moves): pick one\n{}",
                    usage()
                )),
            }
        }
        [sub, n, tx, reason @ ..] if sub == "move" && reference(tx) && !reason.is_empty() => {
            Ok(MarkCmd::Move {
                name: name(n),
                tx: tx.clone(),
                reason: reason.join(" "),
                allow_protected: flags.allow_protected,
            })
        }
        [sub, n, reason @ ..] if sub == "delete" && !reason.is_empty() => Ok(MarkCmd::Delete {
            name: name(n),
            reason: reason.join(" "),
            allow_protected: flags.allow_protected,
        }),
        [sub] if sub == "list" => Ok(MarkCmd::List),
        [sub, n] if sub == "show" => Ok(MarkCmd::Show { name: name(n) }),
        _ => Err(usage()),
    }
}

impl App {
    /// Runs `jig mark`.
    pub(crate) fn mark(&self, cmd: &MarkCmd) -> u8 {
        let project = match self.project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let agent = self.agent_id();
        let Some(agent) = agent.or_else(|| std::env::var("USER").ok()) else {
            let word = msg!(es: "Sin agente", en: "No agent").get();
            let why = msg!(es: "jig mark necesita saber quién eres: define JIG_AGENT o usa --agent", en: "jig mark needs to know who you are: set JIG_AGENT or use --agent").get();
            err(&style::head(style::bad(word), why));
            return crate::EXIT_USAGE;
        };
        match cmd {
            MarkCmd::Create {
                name,
                tx,
                fixed,
                reason,
            } => {
                let r = self.request(
                    "mark_create",
                    json!({"project": project, "name": name, "tx": tx, "kind": if *fixed { "fixed" } else { "moving" }, "reason": reason, "agent": agent}),
                );
                self.finish(r, created)
            }
            MarkCmd::Move {
                name,
                tx,
                reason,
                allow_protected,
            } => {
                let r = self.request(
                    "mark_move",
                    json!({"project": project, "name": name, "tx": tx, "reason": reason, "agent": agent, "permit_protected": allow_protected}),
                );
                self.finish(r, moved)
            }
            MarkCmd::Delete {
                name,
                reason,
                allow_protected,
            } => {
                let r = self.request(
                    "mark_delete",
                    json!({"project": project, "name": name, "reason": reason, "agent": agent, "permit_protected": allow_protected}),
                );
                self.finish(r, deleted)
            }
            MarkCmd::List => {
                let r = self.request("markers", json!({"project": project}));
                self.finish(r, list)
            }
            MarkCmd::Show { name } => {
                let r = self.request("markers", json!({"project": project, "name": name}));
                self.finish(r, show)
            }
        }
    }
}

fn tx(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}

fn created(r: &Value) -> String {
    let m = &r["marker"];
    let name = m["name"].as_str().unwrap_or("");
    let kind = if m["kind"] == "fixed" {
        msg!(es: "fijo", en: "fixed").get()
    } else {
        msg!(es: "móvil", en: "moving").get()
    };
    style::head(
        style::good(&tr!(es: "Marcado @{}", en: "Marked @{}", tx(m, "tx"))),
        &format!("@{name} ({kind})"),
    ) + &style::next(&tr!(
        es: "jig show @{name} · jig export @{name} <carpeta> · jig mark list",
        en: "jig show @{name} · jig export @{name} <folder> · jig mark list"
    ))
}

fn moved(r: &Value) -> String {
    let m = &r["marker"];
    let name = m["name"].as_str().unwrap_or("");
    let history = m["history"].as_array();
    let last = history.and_then(|h| h.last());
    match last.and_then(|l| l["from"].as_u64()) {
        Some(from) if last.is_some_and(|l| l["op"] == "move") => {
            let word = msg!(es: "Movido", en: "Moved").get();
            style::head(
                style::good(word),
                &tr!(es: "@{name}: de @{from} a @{}", en: "@{name}: from @{from} to @{}", tx(m, "tx")),
            ) + &style::next(&format!("jig mark show {name}"))
        }
        _ => style::head(
            style::good(msg!(es: "Sin cambios", en: "Unchanged").get()),
            &tr!(es: "@{name} ya apunta a @{}", en: "@{name} already points to @{}", tx(m, "tx")),
        ),
    }
}

fn deleted(r: &Value) -> String {
    let word = msg!(es: "Borrado", en: "Deleted").get();
    style::head(
        style::good(word),
        &tr!(
            es: "marcador @{} (apuntaba a @{}) · queda en la historia y el nombre no se reutiliza",
            en: "marker @{} (it pointed to @{}) · it stays in the history and the name is not reused",
            r["deleted"].as_str().unwrap_or(""),
            tx(r, "tx")
        ),
    )
}

fn list(r: &Value) -> String {
    let markers = r["markers"].as_array().cloned().unwrap_or_default();
    let mut out = if markers.is_empty() {
        let word = msg!(es: "Sin marcadores", en: "No markers").get();
        style::head(
            style::good(word),
            msg!(es: "propios", en: "of your own").get(),
        )
    } else {
        let word = msg!(es: "Marcadores", en: "Markers").get();
        style::head(style::good(word), &markers.len().to_string())
    };
    for m in r["reserved"].as_array().into_iter().flatten() {
        let at = m["tx"].as_u64().map_or(
            msg!(es: "todavía no existe", en: "does not exist yet")
                .get()
                .to_string(),
            |t| format!("@{t}"),
        );
        out.push_str(&style::plain(&tr!(
            es: "@{}\t(del servidor)\t{at}",
            en: "@{}\t(from the server)\t{at}",
            m["name"].as_str().unwrap_or("")
        )));
    }
    for m in &markers {
        let mut line = format!(
            "@{}\t{}{}\t@{}\t{}",
            m["name"].as_str().unwrap_or(""),
            if m["kind"] == "fixed" {
                msg!(es: "fijo", en: "fixed").get()
            } else {
                msg!(es: "móvil", en: "moving").get()
            },
            if m["protected"] == true {
                msg!(es: ", protegido", en: ", protected").get()
            } else {
                ""
            },
            tx(m, "tx"),
            m["reason"].as_str().unwrap_or("")
        );
        if let Some(rule) = m["rule"].as_object() {
            line.push_str(&tr!(
                es: "  [sigue a @{}{}]",
                en: "  [follows @{}{}]",
                rule.get("follow").and_then(Value::as_str).unwrap_or(""),
                rule.get("min_age")
                    .and_then(Value::as_str)
                    .map(|a| tr!(es: ", al menos {a}", en: ", at least {a}"))
                    .unwrap_or_default()
            ));
        }
        out.push_str(&style::plain(&line));
        if let Some(w) = m["warning"].as_str() {
            out.push_str(&style::plain(
                &tr!(es: "  ATENCIÓN: {w}", en: "  WARNING: {w}"),
            ));
        }
    }
    if markers.is_empty() {
        out.push_str(&style::next(
            msg!(es: "jig mark create <nombre> @N (--fixed | --moving) \"motivo\"", en: "jig mark create <name> @N (--fixed | --moving) \"reason\"").get(),
        ));
    } else {
        out.push_str(&style::detail(
            msg!(es: "se usan donde va un @N: jig show @nombre, jig diff @a..@b, jig export @nombre <carpeta>", en: "use them where an @N goes: jig show @name, jig diff @a..@b, jig export @name <folder>").get(),
        ));
        out.push_str(&style::next(
            msg!(es: "jig mark show <nombre> (historia)", en: "jig mark show <name> (history)")
                .get(),
        ));
    }
    out
}

fn show(r: &Value) -> String {
    let m = &r["marker"];
    let name = m["name"].as_str().unwrap_or("");
    let kind = match m["kind"].as_str() {
        Some("fixed") => msg!(es: "fijo", en: "fixed").get(),
        Some("reserved") => msg!(es: "del servidor", en: "from the server").get(),
        _ => msg!(es: "móvil", en: "moving").get(),
    };
    let at = m["tx"].as_u64().map_or(
        msg!(es: "todavía no existe", en: "does not exist yet")
            .get()
            .to_string(),
        |t| format!("@{t}"),
    );
    let mut out = style::head(style::good(&format!("@{name}")), &format!("{kind} · {at}"));
    if let Some(reason) = m["reason"].as_str() {
        out.push_str(&style::plain(reason));
    }
    if let Some(w) = m["warning"].as_str() {
        out.push_str(&style::plain(&tr!(es: "ATENCIÓN: {w}", en: "WARNING: {w}")));
    }
    for h in m["history"].as_array().into_iter().flatten() {
        let by = h["by"].as_str().unwrap_or("");
        let why = h["reason"].as_str().unwrap_or("");
        let what = match h["op"].as_str() {
            Some("create") => tr!(es: "creado en @{}", en: "created at @{}", tx(h, "tx")),
            Some("move") => {
                tr!(es: "de @{} a @{}", en: "from @{} to @{}", tx(h, "from"), tx(h, "tx"))
            }
            Some(other) => format!("{other} @{}", tx(h, "tx")),
            None => format!("@{}", tx(h, "tx")),
        };
        out.push_str(&style::plain(&format!(
            "{} {what}{}{}",
            h["time_ms"].as_u64().unwrap_or(0),
            if by.is_empty() && r["public_view"] == true {
                msg!(es: " por «(oculto)»", en: " by “(hidden)”")
                    .get()
                    .to_string()
            } else if by.is_empty() {
                String::new()
            } else {
                tr!(es: " por {by}", en: " by {by}")
            },
            if why.is_empty() {
                String::new()
            } else {
                format!(": {why}")
            },
        )));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_reader_of_a_marker_is_told_who_is_hidden() {
        let answer = json!({"public_view": true, "marker": {"name": "v1", "kind": "fixed", "tx": 2,
            "history": [{"op": "create", "tx": 2, "time_ms": 1, "reason": "r"}]}});
        assert!(show(&answer).contains("por «(oculto)»"));
    }

    fn p(args: &[&str], fixed: bool, moving: bool) -> Result<MarkCmd, String> {
        let rest: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(
            &rest,
            &Flags {
                fixed,
                moving,
                allow_protected: false,
            },
        )
    }

    #[test]
    fn the_subcommands_parse() {
        assert_eq!(
            p(
                &["create", "v1.4", "@50", "primera", "versión"],
                true,
                false
            )
            .unwrap(),
            MarkCmd::Create {
                name: "v1.4".into(),
                tx: "@50".into(),
                fixed: true,
                reason: "primera versión".into()
            }
        );
        assert!(
            p(&["create", "v1.4", "@50", "x"], false, false).is_err(),
            "falta --fixed o --moving"
        );
        assert!(p(&["create", "v1.4", "@50", "x"], true, true).is_err());
        assert!(
            p(&["create", "v1.4", "@50"], true, false).is_err(),
            "el motivo es obligatorio"
        );
        assert!(
            p(&["create", "v1.4", "50", "x"], true, false).is_err(),
            "el cambio va como @N"
        );
        assert!(matches!(
            p(
                &["move", "produccion", "@verde-completo", "sube"],
                false,
                false
            ),
            Ok(MarkCmd::Move { .. })
        ));
        assert!(matches!(
            p(&["delete", "viejo", "ya no"], false, false),
            Ok(MarkCmd::Delete { .. })
        ));
        assert_eq!(p(&["list"], false, false).unwrap(), MarkCmd::List);
        assert!(p(&["show", "@v1.4"], false, false).is_ok());
        assert!(p(&[], false, false).is_err());
    }
}
