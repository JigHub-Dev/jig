// lang:file
//! Agent-facing text of the change cards (contract F6 §2): `jig show`, `jig why`, `jig note`, the open
//! review notes in `jig status` and `jig board`, and how `jig land` reads its notes file.
//!
//! Everything an agent wrote (motives, notes, links' text) reaches the terminal through `out()`, which
//! neutralizes control characters; line breaks of the short fields are flattened by `flatten_agent_text`.
//! The notes are long text: they are indented under a heading so they cannot pass for a line of the report.

use jig_fs::os::{MetadataExt, OpenOptionsExt};
use jig_types::{msg, tr};
use std::io::Read;

use serde_json::Value;

use crate::render::format_time;
use crate::style;

/// The largest notes `jig land` sends (the server's limit).
pub const NOTES_MAX: usize = 256 * 1024;
/// Lines of notes `jig show` prints without `--full`.
const NOTES_LINES: usize = 40;

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The person behind what `agent` wrote, for a line of its own. The issuer goes before the name: the
/// server verified it, and no name can write over it.
fn person_line(agent: &str, person: &Value) -> Option<String> {
    let name = person["name"].as_str()?;
    let by_an_agent =
        !person["act"].is_null() || (person["id"].as_str() != Some(agent) && name != agent);
    Some(tr!(
        es: "{} [emisor: {}]: {}",
        en: "{} [issuer: {}]: {}",
        if by_an_agent {
            msg!(es: "en nombre de", en: "on behalf of").get()
        } else {
            msg!(es: "persona", en: "person").get()
        },
        flat(person["issuer"].as_str().unwrap_or("local")),
        flat(name)
    ))
}

/// Reads the notes a `land` or `note` sends: `-` is the standard input.
pub fn read_notes(source: &str) -> Result<String, String> {
    let mut bytes = Vec::new();
    if source == "-" {
        std::io::stdin()
            .lock()
            .take(NOTES_MAX as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                tr!(es: "No se pudo leer la entrada estándar: {e}", en: "Could not read standard input: {e}")
            })?;
    } else {
        // A named pipe must not hang the command, and a file with a second name may be any file.
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(jig_fs::os::flags::O_NONBLOCK)
            .open(source)
            .map_err(|e| {
                tr!(es: "No se pudo abrir el archivo de notas {source}: {e}", en: "Could not open the notes file {source}: {e}")
            })?;
        if !f.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1) {
            return Err(tr!(
                es: "{source} no es un archivo normal con un solo nombre: pasa las notas por la entrada estándar con --notes -.",
                en: "{source} is not a regular file with a single name: pass the notes on standard input with --notes -."
            ));
        }
        f.by_ref()
            .take(NOTES_MAX as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(
                |e| tr!(es: "No se pudo leer {source}: {e}", en: "Could not read {source}: {e}"),
            )?;
    }
    if bytes.len() > NOTES_MAX {
        return Err(tr!(
            es: "Las notas pesan más de {NOTES_MAX} bytes (el tope). Resume el texto o déjalo en un archivo del proyecto.",
            en: "The notes are larger than {NOTES_MAX} bytes (the limit). Summarize the text or leave it in a file of the project."
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        msg!(es: "Las notas no son texto UTF-8.", en: "The notes are not UTF-8 text.")
            .get()
            .to_string()
    })
}

