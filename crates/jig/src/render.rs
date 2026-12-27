// lang:file
//! Agent-facing text: facts, paths and the possible next step.

use jig_types::{msg, tr};
use serde_json::Value;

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
        "modify_modify" => msg!(es: "tú y el tronco modificaron el archivo de forma distinta", en: "you and the trunk changed the file in different ways").get(),
        "modify_delete" => msg!(es: "tú lo modificaste y el tronco lo borró", en: "you changed it and the trunk deleted it").get(),
        "delete_modify" => msg!(es: "tú lo borraste y el tronco lo modificó", en: "you deleted it and the trunk changed it").get(),
        "add_add" => msg!(es: "tú y el tronco lo crearon con contenido distinto", en: "you and the trunk created it with different content").get(),
        "file_directory" => msg!(es: "un archivo choca con un directorio del mismo nombre", en: "a file clashes with a directory of the same name").get(),
        "case_collision" => msg!(es: "dos rutas solo se diferencian en mayúsculas y minúsculas", en: "two paths differ only in letter case").get(),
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
        return tr!(es: "      {label}| (sin líneas)\n", en: "      {label}| (no lines)\n");
    }
    let mut out = String::new();
    for (i, line) in lines.iter().take(HUNK_LINES).enumerate() {
        let tag = if i == 0 { label } else { "         " };
        out.push_str(&format!("      {tag}| {line}\n"));
    }
    let hidden = lines.len().saturating_sub(HUNK_LINES) as u64 + n(side, "lines_more");
    if hidden > 0 {
        out.push_str(&tr!(
            es: "         | … y {hidden} líneas más\n",
            en: "         | … and {hidden} more lines\n"
        ));
    }
    out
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
            tr!(
                es: "tus líneas {} chocan con las del tronco ({}){extra}",
                en: "your lines {} clash with the trunk's ({}){extra}",
                span_text(&h["mine"]),
                span_text(&h["theirs"])
            )
        } else if !keys.is_empty() {
            tr!(
                es: "{} {} cambió distinto en los dos lados",
                en: "{} {} changed differently on each side",
                if keys.len() == 1 {
                    msg!(es: "la clave", en: "key").get()
                } else {
                    msg!(es: "las claves", en: "keys").get()
                },
                keys.join(", ")
            )
        } else if let Some(note) = c["note"].as_str() {
            note.to_string()
        } else {
            conflict_meaning(s(c, "kind")).to_string()
        };
        let change = &c["theirs_change"];
        let by = if change.is_object() && change["in_batch"] == true {
            tr!(
                es: ", cambiado por la carpeta {} «{}» (agente {}), que entra en el mismo lote",
                en: ", changed by folder {} “{}” (agent {}), which lands in the same batch",
                s(change, "folder"),
                s(change, "motive"),
                s(change, "agent")
            )
        } else if change.is_object() {
            tr!(
                es: ", cambiado en @{} «{}» (agente {})",
                en: ", changed in @{} “{}” (agent {})",
                n(change, "tx"),
                short(s(change, "motive").lines().next().unwrap_or(""), 70),
                s(change, "agent")
            )
        } else {
            String::new()
        };
        let by = match change["note"].as_str() {
            Some(note) if !note.is_empty() => {
                tr!(es: "{by}; nota del autor: «{}»", en: "{by}; author's note: “{}”", short(note, 100))
            }
            _ => by,
        };
        let fallback = c["fallback"]
            .as_str()
            .map(|f| {
                tr!(
                    es: " [la regla {rule} no pudo aplicarse; se probó por {f}]",
                    en: " [rule {rule} could not be applied; tried by {f}]"
                )
            })
            .unwrap_or_default();
        let marks = match s(c, "marks") {
            "marked" => msg!(es: " (marcado en el archivo)", en: " (marked in the file)").get(),
            "edited" => {
                msg!(es: " (ya editado, sin marcas)", en: " (already edited, no marks)").get()
            }
            _ => "",
        };
        out.push_str(&format!(
            "  {}  [{}]{marks}  {what}{by}{fallback}\n",
            s(c, "path"),
            rule_label(rule)
        ));
        for h in hunks.iter().take(HUNK_SHOWN) {
            out.push_str(&side_lines(
                msg!(es: "tuyo:    ", en: "mine:    ").get(),
                &h["mine"],
            ));
            out.push_str(&side_lines(
                msg!(es: "tronco:  ", en: "trunk:   ").get(),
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
        out.push_str(&tr!(
            es: "Unidos de verdad (tú y el tronco tocaron el mismo archivo): {}.\n",
            en: "Truly merged (you and the trunk touched the same file): {}.\n",
            shown_list(&joined)
        ));
    }
    for rn in r["renumbered"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "Renumerado {} → {} (otra migración tomó ese número).\n",
            en: "Renumbered {} → {} (another migration took that number).\n",
            s(rn, "from"),
            s(rn, "to")
        ));
    }
    let regenerated: Vec<&str> = r["regenerated"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !regenerated.is_empty() {
        out.push_str(&tr!(
            es: "Regenerado con el comando del proyecto: {}.\n",
            en: "Regenerated with the project's command: {}.\n",
            regenerated.join(", ")
        ));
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
        out.push_str(&tr!(
            es: "Por regenerar: {} (se regeneró una sola vez para todo el lote, en{last}; tu cambio quedó con la versión del tronco de esos archivos; jig sync trae la regenerada).\n",
            en: "To regenerate: {} (regenerated only once for the whole batch, in{last}; your change kept the trunk's version of those files; jig sync brings the regenerated one).\n",
            pending.join(", ")
        ));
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
}

/// The answer of `jig test`: the verdict with its time, the exact command that ran (so the agent knows
/// what it covers) and the next step (contract F9 §3).
pub fn test_result(t: &TestRun<'_>) -> String {
    let (what, ok_word, bad_word, over_word) = if t.heavy {
        (
            msg!(es: "Las pruebas", en: "The tests").get(),
            msg!(es: "pasaron", en: "passed").get(),
            msg!(es: "fallaron", en: "failed").get(),
            msg!(es: "superaron", en: "exceeded").get(),
        )
    } else {
        (
            msg!(es: "La comprobación ligera", en: "The light check").get(),
            msg!(es: "pasó", en: "passed").get(),
            msg!(es: "falló", en: "failed").get(),
            msg!(es: "superó", en: "exceeded").get(),
        )
    };
    let verdict = if t.exit_code == 0 {
        ok_word.to_string()
    } else if t.timed_out {
        tr!(
            es: "{over_word} el límite de {} s y se detuvo",
            en: "{over_word} the {} s limit and was stopped",
            t.limit_s)
    } else {
        bad_word.to_string()
    };
    let origin = match t.source {
        "check" => {
            msg!(es: "[commands] check de jig.toml", en: "[commands] check of jig.toml").get()
        }
        "agent_test" => {
            msg!(es: "[commands] agent_test de jig.toml", en: "[commands] agent_test of jig.toml")
                .get()
        }
        "test" => msg!(es: "[commands] test de jig.toml", en: "[commands] test of jig.toml").get(),
        _ => msg!(es: "el comando que pasaste", en: "the command you passed").get(),
    };
    let receipt_text = if t.receipt_stored {
        msg!(es: "Comprobante guardado para este contenido exacto.", en: "Receipt saved for this exact content.").get()
    } else {
        msg!(es: "La carpeta cambió durante la corrida o no se pudo guardar el comprobante.", en: "The folder changed during the run or the receipt could not be saved.").get()
    };
    let next = if t.exit_code != 0 {
        msg!(es: "Siguiente paso: arregla lo que dice la salida y repite jig test.", en: "Next step: fix what the output says and run jig test again.").get()
    } else if t.heavy {
        msg!(es: "Siguiente paso: jig land \"por qué\".", en: "Next step: jig land \"why\".").get()
    } else if t.will_verify == Some(true) {
        msg!(es: "Siguiente paso: jig land \"por qué\" (esto cubre solo ese comando; no corriste la batería: el servidor prueba después, según el modo del proyecto).", en: "Next step: jig land \"why\" (this covers only that command; you did not run the full suite: the server tests later, as the project's mode says).").get()
    } else {
        msg!(es: "Siguiente paso: jig land \"por qué\" (esto cubre solo ese comando; no corriste la batería).", en: "Next step: jig land \"why\" (this covers only that command; you did not run the full suite).").get()
    };
    tr!(
        es: "{what} {verdict} (código {}) en {}.\nComando ({origin}): {}\n{receipt_text}\n{next}\n",
        en: "{what} {verdict} (code {}) in {}.\nCommand ({origin}): {}\n{receipt_text}\n{next}\n",
        t.exit_code,
        duration(t.duration_ms),
        short(t.label, COMMAND_SHOWN)
    )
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

/// What to do next about the conflicts listed: the recommended path first, `--theirs` last.
fn resolve_hint(conflicts: &Value) -> String {
    let all: &[Value] = conflicts.as_array().map(Vec::as_slice).unwrap_or(&[]);
    // A conflict about names says in its note what each side keeps; no text of a file is at stake.
    let (names, list): (Vec<&Value>, Vec<&Value>) = all
        .iter()
        .partition(|c| s(c, "note").contains("\njig resolve "));
    let names_advice = msg!(
        es: "Choques de nombres: la nota de cada uno dice qué nombre queda con --theirs (el del tronco) y con --mine (el tuyo). Elige con jig resolve <ruta> --theirs o --mine: una orden cierra todas las rutas de ese choque.\n",
        en: "Name clashes: the note of each one says which name stays with --theirs (the trunk's) and with --mine (yours). Pick with jig resolve <path> --theirs or --mine: one command closes every path of that clash.\n"
    )
    .get();
    if list.is_empty() && !names.is_empty() {
        return names_advice.to_string();
    }
    let first = list
        .first()
        .map(|c| s(c, "path"))
        .unwrap_or(msg!(es: "<ruta>", en: "<path>").get());
    let marks = |c: &Value| s(c, "marks").to_string();
    let any = |m: &str| list.iter().any(|c| marks(c) == m);
    let unknown = list
        .iter()
        .any(|c| c.get("marks").is_none_or(Value::is_null) || marks(c) == "pending");
    let mut out = String::new();
    if any("marked") {
        out.push_str(msg!(
            es: "Camino recomendado: los archivos con marcas ya traen lo del tronco unido; solo los tramos marcados chocan, cada uno con tres partes: <<<<<<< mine (lo tuyo), ||||||| base (como estaba antes) y, tras =======, >>>>>>> theirs (lo del tronco). Deja el texto final sin ninguna línea de marca (<<<<<<<, |||||||, =======, >>>>>>>) y cierra con jig resolve <ruta>.\n",
            en: "Recommended: files with marks already hold the trunk's changes merged in; only the marked stretches clash, each in three parts: <<<<<<< mine (yours), ||||||| base (as it was before) and, after =======, >>>>>>> theirs (the trunk's). Leave the final text with no mark line (<<<<<<<, |||||||, =======, >>>>>>>) and close with jig resolve <path>.\n"
        ).get());
    }
    if any("edited") {
        out.push_str(msg!(
            es: "Los archivos «ya editados» no tienen marcas: si el contenido es el final, jig resolve <ruta> los cierra.\n",
            en: "“Already edited” files have no marks: if the content is final, jig resolve <path> closes them.\n"
        ).get());
    }
    if unknown {
        out.push_str(msg!(
            es: "Camino recomendado: jig sync trae el tronco y deja marcados, en cada archivo de texto, solo los tramos que chocan (lo demás queda unido); edítalos y cierra con jig resolve <ruta>.\n",
            en: "Recommended: jig sync brings the trunk and marks, in each text file, only the stretches that clash (the rest is merged); edit them and close with jig resolve <path>.\n"
        ).get());
    }
    if any("none") {
        out.push_str(msg!(
            es: "Los archivos sin marcas (borrados, binarios, JSON por claves…) se cierran eligiendo una versión: jig resolve <ruta> --mine o --theirs.\n",
            en: "Files with no marks (deletions, binaries, JSON by keys…) are closed by picking a version: jig resolve <path> --mine or --theirs.\n"
        ).get());
    }
    out.push_str(&tr!(
        es: "Último recurso: jig resolve {first} --theirs se queda con el archivo entero del tronco y descarta TODOS tus cambios en él (la salida dice cuántas líneas); --mine conserva el tuyo y descarta lo del tronco.\n",
        en: "Last resort: jig resolve {first} --theirs takes the trunk's whole file and discards ALL your changes in it (the output says how many lines); --mine keeps yours and discards the trunk's.\n"
    ));
    if !names.is_empty() {
        out.push_str(names_advice);
    }
    out
}

/// `jig import`.
pub fn import(r: &Value, dir: &str) -> String {
    let project = s(r, "project");
    let mut out = tr!(
        es: "Proyecto {project} creado desde {dir}: @1 con {}.\n",
        en: "Project {project} created from {dir}: @1 with {}.\n",
        files(n(r, "files"))
    );
    if r.get("template").and_then(Value::as_bool) == Some(true) {
        out.push_str(msg!(es: "Esa carpeta quedó registrada como plantilla para las carpetas nuevas.\n", en: "That folder is now registered as the template for new folders.\n").get());
    }
    out.push_str(&tr!(
        es: "Para trabajar: jig start \"tarea\" --project {project}\n",
        en: "To work: jig start \"task\" --project {project}\n"
    ));
    out
}

/// `jig start`.
pub fn start(r: &Value) -> String {
    let mut out = format!("{}\n", s(r, "path"));
    let base = n(r, "base_tx");
    let tip = n(r, "tip");
    let origin = match s(r, "status") {
        "created" | "reused" => {
            let verb = if s(r, "status") == "created" {
                msg!(es: "creada", en: "created").get()
            } else {
                msg!(es: "lista", en: "ready").get()
            };
            let behind = n(r, "behind");
            if behind == 0 {
                tr!(
                    es: "Carpeta {} {verb}: limpia (sin restos de otro agente) y en la punta del tronco, @{base}.",
                    en: "Folder {} {verb}: clean (no leftovers of another agent) and at the tip of the trunk, @{base}.",
                    s(r, "folder")
                )
            } else {
                tr!(
                    es: "Carpeta {} {verb}: limpia (sin restos de otro agente) en @{base}; el tronco ya está en @{tip} ({} cambiaron mientras tanto): jig sync los trae.",
                    en: "Folder {} {verb}: clean (no leftovers of another agent) at @{base}; the trunk is already at @{tip} ({} changed meanwhile): jig sync brings them.",
                    s(r, "folder"),
                    files(behind)
                )
            }
        }
        _ => {
            let behind = n(r, "behind");
            if behind == 0 {
                tr!(
                    es: "Ya tenías la carpeta {} para esta tarea; está al día con @{tip}.",
                    en: "You already had folder {} for this task; it is up to date with @{tip}.",
                    s(r, "folder")
                )
            } else {
                tr!(
                    es: "Ya tenías la carpeta {} para esta tarea; tu base es @{base} y el tronco está en @{tip} ({} cambiaron).",
                    en: "You already had folder {} for this task; your base is @{base} and the trunk is at @{tip} ({} changed).",
                    s(r, "folder"),
                    files(behind)
                )
            }
        }
    };
    out.push_str(&origin);
    out.push('\n');
    out.push_str(&followed(r));
    for w in r["warnings"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "Aviso: {}.\n",
            en: "Notice: {}.\n",
            s(w, "message")));
        if !s(w, "next").is_empty() {
            out.push_str(&tr!(
                es: "Siguiente paso: {}.\n",
                en: "Next step: {}.\n",
                s(w, "next")));
        }
    }
    out.push_str(&tr!(
        es: "Puesto {}; puertos desde {} (variables en .jig/env).\n",
        en: "Slot {}; ports from {} (variables in .jig/env).\n",
        n(r, "slot"),
        n(r, "port_base")
    ));
    match r.get("clone_mode").and_then(Value::as_str) {
        Some("clone") => out.push_str(msg!(es: "Archivos: reflink (comparten bloques con el almacén; copia instantánea).\n", en: "Files: reflink (they share blocks with the store; instant copy).\n").get()),
        Some("copy") => out.push_str(
            msg!(es: "Archivos: copia normal (este disco no soporta reflink; en Linux conviene btrfs o XFS con reflink, ver docs/LINUX.md).\n", en: "Files: plain copy (this disk does not support reflink; on Linux use btrfs or XFS with reflink, see docs/LINUX.md).\n").get(),
        ),
        Some("mixed") => out.push_str(msg!(es: "Archivos: reflink en parte y copia normal en parte.\n", en: "Files: partly reflink and partly plain copy.\n").get()),
        _ => {}
    }
    let zones = r.get("busy_zones").and_then(Value::as_array);
    if zones.is_some_and(|z| !z.is_empty()) {
        out.push_str(msg!(es: "Otras carpetas con cambios sin entrar:\n", en: "Other folders with changes not landed:\n").get());
        for z in zones.into_iter().flatten() {
            let paths: Vec<&str> = z
                .get("paths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(6)
                .collect();
            let total = n(z, "total");
            let more = if total > paths.len() as u64 {
                tr!(
                    es: " (+{} más)",
                    en: " (+{} more)",
                    total - paths.len() as u64)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {} (\"{}\"): {}{more}\n",
                s(z, "folder"),
                s(z, "task"),
                paths.join(", ")
            ));
        }
    }
    out.push_str(&crate::render_board::occupied(r));
    out.push_str(&crate::approval_cmd::notices(r));
    out.push_str(&crate::dossier_cmd::concerns(r));
    let tests = match (r["agents_test"] == false, r["will_verify"] == false) {
        (true, false) => {
            msg!(es: " Puedes compilar y correr la comprobación o el lint del proyecto, pero no corras pruebas: las corre el servidor antes del release.", en: " You may compile and run the project's check or lint, but do not run tests: the server runs them before the release.").get()
        }
        (true, true) => {
            msg!(es: " Puedes compilar y correr la comprobación o el lint del proyecto, pero no corras pruebas. Este proyecto no tiene pruebas automáticas.", en: " You may compile and run the project's check or lint, but do not run tests. This project has no automatic tests.").get()
        }
        (false, false) => msg!(es: " El servidor verifica después de entrar, según el modo del proyecto.", en: " The server verifies after landing, as the project's mode says.").get(),
        (false, true) => {
            msg!(es: " Este proyecto no tiene pruebas automáticas: nadie prueba el cambio por ti.", en: " This project has no automatic tests: nobody tests the change for you.").get()
        }
    };
    out.push_str(&tr!(
        es: "Siguiente paso posible: editar ahí y entrar con jig land \"por qué\".{tests} jig help da el resto.\n",
        en: "Possible next step: edit there and land with jig land \"why\".{tests} jig help gives the rest.\n"
    ));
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

/// `jig status`.
pub fn status(r: &Value) -> String {
    let task = r.get("task").and_then(Value::as_str);
    let mut out = tr!(
        es: "Carpeta {} ({}), tarea: {}. Base @{}, tronco @{}.\n",
        en: "Folder {} ({}), task: {}. Base @{}, trunk @{}.\n",
        s(r, "folder"),
        s(r, "state"),
        task.map(|t| format!("\"{t}\""))
            .unwrap_or_else(|| msg!(es: "ninguna", en: "none").get().into()),
        n(r, "base_tx"),
        n(r, "tip"),
    );
    let who: Vec<String> = [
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
        out.push_str(&tr!(
            es: "Quién firma tus cambios (declarado, no verificado): {}.\n",
            en: "Who signs your changes (declared, not verified): {}.\n",
            who.join(", ")
        ));
    }
    if let Some(label) = responsible_label(&r["responsible"]) {
        out.push_str(&tr!(
            es: "Responsable del agente: {label}.\n",
            en: "Responsible for the agent: {label}.\n"));
    }
    out.push_str(&followed(r));
    if let Some(warning) = r["follow_warning"].as_str() {
        out.push_str(&tr!(
            es: "Aviso: {warning}.\nSe compara con lo último que llegó a este equipo (@{}).\n",
            en: "Notice: {warning}.\nComparing with the last that reached this machine (@{}).\n",
            n(r, "tip")
        ));
    }
    if r["unanswered_land"] == true {
        out.push_str(msg!(es: "Hay un land sin respuesta: repite jig land (no entra dos veces).\n", en: "There is a land with no answer: run jig land again (it does not land twice).\n").get());
    }
    let draft = &r["draft"];
    if n(draft, "total") == 0 {
        out.push_str(msg!(es: "Borrador vacío: no hay cambios sin entrar.\n", en: "Empty draft: nothing left to land.\n").get());
    } else {
        out.push_str(&tr!(
            es: "Borrador: {}.\n",
            en: "Draft: {}.\n",
            counts(draft)));
        out.push_str(&change_lines(draft, "  "));
    }
    let behind = n(r, "behind_total");
    if behind > 0 {
        out.push_str(&tr!(
            es: "El tronco tiene {} que tu carpeta no tiene todavía.\n",
            en: "The trunk has {} that your folder does not have yet.\n",
            files(behind)
        ));
    }
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        out.push_str(
            msg!(es: "Conflictos con el tronco:\n", en: "Conflicts with the trunk:\n").get(),
        );
        out.push_str(&conflict_lines(conflicts));
        out.push_str(&resolve_hint(conflicts));
    } else if behind > 0 {
        out.push_str(msg!(es: "Ninguno choca con tus cambios; jig sync los trae.\n", en: "None clashes with your changes; jig sync brings them.\n").get());
    }
    for notice in r["notices"].as_array().into_iter().flatten() {
        if let Some(text) = notice.as_str() {
            out.push_str(&tr!(
                es: "Aviso: {text}\n",
                en: "Notice: {text}\n"));
        }
    }
    out.push_str(&crate::render_board::overlaps(r));
    out.push_str(&crate::approval_cmd::notices(r));
    out.push_str(&crate::dossier_cmd::concerns(r));
    let landable = r["disk_full"] != true && conflicts.as_array().is_none_or(Vec::is_empty);
    if n(draft, "total") > 0 && landable {
        out.push_str(msg!(es: "Siguiente paso posible: jig land \"por qué\" entra tu cambio.\n", en: "Possible next step: jig land \"why\" lands your change.\n").get());
    }
    out
}

/// What a copy did by itself before answering.
fn followed(r: &Value) -> String {
    let moved = &r["followed"];
    if n(moved, "files") == 0 {
        return String::new();
    }
    tr!(
        es: "La carpeta se puso al día sola: @{} → @{} ({} del tronco).\n",
        en: "The folder updated itself: @{} → @{} ({} from the trunk).\n",
        n(moved, "from"),
        n(moved, "to"),
        files(n(moved, "files"))
    )
}

/// `jig sync`: the result first, then what came from the trunk, what is yours and what clashes.
pub fn sync(r: &Value) -> String {
    let entered = &r["entered"];
    let total = n(entered, "total");
    let conflicts = &r["conflicts"];
    let clashing = conflicts.as_array().map(Vec::len).unwrap_or(0) as u64;
    let mut out = if clashing > 0 {
        tr!(
            es: "Al día con @{} salvo {} que {} con tus cambios (abajo, «En conflicto»).\n",
            en: "Up to date with @{} except {} that {} with your changes (below, “In conflict”).\n",
            n(r, "tip"),
            files(clashing),
            if clashing == 1 { msg!(es: "choca", en: "clashes").get() } else { msg!(es: "chocan", en: "clash").get() }
        )
    } else if total == 0 {
        tr!(
            es: "Al día con @{}: no había cambios nuevos en el tronco.\n",
            en: "Up to date with @{}: there were no new changes on the trunk.\n",
            n(r, "tip")
        )
    } else {
        tr!(
            es: "Al día con @{} (tu base era @{}).\n",
            en: "Up to date with @{} (your base was @{}).\n",
            n(r, "tip"),
            n(r, "base_tx_before")
        )
    };
    if total > 0 {
        out.push_str(&tr!(
            es: "Llegó del tronco, ya está en tu carpeta ({}):\n{}",
            en: "Came from the trunk, already in your folder ({}):\n{}",
            files(total),
            change_words(entered, "  ", SYNC_SHOWN)
        ));
    }
    out.push_str(&merge_notes(r));
    let draft = n(r, "draft");
    if draft > 0 {
        out.push_str(&tr!(
            es: "Tuyo, sin entrar todavía: {} (jig status los lista).\n",
            en: "Yours, not landed yet: {} (jig status lists them).\n",
            files(draft)
        ));
    }
    if clashing > 0 {
        out.push_str(&tr!(
            es: "En conflicto ({}; el tronco y tú cambiaron lo mismo):\n",
            en: "In conflict ({}; the trunk and you changed the same thing):\n",
            files(clashing)
        ));
        out.push_str(&conflict_lines(conflicts));
        out.push_str(&resolve_hint(conflicts));
    }
    let skipped = r["skipped"].as_array().map(Vec::len).unwrap_or(0);
    if skipped > 0 {
        out.push_str(&tr!(
            es: "{} no se tocaron porque la carpeta cambió o los ignoran las reglas.\n",
            en: "{} not touched because the folder changed or the rules ignore them.\n",
            plural(skipped as u64, msg!(es: "ruta", en: "path").get(), msg!(es: "rutas", en: "paths").get())
        ));
    }
    out.push_str(&crate::render_board::resolver_failure(
        &serde_json::json!({"resolver": r["resolver"]}),
    ));
    out.push_str(&crate::render_board::resolved(r));
    out.push_str(&crate::render_board::overlaps(r));
    for one in r["came_back"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "Habías borrado {} y el tronco lo tiene ahora como {}: ha vuelto. Bórralo otra vez si aún no lo quieres.\n",
            en: "You had deleted {} and the trunk now has it as {}: it is back. Delete it again if you still do not want it.\n",
            s(one, "deleted"),
            s(one, "path")
        ));
    }
    let ignored: Vec<&str> = r["ignored_tracked"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !ignored.is_empty() {
        out.push_str(&tr!(
            es: "Llegaron del tronco archivos que las reglas de tu borrador ignoran: {}. Quedan versionados, como en Git: sus cambios entran con jig land; si no los quieres, bórralos.\n",
            en: "Files came from the trunk that the rules of your draft ignore: {}. They stay versioned, as in Git: their changes go in with jig land; if you do not want them, delete them.\n",
            ignored.join(", ")
        ));
    }
    out
}

