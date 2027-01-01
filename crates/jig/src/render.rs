// lang:file
//! What `jig` says: the shape of `style`, one text for people and agents.

use jig_types::lang::Text;
use jig_types::refusal::propose_step;
use jig_types::{msg, tr};
use serde_json::Value;

use crate::style::{self, bad, bold, detail, dim, good, head, next, plain};

/// How many paths a listing shows before it only counts the rest.
const SHOWN: usize = 12;
/// Lines of each side shown for a clashing stretch, and how many stretches get their text.
const HUNK_LINES: usize = 6;
const HUNK_SHOWN: usize = 2;

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn plural(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

pub(crate) fn files(count: u64) -> String {
    plural(
        count,
        msg!(es: "archivo", en: "file").get(),
        msg!(es: "archivos", en: "files").get(),
    )
}

/// `A a.rs`, `M b.rs`, `D c.rs` lines for a change summary, capped.
fn change_lines(summary: &Value, indent: &str) -> String {
    let list = summary.get("changes").and_then(Value::as_array);
    let mut out = String::new();
    for c in list.into_iter().flatten().take(SHOWN) {
        let mark = match s(c, "op") {
            "add" => "A",
            "delete" => "D",
            _ => "M",
        };
        out.push_str(&format!("{indent}{mark} {}\n", s(c, "path")));
    }
    let total = n(summary, "total");
    if total > SHOWN as u64 {
        out.push_str(&tr!(
            es: "{indent}… y {} más\n",
            en: "{indent}… and {} more\n",
            total - SHOWN as u64));
    }
    out
}

fn counts(summary: &Value) -> String {
    let (a, m, d) = (
        n(summary, "added"),
        n(summary, "modified"),
        n(summary, "deleted"),
    );
    let mut parts = Vec::new();
    if m > 0 {
        parts.push(plural(
            m,
            msg!(es: "modificado", en: "modified").get(),
            msg!(es: "modificados", en: "modified").get(),
        ));
    }
    if a > 0 {
        parts.push(plural(
            a,
            msg!(es: "nuevo", en: "new").get(),
            msg!(es: "nuevos", en: "new").get(),
        ));
    }
    if d > 0 {
        parts.push(plural(
            d,
            msg!(es: "borrado", en: "deleted").get(),
            msg!(es: "borrados", en: "deleted").get(),
        ));
    }
    if parts.is_empty() {
        msg!(es: "sin cambios", en: "no changes").get().into()
    } else {
        parts.join(", ")
    }
}

fn conflict_meaning(kind: &str) -> &'static str {
    match kind {
        "modify_modify" => msg!(es: "cambiado en los dos lados", en: "changed on both sides").get(),
        "modify_delete" => msg!(es: "tú lo modificaste, el tronco lo borró", en: "you changed it, the trunk deleted it").get(),
        "delete_modify" => msg!(es: "tú lo borraste, el tronco lo modificó", en: "you deleted it, the trunk changed it").get(),
        "add_add" => msg!(es: "creado en los dos lados", en: "created on both sides").get(),
        "file_directory" => msg!(es: "archivo contra directorio del mismo nombre", en: "file against a directory of the same name").get(),
        "case_collision" => msg!(es: "rutas que solo difieren en mayúsculas", en: "paths that differ only in letter case").get(),
        _ => msg!(es: "choca con el tronco", en: "clashes with the trunk").get(),
    }
}

fn rule_label(rule: &str) -> &'static str {
    match rule {
        "lines" => msg!(es: "líneas", en: "lines").get(),
        "keys" => msg!(es: "claves", en: "keys").get(),
        "set-lines" => msg!(es: "conjunto de líneas", en: "set of lines").get(),
        "union" => msg!(es: "unión de inserciones", en: "union of insertions").get(),
        "regenerate" => msg!(es: "regenerar", en: "regenerate").get(),
        _ => msg!(es: "archivo", en: "file").get(),
    }
}

/// `7`, `7-9` or `tras la línea 6` for a span of lines.
fn span_text(span: &Value) -> String {
    let (start, count) = (n(span, "start"), n(span, "count"));
    match count {
        0 => tr!(es: "tras la línea {}", en: "after line {}", start.saturating_sub(1)),
        1 => start.to_string(),
        _ => format!("{start}-{}", start + count - 1),
    }
}

/// Up to `HUNK_LINES` lines of one side of a clashing stretch, indented under the conflict.
fn side_lines(label: &str, side: &Value) -> String {
    let lines: Vec<&str> = side["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if lines.is_empty() {
        return format!(
            "    {}  {}\n",
            dim(label),
            msg!(es: "(sin líneas)", en: "(no lines)").get()
        );
    }
    let mut out = String::new();
    for (i, line) in lines.iter().take(HUNK_LINES).enumerate() {
        if i == 0 {
            out.push_str(&format!("    {}  {line}\n", dim(label)));
        } else {
            out.push_str(&format!("            {line}\n"));
        }
    }
    let hidden = lines.len().saturating_sub(HUNK_LINES) as u64 + n(side, "lines_more");
    if hidden > 0 {
        out.push_str(&tr!(
            es: "            … y {hidden} líneas más\n",
            en: "            … and {hidden} more lines\n"
        ));
    }
    out
}

/// The note of a conflict about names, as what happened and what each side keeps. The client puts
/// the strings of an answer on one line before they are rendered, so ` ⏎ ` is that break too.
fn name_note(conflict: &Value) -> Option<(&str, &str)> {
    let note = s(conflict, "note");
    ["\n", " ⏎ "].iter().find_map(|br| {
        note.split_once(br)
            .filter(|(_, choices)| choices.starts_with("jig resolve "))
    })
}

fn conflict_lines(conflicts: &Value) -> String {
    let mut out = String::new();
    for c in conflicts.as_array().into_iter().flatten() {
        let rule = s(c, "rule");
        let hunks: &[Value] = c["hunks"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let keys: Vec<&str> = c["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let what = if let Some(h) = hunks.first() {
            let more = n(c, "hunks_more") + hunks.len() as u64 - 1;
            let extra = if more > 0 {
                tr!(es: " (y {} tramos más)", en: " (and {} more stretches)", more)
            } else {
                String::new()
            };
            let (mine, theirs) = (span_text(&h["mine"]), span_text(&h["theirs"]));
            if mine == theirs && n(&h["mine"], "count") == 1 {
                tr!(es: "línea {mine}{extra}", en: "line {mine}{extra}")
            } else {
                tr!(
                    es: "líneas: tuyas {mine}, tronco {theirs}{extra}",
                    en: "lines: yours {mine}, trunk {theirs}{extra}"
                )
            }
        } else if !keys.is_empty() {
            tr!(
                es: "{} {}",
                en: "{} {}",
                if keys.len() == 1 {
                    msg!(es: "clave", en: "key").get()
                } else {
                    msg!(es: "claves", en: "keys").get()
                },
                keys.join(", ")
            )
        } else if let Some((happened, _)) = name_note(c) {
            // Who changed it follows with a comma.
            happened.trim_end_matches('.').to_string()
        } else if let Some(note) = c["note"].as_str() {
            note.to_string()
        } else {
            conflict_meaning(s(c, "kind")).to_string()
        };
        let mut facts = vec![what];
        let change = &c["theirs_change"];
        if change.is_object() && change["in_batch"] == true {
            facts.push(tr!(
                es: "{} «{}» (carpeta {}, mismo lote)",
                en: "{} “{}” (folder {}, same batch)",
                s(change, "agent"),
                s(change, "motive"),
                s(change, "folder")
            ));
        } else if change.is_object() {
            facts.push(tr!(
                es: "@{} {} «{}»",
                en: "@{} {} “{}”",
                n(change, "tx"),
                s(change, "agent"),
                short(s(change, "motive").lines().next().unwrap_or(""), 70)
            ));
        }
        if let Some(note) = change["note"].as_str().filter(|note| !note.is_empty()) {
            facts.push(tr!(es: "nota: «{}»", en: "note: “{}”", short(note, 100)));
        }
        match s(c, "marks") {
            "marked" => facts.push(
                msg!(es: "marcado en el archivo", en: "marked in the file")
                    .get()
                    .into(),
            ),
            "edited" => facts.push(
                msg!(es: "ya editado, sin marcas", en: "already edited, no marks")
                    .get()
                    .into(),
            ),
            _ => {}
        }
        if let Some(f) = c["fallback"].as_str() {
            facts.push(tr!(
                es: "la regla {} no pudo aplicarse, se probó {f}",
                en: "rule {} could not be applied, tried {f}",
                rule_label(rule)
            ));
        }
        out.push_str(&format!(
            "  {}  {}\n",
            s(c, "path"),
            dim(&facts.join(" · "))
        ));
        // On its own line: who changed it is said of what happened, not of a choice.
        if let Some((_, choices)) = name_note(c) {
            out.push_str(&format!("      {choices}\n"));
        }
        for h in hunks.iter().take(HUNK_SHOWN) {
            out.push_str(&side_lines(
                msg!(es: "tuyo  ", en: "yours ").get(),
                &h["mine"],
            ));
            out.push_str(&side_lines(
                msg!(es: "tronco", en: "trunk ").get(),
                &h["theirs"],
            ));
        }
    }
    out
}

/// Joins, renumbering and regeneration the merge did (contract F2 §A.7).
fn merge_notes(r: &Value) -> String {
    let mut out = String::new();
    let paths = |key: &str| -> Vec<String> {
        r[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|j| match j.get("rule").and_then(Value::as_str) {
                Some(rule) => format!("{} ({})", s(j, "path"), rule_label(rule)),
                None => s(j, "path").to_string(),
            })
            .collect()
    };
    let joined = paths("joined");
    if !joined.is_empty() {
        out.push_str(&detail(&tr!(
            es: "unidos con lo del tronco: {}",
            en: "merged with the trunk's: {}",
            shown_list(&joined)
        )));
    }
    for rn in r["renumbered"].as_array().into_iter().flatten() {
        out.push_str(&plain(&tr!(
            es: "renumerado {} → {}",
            en: "renumbered {} → {}",
            s(rn, "from"),
            s(rn, "to")
        )));
    }
    let regenerated: Vec<&str> = r["regenerated"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !regenerated.is_empty() {
        out.push_str(&detail(&tr!(
            es: "regenerado: {}",
            en: "regenerated: {}",
            regenerated.join(", ")
        )));
    }
    let pending: Vec<&str> = r["regenerate_pending"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !pending.is_empty() {
        let last = r["regenerated_in"]
            .as_u64()
            .map_or_else(String::new, |tx| format!(" @{tx}"));
        out.push_str(&plain(&tr!(
            es: "por regenerar: {} (se hace una vez para el lote, en{last}; quedó la versión del tronco, jig sync trae la nueva)",
            en: "to regenerate: {} (done once for the batch, in{last}; the trunk's version was kept, jig sync brings the new one)",
            pending.join(", ")
        )));
    }
    out
}

fn shown_list(items: &[String]) -> String {
    if items.len() <= SHOWN {
        return items.join(", ");
    }
    tr!(
        es: "{}, … y {} más",
        en: "{}, … and {} more",
        items[..SHOWN].join(", "),
        items.len() - SHOWN
    )
}

/// `text` cut to `max` characters, on one line.
pub fn short(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{cut}…")
}

/// The longest project command printed to an agent (one line).
const COMMAND_SHOWN: usize = 120;

/// What one `jig test` run was and how it went.
pub struct TestRun<'a> {
    /// The command line that ran.
    pub label: &'a str,
    /// Where it came from: `check`, `agent_test`, `test` (`--full`) or `custom` (`jig test -- cmd`).
    pub source: &'a str,
    /// Whether it is the project's battery (a person asked for it) and not the light check.
    pub heavy: bool,
    /// Exit code.
    pub exit_code: i64,
    /// Whether the time limit killed it.
    pub timed_out: bool,
    /// The time limit, seconds.
    pub limit_s: u64,
    /// Wall time.
    pub duration_ms: u64,
    /// Whether the receipt was stored.
    pub receipt_stored: bool,
    /// Whether the server said the change will be tested after it enters.
    pub will_verify: Option<bool>,
    /// What follows a green one ([`land_step`]).
    pub land_step: &'a str,
}

/// The answer of `jig test`: the verdict with its time, the exact command that ran (so the agent knows
/// what it covers) and the next step (contract F9 §3).
pub fn test_result(t: &TestRun<'_>) -> String {
    let what = if t.heavy {
        msg!(es: "pruebas", en: "tests").get()
    } else {
        msg!(es: "comprobación ligera", en: "light check").get()
    };
    let time = duration(t.duration_ms);
    let mut out = if t.exit_code == 0 {
        head(
            good(msg!(es: "Pasó", en: "Passed").get()),
            &tr!(es: "{what} · código 0 · {time}", en: "{what} · code 0 · {time}"),
        )
    } else if t.timed_out {
        head(
            bad(msg!(es: "Detenida", en: "Timed out").get()),
            &tr!(
                es: "{what} · superó el límite de {} s",
                en: "{what} · over the {} s limit",
                t.limit_s
            ),
        )
    } else {
        head(
            bad(msg!(es: "Falló", en: "Failed").get()),
            &tr!(es: "{what} · código {} · {time}", en: "{what} · code {} · {time}", t.exit_code),
        )
    };
    out.push_str(&plain(&short(t.label, COMMAND_SHOWN)));
    let origin = match t.source {
        "check" => {
            msg!(es: "[commands] check de jig.toml", en: "[commands] check of jig.toml").get()
        }
        "agent_test" => {
            msg!(es: "[commands] agent_test de jig.toml", en: "[commands] agent_test of jig.toml")
                .get()
        }
        "test" => msg!(es: "[commands] test de jig.toml", en: "[commands] test of jig.toml").get(),
        _ => msg!(es: "tu comando", en: "your command").get(),
    };
    let receipt = if t.receipt_stored {
        msg!(es: "comprobante guardado", en: "receipt saved").get()
    } else {
        msg!(es: "sin comprobante (la carpeta cambió o no se pudo guardar)", en: "no receipt (the folder changed or it could not be saved)").get()
    };
    out.push_str(&detail(&format!("{origin} · {receipt}")));
    if t.exit_code == 0 && !t.heavy {
        out.push_str(&detail(if t.will_verify == Some(true) {
            msg!(es: "cubre solo ese comando · el servidor prueba después de entrar", en: "covers only that command · the server tests after landing").get()
        } else {
            msg!(es: "cubre solo ese comando", en: "covers only that command").get()
        }));
    }
    out.push_str(&next(if t.exit_code != 0 {
        msg!(es: "arregla lo que dice la salida y repite jig test", en: "fix what the output says, then jig test").get()
    } else {
        t.land_step
    }));
    out
}

/// `12,3 s` or `850 ms`.
fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        tr!(
            es: "{},{} s",
            en: "{}.{} s",
            ms / 1000, (ms % 1000) / 100)
    }
}