fn link_phrase(kind: &str, outgoing: bool) -> &'static str {
    match (kind, outgoing) {
        ("follows", true) => msg!(es: "da seguimiento a", en: "follows up").get(),
        ("follows", false) => msg!(es: "seguido por", en: "followed up by").get(),
        ("fixes", true) => msg!(es: "corrige a", en: "fixes").get(),
        ("fixes", false) => msg!(es: "corregido por", en: "fixed by").get(),
        ("relates", _) => msg!(es: "relacionado con", en: "related to").get(),
        ("reverts", true) => msg!(es: "revierte a", en: "reverts").get(),
        ("reverts", false) => msg!(es: "revertido por", en: "reverted by").get(),
        ("reapplies", true) => msg!(es: "reaplica a", en: "reapplies").get(),
        ("reapplies", false) => msg!(es: "reaplicado por", en: "reapplied by").get(),
        ("repairs", true) => msg!(es: "repara la reversión", en: "repairs the revert").get(),
        ("repairs", false) => msg!(es: "reparada por", en: "repaired by").get(),
        ("resolves_conflict_with", true) => {
            msg!(es: "resolvió el choque con", en: "resolved the clash with").get()
        }
        ("resolves_conflict_with", false) => {
            msg!(es: "su choque lo resolvió", en: "its clash was resolved by").get()
        }
        ("batch_with", _) => {
            msg!(es: "entró en el mismo lote que", en: "landed in the same batch as").get()
        }
        _ => msg!(es: "enlazado con", en: "linked to").get(),
    }
}

fn link_line(l: &Value, outgoing: bool) -> String {
    let other = if outgoing {
        n(l, "to").max(n(l, "tx"))
    } else {
        n(l, "tx")
    };
    let who = s(l, "agent");
    let motive = s(l, "motive");
    let tail = if motive.is_empty() {
        String::new()
    } else {
        tr!(es: " «{}» ({who})", en: " “{}” ({who})", flat(motive))
    };
    format!("  {} @{other}{tail}\n", link_phrase(s(l, "kind"), outgoing))
}

fn ms(v: &Value) -> String {
    if v.is_null() {
        return "—".into();
    }
    format!("{:.1} s", v.as_u64().unwrap_or(0) as f64 / 1000.0)
}