/// How many incoming paths `jig sync` lists.
const SYNC_SHOWN: usize = 8;
/// How many other changes of a batch a `land` names.
const OTHERS_SHOWN: usize = 5;

/// `nuevo a.rs`, `modificado b.rs`, `borrado c.rs` lines for a change summary, capped.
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
    let mut out = tr!(
        es: "Entró en un lote de {size} cambios (tú, el {} de {size}).\n",
        en: "Landed in a batch of {size} changes (yours was {} of {size}).\n",
        n(batch, "position")
    );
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
        out.push_str(&tr!(
            es: "Con: {}",
            en: "With: {}",
            with[..with.len().min(OTHERS_SHOWN)].join(", ")
        ));
        if with.len() > OTHERS_SHOWN {
            out.push_str(&tr!(
                es: " … y {} más: jig log",
                en: " … and {} more: jig log",
                with.len() - OTHERS_SHOWN));
        }
        out.push_str(".\n");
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
            what.push(tr!(
                es: "los archivos {}",
                en: "the files {}",
                paths.join(", ")));
        }
        if !zones.is_empty() {
            what.push(tr!(
                es: "la zona {}",
                en: "the zone {}",
                zones.join(", ")));
        }
        out.push_str(&tr!(
            es: "Ojo: @{} «{}» (agente {}) tocó también {}; se unió sin choque.\n",
            en: "Note: @{} “{}” (agent {}) also touched {}; merged without a clash.\n",
            n(o, "tx"),
            short(s(o, "motive").lines().next().unwrap_or(""), 70),
            s(o, "agent"),
            what.join(msg!(es: " y ", en: " and ").get())
        ));
    }
    if batch["culprit_search"] == true {
        out.push_str(&tr!(
            es: "Para entrar hubo que buscar un culpable: {} corridas de check en el lote.\n",
            en: "To land, a culprit had to be searched for: {} check runs in the batch.\n",
            n(batch, "checks")
        ));
    }
    out
}