/// What to do about the conflicts listed: the next step and, under it, what `--theirs` would lose.
/// The end of an answer.
fn resolve_hint(conflicts: &Value) -> String {
    let all: &[Value] = conflicts.as_array().map(Vec::as_slice).unwrap_or(&[]);
    // A conflict about names says in its note what each side keeps; no text of a file is at stake.
    let (names, list): (Vec<&Value>, Vec<&Value>) =
        all.iter().partition(|c| name_note(c).is_some());
    if list.is_empty() && !names.is_empty() {
        return next(msg!(
            es: "jig resolve <ruta> --theirs o --mine, según la nota (choques de nombres: una orden cierra todas sus rutas)",
            en: "jig resolve <path> --theirs or --mine, as the note says (name clashes: one command closes all their paths)"
        ).get());
    }
    let first = list
        .first()
        .map(|c| s(c, "path"))
        .unwrap_or(msg!(es: "<ruta>", en: "<path>").get());
    let target = if list.len() > 1 {
        tr!(es: "{first} (y cada uno de los demás)", en: "{first} (and each of the others)")
    } else {
        first.to_string()
    };
    let marks = |c: &Value| s(c, "marks").to_string();
    let any = |m: &str| list.iter().any(|c| marks(c) == m);
    let unknown = list
        .iter()
        .any(|c| c.get("marks").is_none_or(Value::is_null) || marks(c) == "pending");
    let (marked, edited, none) = (any("marked"), any("edited"), any("none"));
    let mut out = String::new();
    if edited && (marked || unknown) {
        out.push_str(&detail(
            msg!(
                es: "ya editados, sin marcas: jig resolve <ruta> los cierra",
                en: "already edited, no marks: jig resolve <path> closes them"
            )
            .get(),
        ));
    }
    if none && (marked || unknown || edited) {
        out.push_str(&detail(msg!(
            es: "sin marcas (borrados, binarios, JSON por claves): jig resolve <ruta> --mine o --theirs",
            en: "no marks (deletions, binaries, JSON by keys): jig resolve <path> --mine or --theirs"
        ).get()));
    }
    if !names.is_empty() {
        out.push_str(&detail(msg!(
            es: "choques de nombres: jig resolve <ruta> --theirs o --mine, según la nota (cierra todas sus rutas)",
            en: "name clashes: jig resolve <path> --theirs or --mine, as the note says (closes all its paths)"
        ).get()));
    }
    if marked {
        out.push_str(&next(
            msg!(
                es: "quita las marcas <<<<<<< ||||||| ======= >>>>>>>",
                en: "remove the <<<<<<< ||||||| ======= >>>>>>> marks"
            )
            .get(),
        ));
        out.push_str(&tr!(
            es: "             y luego jig resolve {target}\n",
            en: "        then jig resolve {target}\n"
        ));
    } else if unknown {
        out.push_str(&detail(
            msg!(
                es: "jig sync marca solo los tramos que chocan; lo demás queda unido",
                en: "jig sync marks only the clashing hunks; the rest is merged"
            )
            .get(),
        ));
        out.push_str(&next(&tr!(
            es: "jig sync, arregla las líneas marcadas, jig resolve {target}",
            en: "jig sync, fix the marked lines, jig resolve {target}"
        )));
    } else if edited {
        out.push_str(&next(&tr!(
            es: "jig resolve {target} (si el contenido es el final)",
            en: "jig resolve {target} (if the content is final)"
        )));
    } else {
        out.push_str(&next(&tr!(
            es: "jig resolve {target} --theirs o --mine",
            en: "jig resolve {target} --theirs or --mine"
        )));
    }
    out.push_str(&detail(
        msg!(
            es: "archivo entero: --theirs descarta TODO lo tuyo · --mine descarta lo del tronco",
            en: "whole file instead: --theirs drops ALL yours · --mine drops the trunk's"
        )
        .get(),
    ));
    out
}

/// `jig import`.
pub fn import(r: &Value, dir: &str) -> String {
    let project = s(r, "project");
    let mut out = head(
        good(msg!(es: "Importado @1", en: "Imported @1").get()),
        &format!("{project} · {}", files(n(r, "files"))),
    );
    out.push_str(&plain(&tr!(es: "desde {dir}", en: "from {dir}")));
    if r.get("template").and_then(Value::as_bool) == Some(true) {
        out.push_str(&detail(msg!(es: "esa carpeta es ahora la plantilla de las carpetas nuevas", en: "that folder is now the template for new folders").get()));
    }
    out.push_str(&detail(&tr!(es: "para hacerla la carpeta principal: jig main <carpeta> --project {project}", en: "to make it the main folder: jig main <folder> --project {project}")));
    out.push_str(&next(&tr!(
        es: "jig start \"tarea\" --project {project}",
        en: "jig start \"task\" --project {project}"
    )));
    out
}

/// `jig start`: the path first. What to do next is said by the caller, after the trunk's notes.
pub fn start(r: &Value) -> String {
    let mut out = format!("{}\n", good(s(r, "path")));
    let (base, tip, behind) = (n(r, "base_tx"), n(r, "tip"), n(r, "behind"));
    let made = matches!(s(r, "status"), "created" | "reused");
    let mut ready = match (made, behind == 0) {
        (true, true) => tr!(es: "lista en @{base}", en: "ready at @{base}"),
        (true, false) => tr!(
            es: "lista en @{base} · el tronco ya está en @{tip} ({} cambiados): jig sync los trae",
            en: "ready at @{base} · the trunk is already at @{tip} ({} changed): jig sync brings them",
            files(behind)
        ),
        (false, true) => {
            tr!(es: "ya la tenías · al día en @{tip}", en: "already yours · up to date at @{tip}")
        }
        (false, false) => tr!(
            es: "ya la tenías · base @{base}, tronco @{tip} ({} cambiados)",
            en: "already yours · base @{base}, trunk @{tip} ({} changed)",
            files(behind)
        ),
    };
    if !s(r, "task").is_empty() {
        ready.push_str(&format!(" · {}", short(s(r, "task"), 60)));
    }
    out.push_str(&plain(&ready));
    out.push_str(&followed(r));
    let mut facts = Vec::new();
    if made {
        facts.push(msg!(es: "limpia", en: "clean").get().to_string());
    }
    let health = crate::render_verify::health(&r["trunk"], &r["will_verify"]);
    if !health.is_empty() {
        facts.push(health);
    }
    facts.push(tr!(
        es: "puertos desde {} (.jig/env)",
        en: "ports from {} (.jig/env)",
        n(r, "port_base")
    ));
    out.push_str(&detail(&facts.join(" · ")));
    match (r["agents_test"] == false, r["will_verify"] == false) {
        (true, false) => out.push_str(&plain(msg!(es: "no corras pruebas, las corre el servidor antes del release (compilar, check y lint sí)", en: "do not run tests, the server runs them before the release (compile, check and lint are fine)").get())),
        (true, true) => out.push_str(&plain(msg!(es: "no corras pruebas (compilar, check y lint sí) · sin pruebas automáticas", en: "do not run tests (compile, check and lint are fine) · no automatic tests").get())),
        (false, true) => out.push_str(&plain(msg!(es: "sin pruebas automáticas: nadie prueba tu cambio", en: "no automatic tests: nobody tests your change").get())),
        (false, false) => {}
    }
    out.push_str(&busy_folders(r));
    out.push_str(&notice_lines(r));
    out.push_str(&crate::approval_cmd::notices(r));
    out.push_str(&crate::dossier_cmd::concerns(r));
    out
}

/// `acme (organización, verificado)` for the `responsible` object of a record or a card (P13).
pub fn responsible_label(r: &Value) -> Option<String> {
    let id = r["id"].as_str()?;
    Some(format!(
        "{id} ({}, {})",
        if s(r, "kind") == "org" {
            msg!(es: "organización", en: "organization").get()
        } else {
            msg!(es: "persona", en: "person").get()
        },
        if r["verified"] == true {
            msg!(es: "verificado", en: "verified").get()
        } else {
            msg!(es: "declarado", en: "declared").get()
        }
    ))
}

/// `jig status`: what happened and its details. [`status_next`] closes the answer.
pub fn status(r: &Value) -> String {
    let draft = &r["draft"];
    let total = n(draft, "total");
    let conflicts = &r["conflicts"];
    let clashing = conflicts.as_array().map_or(0, Vec::len) as u64;
    let mut name = s(r, "folder").to_string();
    // Stored in Spanish, and nobody's words.
    let of_main = msg!(es: "carpeta principal", en: "main folder").get();
    let task = r.get("task").and_then(Value::as_str);
    if let Some(task) = task.map(|t| if r["main"] == true { of_main } else { t }) {
        name.push_str(&format!(" · {task}"));
    }
    let mut out = if clashing > 0 {
        head(
            bad(msg!(es: "Choque", en: "Clash").get()),
            &tr!(es: "{} por arreglar · {name}", en: "{} to fix · {name}", files(clashing)),
        )
    } else if total == 0 {
        head(
            good(msg!(es: "Nada que entrar", en: "Nothing to land").get()),
            &name,
        )
    } else {
        let what = if total == 1 {
            tr!(es: "1 cambio por entrar", en: "1 change to land")
        } else {
            tr!(es: "{total} cambios por entrar", en: "{total} changes to land")
        };
        head(good(&what), &name)
    };
    if total > 0 {
        out.push_str(&change_lines(draft, "  "));
    }
    let behind = n(r, "behind_total");
    let mut facts = vec![tr!(
        es: "base @{} · tronco @{}",
        en: "base @{} · trunk @{}",
        n(r, "base_tx"),
        n(r, "tip")
    )];
    let health = crate::render_verify::health(&r["trunk"], &r["will_verify"]);
    if !health.is_empty() {
        facts.push(health);
        if r["trunk"]["unknown"].is_null() && n(&r["trunk"], "unverified") == 0 {
            facts.push(
                msg!(es: "nada sin verificar", en: "nothing unverified")
                    .get()
                    .into(),
            );
        }
    }
    if behind > 0 {
        let lack = match behind {
            1 => msg!(es: "te falta", en: "you lack"),
            _ => msg!(es: "te faltan", en: "you lack"),
        };
        facts.push(tr!(
            es: "{} {} del tronco",
            en: "{} {} of the trunk",
            lack.get(),
            files(behind)
        ));
        if clashing == 0 {
            facts.push(msg!(es: "ninguno choca", en: "none clashes").get().into());
        }
    }
    if !matches!(s(r, "state"), "" | "busy") {
        facts.push(tr!(es: "estado {}", en: "state {}", s(r, "state")));
    }
    out.push_str(&detail(&facts.join(" · ")));
    if r["main"] == true {
        out.push_str(&plain(if r["follow"] == false {
            msg!(es: "es tu carpeta principal: no se pone al día sola (jig main --follow on)", en: "this is your main folder: it does not update itself (jig main --follow on)").get()
        } else {
            msg!(es: "es tu carpeta principal: se pone al día sola", en: "this is your main folder: it updates itself").get()
        }));
        if behind > 0 && (total > 0 || clashing > 0) {
            out.push_str(&plain(msg!(es: "con algo a medias no se pone al día: jig sync trae lo que falta", en: "with something half done it does not update: jig sync brings what is missing").get()));
        }
    }
    let mut who: Vec<String> = [
        (msg!(es: "modelo", en: "model").get(), "model"),
        (msg!(es: "persona", en: "person").get(), "human"),
    ]
    .iter()
    .filter_map(|(label, key)| {
        r.get(*key)
            .and_then(Value::as_str)
            .map(|v| format!("{label} {v}"))
    })
    .collect();
    if !who.is_empty() {
        who = vec![tr!(es: "firma (declarada): {}", en: "signed (declared): {}", who.join(", "))];
    }
    if let Some(label) = responsible_label(&r["responsible"]) {
        who.push(tr!(es: "responsable: {label}", en: "responsible: {label}"));
    }
    if !who.is_empty() {
        out.push_str(&detail(&who.join(" · ")));
    }
    out.push_str(&followed(r));
    if let Some(warning) = r["follow_warning"].as_str() {
        out.push_str(&plain(&tr!(
            es: "Aviso: {warning}; se compara con lo último que llegó a este equipo (@{})",
            en: "Warning: {warning}; comparing with the last that reached this machine (@{})",
            n(r, "tip")
        )));
    }
    if r["unanswered_land"] == true {
        out.push_str(&plain(msg!(es: "hay un land sin respuesta: repite jig land (no entra dos veces)", en: "a land got no answer: run jig land again (it does not land twice)").get()));
    }
    let queued = queued_names(&r["queued"]);
    if !queued.is_empty() {
        match r["queue_stopped"].as_str() {
            Some(why) => out.push_str(&plain(&tr!(es: "la cola se detuvo ({why}). Sin entrar y como borrador: {queued}; arregla lo que dice y jig land \"por qué\" lo mete", en: "the queue stopped ({why}). Not landed, back to draft: {queued}; fix what it says and jig land \"why\" lands it"))),
            None => out.push_str(&plain(&tr!(es: "en cola, todavía no están en el tronco: {queued}; se envían solos al volver la conexión", en: "queued, not in the trunk yet: {queued}; they are sent by themselves once the connection is back"))),
        }
    }
    if clashing > 0 {
        out.push_str(&conflict_lines(conflicts));
    }
    for notice in r["notices"].as_array().into_iter().flatten() {
        if let Some(text) = notice.as_str() {
            out.push_str(&plain(&tr!(es: "Aviso: {text}", en: "Warning: {text}")));
        }
    }
    out.push_str(&crate::render_board::overlaps(r));
    out.push_str(&crate::approval_cmd::notices(r));
    out.push_str(&crate::dossier_cmd::concerns(r));
    out
}

/// What a copy did by itself before answering.
fn followed(r: &Value) -> String {
    let moved = &r["followed"];
    if n(moved, "files") == 0 {
        return String::new();
    }
    detail(&tr!(
        es: "la carpeta se puso al día sola: @{} → @{} ({} del tronco)",
        en: "the folder updated itself: @{} → @{} ({} from the trunk)",
        n(moved, "from"),
        n(moved, "to"),
        files(n(moved, "files"))
    ))
}