/// `jig show @N`: the whole card. The agent's words and the server's findings are kept apart.
pub fn show(r: &Value, full: bool) -> String {
    let mut out = crate::render_verify::show(r);
    let says = &r["agent_says"];
    if says.is_object() {
        out.push_str(&style::detail(msg!(es: "Lo que dice el agente (no verificado)", en: "What the agent says (not verified)").get()));
        out.push_str(&style::plain(
            &tr!(es: "motivo: {}", en: "reason: {}", flat(s(says, "motive"))),
        ));
        let notes = &says["notes"];
        if notes.is_object() {
            let text = s(notes, "text");
            out.push_str(&style::plain(
                &tr!(es: "notas ({} bytes):", en: "notes ({} bytes):", n(notes, "bytes")),
            ));
            let total = text.lines().count();
            let shown = if full { total } else { NOTES_LINES };
            for line in text.lines().take(shown) {
                out.push_str(&style::plain(&format!("| {line}")));
            }
            if total > shown {
                out.push_str(&style::plain(&tr!(
                    es: "| … {} líneas más (jig show @{} --full)",
                    en: "| … {} more lines (jig show @{} --full)",
                    total - shown,
                    n(r, "tx")
                )));
            }
        }
    }
    let links = &r["links"];
    // Said once: by the line above when the answer carries it, else by what the server checked.
    let told = r["reverted_by"].as_u64();
    let reverted_by = told.or_else(|| r["server_saw"]["reverted_by"].as_u64());
    let incoming: Vec<&Value> = list(links, "in")
        .filter(|l| s(l, "kind") != "reverts" || l["tx"].as_u64() != reverted_by)
        .collect();
    if list(links, "out").next().is_some() || !incoming.is_empty() {
        out.push_str(&style::detail(msg!(es: "enlaces", en: "links").get()));
        for l in list(links, "out") {
            out.push_str(&link_line(l, true));
        }
        for l in incoming {
            out.push_str(&link_line(l, false));
        }
    }
    let origin = &r["declared_origin"];
    if origin.is_object() {
        out.push_str(&style::detail(msg!(es: "Declarado por el servidor de origen, no comprobado aquí", en: "Declared by the source server, not checked here").get()));
        out.push_str(&style::plain(&tr!(
            es: "proyecto de origen: {}",
            en: "source project: {}",
            flat(s(origin, "project_id"))
        )));
        if origin["check"].is_object() {
            out.push_str(&style::plain(&format!(
                "check: {} ({})",
                flat(s(&origin["check"], "command")),
                ms(&origin["check"]["duration_ms"])
            )));
        }
        if let Some(green) = origin["green"].as_str() {
            out.push_str(&style::plain(
                &tr!(es: "verde: {}", en: "green: {}", flat(green)),
            ));
        }
    }
    let omitted: Vec<String> = list(r, "omitted")
        .map(|f| flat(f.as_str().unwrap_or_default()))
        .collect();
    if !omitted.is_empty() {
        out.push_str(&style::plain(&tr!(
            es: "no publicado por el origen: {}",
            en: "not published by the source: {}",
            omitted.join(", ")
        )));
    }
    let seen = &r["server_saw"];
    let checked = msg!(es: "Lo que comprobó el servidor", en: "What the server checked").get();
    let reverted = |by: u64| {
        style::plain(&style::bad(
            &tr!(es: "revertido por @{by}", en: "reverted by @{by}"),
        ))
    };
    let mut bring_back = None;
    if seen.is_object() && r["public_view"] == true {
        out.push_str(&style::detail(checked));
        for field in [
            "check",
            msg!(es: "aprobado por", en: "approved by").get(),
            msg!(es: "unido por", en: "merged by").get(),
            msg!(es: "verificado", en: "verified").get(),
        ] {
            out.push_str(&style::plain(
                &tr!(es: "{field}: «(oculto)»", en: "{field}: “(hidden)”"),
            ));
        }
        if let Some(by) = seen["reverted_by"].as_u64().filter(|_| told.is_none()) {
            out.push_str(&reverted(by));
        }
    } else if seen.is_object() {
        out.push_str(&style::detail(checked));
        let check = &seen["check"];
        if check.is_object() {
            out.push_str(&style::plain(&tr!(
                es: "check: pasó ({}, {}; el servidor lo corrió sobre el tronco más el cambio{})",
                en: "check: passed ({}, {}; the server ran it on the trunk plus the change{})",
                flat(s(check, "command")),
                ms(&check["duration_ms"]),
                if n(seen, "batch_size") > 1 {
                    tr!(es: ", en un lote de {}", en: ", in a batch of {}", n(seen, "batch_size"))
                } else {
                    String::new()
                }
            )));
        } else {
            out.push_str(&style::plain(msg!(es: "check: el servidor no lo corrió para este cambio", en: "check: the server did not run it for this change").get()));
        }
        for z in list(seen, "zones") {
            out.push_str(&style::plain(&tr!(
                es: "zona delicada {}: pasó ({})",
                en: "protected zone {}: passed ({})",
                flat(s(z, "command")),
                ms(&z["duration_ms"])
            )));
        }
        let t = &seen["agent_test"];
        if t.is_object() {
            out.push_str(&style::plain(&tr!(
                es: "jig test del agente: código {} ({}, {}). Lo corrió el cliente, no el servidor",
                en: "agent’s jig test: exit code {} ({}, {}). The client ran it, not the server",
                t["exit_code"],
                flat(s(t, "command")),
                ms(&t["duration_ms"])
            )));
        }
        for w in list(seen, "warnings") {
            out.push_str(&style::plain(&tr!(
                es: "aviso: {}",
                en: "warning: {}",
                flat(w.as_str().unwrap_or_default())
            )));
        }
        if let Some(by) = seen["approved_by"].as_str() {
            out.push_str(&style::plain(
                &tr!(es: "aprobado por: {}", en: "approved by: {}", flat(by)),
            ));
        }
        if let Some(by) = seen["merged_by"].as_str() {
            out.push_str(&style::plain(&tr!(
                es: "unido por: {} (identidad que el servidor comprobó; el autor «{}» es lo que ese llamador declaró)",
                en: "merged by: {} (identity checked by the server; the author “{}” is what that caller declared)",
                flat(by),
                flat(says["author"].as_str().unwrap_or("-"))
            )));
        }
        let res = &seen["resolver"];
        if res.is_object() {
            out.push_str(&style::plain(&tr!(
                es: "resuelto por el resolutor ({}): {}",
                en: "resolved by the resolver ({}): {}",
                flat(s(res, "resolver")),
                flat(s(res, "explanation"))
            )));
            if res["clean_copy"] == true {
                out.push_str(&style::plain(msg!(es: "  el resultado del resolutor se verificó en una copia limpia", en: "  the resolver’s result was verified in a clean copy").get()));
            }
        }
        let rep = &seen["repair"];
        if rep.is_object() {
            out.push_str(&style::plain(&tr!(
                es: "reparación automática de @{} (revertido en @{}): la hizo el reparador ({}), intento {} de {}; veredicto «{}»",
                en: "automatic repair of @{} (reverted at @{}): made by the repairer ({}), attempt {} of {}; verdict “{}”",
                n(rep, "of"),
                n(rep, "revert_tx"),
                flat(s(rep, "repairer")),
                n(rep, "attempt"),
                n(rep, "max_attempts"),
                flat(s(rep, "verdict"))
            )));
            out.push_str(&style::plain(msg!(es: "  lo que el servidor comprobó él mismo sobre el resultado:", en: "  what the server itself checked about the result:").get()));
            if rep["clean_copy"] == true {
                out.push_str(&style::plain(msg!(es: "  - el resultado del reparador se verificó en una copia limpia", en: "  - the repairer’s result was verified in a clean copy").get()));
            }
            for c in list(rep, "checks") {
                let how = if c["skipped"] == true {
                    tr!(es: "no se corrió: {}", en: "not run: {}", flat(s(c, "note")))
                } else if c["ok"] == true {
                    tr!(es: "pasó ({})", en: "passed ({})", ms(&c["duration_ms"]))
                } else {
                    tr!(es: "falló ({})", en: "failed ({})", ms(&c["duration_ms"]))
                };
                out.push_str(&style::plain(&format!(
                    "  - {}: {how} · {}",
                    s(c, "name"),
                    flat(s(c, "command"))
                )));
            }
            out.push_str(&style::plain(&tr!(
                es: "  - repetición de las pruebas que fallaron: {} ({})",
                en: "  - rerun of the tests that failed: {} ({})",
                flat(s(&rep["rerun"], "command")),
                if s(&rep["rerun"], "scope") == "narrow" {
                    msg!(es: "solo esas pruebas", en: "only those tests").get()
                } else {
                    msg!(es: "la batería completa: no se pudo acotar", en: "the full suite: it could not be narrowed").get()
                }
            )));
            if rep["allow_test_changes"] == true {
                out.push_str(&style::plain(msg!(es: "  - el proyecto permite cambiar las pruebas (allow_test_changes = true): no se exigió que siguieran intactas", en: "  - the project allows changing tests (allow_test_changes = true): they were not required to stay untouched").get()));
            } else {
                out.push_str(&style::plain(msg!(es: "  - no se borró ni se saltó ninguna de las pruebas que fallaron", en: "  - none of the tests that failed was deleted or skipped").get()));
            }
            let touched: Vec<&str> = list(rep, "test_files_touched")
                .filter_map(Value::as_str)
                .collect();
            if !touched.is_empty() {
                out.push_str(&style::plain(&tr!(
                    es: "  - OJO: el reparador editó archivos con las pruebas que fallaron: {} (revísalo)",
                    en: "  - CAREFUL: the repairer edited files with the tests that failed: {} (review it)",
                    touched.join(", ")
                )));
            }
            let why = s(rep, "explanation");
            if !why.is_empty() {
                out.push_str(&style::plain(&tr!(
                    es: "  - lo que dice el reparador (texto de un agente, no verificado): {}",
                    en: "  - what the repairer says (text from an agent, not verified): {}",
                    flat(why)
                )));
            }
        }
        let v = &seen["verified"];
        if v.is_object() {
            out.push_str(&style::plain(&tr!(
                es: "verificado: @verde está en @{} ({}), que lo incluye",
                en: "verified: green is at @{} ({}), which includes it",
                n(v, "green_tx"),
                s(v, "scope")
            )));
        } else {
            out.push_str(&style::plain(msg!(es: "verificado: todavía no (@verde no llega a este cambio)", en: "verified: not yet (green does not reach this change)").get()));
        }
        if let Some(by) = seen["reverted_by"].as_u64() {
            if told.is_none() {
                out.push_str(&reverted(by));
            }
            bring_back = Some(n(r, "tx"));
        }
    }
    let post: Vec<&Value> = list(r, "post_notes").collect();
    if !post.is_empty() {
        out.push_str(&style::detail(
            msg!(es: "notas posteriores (después de entrar)", en: "later notes (after landing)")
                .get(),
        ));
        for p in post {
            let state = match (s(p, "kind"), p["closed_by"].as_str()) {
                ("review-concern", Some(by)) => {
                    tr!(es: "cerrada por {}", en: "closed by {}", flat(by))
                }
                ("review-concern", None) => msg!(es: "ABIERTA", en: "OPEN").get().to_string(),
                _ => String::new(),
            };
            out.push_str(&style::plain(&format!(
                "{} [{}] {} · {} {}",
                s(p, "id"),
                s(p, "kind"),
                flat(s(p, "agent")),
                format_time(n(p, "time_unix_ms")),
                state
            )));
            if let Some(line) = person_line(s(p, "agent"), &p["person"]) {
                out.push_str(&style::plain(&format!("  {line}")));
            }
            if let Some(line) = p["closed_by"]
                .as_str()
                .and_then(|by| person_line(by, &p["closed_by_person"]))
            {
                out.push_str(&style::plain(
                    &tr!(es: "  cierre {line}", en: "  closing {line}"),
                ));
            }
            for line in s(p, "text").lines().take(NOTES_LINES) {
                out.push_str(&style::plain(&format!("| {line}")));
            }
        }
    }
    let tx = n(r, "tx");
    out.push_str(&style::next(&match bring_back {
        Some(back) => format!("jig reapply @{back} · jig show @{tx} --diff"),
        None => format!("jig show @{tx} --diff"),
    }));
    out
}