/// What an answer says when its change entered without `[commands] check`; empty when it ran, when
/// nothing entered and for a reason this client does not know.
pub(crate) fn unchecked_line(r: &Value) -> String {
    if r["checked"] != false {
        return String::new();
    }
    let why = match r["check_skipped"].as_str() {
        Some("host_only") => msg!(es: "este servidor no ejecuta pruebas; las corre un runner", en: "this server does not run tests; a runner runs them").get(),
        Some("server_exec_off") => msg!(es: "este proyecto no puede ejecutar órdenes en el servidor", en: "this project cannot run commands on the server").get(),
        // Most projects without a check never will have one: a hint, not a warning.
        Some("no_check_declared") => return msg!(es: "(sin check declarado)\n", en: "(no check declared)\n").get().to_string(),
        _ => return String::new(),
    };
    tr!(
        es: "Entró @{} sin probar: {why}.\n",
        en: "Landed @{} untested: {why}.\n",
        n(r, "tx"))
}

/// A successful `jig land`: «Entró @N» is the first line.
pub fn land(r: &Value) -> String {
    if r.get("pending").and_then(Value::as_bool) == Some(true) {
        return crate::approval_cmd::render_pending(r);
    }
    if r.get("landed").and_then(Value::as_bool) != Some(true) {
        let mut out = if r.get("already_in_trunk").and_then(Value::as_bool) == Some(true) {
            tr!(
                es: "Ya estaba en el tronco: @{} contiene lo que tenías sin entrar.\n",
                en: "Already on the trunk: @{} contains what you had not landed.\n",
                n(r, "tx")
            )
        } else {
            let moved = if r["base_moved"] == true {
                tr!(
                    es: " Tu base pasó de @{} a @{}.",
                    en: " Your base went from @{} to @{}.",
                    n(r, "base_tx_before"),
                    n(r, "base_tx")
                )
            } else {
                String::new()
            };
            tr!(
                es: "Nada que entrar: tu carpeta no tiene cambios propios respecto a tu base (el tronco está en @{}).{moved} No se registró ningún cambio.\n",
                en: "Nothing to land: your folder has no changes of its own against your base (the trunk is at @{}).{moved} No change was recorded.\n",
                n(r, "tip")
            )
        };
        let total = n(&r["entered"], "total");
        if total > 0 {
            out.push_str(&tr!(
                es: "Se puso al día: {} del tronco entraron a tu carpeta.\n",
                en: "Brought up to date: {} from the trunk went into your folder.\n",
                files(total)
            ));
        }
        return out;
    }
    let tx = n(r, "tx");
    let changes = &r["changes"];
    let entered = n(&r["entered"], "total");
    let mut out = tr!(
        es: "Entró @{tx} ({}: {}).\n",
        en: "Landed @{tx} ({}: {}).\n",
        files(n(changes, "total")),
        counts(changes)
    );
    for text in r["notices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        out.push_str(&tr!(
            es: "Aviso: {text}\n",
            en: "Notice: {text}\n"));
    }
    let notes_file = &r["notes_file"];
    if notes_file.is_object() {
        out.push_str(&tr!(
            es: "Tu archivo de notas {} no entró en el cambio{} (la próxima vez: --notes - con la nota por la entrada estándar).\n",
            en: "Your notes file {} did not go into the change{} (next time: --notes - with the note on standard input).\n",
            s(notes_file, "path"),
            if notes_file["removed"] == true {
                msg!(es: " y se borró de la carpeta", en: " and was deleted from the folder").get()
            } else {
                ""
            }
        ));
    }
    let check = &r["check"];
    if check.is_object() {
        out.push_str(&tr!(
            es: "check: pasó «{}» en {} ([commands] check de jig.toml; lo corrió el servidor sobre el tronco más tu cambio{}).\n",
            en: "check: passed “{}” in {} ([commands] check of jig.toml; the server ran it on the trunk plus your change{}).\n",
            short(s(check, "command"), COMMAND_SHOWN),
            duration(n(check, "duration_ms")),
            if n(&r["batch"], "size") > 1 {
                msg!(es: " y los demás del lote", en: " and the others of the batch").get()
            } else {
                ""
            }
        ));
    } else if r.get("checked").and_then(Value::as_bool) == Some(true) {
        out.push_str(msg!(es: "check: pasó (lo corrió el servidor sobre el tronco más tu cambio).\n", en: "check: passed (the server ran it on the trunk plus your change).\n").get());
    }
    out.push_str(&unchecked_line(r));
    if entered > 0 {
        out.push_str(&tr!(
            es: "{} cambiaron en el tronco desde tu base; ninguno choca con los tuyos.\n",
            en: "{} changed on the trunk since your base; none clashes with yours.\n",
            files(entered)
        ));
    }
    out.push_str(&merge_notes(r));
    out.push_str(&crate::render_board::resolved(r));
    out.push_str(&batch_notes(r));
    if n(r, "replans") > 0 {
        out.push_str(&tr!(
            es: "El tronco avanzó {} durante la entrada; se volvió a unir sin choques.\n",
            en: "The trunk moved {} while landing; merged again without clashes.\n",
            plural(n(r, "replans"), msg!(es: "vez", en: "time").get(), msg!(es: "veces", en: "times").get())
        ));
    }
    out
}