/// `jig sync`: the result first, then what came from the trunk, what is yours and what clashes.
/// [`sync_next`] closes the answer.
pub fn sync(r: &Value) -> String {
    let entered = &r["entered"];
    let total = n(entered, "total");
    let conflicts = &r["conflicts"];
    let clashing = conflicts.as_array().map(Vec::len).unwrap_or(0) as u64;
    let tip = n(r, "tip");
    let blocked = r["blocked"].as_array().map_or(0, Vec::len);
    let mut out = if clashing > 0 {
        head(
            bad(msg!(es: "Choque", en: "Clash").get()),
            &tr!(es: "al día con @{tip} · {} por arreglar", en: "synced to @{tip} · {} to fix", files(clashing)),
        )
    } else if blocked > 0 {
        head(
            bad(msg!(es: "Incompleta", en: "Incomplete").get()),
            &tr!(es: "{} de @{tip} sin escribir", en: "{} of @{tip} not written", files(blocked as u64)),
        )
    } else if total == 0 {
        head(
            good(&tr!(es: "Al día @{tip}", en: "Up to date @{tip}")),
            msg!(es: "sin cambios nuevos en el tronco", en: "no new changes on the trunk").get(),
        )
    } else {
        head(
            good(&tr!(es: "Al día @{tip}", en: "Up to date @{tip}")),
            &tr!(es: "desde @{}", en: "from @{}", n(r, "base_tx_before")),
        )
    };
    if total > 0 {
        out.push_str(&change_words(entered, "  ", SYNC_SHOWN));
    }
    out.push_str(&merge_notes(r));
    let draft = n(r, "draft");
    if draft > 0 {
        out.push_str(&detail(&tr!(
            es: "tuyo sin entrar: {} (jig status)",
            en: "yours, not landed: {} (jig status)",
            files(draft)
        )));
    }
    if clashing > 0 {
        out.push_str(&conflict_lines(conflicts));
    }
    // The blocked ones have their own notice.
    let skipped = r["skipped"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0)
        .saturating_sub(blocked);
    if skipped > 0 {
        out.push_str(&plain(&tr!(
            es: "sin tocar: {} (la carpeta cambió o las reglas las ignoran)",
            en: "left alone: {} (the folder changed or the rules ignore them)",
            plural(skipped as u64, msg!(es: "ruta", en: "path").get(), msg!(es: "rutas", en: "paths").get())
        )));
    }
    out.push_str(&crate::render_board::resolver_failure(
        &serde_json::json!({"resolver": r["resolver"]}),
    ));
    out.push_str(&crate::render_board::resolved(r));
    out.push_str(&crate::render_board::overlaps(r));
    for one in r["came_back"].as_array().into_iter().flatten() {
        out.push_str(&plain(&tr!(
            es: "volvió: {} (lo habías borrado como {}); bórralo otra vez si no lo quieres",
            en: "back: {} (you had deleted it as {}); delete it again if you do not want it",
            s(one, "path"),
            s(one, "deleted")
        )));
    }
    let ignored: Vec<&str> = r["ignored_tracked"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !ignored.is_empty() {
        out.push_str(&plain(&tr!(
            es: "llegaron del tronco aunque tus reglas los ignoran: {} (quedan versionados y entran con jig land; bórralos si no los quieres)",
            en: "came from the trunk although your rules ignore them: {} (they stay versioned and go in with jig land; delete them if unwanted)",
            ignored.join(", ")
        )));
    }
    out.push_str(&notice_lines(r));
    out
}

/// How many incoming paths `jig sync` lists.
const SYNC_SHOWN: usize = 8;
/// How many other changes of a batch a `land` names.
const OTHERS_SHOWN: usize = 5;

/// `new a.rs`, `modified b.rs`, `deleted c.rs` lines for a change summary, capped.
fn change_words(summary: &Value, indent: &str, cap: usize) -> String {
    let list = summary.get("changes").and_then(Value::as_array);
    let mut out = String::new();
    for c in list.into_iter().flatten().take(cap) {
        let word = match s(c, "op") {
            "add" => msg!(es: "nuevo", en: "new").get(),
            "delete" => msg!(es: "borrado", en: "deleted").get(),
            _ => msg!(es: "modificado", en: "modified").get(),
        };
        out.push_str(&format!("{indent}{word} {}\n", s(c, "path")));
    }
    let total = n(summary, "total");
    if total > cap as u64 {
        out.push_str(&tr!(
            es: "{indent}… y {} más (jig status)\n",
            en: "{indent}… and {} more (jig status)\n",
            total - cap as u64
        ));
    }
    out
}

/// Who entered together with this change, and what of theirs touched what this one touched.
fn batch_notes(r: &Value) -> String {
    let batch = &r["batch"];
    let size = n(batch, "size");
    if size <= 1 {
        return String::new();
    }
    let mut out = detail(&tr!(
        es: "lote de {size}, tú el {}",
        en: "batch of {size}, yours was {}",
        n(batch, "position")
    ));
    let with: Vec<String> = batch["with"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| {
            let first = s(w, "motive").lines().next().unwrap_or("");
            tr!(es: "@{} ({}) «{}»", en: "@{} ({}) “{}”", n(w, "tx"), s(w, "agent"), short(first, 70))
        })
        .collect();
    if !with.is_empty() {
        let mut line = tr!(
            es: "con: {}",
            en: "with: {}",
            with[..with.len().min(OTHERS_SHOWN)].join(", ")
        );
        if with.len() > OTHERS_SHOWN {
            line.push_str(&tr!(
                es: " … y {} más: jig log",
                en: " … and {} more: jig log",
                with.len() - OTHERS_SHOWN));
        }
        out.push_str(&detail(&line));
    }
    for o in batch["overlaps"]
        .as_array()
        .into_iter()
        .flatten()
        .take(OTHERS_SHOWN)
    {
        let paths: Vec<&str> = o["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let zones: Vec<&str> = o["zones"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut what = Vec::new();
        if !paths.is_empty() {
            what.push(paths.join(", "));
        }
        if !zones.is_empty() {
            what.push(tr!(
                es: "la zona {}",
                en: "the zone {}",
                zones.join(", ")));
        }
        out.push_str(&plain(&tr!(
            es: "ojo: @{} «{}» ({}) tocó también {}; unido sin choque",
            en: "note: @{} “{}” ({}) also touched {}; merged without a clash",
            n(o, "tx"),
            short(s(o, "motive").lines().next().unwrap_or(""), 70),
            s(o, "agent"),
            what.join(msg!(es: " y ", en: " and ").get())
        )));
    }
    if batch["culprit_search"] == true {
        out.push_str(&detail(&tr!(
            es: "se buscó un culpable: {} corridas de check",
            en: "a culprit was searched for: {} check runs",
            n(batch, "checks")
        )));
    }
    out
}

/// What an answer says when its change entered without `[commands] check` because it could not run;
/// empty when it ran, when nothing entered, when none is declared and for a reason this client does
/// not know.
pub(crate) fn unchecked_line(r: &Value) -> String {
    if r["checked"] != false {
        return String::new();
    }
    let why = match r["check_skipped"].as_str() {
        Some("host_only") => msg!(es: "este servidor no ejecuta pruebas; las corre un runner", en: "this server does not run tests; a runner runs them").get(),
        Some("windows") => msg!(es: "jig en Windows todavía no ejecuta los comandos de un proyecto", en: "jig on Windows does not run a project's commands yet").get(),
        Some("server_exec_off") => msg!(es: "este proyecto no puede ejecutar órdenes en el servidor", en: "this project cannot run commands on the server").get(),
        _ => return String::new(),
    };
    tr!(
        es: "Entró @{} sin probar: {why}.\n",
        en: "Landed @{} untested: {why}.\n",
        n(r, "tx"))
}

/// A successful `jig land`: «Entró @N» opens the first line.
pub fn land(r: &Value) -> String {
    if r.get("pending").and_then(Value::as_bool) == Some(true) {
        return crate::approval_cmd::render_pending(r) + &notice_lines(r);
    }
    if r["queued"] == true {
        return queued_land(r);
    }
    if r.get("landed").and_then(Value::as_bool) != Some(true) {
        let mut out = if r.get("already_in_trunk").and_then(Value::as_bool) == Some(true) {
            head(
                good(msg!(es: "Ya en el tronco", en: "Already landed").get()),
                &tr!(
                    es: "@{} tiene lo que no habías entrado",
                    en: "@{} contains what you had not landed",
                    n(r, "tx")
                ),
            )
        } else {
            let mut out = head(
                bad(msg!(es: "No entró", en: "Not landed").get()),
                msg!(es: "nada cambió desde tu base", en: "nothing changed since your base").get(),
            );
            let mut facts = vec![tr!(es: "tronco @{}", en: "trunk @{}", n(r, "tip"))];
            if r["base_moved"] == true {
                facts.push(tr!(
                    es: "tu base pasó de @{} a @{}",
                    en: "your base went from @{} to @{}",
                    n(r, "base_tx_before"),
                    n(r, "base_tx")
                ));
            }
            out.push_str(&detail(&facts.join(" · ")));
            out
        };
        let total = n(&r["entered"], "total");
        if total > 0 {
            out.push_str(&detail(&tr!(
                es: "puesta al día: {} del tronco en tu carpeta",
                en: "brought up to date: {} from the trunk in your folder",
                files(total)
            )));
        }
        out.push_str(&notice_lines(r));
        return out;
    }
    let tx = n(r, "tx");
    let entered = n(&r["entered"], "total");
    let mut out = head(
        good(&tr!(es: "Entró @{tx}", en: "Landed @{tx}")),
        s(r, "motive"),
    );
    let mut line = changed(&r["changes"]);
    if r["checked"] == false && r["check_skipped"] == "no_check_declared" {
        line.push_str(msg!(es: " · sin check declarado", en: " · no check declared").get());
    }
    let health = crate::render_verify::health(&r["trunk"], &r["will_verify"]);
    if !health.is_empty() {
        line.push_str(&format!(" · {health}"));
    }
    out.push_str(&detail(&line));
    out.push_str(&notice_lines(r));
    let notes_file = &r["notes_file"];
    if notes_file.is_object() {
        out.push_str(&plain(&tr!(
            es: "tu archivo de notas {} no entró{} (la próxima vez: --notes - con la nota por la entrada estándar)",
            en: "your notes file {} did not go in{} (next time: --notes - with the note on standard input)",
            s(notes_file, "path"),
            if notes_file["removed"] == true {
                msg!(es: " y se borró de la carpeta", en: " and was deleted from the folder").get()
            } else {
                ""
            }
        )));
    }
    let check = &r["check"];
    if check.is_object() {
        out.push_str(&detail(&tr!(
            es: "check pasó en {}: {}",
            en: "check passed in {}: {}",
            duration(n(check, "duration_ms")),
            short(s(check, "command"), COMMAND_SHOWN)
        )));
    } else if r.get("checked").and_then(Value::as_bool) == Some(true) {
        out.push_str(&detail(msg!(es: "check pasó", en: "check passed").get()));
    }
    out.push_str(&untested(r));
    if entered > 0 {
        let changed = match entered {
            1 => msg!(es: "cambió", en: "changed"),
            _ => msg!(es: "cambiaron", en: "changed"),
        };
        out.push_str(&detail(&tr!(
            es: "{} {} en el tronco desde tu base; ninguno choca",
            en: "{} {} on the trunk since your base; none clashes",
            files(entered),
            changed.get()
        )));
    }
    out.push_str(&merge_notes(r));
    out.push_str(&crate::render_board::resolved(r));
    out.push_str(&batch_notes(r));
    out
}

/// `L1 «reason», L2 «reason»` of the `queued` of a `status`.
fn queued_names(queued: &Value) -> String {
    (queued.as_array().into_iter().flatten())
        .map(|q| {
            let (local, motive) = (s(q, "local"), short(s(q, "motive"), 40));
            tr!(es: "{local} «{motive}»", en: "{local} “{motive}”")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A `land` that waits for the connection.
fn queued_land(r: &Value) -> String {
    let waiting = (r["waiting"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let local = s(r, "local");
    let mut out = if r["nothing_to_land"] == true {
        head(
            good(msg!(es: "Nada nuevo que encolar", en: "Nothing new to queue").get()),
            &tr!(es: "en cola, todavía no están en el tronco: {waiting}", en: "queued, not in the trunk yet: {waiting}"),
        )
    } else {
        head(
            good(
                &tr!(es: "En cola {local}, todavía no está en el tronco", en: "Queued as {local}, not in the trunk yet"),
            ),
            s(r, "motive"),
        )
    };
    out.push_str(&detail(msg!(es: "se envía solo al volver la conexión, aunque no ejecutes nada", en: "it is sent by itself once the connection is back, even if you run nothing").get()));
    if r["release_waits"] == true {
        out.push_str(&plain(msg!(es: "la carpeta no se soltó: tiene lands en cola", en: "the folder was not released: it has queued lands").get()));
    }
    out.push_str(&notice_lines(r));
    out
}

/// The last line of `land`: what to do next, said once and kept at the very end of the answer so the
/// trunk's health does not bury it (contract F9 §1).
pub fn land_next(r: &Value) -> String {
    if r.get("landed").and_then(Value::as_bool) != Some(true) {
        return String::new();
    }
    // The main folder is not released.
    if r["main"] == true {
        return match r["with_dossier"] == true {
            true => next(&format!("jig show @{}", n(r, "tx"))),
            false => String::new(),
        };
    }
    let release =
        msg!(es: "jig release cuando termines la tarea, o entra con --release", en: "jig release when the task is done, or land with --release")
            .get();
    // With notes or links, where to read them back.
    if r["with_dossier"] == true {
        let tx = n(r, "tx");
        next(&format!("{release} · jig show @{tx}"))
    } else {
        next(release)
    }
}

/// Where the server writes what went wrong.
const SERVER_LOG: Text = msg!(
    es: "jigd.out y jigd.err en ~/.jig, en la máquina del servidor",
    en: "jigd.out and jigd.err in ~/.jig, on the server's machine"
);

/// The files a refused `land` left conflict marks in.
fn marked_paths(details: &Value) -> String {
    (details["marked"].as_array().into_iter().flatten())
        .filter(|c| c["marks"] == "marked")
        .map(|c| s(c, "path"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the client prints for a failed request, and the exit code it maps to.
pub fn error(e: &Value) -> (String, u8) {
    let (mut text, code) = error_text(e);
    text.push_str(&notice_lines(&e["details"]));
    (text, code)
}

/// The `notices` of an answer, or of the details of a refusal.
pub fn notice_lines(r: &Value) -> String {
    let said = r["notices"].as_array().into_iter().flatten();
    said.filter_map(Value::as_str)
        .map(|text| {
            let text = text.trim_end_matches('.');
            plain(&tr!(es: "Aviso: {text}", en: "Warning: {text}"))
        })
        .collect()
}

fn error_text(e: &Value) -> (String, u8) {
    let code = s(e, "code");
    let message = s(e, "message");
    let details = &e["details"];
    let refused = |word: Text| head(bad(word.get()), message);
    let not_landed = || msg!(es: "No entró", en: "Not landed").get();
    match (code, s(details, "reason")) {
        ("Conflict", "graft_conflict") => {
            let mut out = head(
                bad(msg!(es: "Injerto con choques", en: "Graft clashes").get()),
                &tr!(
                    es: "{} .. {} en {}",
                    en: "{} .. {} into {}",
                    s(details, "from"),
                    s(details, "to"),
                    s(details, "folder")
                ),
            );
            for c in details["conflicts"].as_array().into_iter().flatten() {
                out.push_str(&plain(
                    &tr!(es: "{} (tramos marcados)", en: "{} (marked stretches)", s(c, "path")),
                ));
            }
            if let Some(rest) = details["remaining"].as_str() {
                out.push_str(&plain(
                    &tr!(es: "falta por injertar: {rest}", en: "still to graft: {rest}"),
                ));
            }
            out.push_str(&next(s(details, "next")));
            (out, 3)
        }
        ("Conflict", "merge") if details["reverts"].is_u64() => {
            let of = n(details, "reverts");
            let mut out = head(
                bad(&tr!(es: "@{of} no revertido", en: "@{of} not reverted")),
                &tr!(
                    es: "choca con lo que entró después (tronco @{})",
                    en: "it clashes with what landed afterwards (trunk @{})",
                    n(details, "tip")
                ),
            );
            out.push_str(&conflict_lines(&details["conflicts"]));
            out.push_str(&next(&tr!(
                es: "jig start \"arreglar @{of}\", edita, jig land \"por qué\" --fixes @{of}",
                en: "jig start \"fix @{of}\", edit, jig land \"why\" --fixes @{of}"
            )));
            (out, 3)
        }
        ("Conflict", _) if !details["conflicts"].is_array() => {
            (refused(msg!(es: "Choque", en: "Conflict")), 3)
        }
        ("Conflict", _) => {
            let conflicts = &details["conflicts"];
            let count = conflicts.as_array().map(Vec::len).unwrap_or(0) as u64;
            let clashes = match count {
                1 => msg!(es: "choca", en: "clashes"),
                _ => msg!(es: "chocan", en: "clash"),
            };
            let mut out = head(
                bad(not_landed()),
                &tr!(
                    es: "{} {} con @{}",
                    en: "{} {} with @{}",
                    files(count),
                    clashes.get(),
                    n(details, "tip")
                ),
            );
            // Marks written into the folder are said in that same first line.
            let marked = marked_paths(details);
            if !marked.is_empty() {
                out.pop();
                let photo = tr!(es: "la foto #{}", en: "snapshot #{}", n(details, "photo"));
                out.push_str(&tr!(
                    es: " · Dejé las marcas en {marked} (antes guardé tu carpeta en {photo})\n",
                    en: " · I left the marks in {marked} (first I saved your folder in {photo})\n"
                ));
            }
            out.push_str(&conflict_lines(conflicts));
            // What the server added to the message under its first line, such as a rule to declare.
            if let Some((_, more)) = message.split_once('\n') {
                out.push_str(more);
                out.push('\n');
            }
            out.push_str(&crate::render_board::resolver_failure(details));
            out.push_str(&detail(if marked.is_empty() {
                msg!(es: "el tronco no cambió · tu carpeta conserva tus versiones", en: "the trunk did not change · your folder keeps your versions").get()
            } else {
                msg!(es: "el tronco no cambió · tu versión está dentro de las marcas; el resto de tu carpeta no se tocó", en: "the trunk did not change · your version is inside the marks; the rest of your folder was not touched").get()
            }));
            out.push_str(&resolve_hint(conflicts));
            (out, 3)
        }
        ("CheckFailed", "regenerate_failed") => {
            let paths = details["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let mut out = head(
                bad(not_landed()),
                &tr!(
                    es: "{message} ({}); no se pudo regenerar {paths}",
                    en: "{message} ({}); could not regenerate {paths}",
                    s(details, "command")
                ),
            );
            let output = s(details, "output").trim_end();
            if !output.is_empty() {
                out.push_str(output);
                out.push('\n');
            }
            out.push_str(&detail(msg!(es: "el tronco no cambió · tu carpeta tiene el tronco más tu cambio", en: "the trunk did not change · your folder holds the trunk plus your change").get()));
            (out, 4)
        }
        ("CheckFailed", "not_verified") => {
            let mut out = refused(msg!(es: "No exportado", en: "Not exported"));
            out.push_str(&detail(msg!(es: "si lo roto es de otro, no es error tuyo", en: "if the break is somebody else's, it is not your error").get()));
            out.push_str(&next(msg!(es: "jig verify dice quién es el responsable", en: "jig verify says who is responsible").get()));
            (out, 4)
        }
        ("InvalidArgument", "verify_unavailable") => {
            let mut out = refused(msg!(es: "No se puede verificar", en: "Cannot verify"));
            out.push_str(&next(msg!(es: "jig export --green <carpeta> exporta el último verde sin verificar de nuevo", en: "jig export --green <folder> exports the last green without verifying again").get()));
            (out, 2)
        }
        ("CheckFailed", "reverted_content_needs_test") => {
            let mut out = refused(msg!(es: "No entró", en: "Not landed"));
            let tests: Vec<&str> = details["tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !tests.is_empty() {
                out.push_str(&plain(
                    &tr!(es: "pruebas que fallaron: {}", en: "failed tests: {}", tests.join(", ")),
                ));
            }
            let summary = s(details, "summary");
            if !summary.is_empty() {
                out.push_str(&plain(summary));
            }
            let ran = match s(details, "ran") {
                "rerun" => msg!(es: "solo las pruebas por las que se revirtió", en: "only the tests it was reverted for").get(),
                "affected" => msg!(es: "las pruebas que afecta el cambio", en: "the tests the change affects").get(),
                _ => msg!(es: "la batería completa", en: "the full suite").get(),
            };
            out.push_str(&detail(&tr!(
                es: "corrió {ran}: {} (código {})",
                en: "ran {ran}: {} (code {})",
                s(details, "command"),
                details["exit_code"]
            )));
            let tail = s(details, "output_tail").trim_end();
            if !tail.is_empty() {
                out.push_str(tail);
                out.push('\n');
            }
            let by: Vec<String> = details["reverted_by"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
                .map(|r| format!("jig show @{r}"))
                .collect();
            if !by.is_empty() {
                out.push_str(&plain(
                    &tr!(es: "informe de la reversión: {}", en: "revert report: {}", by.join(", ")),
                ));
            }
            out.push_str(&detail(msg!(es: "el tronco no cambió · tu carpeta tiene el tronco más tu cambio", en: "the trunk did not change · your folder holds the trunk plus your change").get()));
            out.push_str(&next(msg!(es: "arregla el contenido para que pasen y repite jig land", en: "fix the content so they pass, then jig land again").get()));
            (out, 4)
        }
        ("CheckFailed", reason) => {
            let mut out = if reason == "zone_failed" || details["timed_out"].as_bool() == Some(true)
            {
                head(
                    bad(not_landed()),
                    &format!("{message} ({})", s(details, "command")),
                )
            } else {
                head(
                    bad(not_landed()),
                    &tr!(
                        es: "check falló con código {} ({})",
                        en: "check failed with code {} ({})",
                        details["exit_code"],
                        s(details, "command")
                    ),
                )
            };
            let output = s(details, "output").trim_end();
            if !output.is_empty() {
                out.push_str(output);
                out.push('\n');
            }
            if n(&details["batch"], "size") > 1 {
                out.push_str(&plain(&tr!(
                    es: "en un lote de {}, el que rompe es el tuyo: los demás entraron",
                    en: "in a batch of {}, yours is the one that breaks: the others landed",
                    n(&details["batch"], "size")
                )));
            }
            out.push_str(&detail(msg!(es: "el tronco no cambió · tu carpeta tiene el tronco más tu cambio", en: "the trunk did not change · your folder holds the trunk plus your change").get()));
            out.push_str(&next(
                msg!(es: "arréglalo y repite jig land", en: "fix it, then jig land again").get(),
            ));
            (out, 4)
        }
        // What `[scan]` refused is said by the server: field or path, line and class, never the value.
        ("BlockedPath", "scan") => {
            let texts = (details["findings"].as_array().into_iter().flatten())
                .any(|f| f["field"].is_string());
            let advice = if texts {
                next(msg!(es: "quítalo del motivo, la tarea o las notas y repite ([[scan.allow]] solo vale para archivos)", en: "take it out of the reason, the task or the notes and run it again ([[scan.allow]] only applies to files)").get())
            } else {
                String::new()
            };
            (format!("{message}\n{advice}"), 1)
        }
        // The server names the paths and how to let them in: said as it is, whatever its wording.
        ("BlockedPath", _) => (format!("{message}\n"), 1),
        // Where the caller's own folders are is added by the caller of this function.
        ("InvalidArgument", "not_owner") => (refused(msg!(es: "No es tuya", en: "Not yours")), 2),
        // The message ends with the command to copy; in text that command is the next step.
        ("InvalidArgument", "comma_paths" | "glued_version") if details["next"].is_string() => {
            let said = message.split('\n').next().unwrap_or("");
            let said = said
                .strip_suffix(". Escribe:")
                .or_else(|| said.strip_suffix(". Type:"))
                .unwrap_or(said);
            let word = msg!(es: "Argumento inválido", en: "Invalid argument").get();
            (head(bad(word), said) + &next(s(details, "next")), 2)
        }
        ("InvalidArgument", _) => (
            refused(msg!(es: "Argumento inválido", en: "Invalid argument")),
            2,
        ),
        ("Busy" | "TooBusy" | "Unavailable", _) => {
            let mut out = refused(msg!(es: "Ocupado", en: "Busy"));
            out.push_str(&next(msg!(es: "repite la orden", en: "run it again").get()));
            (out, 5)
        }
        ("NotFound", _) => {
            let advice = match s(details, "next") {
                "" => msg!(
                    es: "comprueba el nombre: jig status · jig log · jig tree · jig photos",
                    en: "check the name: jig status · jig log · jig tree · jig photos"
                )
                .get(),
                advice => advice,
            };
            (
                refused(msg!(es: "No existe", en: "Not found")) + &next(advice),
                1,
            )
        }
        ("Unsupported", _) => (refused(msg!(es: "No se puede", en: "Not possible")), 8),
        ("Forbidden", "untrusted_commands") => (format!("jig: {message}\n"), crate::EXIT_UNTRUSTED),
        ("Forbidden", _) => {
            let mut out = refused(msg!(es: "Sin permiso", en: "Not allowed"));
            let (needed, advice) = (s(details, "needed"), s(details, "next"));
            if !needed.is_empty() {
                out.push_str(&plain(
                    &tr!(es: "falta el permiso {needed}", en: "missing permission {needed}"),
                ));
            }
            if !advice.is_empty() {
                out.push_str(&next(advice));
            }
            (out, 10)
        }
        ("Closed", _) => {
            let mut out = refused(msg!(es: "Tronco cerrado", en: "Trunk closed"));
            out.push_str(&detail(
                msg!(es: "las lecturas siguen", en: "reads still work").get(),
            ));
            out.push_str(&next(msg!(es: "jig trunk create (otro tronco desde su punta)", en: "jig trunk create (another trunk from its tip)").get()));
            (out, 11)
        }
        ("TrunkLimit", _) => {
            let mut out = refused(msg!(es: "Demasiados troncos", en: "Too many trunks"));
            out.push_str(&next(msg!(es: "jig trunk close <nombre> (uno que ya no uses)", en: "jig trunk close <name> (one you no longer use)").get()));
            (out, 12)
        }
        ("QuotaExceeded", _) => (refused(msg!(es: "Sin espacio", en: "No space")), 13),
        ("Clobber", _) => (refused(msg!(es: "No entró", en: "Not landed")), 15),
        ("Unlanded", "unlanded") => {
            let held = &details["unlanded"];
            let mut out = head(
                bad(msg!(es: "No soltada", en: "Not released").get()),
                &tr!(es: "{} sin entrar", en: "{} not landed", files(n(held, "total"))),
            );
            out.push_str(&change_lines(held, "  "));
            out.push_str(&plain(&tr!(
                es: "guardados en la foto {}",
                en: "kept in snapshot {}",
                n(details, "photo")
            )));
            if let Some(step) = propose_step(details) {
                out.push_str(&plain(msg!(es: "para descartarlos: jig release --discard", en: "to drop them: jig release --discard").get()));
                out.push_str(&next(&step));
            } else {
                out.push_str(&next(msg!(es: "jig land \"por qué\", o jig release --discard para descartarlos", en: "jig land \"why\", or jig release --discard to drop them").get()));
            }
            (out, 16)
        }
        ("Unlanded", _) => (refused(msg!(es: "No soltada", en: "Not released")), 16),
        ("Gone", _) => {
            let mut out = refused(msg!(es: "Ya no está", en: "Gone"));
            out.push_str(&next(msg!(es: "lee el estado actual y sigue desde el cursor que da (jig events --json sin --after da el de ahora)", en: "read the current state and go on from the cursor it gives (jig events --json without --after gives the one of now)").get()));
            (out, 9)
        }
        ("Io", "offline") => (refused(msg!(es: "Sin conexión", en: "No connection")), 1),
        ("Io", "disk_full") => (refused(msg!(es: "Sin espacio", en: "No space")), 13),
        ("Io", _) => {
            let log = SERVER_LOG.get();
            let mut out = refused(msg!(es: "Error", en: "Error"));
            out.push_str(&next(&tr!(
                es: "repite la orden; si sigue, jig health y el log del servidor ({log})",
                en: "run it again; if it persists, jig health and the server log ({log})"
            )));
            (out, 1)
        }
        ("Internal", _) => {
            let log = SERVER_LOG.get();
            let mut out = refused(msg!(es: "Error", en: "Error"));
            out.push_str(&next(&tr!(
                es: "repite una vez; si sigue es un fallo de jig: jig health, log del servidor ({log}) y avisa a quien lo administra",
                en: "run it once more; if it persists it is a jig bug: jig health, server log ({log}) and tell whoever runs it"
            )));
            (out, 1)
        }
        ("Corrupt", _) => {
            let log = SERVER_LOG.get();
            let mut out = refused(msg!(es: "Error", en: "Error"));
            out.push_str(&next(&tr!(
                es: "no borres nada; jig health, log del servidor ({log}) y avisa a quien lo administra (puede hacer falta un respaldo: jig backup --list)",
                en: "delete nothing; jig health, server log ({log}) and tell whoever runs it (a backup may be needed: jig backup --list)"
            )));
            (out, 1)
        }
        _ => (head(bad("Error"), &format!("{code}: {message}")), 1),
    }
}

/// `A`, `M`, `D` or `R` for a row of a diff.
fn op_mark(f: &Value) -> char {
    match s(f, "op") {
        "add" => 'A',
        "delete" => 'D',
        "rename" => 'R',
        _ => 'M',
    }
}

/// `a → b (85 %)` for a rename, the path otherwise.
fn diff_name(f: &Value) -> String {
    if s(f, "op") == "rename" {
        format!(
            "{} → {} ({} %)",
            s(f, "from"),
            s(f, "path"),
            n(f, "similarity")
        )
    } else {
        s(f, "path").to_string()
    }
}

/// ` +a -r` when the row has line counts.
fn diff_counts(f: &Value) -> Option<String> {
    let (a, r) = (f.get("added")?.as_u64()?, f.get("removed")?.as_u64()?);
    Some(format!("+{a} -{r}"))
}

/// One row of the list of every touched file: `  M +3 -1  path`.
fn diff_row(f: &Value) -> String {
    let what = diff_counts(f).unwrap_or_else(|| format!("({})", s(f, "note")));
    format!("  {} {}  {}\n", op_mark(f), what, diff_name(f))
}

/// `jig diff`, `jig diff @N`, `jig diff @A..@B`, `jig show @N --diff`.
pub fn diff(r: &Value) -> String {
    diff_page(r, true)
}

/// One page of `jig diff`; the header only on the `first` (`--all` prints one page after another).
pub fn diff_page(r: &Value, first: bool) -> String {
    let label = &r["label"];
    let (what, cmd) = match s(label, "kind") {
        "draft" => (
            tr!(
                es: "borrador contra su base @{}",
                en: "draft vs base @{}",
                n(label, "base_tx")),
            "jig diff".to_string(),
        ),
        "approval" => (
            tr!(
                es: "{} «{}» (pendiente, contra su base)",
                en: "{} “{}” (pending, against its base)",
                s(label, "id"),
                short(s(label, "motive").lines().next().unwrap_or(""), 70)
            ),
            format!("jig diff {}", s(label, "id")),
        ),
        "range" => (
            tr!(
                es: "@{}..@{} (diferencia neta)",
                en: "@{}..@{} (net difference)",
                n(label, "from"),
                n(label, "to")
            ),
            format!("jig diff @{}..@{}", n(label, "from"), n(label, "to")),
        ),
        _ => (
            tr!(
                es: "@{} «{}»",
                en: "@{} “{}”",
                n(label, "tx"),
                short(s(label, "motive").lines().next().unwrap_or(""), 70)
            ),
            format!("jig diff @{}", n(label, "tx")),
        ),
    };
    let only = r["path"]
        .as_str()
        .map(|p| {
            tr!(
            es: " (solo {p})",
            en: " (only {p})")
        })
        .unwrap_or_default();
    let matching = n(r, "matching");
    if matching == 0 {
        return head(
            good(msg!(es: "Sin cambios", en: "No changes").get()),
            &dim(&format!("{what}{only}")),
        );
    }
    let stat = r["stat_only"] == true;
    let rows: Vec<&Value> = r["files"].as_array().into_iter().flatten().collect();
    // One file with its text: its name and counts are the first line.
    let single = first && !stat && matching == 1 && rows.len() == 1 && rows[0]["diff"].is_string();
    let mut out = String::new();
    if first {
        let title = if single {
            file_title(rows[0])
        } else if r.get("added").is_some() {
            format!(
                "{}  +{} -{}",
                files(matching),
                n(r, "added"),
                n(r, "removed")
            )
        } else {
            files(matching)
        };
        out.push_str(&head(good(&title), &dim(&format!("{what}{only}"))));
    }
    if stat {
        for f in &rows {
            out.push_str(&diff_row(f));
        }
        out.push_str(&detail(&tr!(
            es: "solo el resumen (tope de {} KB)",
            en: "summary only ({} KB cap)",
            n(r, "cap_bytes") / 1000
        )));
        let path = if only.is_empty() {
            msg!(es: " <ruta>", en: " <path>").get()
        } else {
            ""
        };
        out.push_str(&next(&tr!(
            es: "{cmd}{path} · {cmd} --all (todo, por partes)",
            en: "{cmd}{path} · {cmd} --all (everything, in parts)"
        )));
        return out;
    }
    let mut cut = Vec::new();
    for f in rows {
        match f["diff"].as_str() {
            Some(d) => {
                if !single {
                    out.push_str(&format!("{}\n", bold(&file_title(f))));
                }
                out.push_str(&diff_text(d));
            }
            None if f.get("note").is_some() => {
                out.push_str(&format!("{}  ({})\n", bold(&diff_name(f)), s(f, "note")));
            }
            None if s(f, "op") == "rename" => {
                out.push_str(&tr!(
                    es: "renombrado {}\n",
                    en: "renamed {}\n",
                    diff_name(f)));
            }
            None => cut.push(f),
        }
    }
    if !cut.is_empty() {
        out.push_str(&plain(&tr!(
            es: "recortado: sin texto por el tope de {} KB ({})",
            en: "cut: no text because of the {} KB cap ({})",
            n(r, "cap_bytes") / 1000,
            files(cut.len() as u64)
        )));
        for f in &cut {
            out.push_str(&diff_row(f));
        }
    }
    if r["rename_limited"] == true && r["next"].is_null() {
        out.push_str(&plain(msg!(es: "Aviso: la búsqueda de renombres llegó a su límite; alguno puede salir como borrado y archivo nuevo", en: "Warning: the rename search reached its limit; some may show as a deletion and a new file").get()));
    }
    if !cut.is_empty() {
        out.push_str(&next(&tr!(
            es: "{cmd} --all (por partes) · {cmd} <ruta> · {cmd} --stat",
            en: "{cmd} --all (in parts) · {cmd} <path> · {cmd} --stat"
        )));
    }
    out
}

/// Whether a conflict is about names: closing it closes every path it holds.
pub fn is_name_clash(conflict: &Value) -> bool {
    name_note(conflict).is_some()
}

/// The open conflict of `path`, among those `status` lists.
pub fn open_conflict(conflicts: &Value, path: &str) -> Option<Value> {
    conflicts
        .as_array()?
        .iter()
        .find(|c| s(c, "path") == path)
        .cloned()
}

/// What `resolve` did about names: what had happened, the choice made and what follows from it.
fn names_done(clash: &Value, path: &str, take: &str) -> String {
    let (happened, choices) = name_note(clash).unwrap_or_default();
    let theirs = take == "theirs";
    // The note's second line: `jig resolve <path> --theirs <what>; --mine <what>`.
    let chosen = choices
        .split_once(" --theirs ")
        .and_then(|(_, rest)| rest.split_once("; --mine "))
        .map(|(a, b)| if theirs { a } else { b })
        .unwrap_or_default();
    // A new file under a moved folder, or two files with one name: the note starts with this path.
    let own = happened.starts_with(&format!("{path}: "));
    let then = match (s(clash, "kind"), own, theirs) {
        ("modify_modify", _, true) => tr!(
            es: "{path} se quitó y queda el nombre del tronco; tus cambios a su contenido no entran",
            en: "{path} was removed and the trunk's name stays; your changes to its content do not land"
        ),
        ("modify_modify", _, false) => tr!(
            es: "queda {path}; jig land borrará del tronco el otro",
            en: "{path} stays; jig land will remove the other one from the trunk"
        ),
        ("delete_modify", _, true) => tr!(
            es: "tu borrado de {path} no se aplica: queda con el nombre del tronco",
            en: "your removal of {path} is not applied: it stays under the trunk's name"
        ),
        ("delete_modify", _, false) => tr!(
            es: "queda borrado: jig land lo quitará del tronco",
            en: "it stays removed: jig land will remove it from the trunk"
        ),
        ("modify_delete", true, true) => tr!(
            es: "{path} se movió a la carpeta nueva",
            en: "{path} was moved to the new folder"
        ),
        ("modify_delete", true, false) => tr!(
            es: "{path} se queda; lo que movió el tronco ya está en la carpeta nueva de tu copia",
            en: "{path} stays; what the trunk moved is now in the new folder of your copy"
        ),
        ("modify_delete", false, true) => tr!(
            es: "{path} se borró; tus cambios a su contenido se descartaron",
            en: "{path} was removed; your changes to its content were discarded"
        ),
        ("modify_delete", false, false) => tr!(
            es: "{path} queda; jig land lo añadirá al tronco",
            en: "{path} stays; jig land will add it to the trunk"
        ),
        ("add_add", _, true) => tr!(
            es: "en {path} quedó el archivo del tronco",
            en: "{path} now holds the trunk's file"
        ),
        ("add_add", _, false) => tr!(
            es: "en {path} queda tu archivo",
            en: "{path} keeps your file"
        ),
        _ => String::new(),
    };
    plain(happened) + &plain(&format!("--{take}: {chosen}. {then}"))
}

/// What `resolve` did with a file that one side deleted: there is one version, so there are no
/// lines to count. `None` for any other conflict.
fn deletion_done(conflict: &Value, path: &str, take: &str) -> Option<String> {
    let then = match (s(conflict, "kind"), take) {
        ("modify_delete", "theirs") => tr!(
            es: "el tronco ya no tiene {path}: quitado de tu carpeta, tus cambios en él se perdieron (reaplica a mano lo que necesites)",
            en: "the trunk no longer has {path}: removed from your folder, your changes in it were lost (reapply by hand what you need)"
        ),
        ("modify_delete", _) => tr!(
            es: "el tronco ya no tiene {path}: el tuyo se queda y jig land lo vuelve a añadir",
            en: "the trunk no longer has {path}: yours stays and jig land adds it again"
        ),
        ("delete_modify", "theirs") => tr!(
            es: "tu borrado de {path} no se aplica: vuelve como está en el tronco",
            en: "your removal of {path} is not applied: it is back as the trunk has it"
        ),
        ("delete_modify", _) => tr!(
            es: "{path} queda borrado: jig land lo quita del tronco, con lo que el tronco cambió en él",
            en: "{path} stays removed: jig land removes it from the trunk, with what the trunk changed in it"
        ),
        _ => return None,
    };
    Some(plain(&then))
}

/// `jig resolve`; `closed` is the conflict it closed, as it was while open.
pub fn resolve(r: &Value, closed: Option<&Value>) -> String {
    resolved(r, closed) + &after_resolved(r)
}

/// What one `resolve` closed and what it dropped.
pub fn resolved(r: &Value, closed: Option<&Value>) -> String {
    let conflicts = &r["conflicts"];
    let open = conflicts.as_array().is_some_and(|c| !c.is_empty());
    let mut rest = s(r, "path").to_string();
    match s(r, "take") {
        "mine" => rest.push_str(msg!(es: " · tu versión", en: " · your version").get()),
        "edited" => {}
        _ => {
            rest.push_str(msg!(es: " · la versión del tronco", en: " · the trunk's version").get())
        }
    }
    if !open {
        rest.push_str(msg!(es: " · sin choques abiertos", en: " · no conflicts left").get());
    }
    let mut out = head(good(msg!(es: "Resuelto", en: "Resolved").get()), &rest);
    let lost = &r["discarded"];
    // About names and deletions there are no lines to count: what was done is said instead.
    if let Some(clash) = closed.filter(|c| name_note(c).is_some()) {
        out.push_str(&names_done(clash, s(r, "path"), s(r, "take")));
    } else if let Some(done) = closed.and_then(|c| deletion_done(c, s(r, "path"), s(r, "take"))) {
        out.push_str(&done);
    } else if lost.is_object() {
        let mine = s(lost, "side") == "mine";
        if lost["hunks"].is_null() {
            out.push_str(&plain(if mine {
                msg!(es: "descartada tu versión del archivo (no es texto): tus cambios se perdieron", en: "discarded your version of the file (not text): your changes were lost").get()
            } else {
                msg!(es: "descartada la versión del tronco del archivo (no es texto): lo del tronco no está en la tuya", en: "discarded the trunk's version of the file (not text): the trunk's change is not in yours").get()
            }));
        } else {
            out.push_str(&plain(&tr!(
                es: "descartados {} {} (+{} −{} líneas){}",
                en: "discarded {} {} (+{} −{} lines){}",
                plural(n(lost, "hunks"), msg!(es: "tramo", en: "stretch").get(), msg!(es: "tramos", en: "stretches").get()),
                if mine {
                    msg!(es: "de tu trabajo", en: "of your work").get()
                } else {
                    msg!(es: "del trabajo de otros", en: "of the work of others").get()
                },
                n(lost, "added"),
                n(lost, "removed"),
                if mine {
                    msg!(es: ": reaplica a mano lo que necesites", en: ": reapply by hand what you need").get()
                } else {
                    ""
                }
            )));
        }
    }
    out
}

/// How an answer of `resolve` ends: what is still open, and what to do now.
pub fn after_resolved(r: &Value) -> String {
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        plain(msg!(es: "quedan conflictos abiertos:", en: "conflicts still open:").get())
            + &conflict_lines(conflicts)
            + &resolve_hint(conflicts)
    } else {
        next(&land_step(r))
    }
}

/// The step an answer asks for once the work is done: `jig land`, or, where the server takes none
/// from this copy (`no_land`), to propose the change to whoever runs the project.
pub(crate) fn land_step(r: &Value) -> String {
    propose_step(r).unwrap_or_else(|| {
        msg!(es: "jig land \"por qué\"", en: "jig land \"why\"")
            .get()
            .to_string()
    })
}

/// `jig undo`.
pub fn undo(r: &Value) -> String {
    let mut out = head(
        good(msg!(es: "Restaurada", en: "Restored").get()),
        &tr!(
            es: "foto {} ({} escritos, {} borrados)",
            en: "snapshot {} ({} written, {} deleted)",
            n(r, "restored"),
            n(r, "written"),
            n(r, "deleted")
        ),
    );
    let before = n(r, "safety_photo");
    out.push_str(&plain(&tr!(
        es: "lo de antes quedó en la foto {before} (jig undo {before})",
        en: "what was there is in snapshot {before} (jig undo {before})"
    )));
    out
}

/// `jig undo <photo> <path>...`.
pub fn restored(r: &Value) -> String {
    let photo = n(r, "photo");
    let safety = n(r, "safety_photo");
    let (written, deleted) = (n(r, "written_total"), n(r, "deleted_total"));
    let mut out = if written + deleted == 0 {
        style::head(
            style::good(msg!(es: "Nada que traer", en: "Nothing to bring back").get()),
            &tr!(es: "eso ya está como en la foto {photo}", en: "that is already as in snapshot {photo}"),
        )
    } else {
        style::head(
            style::good(
                &tr!(es: "Traído de la foto {photo}", en: "Brought back from snapshot {photo}"),
            ),
            &tr!(es: "escritos: {written}, borrados: {deleted}", en: "written: {written}, deleted: {deleted}"),
        )
    };
    let paths = |key: &str| -> Vec<&str> {
        r[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    for (key, total, what) in [
        (
            "written",
            written,
            msg!(es: "como en la foto", en: "as in the snapshot").get(),
        ),
        (
            "deleted",
            deleted,
            msg!(es: "borrado: no estaba en la foto", en: "deleted: it was not in the snapshot")
                .get(),
        ),
    ] {
        let listed = paths(key);
        for path in listed.iter().take(SHOWN) {
            out.push_str(&style::plain(&format!("{path}  {}", style::dim(what))));
        }
        let shown = listed.len().min(SHOWN) as u64;
        if total > shown {
            out.push_str(&style::detail(&tr!(es: "… y {} más ({what}; --json los nombra)", en: "… and {} more ({what}; --json names them)", total - shown)));
        }
    }
    for (key, what) in [
        ("ignored", msg!(es: "Ignorados, no se tocan", en: "Ignored, left alone").get()),
        (
            "skipped",
            msg!(es: "No se pudieron cambiar (mira qué hay en esa ruta y repite)", en: "Could not be changed (see what is at that path and repeat)").get(),
        ),
    ] {
        let listed = paths(key);
        if !listed.is_empty() {
            let shown = &listed[..listed.len().min(SHOWN)];
            out.push_str(&style::plain(&format!("{what}: {}", shown.join(", "))));
        }
    }
    if written + deleted > 0 {
        out.push_str(&style::next(&tr!(
            es: "jig undo {safety} deja la carpeta como estaba antes",
            en: "jig undo {safety} leaves the folder as it was before"
        )));
    }
    out
}

/// `jig discard`.
pub fn discard(r: &Value) -> String {
    let total = n(r, "total");
    let mut out = if total == 0 {
        head(
            good(msg!(es: "Nada que descartar", en: "Nothing to discard").get()),
            msg!(es: "ninguno difiere de tu base", en: "none of them differs from your base").get(),
        )
    } else {
        head(
            good(msg!(es: "Descartado", en: "Discarded").get()),
            &tr!(es: "{} de vuelta a tu base", en: "{} back to your base", files(total)),
        )
    };
    let listed: Vec<&Value> = r["discarded"].as_array().into_iter().flatten().collect();
    for f in &listed {
        let what = match s(f, "change") {
            "new" => msg!(es: "quitado (era nuevo)", en: "removed (it was new)").get(),
            "deleted" => {
                msg!(es: "recuperado (lo habías borrado)", en: "recovered (you had deleted it)")
                    .get()
            }
            _ => msg!(es: "restaurado", en: "restored").get(),
        };
        out.push_str(&format!("  {}  {what}\n", s(f, "path")));
    }
    if total > listed.len() as u64 {
        out.push_str(&tr!(
            es: "  … y {} más\n",
            en: "  … and {} more\n",
            total - listed.len() as u64));
    }
    for (key, what) in [
        ("ignored", msg!(es: "ignorados, no se tocan", en: "ignored, left alone").get()),
        (
            "skipped",
            msg!(es: "no se pudieron cambiar (mira qué hay en esa ruta y repite)", en: "could not be changed (see what is at that path and repeat)").get(),
        ),
    ] {
        let paths: Vec<&str> = r[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(SHOWN)
            .collect();
        if !paths.is_empty() {
            out.push_str(&plain(&format!("{what}: {}", paths.join(", "))));
        }
    }
    if let Some(undo) = r["undo"].as_str() {
        out.push_str(&plain(
            &tr!(es: "para recuperarlo: {undo}", en: "to get it back: {undo}"),
        ));
    }
    out
}

/// `jig release`.
pub fn release(r: &Value) -> String {
    if r.get("already").and_then(Value::as_bool) == Some(true) {
        return head(
            good(msg!(es: "Nada que soltar", en: "Nothing to release").get()),
            &tr!(es: "{} ya no está a tu nombre", en: "{} is no longer in your name", s(r, "folder")),
        );
    }
    let pending = n(&r["unlanded"], "total");
    let mut out = head(
        good(msg!(es: "Liberada", en: "Released").get()),
        s(r, "folder"),
    );
    if let Some(warning) = r.get("warning").and_then(Value::as_str) {
        out.push_str(&plain(
            &tr!(es: "Aviso: {warning}", en: "Warning: {warning}"),
        ));
    }
    out.push_str(&crate::render_verify::warning_lines(r));
    if pending > 0 {
        let photo = n(r, "photo");
        out.push_str(&plain(&tr!(
            es: "{} sin entrar, en la foto {photo} (jig undo {photo} en una carpeta tuya)",
            en: "{} not landed, in snapshot {photo} (jig undo {photo} in a folder of yours)",
            files(pending)
        )));
    }
    out.push_str(&notice_lines(r));
    out
}

/// What `jig photos` calls a photo, from its stored reason. "before" and "after" are said only where
/// every photo of that reason is taken on that side of the operation; `land`, `sync`, `reclaim` and
/// `test` are taken on both, or at different moments, so they are only named.
///
/// `rebase` is the folder right after jig wrote the trunk into it: the start of a task when it is the
/// first photo of the folder or follows a `start` or a `release`, else an update.
fn photo_name<'a>(reason: &'a str, first: bool, previous: &str) -> &'a str {
    let start = msg!(es: "inicio", en: "start");
    let known = match reason {
        "start" => start,
        "rebase" if first || matches!(previous, "start" | "release") => start,
        "rebase" => msg!(es: "al día", en: "updated"),
        "status" => msg!(es: "estado", en: "status"),
        "auto" => msg!(es: "automática", en: "automatic"),
        "land" => msg!(es: "entrada", en: "land"),
        "sync" => msg!(es: "sincronización", en: "sync"),
        "resolve" => msg!(es: "antes de resolver", en: "before resolve"),
        "undo" => msg!(es: "antes de deshacer", en: "before undo"),
        "discard" => msg!(es: "antes de descartar", en: "before discard"),
        "discarded" => msg!(es: "después de descartar", en: "after discard"),
        "child" => msg!(es: "antes de abrir un subagente", en: "before subagent start"),
        "child-finish" => msg!(es: "al terminar el subagente", en: "subagent finished"),
        "adopt" => msg!(es: "antes de adoptar", en: "before adopt"),
        "split" => msg!(es: "antes de dividir", en: "before split"),
        "reclaim" => msg!(es: "recuperación de un cambio", en: "reclaim"),
        "graft" => msg!(es: "antes de injertar", en: "before graft"),
        "reapply" => msg!(es: "después de reaplicar", en: "after reapply"),
        "repair" => msg!(es: "después de reparar", en: "after repair"),
        "regenerate" => msg!(es: "después de regenerar", en: "after regenerate"),
        "trunk_closed" => msg!(es: "cierre del tronco", en: "trunk closed"),
        "manual" => msg!(es: "a mano", en: "manual"),
        "test" => msg!(es: "prueba", en: "test"),
        other => return other,
    };
    known.get()
}

/// `jig photos`.
pub fn photos(r: &Value) -> String {
    let mut out = head(
        good(msg!(es: "Fotos", en: "Snapshots").get()),
        s(r, "folder"),
    );
    let mut previous = "";
    for p in r["photos"].as_array().into_iter().flatten() {
        let name = photo_name(s(p, "reason"), n(p, "photo") == 1, previous);
        // An automatic photo is between two steps, not one of them.
        if s(p, "reason") != "auto" {
            previous = s(p, "reason");
        }
        let line = format!(
            "{}  {}  {}  {}",
            n(p, "photo"),
            format_time(n(p, "time")),
            name,
            p.get("files")
                .and_then(Value::as_u64)
                .map(files)
                .unwrap_or_default()
        );
        // The automatic ones are the secondary ones.
        out.push_str(&match s(p, "reason") {
            "auto" => detail(&line),
            _ => plain(&line),
        });
    }
    out
}

/// `jig log`: every change is a line that starts with its `@N`.
pub fn log(r: &Value) -> String {
    let green = r["verde"]["tx"]
        .as_u64()
        .map(|g| dim(&tr!(es: "verde en @{g}", en: "green at @{g}")))
        .unwrap_or_default();
    let mut out = head(
        good(&format!("{} @{}", s(r, "project"), n(r, "tip"))),
        &green,
    );
    for t in r["records"].as_array().into_iter().flatten() {
        let mut marks = String::new();
        if let Some(by) = t.get("reverted_by").and_then(Value::as_u64) {
            let said = tr!(es: "revertido por @{by}", en: "reverted by @{by}");
            marks.push_str(&format!("  {}", bad(&said)));
        }
        marks.push_str(&according_to_git(t));
        marks.push_str(&crate::dossier_cmd::log_marks(t));
        marks.push_str(&marker_names(t));
        let mut motive = short(s(t, "motive"), LOG_MOTIVE);
        if motive.chars().count() > LOG_MOTIVE {
            // The mark of the cut counts too.
            motive = short(&motive, LOG_MOTIVE - 1);
        }
        let used =
            motive.chars().count() + marks.chars().filter(|c| !crate::style::is_mark(*c)).count();
        let pad = " ".repeat(LOG_WIDTH.saturating_sub(used));
        out.push_str(&format!(
            "{}  {motive}{marks}{pad}  {}\n",
            bold(&format!("{:<3}", format!("@{}", n(t, "tx")))),
            dim(&format!(
                "{:<4} {}",
                delegated(t).map_or(s(t, "agent"), |(author, _)| author),
                log_time(n(t, "time_unix_ms"))
            ))
        ));
        if let Some((_, by)) = delegated(t) {
            out.push_str(&detail(&accepted_by(&by)));
        }
    }
    out
}

/// The author of a change somebody else landed (`land --author`), and who accepted it. Only
/// `merged_by` tells the two apart: the server writes it, for a caller allowed to declare authors. A
/// `human` without it is whoever was behind the agent.
pub(crate) fn delegated(r: &Value) -> Option<(&str, String)> {
    let by = r["merged_by"].as_str()?;
    let author = r["human"].as_str().filter(|h| !h.trim().is_empty())?;
    // Through the local socket `merged_by` is the system user: the agent says which person it was.
    let accepted = match r["agent"].as_str().filter(|a| !a.is_empty() && *a != by) {
        Some(agent) => format!("{agent} ({by})"),
        None => by.to_string(),
    };
    Some((author, accepted))
}

/// The line under a delegated change: the author is what the one who accepted it declared.
pub(crate) fn accepted_by(by: &str) -> String {
    tr!(
        es: "lo aceptó: {by}, que declaró el autor",
        en: "accepted by: {by}, who declared the author")
}

/// The markers that point at a change (P2), as ` @v1.4 @verde`; empty when none.
fn marker_names(r: &Value) -> String {
    r["markers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["name"].as_str())
        .map(|name| format!(" @{name}"))
        .collect()
}

/// Who Git says made a change that somebody else uploaded; empty when it says nothing.
pub(crate) fn according_to_git(r: &Value) -> String {
    let said: Vec<String> = [
        (msg!(es: "agente", en: "agent").get(), "agent"),
        (msg!(es: "modelo", en: "model").get(), "model"),
        (msg!(es: "persona", en: "person").get(), "human"),
        (msg!(es: "autor", en: "author").get(), "author"),
    ]
    .iter()
    .filter_map(|(label, key)| {
        let v = r["claimed"][*key].as_str()?;
        Some(format!("{label} {}", crate::term::line(v)))
    })
    .collect();
    match said.is_empty() {
        true => String::new(),
        false => tr!(
            es: " [según git (sin verificar): {}]",
            en: " [according to git (unverified): {}]",
            said.join(", ")),
    }
}

/// `jig show`: the change itself. What the agent says, what the server checked and the next step
/// are added by the caller.
pub fn show(r: &Value) -> String {
    let motive = s(r, "motive");
    let mut out = head(good(&format!("@{}", n(r, "tx"))), &bold(motive));
    let mut meta = vec![s(r, "agent").to_string()];
    if let Some(folder) = r.get("folder").and_then(Value::as_str) {
        meta.push(folder.to_string());
    }
    meta.push(format_time(n(r, "time_unix_ms")));
    meta.push(tr!(es: "tras @{}", en: "after @{}", n(r, "parent")));
    let kind = s(&r["kind"], "type");
    if !matches!(kind, "" | "land") {
        meta.push(kind.to_string());
    }
    out.push_str(&detail(&meta.join(" · ")));
    let task = s(r, "task");
    if !task.is_empty() && task != motive {
        out.push_str(&plain(&tr!(es: "tarea: {task}", en: "task: {task}")));
    }
    // Read only because the project is public: the server leaves fields out.
    let public = r["public_view"] == true;
    if let Some(label) = responsible_label(&r["responsible"]) {
        out.push_str(&detail(&tr!(
            es: "Responsable del agente: {label}",
            en: "Responsible for the agent: {label}")));
    } else if public && r["responsible"].is_object() {
        let name = r["responsible"]["display"]
            .as_str()
            .unwrap_or(msg!(es: "«(oculto)»", en: "“(hidden)”").get());
        out.push_str(&detail(&tr!(
            es: "Responsable del agente: {name}",
            en: "Responsible for the agent: {name}")));
    }
    if public {
        out.push_str(&detail(msg!(es: "carpeta y quién lo unió: «(oculto)»", en: "folder and who landed it: “(hidden)”").get()));
    }
    if let Some(by) = r["merged_by"].as_str() {
        out.push_str(&plain(&tr!(
            es: "autor declarado: {} · lo unió (comprobado por el servidor): {by}",
            en: "declared author: {} · landed by (checked by the server): {by}",
            r["human"].as_str().unwrap_or("-")
        )));
    } else if let Some(human) = r["human"].as_str() {
        out.push_str(&detail(&tr!(
            es: "persona (declarada): {human}",
            en: "person (declared): {human}")));
    }
    if let Some(commit) = r["git_commit"].as_str() {
        out.push_str(&plain(
            &tr!(es: "commit de Git: {commit}", en: "Git commit: {commit}"),
        ));
    }
    let said = according_to_git(r);
    if !said.is_empty() {
        out.push_str(&detail(said.trim()));
    }
    let names = marker_names(r);
    if !names.is_empty() {
        out.push_str(&plain(
            &tr!(es: "marcadores:{names}", en: "markers:{names}"),
        ));
    }
    for c in r["changes"].as_array().into_iter().flatten() {
        let mark = match s(c, "op") {
            "add" => "A",
            "delete" => "D",
            _ => "M",
        };
        out.push_str(&format!("  {mark} {}\n", s(c, "path")));
    }
    out
}

/// `jig projects`.
pub fn projects(r: &Value) -> String {
    let mut out = names(r, "");
    let servers = r["servers"].as_array().map_or(&[][..], Vec::as_slice);
    for server in servers {
        out.push_str(&tr!(
            es: "En {}:\n",
            en: "On {}:\n",
            crate::term::line(s(server, "url"))));
        if let Some(error) = server["error"].as_str() {
            out.push_str(&plain(&tr!(
                es: "no se pudo preguntar: {}",
                en: "could not ask: {}",
                crate::term::line(error)
            )));
            // What is queued here is known without the server.
            let here = server["queued"].as_object();
            let listed: Vec<&String> = here.into_iter().flat_map(|m| m.keys()).collect();
            out.push_str(&names(
                &serde_json::json!({"projects": listed, "queued": server["queued"]}),
                "  ",
            ));
            continue;
        }
        let there = names(server, "  ");
        if there.is_empty() {
            out.push_str(&detail(msg!(es: "ningún proyecto que esta sesión pueda ver", en: "no project this session can see").get()));
        } else {
            out.push_str(&there);
        }
    }
    if out.is_empty() {
        out.push_str(&head(
            good(msg!(es: "Sin proyectos", en: "No projects").get()),
            "",
        ));
        out.push_str(&next(msg!(es: "jig import <carpeta> --project <nombre>", en: "jig import <folder> --project <name>").get()));
    }
    out
}

/// The names of `r["projects"]`, one a line after `indent`.
fn names(r: &Value, indent: &str) -> String {
    let public: Vec<&str> = r["public"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut out = String::new();
    for name in r["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let mark = if public.contains(&name) {
            msg!(es: "  (público)", en: "  (public)").get()
        } else {
            ""
        };
        let stopped = match r["queue_stopped"][name].as_u64() {
            Some(1) => msg!(es: "  1 carpeta con cambios sin entrar", en: "  1 folder with changes not landed").get().to_string(),
            Some(n) => tr!(es: "  {n} carpetas con cambios sin entrar", en: "  {n} folders with changes not landed", n = n),
            None => String::new(),
        };
        // Read from disk for a server's copy, where waiting and stopped are not told apart.
        let queued = match r["queued"][name].as_u64() {
            Some(1) => msg!(es: "  1 carpeta con cola", en: "  1 folder with a queue")
                .get()
                .to_string(),
            Some(n) => tr!(es: "  {n} carpetas con cola", en: "  {n} folders with a queue", n = n),
            None => String::new(),
        };
        out.push_str(&format!(
            "{indent}{}{mark}{stopped}{queued}\n",
            crate::term::line(name)
        ));
    }
    out
}

/// `jig export`.
pub fn export(r: &Value) -> String {
    let mut out = head(
        good(&tr!(es: "Exportado @{}", en: "Exported @{}", n(r, "tx"))),
        &format!("{}  ({})", s(r, "dest"), files(n(r, "files"))),
    );
    out.push_str(&export_rules(r));
    out
}

/// Whether the content rules were applied to an export, from which files, and what they could not read.
pub fn export_rules(r: &Value) -> String {
    let rules = &r["export_rules"];
    if !rules.is_object() {
        return String::new();
    }
    let list = |key: &str| {
        rules[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = if rules["skipped"] == true {
        plain(msg!(es: "reglas de contenido sin comprobar (--skip-export-scan)", en: "content rules not checked (--skip-export-scan)").get())
    } else if rules["applied"] == true {
        detail(&tr!(
            es: "reglas de contenido aplicadas: {}",
            en: "content rules applied: {}",
            list("files")))
    } else {
        detail(msg!(es: "sin archivo de reglas de contenido: no se comprobó", en: "no content rules file: nothing was checked").get())
    };
    if n(rules, "unread_count") > 0 {
        out.push_str(&plain(&tr!(
            es: "sin leer como texto ({}): {}",
            en: "not read as text ({}): {}",
            n(rules, "unread_count"),
            list("unread")
        )));
    }
    out
}

/// `jig folders`.
pub fn folders(r: &Value) -> String {
    let mut out = head(
        good(&format!("{} @{}", s(r, "project"), n(r, "tip"))),
        msg!(es: "carpetas", en: "folders").get(),
    );
    let mut rows: Vec<&Value> = r["folders"].as_array().into_iter().flatten().collect();
    rows.sort_by_key(|f| f["main"] != true);
    for f in rows {
        let task = f
            .get("task")
            .and_then(Value::as_str)
            .map(|t| format!(" \"{t}\""))
            .unwrap_or_default();
        if f["main"] == true {
            let held = match f["follow"] == false {
                true => {
                    msg!(es: " (no se pone al día sola)", en: " (does not update itself)").get()
                }
                false => "",
            };
            out.push_str(&tr!(
                es: "  {}  PRINCIPAL{held}  base @{}  {} sin entrar  {}\n",
                en: "  {}  MAIN{held}  base @{}  {} not landed  {}\n",
                s(f, "folder"),
                n(f, "base_tx"),
                files(n(f, "draft_total")),
                s(f, "path")
            ));
            out.push_str(&folder_queue(f));
            out.push_str(&folder_files(f));
            continue;
        }
        out.push_str(&tr!(
            es: "  {}  {}{}  base @{}  {} sin entrar  {}\n",
            en: "  {}  {}{}  base @{}  {} not landed  {}\n",
            s(f, "folder"),
            s(f, "state"),
            task,
            n(f, "base_tx"),
            files(n(f, "draft_total")),
            s(f, "path")
        ));
        out.push_str(&folder_queue(f));
        out.push_str(&folder_files(f));
    }
    out
}

/// The `land`s of a folder of `jig folders` that are not in the trunk, and why they stopped.
fn folder_queue(f: &Value) -> String {
    let queued = queued_names(&f["queued"]);
    if queued.is_empty() {
        return String::new();
    }
    plain(&match f["queue_stopped"].as_str() {
        Some(why) => {
            tr!(es: "  PARADA, no entró: {queued} · {why}", en: "  STOPPED, not landed: {queued} · {why}", queued = queued, why = why)
        }
        None => {
            tr!(es: "  en cola, esperando la conexión: {queued}", en: "  queued, waiting for the connection: {queued}", queued = queued)
        }
    })
}

/// Files named under a folder of `jig folders`.
const FOLDER_FILES: usize = 6;

/// Who works in a folder of `jig folders` and on which files; empty when it has nothing to land.
fn folder_files(f: &Value) -> String {
    let paths: Vec<&str> = f["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(FOLDER_FILES)
        .collect();
    if paths.is_empty() {
        return String::new();
    }
    let total = n(f, "draft_total");
    let more = if total > paths.len() as u64 {
        tr!(es: " (+{} más)", en: " (+{} more)", total - paths.len() as u64)
    } else {
        String::new()
    };
    let agent = match s(f, "agent") {
        "" => String::new(),
        agent => format!("{agent}: "),
    };
    plain(&format!("  {agent}{}{more}", paths.join(", ")))
}

/// A UTC `YYYY-MM-DD HH:MM:SS` rendering of a Unix time in milliseconds.
pub fn format_time(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `1 new file`; with more than one kind, the total and each of them.
fn changed(summary: &Value) -> String {
    let (a, m, d) = (
        n(summary, "added"),
        n(summary, "modified"),
        n(summary, "deleted"),
    );
    match (a, m, d) {
        (1, 0, 0) => tr!(es: "1 archivo nuevo", en: "1 new file"),
        (_, 0, 0) if a > 0 => tr!(es: "{a} archivos nuevos", en: "{a} new files"),
        (0, 1, 0) => tr!(es: "1 archivo modificado", en: "1 modified file"),
        (0, _, 0) if m > 0 => tr!(es: "{m} archivos modificados", en: "{m} modified files"),
        (0, 0, 1) => tr!(es: "1 archivo borrado", en: "1 deleted file"),
        (0, 0, _) if d > 0 => tr!(es: "{d} archivos borrados", en: "{d} deleted files"),
        _ => format!("{}: {}", files(n(summary, "total")), counts(summary)),
    }
}

/// What `jig start` says about the other folders with changes not landed: how many, and where the
/// list is.
fn busy_folders(r: &Value) -> String {
    match r["busy_zones"].as_array().map_or(0, Vec::len) {
        0 => String::new(),
        1 => plain(msg!(es: "1 carpeta con cambios sin entrar · jig folders la lista", en: "1 folder with unlanded changes · jig folders lists it").get()),
        many => plain(&tr!(
            es: "{many} carpetas con cambios sin entrar · jig folders las lista",
            en: "{many} folders with unlanded changes · jig folders lists them"
        )),
    }
}

/// The end of `jig status`: what to do now, if anything.
pub fn status_next(r: &Value) -> String {
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        return resolve_hint(conflicts);
    }
    let to_land = n(&r["draft"], "total") > 0 && r["disk_full"] != true;
    if r["unanswered_land"] == true {
        // Only the same `land` again says what became of the first.
        next(msg!(es: "jig land \"por qué\"", en: "jig land \"why\"").get())
    } else if to_land {
        next(&land_step(r))
    } else if r["queued"].is_array() && r["queue_stopped"].is_null() {
        next("jig status")
    } else if n(r, "behind_total") > 0 {
        next("jig sync")
    } else {
        String::new()
    }
}

/// The end of `jig sync`: what to do about its clashes.
pub fn sync_next(r: &Value) -> String {
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        resolve_hint(conflicts)
    } else {
        String::new()
    }
}

/// [`unchecked_line`] as a detail of an answer.
pub(crate) fn untested(r: &Value) -> String {
    let line = unchecked_line(r);
    if line.is_empty() {
        return line;
    }
    plain(line.trim_end().trim_end_matches('.'))
}

/// The name of a file of a diff with its line counts.
fn file_title(f: &Value) -> String {
    let mut title = diff_name(f);
    if let Some(c) =
        diff_counts(f).filter(|_| s(f, "op") != "rename" || n(f, "added") + n(f, "removed") > 0)
    {
        title.push_str(&format!("  {c}"));
    }
    title
}

/// The text of a file's diff, colored by line and without its two header lines: the name is already
/// said above it.
fn diff_text(diff: &str) -> String {
    let mut lines = diff.lines().peekable();
    if lines.next_if(|l| l.starts_with("--- ")).is_some() {
        lines.next_if(|l| l.starts_with("+++ "));
    }
    lines
        .map(|line| match line.chars().next() {
            Some('+') => good(line) + "\n",
            Some('-' | '@') => dim(line) + "\n",
            _ => format!("{line}\n"),
        })
        .collect()
}

/// The longest motive a line of `jig log` carries; `jig show @N` has it whole.
const LOG_MOTIVE: usize = 120;
/// The column where the author of a line of `jig log` starts, when the motive is short enough.
const LOG_WIDTH: usize = 57;

/// The time of a line of `jig log`: as much of the date as is not today's.
fn log_time(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let (then, today) = (format_time(ms), format_time(now));
    if then[..10] == today[..10] {
        then[11..16].to_string()
    } else if then[..4] == today[..4] {
        then[5..16].to_string()
    } else {
        then[..10].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photos_say_before_or_after_only_where_it_is_certain() {
        use jig_types::lang::{self, Lang};
        let cases = [
            ("discard", "antes de descartar", "before discard"),
            ("discarded", "después de descartar", "after discard"),
            ("undo", "antes de deshacer", "before undo"),
            ("repair", "después de reparar", "after repair"),
            ("sync", "sincronización", "sync"),
            ("reclaim", "recuperación de un cambio", "reclaim"),
            (
                "child-finish",
                "al terminar el subagente",
                "subagent finished",
            ),
            ("trunk_closed", "cierre del tronco", "trunk closed"),
            ("unheard-of", "unheard-of", "unheard-of"),
        ];
        let listed: Vec<Value> = (cases.iter().enumerate())
            .map(|(i, c)| serde_json::json!({"photo": i + 2, "time": 0, "reason": c.0}))
            .collect();
        let listed = serde_json::json!({"folder": "p-01", "photos": listed});
        for lang in [Lang::Es, Lang::En] {
            let _speaking = lang::enter(Some(lang));
            let said = photos(&listed);
            for (line, (_, es, en)) in said.lines().skip(1).zip(cases) {
                let name = if lang == Lang::Es { es } else { en };
                assert!(
                    line.trim_end().ends_with(&format!("  {name}")),
                    "{line}: {name}"
                );
            }
        }
    }

    #[test]
    fn automatic_photos_are_named_and_do_not_stand_between_two_steps() {
        let photo =
            |id: u64, reason: &str| serde_json::json!({"photo": id, "time": 0, "reason": reason});
        let listed = serde_json::json!({"folder": "p-01", "photos": [
            photo(2, "start"), photo(3, "auto"), photo(4, "rebase"),
        ]});
        let said = photos(&listed);
        assert!(
            said.contains("automatic") || said.contains("automática"),
            "{said}"
        );
        // The `rebase` after it still follows the `start`: it is named as the start.
        assert!(
            !said.contains("updated") && !said.contains("al día"),
            "{said}"
        );
    }

    #[test]
    fn photos_call_the_first_one_start_and_never_rebase() {
        use jig_types::lang::{self, Lang};
        let photo = |id: u64, reason: &str| json!({"photo": id, "time": 0, "reason": reason});
        let listed = json!({"folder": "p-01", "photos": [
            photo(1, "rebase"), photo(2, "status"), photo(3, "land"), photo(4, "rebase"),
            photo(5, "release"), photo(6, "rebase"), photo(7, "start"), photo(8, "rebase"),
        ]});
        for (lang, start, updated) in [
            (Lang::Es, "inicio", "al día"),
            (Lang::En, "start", "updated"),
        ] {
            let _speaking = lang::enter(Some(lang));
            let said = photos(&listed);
            let spanish = lang == Lang::Es;
            let status = if spanish { "estado" } else { "status" };
            let land = if spanish { "entrada" } else { "land" };
            let wanted = [start, status, land, updated, "release", start, start, start];
            assert_eq!(said.lines().count(), wanted.len() + 1, "{said}");
            for (line, name) in said.lines().skip(1).zip(wanted) {
                assert!(
                    line.trim_end().ends_with(&format!("  {name}")),
                    "{line}: {name}"
                );
            }
            assert!(!said.contains("rebase"), "{said}");
        }
    }
    use serde_json::json;

    /// What a pipe gets: no color marks.
    fn bare(text: &str) -> String {
        crate::style::paint(text, false, str::to_string)
    }

    fn scan_refusal(message: &str, finding: Value) -> String {
        error(&json!({"code": "BlockedPath", "message": message,
            "details": {"reason": "scan", "paths": [], "findings": [finding]}}))
        .0
    }

    #[test]
    fn a_land_refused_for_its_reason_names_the_field() {
        let text = scan_refusal(
            "Texto bloqueado por [scan]: motivo, línea 1: keys.",
            json!({"path": null, "field": "motivo", "type": "keys", "line": 1}),
        );
        assert!(
            text.starts_with("Texto bloqueado por [scan]: motivo"),
            "{text}"
        );
        assert!(text.contains("quítalo del motivo"), "{text}");
        assert!(!text.contains("no ignoradas"), "{text}");
    }

    #[test]
    fn a_graft_refused_for_its_notes_names_the_field() {
        let text = scan_refusal(
            "Texto bloqueado por [scan]: notas, línea 3: keys.",
            json!({"path": null, "field": "notas", "type": "keys", "line": 3}),
        );
        assert!(text.contains("notas, línea 3"), "{text}");
        assert!(text.contains("siguiente:"), "{text}");
    }

    #[test]
    fn a_refused_push_says_what_the_server_said() {
        let said =
            "[scan] keys = \"block\": hay claves escritas en a.txt; para que vayan: [[scan.allow]]";
        let text = scan_refusal(
            said,
            json!({"path": "a.txt", "field": null, "type": "key", "line": 1}),
        );
        assert_eq!(text, format!("{said}\n"));
    }

    #[test]
    fn a_blocked_path_is_told_the_same_in_any_wording() {
        let said = "Blocked for security and not ignored: .npmrc.";
        let refusal =
            json!({"code": "BlockedPath", "message": said, "details": {"paths": [".npmrc"]}});
        assert_eq!(error(&refusal), (format!("{said}\n"), 1));
    }

    #[test]
    fn jig_test_names_the_exact_command_and_its_time() {
        let run = TestRun {
            label: "cargo check --workspace -j 4",
            source: "check",
            heavy: false,
            will_verify: None,
            land_step: "jig land",
            exit_code: 0,
            timed_out: false,
            limit_s: 600,
            duration_ms: 12_300,
            receipt_stored: true,
        };
        let text = bare(&test_result(&run));
        assert!(
            text.starts_with("Pasó  comprobación ligera · código 0 · 12,3 s\n"),
            "{text}"
        );
        assert!(
            text.contains("\n  cargo check --workspace -j 4\n"),
            "{text}"
        );
        assert!(text.contains("[commands] check de jig.toml"), "{text}");
        assert!(text.contains("cubre solo ese comando"), "{text}");
        let long = "x ".repeat(200);
        let t = bare(&test_result(&TestRun {
            label: &long,
            source: "agent_test",
            ..run
        }));
        let line = t.lines().nth(1).unwrap();
        assert!(line.chars().count() < 200 && line.ends_with('…'), "{line}");
        assert!(t.contains("agent_test"), "{t}");
    }

    #[test]
    fn a_refused_land_prints_what_the_message_adds_under_its_first_line() {
        let refused = serde_json::json!({
            "code": "Conflict",
            "message": "1 file(s) clash with the trunk\nTry the union rule.",
            "details": {"reason": "file_conflict", "tip": 2, "conflicts": [{"path": "log.md"}]},
        });
        let (text, code) = super::error(&refused);
        assert_eq!(code, 3);
        assert!(text.contains("\nTry the union rule.\n"), "{text}");
    }

    /// What `resolve` answers, with the note as `jig` renders it: already on one line.
    fn resolved(path: &str, take: &str, conflict: &Value) -> String {
        let side = if take == "mine" { "theirs" } else { "mine" };
        let r = json!({"path": path, "take": take, "conflicts": [],
            "discarded": {"side": side, "hunks": null}});
        resolve(&r, Some(conflict))
    }

    #[test]
    fn a_name_clash_is_recognised_in_a_note_put_on_one_line() {
        let mut answer = json!({"conflicts": [{"path": "b", "kind": "modify_modify", "rule": "file",
            "note": "a: you renamed it to b and @2 to c.\njig resolve b --theirs keeps c; --mine keeps b",
            "theirs_change": {"tx": 2, "motive": "one", "agent": "a1"}}]});
        crate::term::flatten(&mut answer);
        let _english = jig_types::lang::enter(Some(jig_types::lang::Lang::En));
        let shown = conflict_lines(&answer["conflicts"]);
        // Who changed it goes with what happened, not after the choice of `--mine`.
        assert_eq!(
            shown,
            format!(
                "  b  {}\n      jig resolve b --theirs keeps c; --mine keeps b\n",
                dim("a: you renamed it to b and @2 to c · @2 a1 “one”")
            )
        );
        assert_eq!(resolve_hint(&answer["conflicts"]).lines().count(), 1);
    }

    #[test]
    fn after_a_name_clash_or_a_deletion_resolve_says_what_happened_in_both_languages() {
        use jig_types::lang::{Lang, enter};
        let named =
            |path: &str, kind: &str, note: &str| json!({"path": path, "kind": kind, "note": note});
        let both = named(
            "b",
            "modify_modify",
            "a: … ⏎ jig resolve b --theirs keeps c; --mine keeps b",
        );
        let i_deleted = named(
            "a",
            "delete_modify",
            "a: … ⏎ jig resolve a --theirs keeps c; --mine deletes it",
        );
        let they_deleted = named(
            "b",
            "modify_delete",
            "a: … ⏎ jig resolve b --theirs deletes it; --mine keeps b",
        );
        let moved = named(
            "d/n",
            "modify_delete",
            "d/n: … ⏎ jig resolve d/n --theirs moves it; --mine leaves it",
        );
        let gone = json!({"path": "a", "kind": "modify_delete", "note": null});
        let kept = json!({"path": "a", "kind": "delete_modify", "note": null});
        #[rustfmt::skip]
        let cases = [
            (&both, "b", "theirs", "b se quitó y queda el nombre del tronco", "b was removed and the trunk's name stays"),
            (&both, "b", "mine", "queda b; jig land borrará del tronco el otro", "b stays; jig land will remove the other one"),
            (&i_deleted, "a", "theirs", "tu borrado de a no se aplica: queda con el nombre del tronco", "your removal of a is not applied: it stays under the trunk's name"),
            (&i_deleted, "a", "mine", "queda borrado: jig land lo quitará del tronco", "it stays removed: jig land will remove it"),
            (&they_deleted, "b", "theirs", "b se borró; tus cambios a su contenido se descartaron", "b was removed; your changes to its content were discarded"),
            (&they_deleted, "b", "mine", "b queda; jig land lo añadirá al tronco", "b stays; jig land will add it"),
            (&moved, "d/n", "theirs", "d/n se movió a la carpeta nueva", "d/n was moved to the new folder"),
            (&moved, "d/n", "mine", "d/n se queda; lo que movió el tronco", "d/n stays; what the trunk moved"),
            (&gone, "a", "theirs", "el tronco ya no tiene a: quitado de tu carpeta, tus cambios en él se perdieron", "the trunk no longer has a: removed from your folder, your changes in it were lost"),
            (&gone, "a", "mine", "el tronco ya no tiene a: el tuyo se queda y jig land lo vuelve a añadir", "the trunk no longer has a: yours stays and jig land adds it again"),
            (&kept, "a", "theirs", "tu borrado de a no se aplica: vuelve como está en el tronco", "your removal of a is not applied: it is back"),
            (&kept, "a", "mine", "a queda borrado: jig land lo quita del tronco, con lo que el tronco cambió en él", "a stays removed: jig land removes it from the trunk, with what the trunk changed in it"),
        ];
        for (conflict, path, take, es, en) in cases {
            for (lang, want) in [(Lang::Es, es), (Lang::En, en)] {
                let _lang = enter(Some(lang));
                let done = resolved(path, take, conflict);
                assert!(done.contains(want), "{done}");
                assert!(
                    !done.contains("líneas") && !done.contains("lines"),
                    "{done}"
                );
            }
        }
        // A file that is not text, on both sides: still no lines, and said in a sentence.
        let binary = json!({"path": "x", "kind": "modify_modify", "note": null});
        for (lang, take, want) in [
            (
                Lang::Es,
                "theirs",
                "descartada tu versión del archivo (no es texto",
            ),
            (
                Lang::Es,
                "mine",
                "descartada la versión del tronco del archivo",
            ),
            (
                Lang::En,
                "theirs",
                "discarded your version of the file (not text",
            ),
            (
                Lang::En,
                "mine",
                "discarded the trunk's version of the file",
            ),
        ] {
            let _lang = enter(Some(lang));
            let done = resolved("x", take, &binary);
            assert!(done.contains(want), "{done}");
        }
    }

    #[test]
    fn clashes_about_names_are_explained_by_names_and_resolve_says_what_it_did() {
        let named = json!({"path": "b", "marks": "none",
            "note": "a: you renamed it to b and @2 to c.\njig resolve b --theirs keeps c; --mine keeps b"});
        let hint = resolve_hint(&json!([named]));
        assert_eq!(hint.lines().count(), 1, "{hint}");
        let mixed = resolve_hint(&json!([named, {"path": "x.txt", "marks": "none"}]));
        assert!(mixed.contains("jig resolve x.txt --theirs"), "{mixed}");
        assert!(mixed.contains("choques de nombres"), "{mixed}");
        let conflicts = json!([{"path": "b", "kind": "modify_modify", "note": named["note"]}]);
        let clash = open_conflict(&conflicts, "b").unwrap();
        let old_shape = json!({"path": "b", "take": "theirs", "conflicts": [],
            "discarded": {"side": "mine", "hunks": null}});
        let done = resolve(&old_shape, Some(&clash));
        assert!(
            done.contains("a: you renamed it to b and @2 to c."),
            "{done}"
        );
        assert!(done.contains("--theirs: keeps c."), "{done}");
        assert_eq!(done.lines().count(), 4, "{done}");
    }

    #[test]
    fn the_conflict_hint_says_to_remove_every_mark_and_what_a_whole_side_drops() {
        let hint = bare(&resolve_hint(
            &serde_json::json!([{"path": "a.txt", "marks": "marked"}]),
        ));
        assert!(
            hint.contains("<<<<<<< ||||||| ======= >>>>>>>")
                && hint.contains("jig resolve a.txt")
                && hint.contains("--theirs descarta TODO lo tuyo"),
            "{hint}"
        );
    }

    #[test]
    fn a_refused_reverted_content_names_the_failed_test_and_the_next_step() {
        let e = serde_json::json!({"code": "CheckFailed", "message": "este cambio vuelve a poner contenido que el verificador revirtió (@4) y la prueba que falló sigue fallando: a::b",
            "details": {"reason": "reverted_content_needs_test", "tests": ["a::b"], "summary": "a::b falló",
                "ran": "rerun", "command": "go test -run '^(B)$'", "exit_code": 1, "reverted_by": [9],
                "output_tail": "--- FAIL: B"}});
        let (text, code) = error(&e);
        assert_eq!(code, 4);
        assert!(text.contains("pruebas que fallaron: a::b\n"), "{text}");
        assert!(
            text.contains("solo las pruebas por las que se revirtió"),
            "{text}"
        );
        assert!(
            text.contains("(código 1)") && !text.contains("null"),
            "{text}"
        );
        assert!(
            text.contains("--- FAIL: B") && text.contains("jig show @9"),
            "{text}"
        );
    }

    #[test]
    fn formats_unix_time() {
        assert_eq!(format_time(0), "1970-01-01 00:00:00");
        assert_eq!(format_time(1_766_102_400_000), "2025-12-19 00:00:00");
    }

    #[test]
    fn a_land_says_it_entered_untested_on_a_host_only_server() {
        let text =
            land(&json!({"landed": true, "tx": 7, "checked": false, "check_skipped": "host_only"}));
        assert!(
            text.contains(
                "Entró @7 sin probar: este servidor no ejecuta pruebas; las corre un runner\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_land_says_it_entered_untested_when_the_project_may_not_run_commands() {
        let text = land(
            &json!({"landed": true, "tx": 7, "checked": false, "check_skipped": "server_exec_off"}),
        );
        assert!(
            text.contains(
                "Entró @7 sin probar: este proyecto no puede ejecutar órdenes en el servidor\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_land_without_a_declared_check_only_hints_at_it() {
        let text = land(
            &json!({"landed": true, "tx": 7, "checked": false, "check_skipped": "no_check_declared"}),
        );
        assert!(text.contains("sin check declarado"), "{text}");
        assert!(!text.contains("sin probar"), "{text}");
        let text = land(&json!({"landed": true, "tx": 7, "checked": true}));
        assert!(
            !text.contains("sin check") && !text.contains("sin probar"),
            "{text}"
        );
    }

    #[test]
    fn every_change_of_the_log_is_a_line_that_starts_with_its_number() {
        let text = bare(&log(&json!({"project": "shop", "tip": 6, "records": [
            {"tx": 6, "agent": "ana", "motive": "x ".repeat(100), "time_unix_ms": 0},
            {"tx": 4, "agent": "dan", "motive": "round tax", "time_unix_ms": 0, "reverted_by": 6},
        ]})));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "shop @6", "{text}");
        assert!(
            lines[1].starts_with("@6 ") && lines[1].contains("…") && lines[1].contains("ana"),
            "{text}"
        );
        assert!(
            lines[2].starts_with("@4 ") && lines[2].contains("revertido por @6"),
            "{text}"
        );
        assert_eq!(lines.len(), 3, "{text}");
    }
}