/// The marks after a record in `jig log`.
pub fn log_marks(t: &Value) -> String {
    let mut marks = Vec::new();
    if t["has_notes"] == true {
        marks.push(msg!(es: "con notas", en: "with notes").get().to_string());
    }
    let links = n(t, "links");
    if links > 0 {
        marks.push(tr!(
            es: "{links} enlace{}",
            en: "{links} link{}",
            if links == 1 { "" } else { "s" }
        ));
    }
    let post = n(t, "post_notes");
    if post > 0 {
        marks.push(if post == 1 {
            tr!(es: "{post} nota posterior", en: "{post} later note")
        } else {
            tr!(es: "{post} notas posteriores", en: "{post} later notes")
        });
    }
    if marks.is_empty() {
        String::new()
    } else {
        format!(" [{}]", marks.join(", "))
    }
}

/// `jig why`.
pub fn why(r: &Value) -> String {
    let line = &r["line"];
    let history = tr!(
        es: "{} cambio{} del tronco (hoy @{})",
        en: "{} trunk change{} (now @{})",
        n(r, "touched_by"),
        if n(r, "touched_by") == 1 { "" } else { "s" },
        n(r, "tip")
    );
    let mut next = None;
    let mut out = if line.is_object() {
        let at = format!("{}:{}", s(r, "path"), n(line, "line"));
        if line["draft"] == true {
            style::head(
                style::good(&at),
                msg!(es: "sin entrar todavía (es de tu borrador)", en: "not landed yet (it is in your draft)").get(),
            ) + &style::plain(&flat(s(line, "text")))
        } else if line["tx"].is_null() {
            style::head(
                style::good(&at),
                msg!(es: "no se pudo atribuir a un cambio", en: "could not be attributed to a change").get(),
            )
        } else {
            next = Some(format!("jig show @{}", n(line, "tx")));
            let mut card = style::head(
                style::good(&at),
                &tr!(
                    es: "la introdujo @{} · {} · {}",
                    en: "introduced by @{} · {} · {}",
                    n(line, "tx"),
                    flat(author_of(line)),
                    format_time(n(line, "time_unix_ms"))
                ),
            );
            card.push_str(&accepted_line(line, ""));
            card.push_str(&style::plain(&flat(s(line, "text"))));
            card.push_str(&style::plain(
                &tr!(es: "«{}»", en: "“{}”", flat(s(line, "motive"))),
            ));
            let task = flat(s(line, "task"));
            if !task.is_empty() && task != flat(s(line, "motive")) {
                card.push_str(&style::detail(
                    &tr!(es: "tarea: {task}", en: "task: {task}"),
                ));
            }
            let said = crate::render::according_to_git(line);
            if !said.is_empty() {
                card.push_str(&style::plain(said.trim()));
            }
            card.push_str(&links_text(line));
            if let Some(note) = line["note"].as_str() {
                card.push_str(&style::plain(
                    &tr!(es: "nota: {}", en: "note: {}", flat(note)),
                ));
            }
            card
        }
    } else {
        style::head(style::good(s(r, "path")), &history)
    };
    if line.is_object() {
        out.push_str(&style::detail(&history));
    }
    for c in list(r, "changes") {
        out.push_str(&style::plain(&tr!(
            es: "@{}  {}  {}  {} «{}»",
            en: "@{}  {}  {}  {} “{}”",
            n(c, "tx"),
            format_time(n(c, "time_unix_ms")),
            flat(author_of(c)),
            match s(c, "op") {
                "add" => msg!(es: "creó", en: "created").get(),
                "delete" => msg!(es: "borró", en: "deleted").get(),
                _ => msg!(es: "modificó", en: "modified").get(),
            },
            flat(s(c, "motive"))
        )));
        out.push_str(&accepted_line(c, "    "));
        let said = crate::render::according_to_git(c);
        if !said.is_empty() {
            out.push_str(&format!("     {}\n", said.trim()));
        }
        out.push_str(&links_text(c));
        if let Some(note) = c["note"].as_str() {
            out.push_str(&tr!(es: "      nota: {}\n", en: "      note: {}\n", flat(note)));
        }
    }
    if next.is_none() && list(r, "changes").next().is_some() {
        next = Some("jig show @N".to_string());
    }
    if let Some(command) = next {
        out.push_str(&style::next(&command));
    }
    out
}