/// The last line of `land`: what to do next, said once and kept at the very end of the answer so the
/// trunk's health does not bury it (contract F9 §1).
pub fn land_next(r: &Value) -> String {
    if r.get("landed").and_then(Value::as_bool) != Some(true) {
        return String::new();
    }
    format!(
        "{}\n",
        r.get("next_step").and_then(Value::as_str).unwrap_or(
            msg!(es: "¿Terminaste la tarea? Ejecuta jig release (jig land no libera tu carpeta). ¿Sigues? Sigue editando y entra con jig land.", en: "Done with the task? Run jig release (jig land does not release your folder). Still going? Keep editing and land with jig land.").get()
        )
    )
}

/// Where the server writes what went wrong.
const SERVER_LOG: jig_types::lang::Text = msg!(
    es: "jigd.out y jigd.err en el hogar de jig, ~/.jig salvo otro, en la máquina del servidor",
    en: "jigd.out and jigd.err in the jig home, ~/.jig unless another, on the server's machine"
);

/// What the client prints for a failed request, and the exit code it maps to.
pub fn error(e: &Value) -> (String, u8) {
    let code = s(e, "code");
    let message = s(e, "message");
    let details = &e["details"];
    match (code, s(details, "reason")) {
        ("Conflict", "graft_conflict") => {
            let mut out = tr!(
                es: "Injerto con choques: {} .. {} no entró limpio en {}.\n",
                en: "Graft with clashes: {} .. {} did not apply cleanly to {}.\n",
                s(details, "from"),
                s(details, "to"),
                s(details, "folder")
            );
            for c in details["conflicts"].as_array().into_iter().flatten() {
                out.push_str(&tr!(es: "  {} (tramos marcados)\n", en: "  {} (marked stretches)\n", s(c, "path")));
            }
            if let Some(rest) = details["remaining"].as_str() {
                out.push_str(
                    &tr!(es: "Falta por injertar: {rest}.\n", en: "Still to graft: {rest}.\n"),
                );
            }
            out.push_str(
                &tr!(es: "Siguiente paso: {}\n", en: "Next step: {}\n", s(details, "next")),
            );
            (out, 3)
        }
        ("Conflict", "merge") if details["reverts"].is_u64() => {
            let of = n(details, "reverts");
            let mut out = tr!(
                es: "No se revirtió @{of}: choca con lo que entró después (tronco @{}).\n",
                en: "@{of} was not reverted: it clashes with what landed afterwards (trunk @{}).\n",
                n(details, "tip")
            );
            out.push_str(&conflict_lines(&details["conflicts"]));
            out.push_str(&tr!(
                es: "Arréglalo a mano: jig start \"arreglar @{of}\", edita y jig land \"por qué\" --fixes @{of}.\n",
                en: "Fix it by hand: jig start \"fix @{of}\", edit and jig land \"why\" --fixes @{of}.\n"
            ));
            (out, 3)
        }
        ("Conflict", _) if !details["conflicts"].is_array() => (
            tr!(es: "Conflicto: {message}\n", en: "Conflict: {message}\n"),
            3,
        ),
        ("Conflict", _) => {
            let conflicts = &details["conflicts"];
            let count = conflicts.as_array().map(Vec::len).unwrap_or(0) as u64;
            let mut out = tr!(
                es: "No entró: {} chocan con el tronco (@{}).\n",
                en: "Not landed: {} clash with the trunk (@{}).\n",
                files(count),
                n(details, "tip")
            );
            out.push_str(&conflict_lines(conflicts));
            // What the server added to the message under its first line, such as a rule to declare.
            if let Some((_, more)) = message.split_once('\n') {
                out.push_str(more);
                out.push('\n');
            }
            out.push_str(&crate::render_board::resolver_failure(details));
            out.push_str(msg!(es: "El tronco no cambió; tu carpeta conserva tus versiones.\n", en: "The trunk did not change; your folder keeps your versions.\n").get());
            out.push_str(&resolve_hint(conflicts));
            (out, 3)
        }
        ("CheckFailed", "regenerate_failed") => {
            let mut out = tr!(
                es: "No entró: {message} ({}); no se pudo regenerar {}. El tronco no cambió.\n",
                en: "Not landed: {message} ({}); could not regenerate {}. The trunk did not change.\n",
                s(details, "command"),
                details["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let output = s(details, "output").trim_end();
            if !output.is_empty() {
                out.push_str(msg!(es: "Salida:\n", en: "Output:\n").get());
                out.push_str(output);
                out.push('\n');
            }
            out.push_str(msg!(es: "Tu carpeta contiene el tronco más tu cambio.\n", en: "Your folder holds the trunk plus your change.\n").get());
            (out, 4)
        }
        ("CheckFailed", "not_verified") => (
            tr!(
                es: "No se exportó: {message}.\nNo es un error tuyo si el cambio roto es de otro: el servidor prueba el tronco y jig verify dice quién es el responsable.\n",
                en: "Not exported: {message}.\nIt is not your error if the broken change is somebody else\'s: the server tests the trunk and jig verify says who is responsible.\n"
            ),
            4,
        ),
        ("InvalidArgument", "verify_unavailable") => (
            tr!(
                es: "No se puede verificar: {message}. jig export --green <carpeta> exporta el último @verde sin verificar de nuevo.\n",
                en: "Cannot verify: {message}. jig export --green <folder> exports the last green @N without verifying again.\n"
            ),
            2,
        ),
        ("CheckFailed", "reverted_content_needs_test") => {
            let mut out = tr!(es: "No entró: {message}. El tronco no cambió.\n", en: "Not landed: {message}. The trunk did not change.\n");
            let tests: Vec<&str> = details["tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !tests.is_empty() {
                out.push_str(&tr!(es: "Pruebas que fallaron: {}.\n", en: "Failed tests: {}.\n", tests.join(", ")));
            }
            let summary = s(details, "summary");
            if !summary.is_empty() {
                out.push_str(&tr!(es: "Resumen: {summary}\n", en: "Summary: {summary}\n"));
            }
            let ran = match s(details, "ran") {
                "rerun" => msg!(es: "solo las pruebas por las que se revirtió", en: "only the tests it was reverted for").get(),
                "affected" => msg!(es: "las pruebas que afecta el cambio", en: "the tests the change affects").get(),
                _ => msg!(es: "la batería completa", en: "the full suite").get(),
            };
            out.push_str(&tr!(
                es: "Corrió {ran}: {} (código {}).\n",
                en: "Ran {ran}: {} (code {}).\n",
                s(details, "command"),
                details["exit_code"]
            ));
            let tail = s(details, "output_tail").trim_end();
            if !tail.is_empty() {
                out.push_str(msg!(es: "Salida (desde la primera línea de fallo):\n", en: "Output (from the first failing line):\n").get());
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
            out.push_str(&tr!(
                es: "Siguiente paso: arregla el contenido para que esas pruebas pasen y repite jig land{}. Tu carpeta contiene el tronco más tu cambio.\n",
                en: "Next step: fix the content so those tests pass and run jig land again{}. Your folder holds the trunk plus your change.\n",
                if by.is_empty() {
                    String::new()
                } else {
                    tr!(es: " (el informe de la reversión: {})", en: " (the revert report: {})", by.join(", "))
                }
            ));
            (out, 4)
        }
        ("CheckFailed", reason) => {
            let mut out = if reason == "zone_failed" || details["timed_out"].as_bool() == Some(true)
            {
                tr!(
                    es: "No entró: {message} ({}). El tronco no cambió.\n",
                    en: "Not landed: {message} ({}). The trunk did not change.\n",
                    s(details, "command")
                )
            } else {
                tr!(
                    es: "No entró: el comando check falló con código {} ({}). El tronco no cambió.\n",
                    en: "Not landed: the check command failed with code {} ({}). The trunk did not change.\n",
                    details["exit_code"],
                    s(details, "command")
                )
            };
            let output = s(details, "output").trim_end();
            if !output.is_empty() {
                out.push_str(msg!(es: "Salida:\n", en: "Output:\n").get());
                out.push_str(output);
                out.push('\n');
            }
            if n(&details["batch"], "size") > 1 {
                out.push_str(&tr!(
                    es: "Tu cambio iba en un lote de {} y es el que rompe: los demás entraron.\n",
                    en: "Your change was in a batch of {} and it is the one that breaks: the others landed.\n",
                    n(&details["batch"], "size")
                ));
            }
            out.push_str(msg!(es: "Tu carpeta contiene el tronco más tu cambio.\n", en: "Your folder holds the trunk plus your change.\n").get());
            (out, 4)
        }
        // What `[scan]` refused is said by the server: field or path, line and class, never the value.
        ("BlockedPath", "scan") => {
            let texts = (details["findings"].as_array().into_iter().flatten())
                .any(|f| f["field"].is_string());
            let next = if texts {
                msg!(es: "Siguiente paso: quítalo del motivo, la tarea o las notas y repite ([[scan.allow]] solo vale para archivos).\n", en: "Next step: take it out of the reason, the task or the notes and run it again ([[scan.allow]] only applies to files).\n").get()
            } else {
                ""
            };
            (format!("{message}\n{next}"), 1)
        }
        // The server names the paths and how to let them in: said as it is, whatever its wording.
        ("BlockedPath", _) => (format!("{message}\n"), 1),
        ("InvalidArgument", _) => (
            tr!(es: "Argumento inválido: {message}\n", en: "Invalid argument: {message}\n"),
            2,
        ),
        ("Busy" | "TooBusy" | "Unavailable", _) => (
            tr!(es: "Ocupado: {message}. Se puede reintentar.\n", en: "Busy: {message}. It can be retried.\n"),
            5,
        ),
        ("NotFound", _) => {
            let next = match s(details, "next") {
                "" => {
                    msg!(
                        es: "comprueba el nombre: jig status (tu carpeta), jig photos (sus fotos), jig log (los cambios), jig tree (los archivos)",
                        en: "check the name: jig status (your folder), jig photos (its snapshots), jig log (the changes), jig tree (the files)"
                    )
                    .get()
                }
                next => next,
            };
            (
                tr!(es: "No existe: {message}\nSiguiente paso: {next}.\n", en: "Not found: {message}\nNext step: {next}.\n"),
                1,
            )
        }
        ("Unsupported", _) => (
            tr!(es: "No se puede: {message}\n", en: "Not possible: {message}\n"),
            8,
        ),
        ("Forbidden", "untrusted_commands") => (format!("jig: {message}\n"), crate::EXIT_UNTRUSTED),
        ("Forbidden", _) => {
            let mut out = tr!(es: "Sin permiso: {message}\n", en: "Not allowed: {message}\n");
            let (needed, next) = (s(details, "needed"), s(details, "next"));
            if !needed.is_empty() {
                out.push_str(&tr!(es: "Permiso que falta: {needed}.\n", en: "Missing permission: {needed}.\n"));
            }
            if !next.is_empty() {
                out.push_str(&tr!(es: "Siguiente paso: {next}\n", en: "Next step: {next}\n"));
            }
            (out, 10)
        }
        ("Closed", _) => (
            tr!(
                es: "Tronco cerrado: {message}\nSiguiente paso: las lecturas siguen; para seguir trabajando crea otro tronco desde su punta (jig trunk create).\n",
                en: "Trunk closed: {message}\nNext step: reads still work; to go on working create another trunk from its tip (jig trunk create).\n"
            ),
            11,
        ),
        ("TrunkLimit", _) => (
            tr!(
                es: "Demasiados troncos: {message}\nSiguiente paso: cierra uno que ya no uses (jig trunk close <nombre>).\n",
                en: "Too many trunks: {message}\nNext step: close one you no longer use (jig trunk close <name>).\n"
            ),
            12,
        ),
        ("QuotaExceeded", _) => (
            tr!(es: "Sin espacio: {message}\n", en: "No space: {message}\n"),
            13,
        ),
        ("Clobber", _) => (
            tr!(es: "No entró: {message}\n", en: "Not landed: {message}\n"),
            15,
        ),
        ("Unlanded", _) => (format!("jig: {message}\n"), 16),
        ("Gone", _) => (
            tr!(
                es: "Ya no está: {message}\nSiguiente paso: vuelve a leer el estado actual y sigue desde el cursor que el error indica (jig events --json sin --after da el cursor de ahora).\n",
                en: "Gone: {message}\nNext step: read the current state again and go on from the cursor the error gives (jig events --json without --after gives the cursor of now).\n"
            ),
            9,
        ),
        ("Io", "offline") => (
            tr!(es: "Sin conexión: {message}\n", en: "No connection: {message}\n"),
            1,
        ),
        ("Io", "disk_full") => (
            tr!(es: "Sin espacio: {message}\n", en: "No space: {message}\n"),
            13,
        ),
        ("Io", _) => (
            tr!(
                es: "Error: {message}\nSiguiente paso: repite el comando; si sigue, jig health y mira el log del servidor ({log}).\n",
                en: "Error: {message}\nNext step: run the command again; if it persists, jig health and look at the server log ({log}).\n",
                log = SERVER_LOG.get()
            ),
            1,
        ),
        ("Internal", _) => (
            tr!(
                es: "Error: {message}\nSiguiente paso: repite el comando una vez; si sigue, es un fallo de jig: jig health, el log del servidor ({log}) y avisa a quien lo administra.\n",
                en: "Error: {message}\nNext step: run the command once more; if it persists, it is a bug in jig: jig health, the server log ({log}) and tell whoever runs it.\n",
                log = SERVER_LOG.get()
            ),
            1,
        ),
        ("Corrupt", _) => (
            tr!(
                es: "Error: {message}\nSiguiente paso: no borres nada; jig health, el log del servidor ({log}) y avisa a quien lo administra (puede hacer falta un respaldo: jig backup --list).\n",
                en: "Error: {message}\nNext step: delete nothing; jig health, the server log ({log}) and tell whoever runs it (a backup may be needed: jig backup --list).\n",
                log = SERVER_LOG.get()
            ),
            1,
        ),
        _ => (format!("Error {code}: {message}\n"), 1),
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
                es: "tu borrador contra su base @{}",
                en: "your draft against its base @{}",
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
                es: "@{}..@{} (diferencia neta entre los dos árboles)",
                en: "@{}..@{} (net difference between the two trees)",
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
        return tr!(
            es: "Diff de {what}{only}: sin cambios.\n",
            en: "Diff of {what}{only}: no changes.\n");
    }
    let stat = r["stat_only"] == true;
    let mut out = String::new();
    if first {
        out.push_str(&tr!(
            es: "Diff de {what}{only}: {}.\n",
            en: "Diff of {what}{only}: {}.\n",
            files(matching)));
        if r.get("added").is_some() && (stat || n(r, "hidden") > 0) {
            out.push_str(&tr!(
                es: "Total: +{} -{} líneas.\n",
                en: "Total: +{} -{} lines.\n",
                n(r, "added"),
                n(r, "removed")
            ));
        }
    }
    let rows = r["files"].as_array().into_iter().flatten();
    if stat {
        for f in rows {
            out.push_str(&diff_row(f));
        }
        out.push_str(&tr!(
            es: "Solo el resumen: para el texto, {cmd}{} (el tope es de {} KB) o {cmd} --all (todo, por partes).\n",
            en: "Only the summary: for the text, {cmd}{} (the cap is {} KB) or {cmd} --all (everything, in parts).\n",
            if only.is_empty() { msg!(es: " <ruta>", en: " <path>").get() } else { "" },
            n(r, "cap_bytes") / 1000
        ));
        return out;
    }
    let mut cut = Vec::new();
    for f in rows {
        match f["diff"].as_str() {
            Some(d) => {
                if s(f, "op") == "rename" {
                    out.push_str(&tr!(
                        es: "renombrado {}",
                        en: "renamed {}",
                        diff_name(f)));
                } else {
                    out.push_str(&format!("diff {}", s(f, "path")));
                }
                if let Some(c) = diff_counts(f)
                    .filter(|_| s(f, "op") != "rename" || n(f, "added") + n(f, "removed") > 0)
                {
                    out.push_str(&format!(" ({c})"));
                }
                out.push('\n');
                out.push_str(d);
            }
            None if f.get("note").is_some() => {
                out.push_str(&format!("diff {} ({})\n", diff_name(f), s(f, "note")));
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
        out.push_str(&tr!(
            es: "Sin texto por el tope de {} KB ({}), con sus líneas:\n",
            en: "Without text because of the {} KB cap ({}), with their lines:\n",
            n(r, "cap_bytes") / 1000,
            files(cut.len() as u64)
        ));
        for f in &cut {
            out.push_str(&diff_row(f));
        }
        out.push_str(&tr!(
            es: "… recortado: faltan {} por el tope de {} KB. Pide todo el texto con {cmd} --all (por partes), un archivo con {cmd} <ruta>, o solo el resumen con {cmd} --stat.\n",
            en: "… cut: {} missing because of the {} KB cap. Ask for the whole text with {cmd} --all (in parts), one file with {cmd} <path>, or only the summary with {cmd} --stat.\n",
            files(cut.len() as u64),
            n(r, "cap_bytes") / 1000,
        ));
    }
    if r["rename_limited"] == true && r["next"].is_null() {
        out.push_str(msg!(es: "Aviso: la búsqueda de renombres llegó a su límite de trabajo; algunos pueden salir como borrado y archivo nuevo.\n", en: "Notice: the rename search reached its work limit; some may show as a deletion and a new file.\n").get());
    }
    out
}

/// The open conflict about the names of `path`, among those `status` lists.
pub fn name_clash(conflicts: &Value, path: &str) -> Option<Value> {
    conflicts
        .as_array()?
        .iter()
        .find(|c| s(c, "path") == path && s(c, "note").contains("\njig resolve "))
        .cloned()
}

/// What `resolve` did about names: what had happened, the choice made and what follows from it.
fn names_done(clash: &Value, path: &str, take: &str) -> String {
    let (happened, choices) = s(clash, "note").split_once('\n').unwrap_or_default();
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
            es: "{path} se quitó de tu carpeta y quedó el nombre del tronco. Si habías cambiado su contenido, esos cambios no entran.",
            en: "{path} was removed from your folder and the trunk's name stayed. If you had changed its content, those changes do not land."
        ),
        ("modify_modify", _, false) => tr!(
            es: "Queda tu nombre, {path}; jig land borrará del tronco el otro.",
            en: "Your name, {path}, stays; jig land will remove the other one from the trunk."
        ),
        ("delete_modify", _, true) => tr!(
            es: "Tu borrado de {path} no se aplica: el archivo queda con el nombre del tronco.",
            en: "Your removal of {path} is not applied: the file stays under the trunk's name."
        ),
        ("delete_modify", _, false) => tr!(
            es: "El archivo queda borrado: jig land lo quitará del tronco.",
            en: "The file stays removed: jig land will remove it from the trunk."
        ),
        ("modify_delete", true, true) => tr!(
            es: "{path} se movió a la carpeta nueva, junto con lo que el tronco movió.",
            en: "{path} was moved to the new folder, along with what the trunk moved."
        ),
        ("modify_delete", true, false) => tr!(
            es: "{path} se queda donde está; lo que el tronco movió ya está en la carpeta nueva de tu copia.",
            en: "{path} stays where it is; what the trunk moved is now in the new folder of your copy."
        ),
        ("modify_delete", false, true) => tr!(
            es: "{path} se borró de tu carpeta. Si habías cambiado su contenido, esos cambios se descartaron.",
            en: "{path} was removed from your folder. If you had changed its content, those changes were discarded."
        ),
        ("modify_delete", false, false) => tr!(
            es: "{path} queda; jig land lo añadirá al tronco.",
            en: "{path} stays; jig land will add it to the trunk."
        ),
        ("add_add", _, true) => tr!(
            es: "En {path} quedó el archivo del tronco.",
            en: "{path} now holds the trunk's file."
        ),
        ("add_add", _, false) => tr!(
            es: "En {path} queda tu archivo.",
            en: "{path} keeps your file."
        ),
        _ => String::new(),
    };
    tr!(
        es: "{happened}\nElegido --{take}: {chosen}. {then}\n",
        en: "{happened}\nPicked --{take}: {chosen}. {then}\n"
    )
}

/// `jig resolve`; `named` is the conflict about names it closed, if it was one.
pub fn resolve(r: &Value, named: Option<&Value>) -> String {
    let side = match s(r, "take") {
        "mine" => msg!(es: "tu versión", en: "your version").get(),
        "edited" => msg!(es: "tu edición", en: "your edit").get(),
        _ => msg!(es: "la versión del tronco", en: "the trunk's version").get(),
    };
    let mut out = tr!(
        es: "Resuelto {} con {side}.\n",
        en: "Resolved {} with {side}.\n",
        s(r, "path"));
    let lost = &r["discarded"];
    // About names there are no lines to count: what was done is said instead.
    if let Some(clash) = named {
        out.push_str(&names_done(clash, s(r, "path"), s(r, "take")));
    } else if lost.is_object() {
        let (whose, what) = if s(lost, "side") == "mine" {
            (
                msg!(es: "tus", en: "your").get(),
                msg!(es: "Tus cambios en ese archivo se perdieron: si necesitabas algo de ellos, reaplícalo a mano", en: "Your changes in that file were lost: if you needed any of them, reapply it by hand").get(),
            )
        } else {
            (
                msg!(es: "del tronco", en: "the trunk's").get(),
                msg!(es: "Lo que el tronco cambió en ese archivo no está en tu versión", en: "What the trunk changed in that file is not in your version").get(),
            )
        };
        if lost["hunks"].is_null() {
            out.push_str(&tr!(
                es: "Se descartó la versión {whose} del archivo (no es texto: no se cuentan líneas).\n",
                en: "Discarded {whose} version of the file (not text: no lines counted).\n"
            ));
        } else {
            out.push_str(&tr!(
                es: "Se descartaron {}: {} (+{} −{} líneas). {what}.\n",
                en: "Discarded {}: {} (+{} −{} lines). {what}.\n",
                plural(n(lost, "hunks"), msg!(es: "tramo", en: "stretch").get(), msg!(es: "tramos", en: "stretches").get()),
                if s(lost, "side") == "mine" {
                    msg!(es: "tu trabajo en este archivo", en: "your work in this file").get()
                } else {
                    msg!(es: "el trabajo de otros en este archivo", en: "the work of others in this file").get()
                },
                n(lost, "added"),
                n(lost, "removed")
            ));
        }
    }
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        out.push_str(
            msg!(es: "Quedan conflictos abiertos:\n", en: "Conflicts still open:\n").get(),
        );
        out.push_str(&conflict_lines(conflicts));
    } else {
        out.push_str(
            msg!(es: "No quedan conflictos abiertos.\n", en: "No conflicts left open.\n").get(),
        );
    }
    out
}

/// `jig undo`.
pub fn undo(r: &Value) -> String {
    tr!(
        es: "La carpeta volvió a la foto {} ({} escritos, {} borrados). Antes se guardó la foto {} con el estado anterior.\n",
        en: "The folder went back to snapshot {} ({} written, {} deleted). Snapshot {} with the previous state was saved first.\n",
        n(r, "restored"),
        n(r, "written"),
        n(r, "deleted"),
        n(r, "safety_photo")
    )
}

/// `jig discard`.
pub fn discard(r: &Value) -> String {
    let total = n(r, "total");
    let mut out = if total == 0 {
        msg!(es: "Nada que descartar: ninguno de esos archivos difiere de tu base.\n", en: "Nothing to discard: none of those files differs from your base.\n").get().to_string()
    } else {
        tr!(
            es: "Devueltos a tu base: {}.\n",
            en: "Put back to your base: {}.\n",
            files(total))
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
        ("ignored", msg!(es: "Ignorados, no se tocan", en: "Ignored, left alone").get()),
        (
            "skipped",
            msg!(es: "No se pudieron cambiar (mira qué hay en esa ruta y repite)", en: "Could not be changed (see what is at that path and repeat)").get(),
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
            out.push_str(&format!("{what}: {}.\n", paths.join(", ")));
        }
    }
    if let Some(undo) = r["undo"].as_str() {
        out.push_str(&tr!(
            es: "Para recuperarlo: {undo}\n",
            en: "To get it back: {undo}\n"));
    }
    out
}

/// `jig release`.
pub fn release(r: &Value) -> String {
    if r.get("already").and_then(Value::as_bool) == Some(true) {
        return tr!(
            es: "La carpeta {} ya no está a tu nombre: no se cambió nada.\n",
            en: "Folder {} is no longer in your name: nothing changed.\n",
            s(r, "folder")
        );
    }
    let pending = n(&r["unlanded"], "total");
    let mut out = tr!(
        es: "Carpeta {} liberada.\n",
        en: "Folder {} released.\n",
        s(r, "folder"));
    if let Some(warning) = r.get("warning").and_then(Value::as_str) {
        out.push_str(&tr!(
            es: "Aviso: {warning}.\n",
            en: "Notice: {warning}.\n"));
    }
    if pending > 0 {
        out.push_str(&tr!(
            es: "Tenía {} sin entrar; quedan guardados en la foto {} (jig undo {} los recupera en una carpeta que tengas).\n",
            en: "It had {} not landed; they are kept in snapshot {} (jig undo {} recovers them in a folder you have).\n",
            files(pending),
            n(r, "photo"),
            n(r, "photo")
        ));
    }
    out
}

/// `jig photos`.
pub fn photos(r: &Value) -> String {
    let mut out = tr!(
        es: "Fotos de {}:\n",
        en: "Snapshots of {}:\n",
        s(r, "folder"));
    for p in r["photos"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  {}  {}  {}  {}\n",
            n(p, "photo"),
            format_time(n(p, "time")),
            s(p, "reason"),
            p.get("files")
                .and_then(Value::as_u64)
                .map(files)
                .unwrap_or_default()
        ));
    }
    out
}

/// `jig log`.
pub fn log(r: &Value) -> String {
    let mut out = tr!(
        es: "Tronco de {} en @{}:\n",
        en: "Trunk of {} at @{}:\n",
        s(r, "project"), n(r, "tip"));
    for t in r["records"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "@{}  {}  {}  {}  ({}){}\n",
            n(t, "tx"),
            format_time(n(t, "time_unix_ms")),
            s(t, "agent"),
            s(t, "motive"),
            files(n(t, "files")),
            t["merged_by"]
                .as_str()
                .map(|by| tr!(
                    es: " [autor declarado: {}; unió: {by}]",
                    en: " [declared author: {}; landed by: {by}]",
                    t["human"].as_str().unwrap_or("-")
                ))
                .unwrap_or_default()
        ));
        let marks = format!(
            "{}{}{}",
            according_to_git(t),
            crate::dossier_cmd::log_marks(t),
            marker_names(t)
        );
        if !marks.is_empty() {
            out.pop();
            out.push_str(&marks);
            out.push('\n');
        }
    }
    out.push_str(msg!(es: "Siguiente paso posible: jig show @N abre la ficha de un cambio; jig why <ruta>[:línea] explica una ruta.\n", en: "Possible next step: jig show @N opens the card of a change; jig why <path>[:line] explains a path.\n").get());
    out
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