/// Who a line of `why` names: the author of a delegated change, else the agent.
fn author_of(c: &Value) -> &str {
    crate::render::delegated(c).map_or(s(c, "agent"), |(author, _)| author)
}

/// `indent` sets it under an entry of the list, as its note.
fn accepted_line(c: &Value, indent: &str) -> String {
    match crate::render::delegated(c) {
        Some((_, by)) => {
            let said = style::detail(&crate::render::accepted_by(&flat(&by)));
            format!("{indent}{said}")
        }
        None => String::new(),
    }
}

fn links_text(c: &Value) -> String {
    let links: Vec<String> = list(c, "links")
        .map(|l| format!("{} @{}", link_phrase(s(l, "kind"), true), n(l, "to")))
        .collect();
    if links.is_empty() {
        String::new()
    } else {
        tr!(es: "      enlaces: {}\n", en: "      links: {}\n", links.join("; "))
    }
}

/// `jig note`.
pub fn note(r: &Value) -> String {
    if let Some(id) = r["resolved"].as_str() {
        return if r["already_closed"] == true {
            style::head(
                style::good(msg!(es: "Ya cerrada", en: "Already closed").get()),
                &tr!(es: "nota {id}", en: "note {id}"),
            )
        } else {
            style::head(
                style::good(msg!(es: "Cerrada", en: "Closed").get()),
                &tr!(es: "nota {id} (cambio @{})", en: "note {id} (change @{})", n(r, "tx")),
            )
        };
    }
    let mut out = style::head(
        style::good(&tr!(es: "Anotado @{}", en: "Noted @{}", n(r, "tx"))),
        &tr!(es: "nota {} ({})", en: "note {} ({})", s(r, "id"), s(r, "kind")),
    );
    if s(r, "kind") == "review-concern" {
        out.push_str(&style::plain(&tr!(
            es: "sale en jig status del autor y en el tablero hasta cerrarla: jig note @{} --resolve {}",
            en: "shows in the author’s jig status and on the board until closed: jig note @{} --resolve {}",
            n(r, "tx"),
            s(r, "id")
        )));
    }
    out + &style::next(&format!("jig show @{}", n(r, "tx")))
}