/// `jig show`.
pub fn show(r: &Value) -> String {
    let mut out = tr!(
        es: "@{} (padre @{}) · {}\nMotivo: {}\nTarea: {}\nAutor: {}{} · {}\n",
        en: "@{} (parent @{}) · {}\nReason: {}\nTask: {}\nAuthor: {}{} · {}\n",
        n(r, "tx"),
        n(r, "parent"),
        s(&r["kind"], "type"),
        s(r, "motive"),
        s(r, "task"),
        s(r, "agent"),
        r.get("folder")
            .and_then(Value::as_str)
            .map(|f| tr!(
                es: " en {f}",
                en: " in {f}"))
            .unwrap_or_default(),
        format_time(n(r, "time_unix_ms")),
    );
    // Read only because the project is public: the server leaves fields out.
    let public = r["public_view"] == true;
    if let Some(label) = responsible_label(&r["responsible"]) {
        out.push_str(&tr!(
            es: "Responsable del agente: {label}\n",
            en: "Responsible for the agent: {label}\n"));
    } else if public && r["responsible"].is_object() {
        let name = r["responsible"]["display"]
            .as_str()
            .unwrap_or(msg!(es: "«(oculto)»", en: "“(hidden)”").get());
        out.push_str(&tr!(
            es: "Responsable del agente: {name}\n",
            en: "Responsible for the agent: {name}\n"));
    }
    if public {
        out.push_str(msg!(es: "Carpeta y quién lo unió: «(oculto)»\n", en: "Folder and who landed it: “(hidden)”\n").get());
    }
    if let Some(by) = r["merged_by"].as_str() {
        out.push_str(&tr!(
            es: "Autor declarado: {} · lo unió (comprobado por el servidor): {by}\n",
            en: "Declared author: {} · landed by (checked by the server): {by}\n",
            r["human"].as_str().unwrap_or("-")
        ));
    } else if let Some(human) = r["human"].as_str() {
        out.push_str(&tr!(
            es: "Persona (declarada): {human}\n",
            en: "Person (declared): {human}\n"));
    }
    if let Some(commit) = r["git_commit"].as_str() {
        out.push_str(&tr!(
            es: "Confirmación de Git: {commit}\n",
            en: "Git commit: {commit}\n"));
    }
    let said = according_to_git(r);
    if !said.is_empty() {
        out.push_str(&tr!(
            es: "Origen:{said}\n",
            en: "Origin:{said}\n"));
    }
    let names = marker_names(r);
    if !names.is_empty() {
        out.push_str(&tr!(
            es: "Marcadores:{names}\n",
            en: "Markers:{names}\n"));
    }
    out.push_str(&format!("{}:\n", files(n(r, "files"))));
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
            out.push_str(&tr!(
                es: "  no se pudo preguntar: {}\n",
                en: "  could not ask: {}\n",
                crate::term::line(error)
            ));
            continue;
        }
        let there = names(server, "  ");
        out.push_str(match there.is_empty() {
            true => msg!(es: "  ningún proyecto que esta sesión pueda ver\n", en: "  no project this session can see\n").get(),
            false => &there,
        });
    }
    if out.is_empty() {
        out.push_str(msg!(es: "No hay proyectos: jig import <carpeta> --project <nombre>.\n", en: "There are no projects: jig import <folder> --project <name>.\n").get());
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
        out.push_str(&format!("{indent}{}{mark}\n", crate::term::line(name)));
    }
    out
}