/// The open review notes on the changes of the caller (`jig status`, `jig start`) or on the project (`jig board`).
pub fn concerns(r: &Value) -> String {
    let mut out = String::new();
    for c in list(r, "concerns") {
        out.push_str(&style::plain(&tr!(
            es: "Nota de revisión abierta {} sobre @{} (de {}): «{}» · al atenderla: jig note @{} --resolve {}",
            en: "Open review note {} on @{} (from {}): “{}” · once dealt with: jig note @{} --resolve {}",
            s(c, "id"),
            n(c, "tx"),
            flat(s(c, "by")),
            flat(s(c, "text")),
            n(c, "tx"),
            s(c, "id")
        )));
        if let Some(line) = person_line(s(c, "by"), &c["person"]) {
            out.push_str(&style::plain(&format!("  {line}")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn card() -> Value {
        json!({
            "tx": 12, "parent": 11, "kind": {"type": "land"}, "motive": "m", "task": "t", "agent": "a",
            "time_unix_ms": 0, "files": 1, "changes": [{"path": "a.rs", "op": "modify", "size": 3}],
            "agent_says": {"motive": "m", "notes": {"text": "uno\ndos\x1b[2J", "bytes": 9}, "links": []},
            "links": {"out": [{"kind": "follows", "to": 7, "tx": 7, "motive": "base", "agent": "b"}],
                      "in": [{"kind": "fixes", "tx": 15, "motive": "arreglo", "agent": "c"}]},
            "server_saw": {"check": {"command": "cargo check", "duration_ms": 2500}, "zones": [],
                           "agent_test": {"exit_code": 0, "command": "cargo test", "duration_ms": 1000},
                           "batch_size": 3, "approved_by": null, "resolver": null,
                           "verified": null, "reverted_by": 20},
            "post_notes": [{"id": "N1", "kind": "review-concern", "agent": "rev", "time_unix_ms": 0, "text": "falta X", "closed_by": null}],
        })
    }

    /// Who proposed is the author only when the server says somebody else accepted it: a `human`
    /// anybody can declare must not take the place of the agent.
    #[test]
    fn log_and_why_name_the_author_only_when_somebody_else_accepted_it() {
        let delegated = json!({"tx": 3, "agent": "carmen", "human": "ana", "merged_by": "carmen",
            "op": "modify", "motive": "m", "time_unix_ms": 0});
        let declared = json!({"tx": 2, "agent": "bot", "human": "zoe", "merged_by": null,
            "op": "modify", "motive": "m", "time_unix_ms": 0});
        let log = crate::render::log(
            &json!({"project": "p", "tip": 3, "records": [delegated, declared]}),
        );
        let why = why(&json!({"path": "a.rs", "tip": 3, "touched_by": 2,
            "changes": [delegated, declared]}));
        for text in [log, why] {
            assert!(text.contains("ana") && text.contains("bot"), "{text}");
            assert_eq!(text.matches("carmen").count(), 1, "{text}");
            assert!(!text.contains("zoe"), "{text}");
        }
    }

    #[test]
    fn a_public_card_says_what_is_hidden_instead_of_what_did_not_happen() {
        let mut c = card();
        c["public_view"] = json!(true);
        c["responsible"] = json!({"display": "Acme"});
        c["server_saw"] = json!({"batch_size": 2});
        let t = show(&c, false);
        for part in [
            "check: «(oculto)»",
            "verificado: «(oculto)»",
            "Responsable del agente: Acme",
        ] {
            assert!(t.contains(part), "{part}: {t}");
        }
        assert!(
            !t.contains("no lo corrió") && !t.contains("todavía no"),
            "{t}"
        );
    }

    #[test]
    fn the_card_keeps_the_agents_words_apart_from_what_the_server_saw() {
        let t = show(&card(), false);
        let says = t.find("Lo que dice el agente").unwrap();
        let saw = t.find("Lo que comprobó el servidor").unwrap();
        assert!(says < saw);
        assert!(t.contains("da seguimiento a @7") && t.contains("corregido por @15"));
        assert!(t.contains("el servidor lo corrió") && t.contains("lote de 3"));
        assert!(t.contains("Lo corrió el cliente"));
        assert!(t.contains("revertido por @20") && t.contains("jig reapply @12"));
        assert!(t.contains("ABIERTA") && t.contains("verificado: todavía no"));
        assert!(
            t.contains("  | uno") && t.contains("  | dos"),
            "notes are indented, never loose lines"
        );
    }

    #[test]
    fn a_reverted_change_says_it_once_and_ends_with_one_next_step() {
        let mut c = card();
        c["reverted_by"] = json!(20);
        c["links"]["in"] =
            json!([{"kind": "reverts", "tx": 20, "motive": "revert m", "agent": "jig"}]);
        let t = show(&c, false);
        assert_eq!(t.matches("revertido por @20").count(), 1, "{t}");
        assert_eq!(t.matches("siguiente:").count(), 1, "{t}");
        let last = t.lines().last().unwrap();
        assert!(
            last.contains("jig reapply @12") && last.contains("jig show @12 --diff"),
            "{t}"
        );
    }

    #[test]
    fn long_notes_are_cut_unless_asked_for() {
        let mut c = card();
        c["agent_says"]["notes"]["text"] =
            json!((0..100).map(|i| format!("l{i}\n")).collect::<String>());
        assert!(show(&c, false).contains("60 líneas más"));
        assert!(!show(&c, true).contains("líneas más"));
    }

    #[test]
    fn why_names_the_change_that_wrote_the_line() {
        let r = json!({"path": "a.rs", "tip": 20, "touched_by": 2,
            "line": {"line": 4, "text": "let x = 1;", "tx": 9, "motive": "m", "agent": "a", "task": "t",
                     "time_unix_ms": 0, "links": [{"kind": "fixes", "to": 3}], "note": "porque sí"},
            "changes": [{"tx": 9, "op": "modify", "motive": "m", "agent": "a", "time_unix_ms": 0, "links": [], "note": null}]});
        let t = why(&r);
        assert!(
            t.contains("a.rs:4")
                && t.contains("@9")
                && t.contains("corrige a @3")
                && t.contains("porque sí")
        );
    }

    #[test]
    fn notes_files_are_read_with_a_limit() {
        let dir = std::env::temp_dir().join(format!("jig-notes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("ok.md");
        std::fs::write(&ok, "# hola\n").unwrap();
        assert_eq!(read_notes(ok.to_str().unwrap()).unwrap(), "# hola\n");
        let big = dir.join("big.md");
        std::fs::write(&big, vec![b'x'; NOTES_MAX + 1]).unwrap();
        assert!(read_notes(big.to_str().unwrap()).is_err());
        let bin = dir.join("bin");
        std::fs::write(&bin, [0xff, 0xfe]).unwrap();
        assert!(read_notes(bin.to_str().unwrap()).is_err());
        assert!(read_notes(dir.join("nope").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concerns_say_how_to_close_them() {
        let t = concerns(&json!({"concerns": [{"id": "N2", "tx": 5, "by": "rev", "text": "mal"}]}));
        assert!(t.contains("jig note @5 --resolve N2"));
        assert_eq!(concerns(&json!({})), "");
    }
}