/// `jig export`.
pub fn export(r: &Value) -> String {
    tr!(
        es: "Exportado @{} en {} ({}).\n{}",
        en: "Exported @{} to {} ({}).\n{}",
        n(r, "tx"),
        s(r, "dest"),
        files(n(r, "files")),
        export_rules(r)
    )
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
        msg!(es: "Reglas de contenido sin comprobar (--skip-export-scan).\n", en: "Content rules not checked (--skip-export-scan).\n").get().to_string()
    } else if rules["applied"] == true {
        tr!(
            es: "Reglas de contenido aplicadas: {}.\n",
            en: "Content rules applied: {}.\n",
            list("files"))
    } else {
        msg!(es: "Sin archivo de reglas de contenido: no se comprobó.\n", en: "No content rules file: nothing was checked.\n").get().to_string()
    };
    if n(rules, "unread_count") > 0 {
        out.push_str(&tr!(
            es: "Sin leer como texto ({}): {}.\n",
            en: "Not read as text ({}): {}.\n",
            n(rules, "unread_count"),
            list("unread")
        ));
    }
    out
}

/// `jig folders`.
pub fn folders(r: &Value) -> String {
    let mut out = tr!(
        es: "Carpetas de {} (tronco @{}):\n",
        en: "Folders of {} (trunk @{}):\n",
        s(r, "project"),
        n(r, "tip")
    );
    for f in r["folders"].as_array().into_iter().flatten() {
        let task = f
            .get("task")
            .and_then(Value::as_str)
            .map(|t| format!(" \"{t}\""))
            .unwrap_or_default();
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
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        assert!(text.contains("Siguiente paso:"), "{text}");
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
            exit_code: 0,
            timed_out: false,
            limit_s: 600,
            duration_ms: 12_300,
            receipt_stored: true,
        };
        let text = test_result(&run);
        assert!(
            text.starts_with("La comprobación ligera pasó (código 0) en 12,3 s."),
            "{text}"
        );
        assert!(
            text.contains("Comando ([commands] check de jig.toml): cargo check --workspace -j 4\n"),
            "{text}"
        );
        assert!(text.contains("esto cubre solo ese comando"), "{text}");
        let long = "x ".repeat(200);
        let t = test_result(&TestRun {
            label: &long,
            source: "agent_test",
            ..run
        });
        let line = t.lines().find(|l| l.starts_with("Comando")).unwrap();
        assert!(
            line.contains("agent_test") && line.chars().count() < 200 && line.ends_with('…'),
            "{line}"
        );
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

    #[test]
    fn clashes_about_names_are_explained_by_names_and_resolve_says_what_it_did() {
        let named = json!({"path": "b", "marks": "none",
            "note": "a: you renamed it to b and @2 to c.\njig resolve b --theirs keeps c; --mine keeps b"});
        let hint = resolve_hint(&json!([named]));
        assert_eq!(hint.lines().count(), 1, "{hint}");
        let mixed = resolve_hint(&json!([named, {"path": "x.txt", "marks": "none"}]));
        assert!(mixed.contains("jig resolve x.txt --theirs"), "{mixed}");
        assert!(mixed.ends_with(&hint), "{mixed}");
        let conflicts = json!([{"path": "b", "kind": "modify_modify", "note": named["note"]}]);
        let clash = name_clash(&conflicts, "b").unwrap();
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
    fn the_conflict_hint_explains_the_three_parts_and_to_remove_every_mark() {
        let hint = resolve_hint(&serde_json::json!([{"path": "a.txt", "marks": "marked"}]));
        assert!(
            hint.contains("<<<<<<< mine (lo tuyo)")
                && hint.contains("||||||| base (como estaba antes)")
                && hint.contains(">>>>>>> theirs (lo del tronco)")
                && hint.contains("sin ninguna línea de marca")
                && hint.contains("jig resolve <ruta>"),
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
        assert!(text.contains("Pruebas que fallaron: a::b."), "{text}");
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
                "Entró @7 sin probar: este servidor no ejecuta pruebas; las corre un runner.\n"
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
                "Entró @7 sin probar: este proyecto no puede ejecutar órdenes en el servidor.\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_land_without_a_declared_check_only_hints_at_it() {
        let text = land(
            &json!({"landed": true, "tx": 7, "checked": false, "check_skipped": "no_check_declared"}),
        );
        assert!(text.contains("\n(sin check declarado)\n"), "{text}");
        assert!(!text.contains("sin probar"), "{text}");
        let text = land(&json!({"landed": true, "tx": 7, "checked": true}));
        assert!(
            !text.contains("sin check") && !text.contains("sin probar"),
            "{text}"
        );
    }
}
