//! Agent-facing text (Spanish): facts, paths and the possible next step.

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
    plural(count, "archivo", "archivos")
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
        out.push_str(&format!("{indent}… y {} más\n", total - SHOWN as u64));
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
        parts.push(plural(m, "modificado", "modificados"));
    }
    if a > 0 {
        parts.push(plural(a, "nuevo", "nuevos"));
    }
    if d > 0 {
        parts.push(plural(d, "borrado", "borrados"));
    }
    if parts.is_empty() {
        "sin cambios".into()
    } else {
        parts.join(", ")
    }
}

fn conflict_meaning(kind: &str) -> &'static str {
    match kind {
        "modify_modify" => "tú y el tronco modificaron el archivo de forma distinta",
        "modify_delete" => "tú lo modificaste y el tronco lo borró",
        "delete_modify" => "tú lo borraste y el tronco lo modificó",
        "add_add" => "tú y el tronco lo crearon con contenido distinto",
        "file_directory" => "un archivo choca con un directorio del mismo nombre",
        "case_collision" => "dos rutas solo se diferencian en mayúsculas y minúsculas",
        _ => "choca con el tronco",
    }
}

fn rule_label(rule: &str) -> &'static str {
    match rule {
        "lines" => "líneas",
        "keys" => "claves",
        "set-lines" => "conjunto de líneas",
        "union" => "unión de inserciones",
        "regenerate" => "regenerar",
        _ => "archivo",
    }
}

/// `7`, `7-9` or `tras la línea 6` for a span of lines.
fn span_text(span: &Value) -> String {
    let (start, count) = (n(span, "start"), n(span, "count"));
    match count {
        0 => format!("tras la línea {}", start.saturating_sub(1)),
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
        return format!("      {label}| (sin líneas)\n");
    }
    let mut out = String::new();
    for (i, line) in lines.iter().take(HUNK_LINES).enumerate() {
        let tag = if i == 0 { label } else { "         " };
        out.push_str(&format!("      {tag}| {line}\n"));
    }
    let hidden = lines.len().saturating_sub(HUNK_LINES) as u64 + n(side, "lines_more");
    if hidden > 0 {
        out.push_str(&format!("         | … y {hidden} líneas más\n"));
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
                format!(" (y {} tramos más)", more)
            } else {
                String::new()
            };
            format!(
                "tus líneas {} chocan con las del tronco ({}){extra}",
                span_text(&h["mine"]),
                span_text(&h["theirs"])
            )
        } else if !keys.is_empty() {
            format!(
                "{} {} cambió distinto en los dos lados",
                if keys.len() == 1 {
                    "la clave"
                } else {
                    "las claves"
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
            format!(
                ", cambiado por la carpeta {} «{}» (agente {}), que entra en el mismo lote",
                s(change, "folder"),
                s(change, "motive"),
                s(change, "agent")
            )
        } else if change.is_object() {
            format!(
                ", cambiado en @{} «{}» (agente {})",
                n(change, "tx"),
                short(s(change, "motive").lines().next().unwrap_or(""), 70),
                s(change, "agent")
            )
        } else {
            String::new()
        };
        let by = match change["note"].as_str() {
            Some(note) if !note.is_empty() => {
                format!("{by}; nota del autor: «{}»", short(note, 100))
            }
            _ => by,
        };
        let fallback = c["fallback"]
            .as_str()
            .map(|f| format!(" [la regla {rule} no pudo aplicarse; se probó por {f}]"))
            .unwrap_or_default();
        let marks = match s(c, "marks") {
            "marked" => " (marcado en el archivo)",
            "edited" => " (ya editado, sin marcas)",
            _ => "",
        };
        out.push_str(&format!(
            "  {}  [{}]{marks}  {what}{by}{fallback}\n",
            s(c, "path"),
            rule_label(rule)
        ));
        for h in hunks.iter().take(HUNK_SHOWN) {
            out.push_str(&side_lines("tuyo:    ", &h["mine"]));
            out.push_str(&side_lines("tronco:  ", &h["theirs"]));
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
        out.push_str(&format!(
            "Unidos de verdad (tú y el tronco tocaron el mismo archivo): {}.\n",
            shown_list(&joined)
        ));
    }
    for rn in r["renumbered"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "Renumerado {} → {} (otra migración tomó ese número).\n",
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
        out.push_str(&format!(
            "Regenerado con el comando del proyecto: {}.\n",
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
        out.push_str(&format!(
            "Por regenerar: {} (se regeneró una sola vez para todo el lote, en{last}; tu cambio quedó con la versión del tronco de esos archivos; jig sync trae la regenerada).\n",
            pending.join(", ")
        ));
    }
    out
}

fn shown_list(items: &[String]) -> String {
    if items.len() <= SHOWN {
        return items.join(", ");
    }
    format!(
        "{}, … y {} más",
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
        ("Las pruebas", "pasaron", "fallaron", "superaron")
    } else {
        ("La comprobación ligera", "pasó", "falló", "superó")
    };
    let verdict = if t.exit_code == 0 {
        ok_word.to_string()
    } else if t.timed_out {
        format!("{over_word} el límite de {} s y se detuvo", t.limit_s)
    } else {
        bad_word.to_string()
    };
    let origin = match t.source {
        "check" => "[commands] check de jig.toml",
        "agent_test" => "[commands] agent_test de jig.toml",
        "test" => "[commands] test de jig.toml",
        _ => "el comando que pasaste",
    };
    let receipt_text = if t.receipt_stored {
        "Comprobante guardado para este contenido exacto."
    } else {
        "La carpeta cambió durante la corrida o no se pudo guardar el comprobante."
    };
    let next = if t.exit_code != 0 {
        "Siguiente paso: arregla lo que dice la salida y repite jig test."
    } else if t.heavy {
        "Siguiente paso: jig land \"por qué\"."
    } else if t.will_verify == Some(true) {
        "Siguiente paso: jig land \"por qué\" (esto cubre solo ese comando; no corriste la batería: el servidor prueba después, según el modo del proyecto)."
    } else {
        "Siguiente paso: jig land \"por qué\" (esto cubre solo ese comando; no corriste la batería)."
    };
    format!(
        "{what} {verdict} (código {}) en {}.\nComando ({origin}): {}\n{receipt_text}\n{next}\n",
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
        format!("{},{} s", ms / 1000, (ms % 1000) / 100)
    }
}

/// What to do next about the conflicts listed: the recommended path first, `--theirs` last.
fn resolve_hint(conflicts: &Value) -> String {
    let list: &[Value] = conflicts.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let first = list.first().map(|c| s(c, "path")).unwrap_or("<ruta>");
    let marks = |c: &Value| s(c, "marks").to_string();
    let any = |m: &str| list.iter().any(|c| marks(c) == m);
    let unknown = list
        .iter()
        .any(|c| c.get("marks").is_none_or(Value::is_null) || marks(c) == "pending");
    let mut out = String::new();
    if any("marked") {
        out.push_str("Camino recomendado: los archivos con marcas ya traen lo del tronco unido; solo los tramos marcados chocan, cada uno con tres partes: <<<<<<< mine (lo tuyo), ||||||| base (como estaba antes) y, tras =======, >>>>>>> theirs (lo del tronco). Deja el texto final sin ninguna línea de marca (<<<<<<<, |||||||, =======, >>>>>>>) y cierra con jig resolve <ruta>.\n");
    }
    if any("edited") {
        out.push_str("Los archivos «ya editados» no tienen marcas: si el contenido es el final, jig resolve <ruta> los cierra.\n");
    }
    if unknown {
        out.push_str("Camino recomendado: jig sync trae el tronco y deja marcados, en cada archivo de texto, solo los tramos que chocan (lo demás queda unido); edítalos y cierra con jig resolve <ruta>.\n");
    }
    if any("none") {
        out.push_str("Los archivos sin marcas (borrados, binarios, JSON por claves…) se cierran eligiendo una versión: jig resolve <ruta> --mine o --theirs.\n");
    }
    out.push_str(&format!(
        "Último recurso: jig resolve {first} --theirs se queda con el archivo entero del tronco y descarta TODOS tus cambios en él (la salida dice cuántas líneas); --mine conserva el tuyo y descarta lo del tronco.\n"
    ));
    out
}

/// `jig import`.
pub fn import(r: &Value, dir: &str) -> String {
    let project = s(r, "project");
    let mut out = format!(
        "Proyecto {project} creado desde {dir}: @1 con {}.\n",
        files(n(r, "files"))
    );
    if r.get("template").and_then(Value::as_bool) == Some(true) {
        out.push_str("Esa carpeta quedó registrada como plantilla para las carpetas nuevas.\n");
    }
    out.push_str(&format!(
        "Para trabajar: jig start \"tarea\" --project {project}\n"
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
                "creada"
            } else {
                "lista"
            };
            let behind = n(r, "behind");
            if behind == 0 {
                format!(
                    "Carpeta {} {verb}: limpia (sin restos de otro agente) y en la punta del tronco, @{base}.",
                    s(r, "folder")
                )
            } else {
                format!(
                    "Carpeta {} {verb}: limpia (sin restos de otro agente) en @{base}; el tronco ya está en @{tip} ({} cambiaron mientras tanto): jig sync los trae.",
                    s(r, "folder"),
                    files(behind)
                )
            }
        }
        _ => {
            let behind = n(r, "behind");
            if behind == 0 {
                format!(
                    "Ya tenías la carpeta {} para esta tarea; está al día con @{tip}.",
                    s(r, "folder")
                )
            } else {
                format!(
                    "Ya tenías la carpeta {} para esta tarea; tu base es @{base} y el tronco está en @{tip} ({} cambiaron).",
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
        out.push_str(&format!("Aviso: {}.\n", s(w, "message")));
        if !s(w, "next").is_empty() {
            out.push_str(&format!("Siguiente paso: {}.\n", s(w, "next")));
        }
    }
    out.push_str(&format!(
        "Puesto {}; puertos desde {} (variables en .jig/env).\n",
        n(r, "slot"),
        n(r, "port_base")
    ));
    match r.get("clone_mode").and_then(Value::as_str) {
        Some("clone") => out.push_str("Archivos: reflink (comparten bloques con el almacén; copia instantánea).\n"),
        Some("copy") => out.push_str(
            "Archivos: copia normal (este disco no soporta reflink; en Linux conviene btrfs o XFS con reflink, ver docs/LINUX.md).\n",
        ),
        Some("mixed") => out.push_str("Archivos: reflink en parte y copia normal en parte.\n"),
        _ => {}
    }
    let zones = r.get("busy_zones").and_then(Value::as_array);
    if zones.is_some_and(|z| !z.is_empty()) {
        out.push_str("Otras carpetas con cambios sin entrar:\n");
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
                format!(" (+{} más)", total - paths.len() as u64)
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
            " Puedes compilar y correr la comprobación o el lint del proyecto, pero no corras pruebas: las corre el servidor antes del release."
        }
        (true, true) => {
            " Puedes compilar y correr la comprobación o el lint del proyecto, pero no corras pruebas. Este proyecto no tiene pruebas automáticas."
        }
        (false, false) => " El servidor verifica después de entrar, según el modo del proyecto.",
        (false, true) => {
            " Este proyecto no tiene pruebas automáticas: nadie prueba el cambio por ti."
        }
    };
    out.push_str(&format!(
        "Siguiente paso posible: editar ahí y entrar con jig land \"por qué\".{tests} jig help da el resto.\n"
    ));
    out
}

/// `acme (organización, verificado)` for the `responsible` object of a record or a card (P13).
pub fn responsible_label(r: &Value) -> Option<String> {
    let id = r["id"].as_str()?;
    Some(format!(
        "{id} ({}, {})",
        if s(r, "kind") == "org" {
            "organización"
        } else {
            "persona"
        },
        if r["verified"] == true {
            "verificado"
        } else {
            "declarado"
        }
    ))
}

/// `jig status`.
pub fn status(r: &Value) -> String {
    let task = r.get("task").and_then(Value::as_str);
    let mut out = format!(
        "Carpeta {} ({}), tarea: {}. Base @{}, tronco @{}.\n",
        s(r, "folder"),
        s(r, "state"),
        task.map(|t| format!("\"{t}\""))
            .unwrap_or_else(|| "ninguna".into()),
        n(r, "base_tx"),
        n(r, "tip"),
    );
    let who: Vec<String> = [("modelo", "model"), ("persona", "human")]
        .iter()
        .filter_map(|(label, key)| {
            r.get(*key)
                .and_then(Value::as_str)
                .map(|v| format!("{label} {v}"))
        })
        .collect();
    if !who.is_empty() {
        out.push_str(&format!(
            "Quién firma tus cambios (declarado, no verificado): {}.\n",
            who.join(", ")
        ));
    }
    if let Some(label) = responsible_label(&r["responsible"]) {
        out.push_str(&format!("Responsable del agente: {label}.\n"));
    }
    out.push_str(&followed(r));
    if let Some(warning) = r["follow_warning"].as_str() {
        out.push_str(&format!(
            "Aviso: {warning}.\nSe compara con lo último que llegó a este equipo (@{}).\n",
            n(r, "tip")
        ));
    }
    if r["unanswered_land"] == true {
        out.push_str("Hay un land sin respuesta: repite jig land (no entra dos veces).\n");
    }
    let draft = &r["draft"];
    if n(draft, "total") == 0 {
        out.push_str("Borrador vacío: no hay cambios sin entrar.\n");
    } else {
        out.push_str(&format!("Borrador: {}.\n", counts(draft)));
        out.push_str(&change_lines(draft, "  "));
    }
    let behind = n(r, "behind_total");
    if behind > 0 {
        out.push_str(&format!(
            "El tronco tiene {} que tu carpeta no tiene todavía.\n",
            files(behind)
        ));
    }
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        out.push_str("Conflictos con el tronco:\n");
        out.push_str(&conflict_lines(conflicts));
        out.push_str(&resolve_hint(conflicts));
    } else if behind > 0 {
        out.push_str("Ninguno choca con tus cambios; jig sync los trae.\n");
    }
    for notice in r["notices"].as_array().into_iter().flatten() {
        if let Some(text) = notice.as_str() {
            out.push_str(&format!("Aviso: {text}\n"));
        }
    }
    out.push_str(&crate::render_board::overlaps(r));
    out.push_str(&crate::approval_cmd::notices(r));
    out.push_str(&crate::dossier_cmd::concerns(r));
    if n(draft, "total") > 0 && conflicts.as_array().is_none_or(Vec::is_empty) {
        out.push_str("Siguiente paso posible: jig land \"por qué\" entra tu cambio.\n");
    }
    out
}

/// What a copy did by itself before answering.
fn followed(r: &Value) -> String {
    let moved = &r["followed"];
    if n(moved, "files") == 0 {
        return String::new();
    }
    format!(
        "La carpeta se puso al día sola: @{} → @{} ({} del tronco).\n",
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
        format!(
            "Al día con @{} salvo {} que {} con tus cambios (abajo, «En conflicto»).\n",
            n(r, "tip"),
            files(clashing),
            if clashing == 1 { "choca" } else { "chocan" }
        )
    } else if total == 0 {
        format!(
            "Al día con @{}: no había cambios nuevos en el tronco.\n",
            n(r, "tip")
        )
    } else {
        format!(
            "Al día con @{} (tu base era @{}).\n",
            n(r, "tip"),
            n(r, "base_tx_before")
        )
    };
    if total > 0 {
        out.push_str(&format!(
            "Llegó del tronco, ya está en tu carpeta ({}):\n{}",
            files(total),
            change_words(entered, "  ", SYNC_SHOWN)
        ));
    }
    out.push_str(&merge_notes(r));
    let draft = n(r, "draft");
    if draft > 0 {
        out.push_str(&format!(
            "Tuyo, sin entrar todavía: {} (jig status los lista).\n",
            files(draft)
        ));
    }
    if clashing > 0 {
        out.push_str(&format!(
            "En conflicto ({}; el tronco y tú cambiaron lo mismo):\n",
            files(clashing)
        ));
        out.push_str(&conflict_lines(conflicts));
        out.push_str(&resolve_hint(conflicts));
    }
    let skipped = r["skipped"].as_array().map(Vec::len).unwrap_or(0);
    if skipped > 0 {
        out.push_str(&format!(
            "{} no se tocaron porque la carpeta cambió o los ignoran las reglas.\n",
            plural(skipped as u64, "ruta", "rutas")
        ));
    }
    out.push_str(&crate::render_board::resolver_failure(
        &serde_json::json!({"resolver": r["resolver"]}),
    ));
    out.push_str(&crate::render_board::resolved(r));
    out.push_str(&crate::render_board::overlaps(r));
    for one in r["came_back"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "Habías borrado {} y el tronco lo tiene ahora como {}: ha vuelto. Bórralo otra vez si aún no lo quieres.\n",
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
        out.push_str(&format!(
            "Llegaron del tronco archivos que las reglas de tu borrador ignoran: {}. Salen como borrados (D) y así entrarían con jig land; para conservarlos quita el patrón de tu .gitignore o .jigignore.\n",
            ignored.join(", ")
        ));
    }
    for one in r["regenerate_by_hand"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "Por regenerar: {} quedó con la versión del tronco: la regla regenerate del proyecto no corrió aquí. Su orden viene del servidor, no la corras por tu cuenta: pide a tu persona que la revise en jig.toml (en un clon se aprueba con jig trust --hash <huella>), o regenera tú el archivo.\n",
            s(one, "path")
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
            "add" => "nuevo",
            "delete" => "borrado",
            _ => "modificado",
        };
        out.push_str(&format!("{indent}{word} {}\n", s(c, "path")));
    }
    let total = n(summary, "total");
    if total > cap as u64 {
        out.push_str(&format!(
            "{indent}… y {} más (jig status)\n",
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
    let mut out = format!(
        "Entró en un lote de {size} cambios (tú, el {} de {size}).\n",
        n(batch, "position")
    );
    let with: Vec<String> = batch["with"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| {
            let first = s(w, "motive").lines().next().unwrap_or("");
            format!("@{} ({}) «{}»", n(w, "tx"), s(w, "agent"), short(first, 70))
        })
        .collect();
    if !with.is_empty() {
        out.push_str(&format!(
            "Con: {}",
            with[..with.len().min(OTHERS_SHOWN)].join(", ")
        ));
        if with.len() > OTHERS_SHOWN {
            out.push_str(&format!(" … y {} más: jig log", with.len() - OTHERS_SHOWN));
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
            what.push(format!("los archivos {}", paths.join(", ")));
        }
        if !zones.is_empty() {
            what.push(format!("la zona {}", zones.join(", ")));
        }
        out.push_str(&format!(
            "Ojo: @{} «{}» (agente {}) tocó también {}; se unió sin choque.\n",
            n(o, "tx"),
            short(s(o, "motive").lines().next().unwrap_or(""), 70),
            s(o, "agent"),
            what.join(" y ")
        ));
    }
    if batch["culprit_search"] == true {
        out.push_str(&format!(
            "Para entrar hubo que buscar un culpable: {} corridas de check en el lote.\n",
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
        Some("host_only") => "este servidor no ejecuta pruebas; las corre un runner",
        Some("server_exec_off") => "este proyecto no puede ejecutar órdenes en el servidor",
        // Most projects without a check never will have one: a hint, not a warning.
        Some("no_check_declared") => return "(sin check declarado)\n".to_string(),
        _ => return String::new(),
    };
    format!("Entró @{} sin probar: {why}.\n", n(r, "tx"))
}

/// A successful `jig land`: «Entró @N» is the first line.
pub fn land(r: &Value) -> String {
    if r.get("pending").and_then(Value::as_bool) == Some(true) {
        return crate::approval_cmd::render_pending(r);
    }
    if r.get("landed").and_then(Value::as_bool) != Some(true) {
        let mut out = if r.get("already_in_trunk").and_then(Value::as_bool) == Some(true) {
            format!(
                "Ya estaba en el tronco: @{} contiene lo que tenías sin entrar.\n",
                n(r, "tx")
            )
        } else {
            let moved = if r["base_moved"] == true {
                format!(
                    " Tu base pasó de @{} a @{}.",
                    n(r, "base_tx_before"),
                    n(r, "base_tx")
                )
            } else {
                String::new()
            };
            format!(
                "Nada que entrar: tu carpeta no tiene cambios propios respecto a tu base (el tronco está en @{}).{moved} No se registró ningún cambio.\n",
                n(r, "tip")
            )
        };
        let total = n(&r["entered"], "total");
        if total > 0 {
            out.push_str(&format!(
                "Se puso al día: {} del tronco entraron a tu carpeta.\n",
                files(total)
            ));
        }
        return out;
    }
    let tx = n(r, "tx");
    let changes = &r["changes"];
    let entered = n(&r["entered"], "total");
    let mut out = format!(
        "Entró @{tx} ({}: {}).\n",
        files(n(changes, "total")),
        counts(changes)
    );
    let notes_file = &r["notes_file"];
    if notes_file.is_object() {
        out.push_str(&format!(
            "Tu archivo de notas {} no entró en el cambio{} (la próxima vez: --notes - con la nota por la entrada estándar).\n",
            s(notes_file, "path"),
            if notes_file["removed"] == true {
                " y se borró de la carpeta"
            } else {
                ""
            }
        ));
    }
    let check = &r["check"];
    if check.is_object() {
        out.push_str(&format!(
            "check: pasó «{}» en {} ([commands] check de jig.toml; lo corrió el servidor sobre el tronco más tu cambio{}).\n",
            short(s(check, "command"), COMMAND_SHOWN),
            duration(n(check, "duration_ms")),
            if n(&r["batch"], "size") > 1 {
                " y los demás del lote"
            } else {
                ""
            }
        ));
    } else if r.get("checked").and_then(Value::as_bool) == Some(true) {
        out.push_str("check: pasó (lo corrió el servidor sobre el tronco más tu cambio).\n");
    }
    out.push_str(&unchecked_line(r));
    if entered > 0 {
        out.push_str(&format!(
            "{} cambiaron en el tronco desde tu base; ninguno choca con los tuyos.\n",
            files(entered)
        ));
    }
    out.push_str(&merge_notes(r));
    out.push_str(&crate::render_board::resolved(r));
    out.push_str(&batch_notes(r));
    if n(r, "replans") > 0 {
        out.push_str(&format!(
            "El tronco avanzó {} durante la entrada; se volvió a unir sin choques.\n",
            plural(n(r, "replans"), "vez", "veces")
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
            "¿Terminaste la tarea? Ejecuta jig release (jig land no libera tu carpeta). ¿Sigues? Sigue editando y entra con jig land."
        )
    )
}

/// Where the server writes what went wrong.
const SERVER_LOG: &str =
    "jigd.out y jigd.err en el hogar de jig, ~/.jig salvo otro, en la máquina del servidor";

/// What the client prints for a failed request, and the exit code it maps to.
pub fn error(e: &Value) -> (String, u8) {
    let code = s(e, "code");
    let message = s(e, "message");
    let details = &e["details"];
    match (code, s(details, "reason")) {
        ("Conflict", "graft_conflict") => {
            let mut out = format!(
                "Injerto con choques: {} .. {} no entró limpio en {}.\n",
                s(details, "from"),
                s(details, "to"),
                s(details, "folder")
            );
            for c in details["conflicts"].as_array().into_iter().flatten() {
                out.push_str(&format!("  {} (tramos marcados)\n", s(c, "path")));
            }
            if let Some(rest) = details["remaining"].as_str() {
                out.push_str(&format!("Falta por injertar: {rest}.\n"));
            }
            out.push_str(&format!("Siguiente paso: {}\n", s(details, "next")));
            (out, 3)
        }
        ("Conflict", "merge") if details["reverts"].is_u64() => {
            let of = n(details, "reverts");
            let mut out = format!(
                "No se revirtió @{of}: choca con lo que entró después (tronco @{}).\n",
                n(details, "tip")
            );
            out.push_str(&conflict_lines(&details["conflicts"]));
            out.push_str(&format!(
                "Arréglalo a mano: jig start \"arreglar @{of}\", edita y jig land \"por qué\" --fixes @{of}.\n"
            ));
            (out, 3)
        }
        ("Conflict", _) if !details["conflicts"].is_array() => {
            (format!("Conflicto: {message}\n"), 3)
        }
        ("Conflict", _) => {
            let conflicts = &details["conflicts"];
            let count = conflicts.as_array().map(Vec::len).unwrap_or(0) as u64;
            let mut out = format!(
                "No entró: {} chocan con el tronco (@{}).\n",
                files(count),
                n(details, "tip")
            );
            out.push_str(&conflict_lines(conflicts));
            out.push_str(&crate::render_board::resolver_failure(details));
            out.push_str("El tronco no cambió; tu carpeta conserva tus versiones.\n");
            out.push_str(&resolve_hint(conflicts));
            (out, 3)
        }
        ("CheckFailed", "regenerate_failed") => {
            let mut out = format!(
                "No entró: {message} ({}); no se pudo regenerar {}. El tronco no cambió.\n",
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
                out.push_str("Salida:\n");
                out.push_str(output);
                out.push('\n');
            }
            out.push_str("Tu carpeta contiene el tronco más tu cambio.\n");
            (out, 4)
        }
        ("CheckFailed", "not_verified") => (
            format!(
                "No se exportó: {message}.\nNo es un error tuyo si el cambio roto es de otro: el servidor prueba el tronco y jig verify dice quién es el responsable.\n"
            ),
            4,
        ),
        ("InvalidArgument", "verify_unavailable") => (
            format!(
                "No se puede verificar: {message}. jig export --green <carpeta> exporta el último @verde sin verificar de nuevo.\n"
            ),
            2,
        ),
        ("CheckFailed", "reverted_content_needs_test") => {
            let mut out = format!("No entró: {message}. El tronco no cambió.\n");
            let tests: Vec<&str> = details["tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !tests.is_empty() {
                out.push_str(&format!("Pruebas que fallaron: {}.\n", tests.join(", ")));
            }
            let summary = s(details, "summary");
            if !summary.is_empty() {
                out.push_str(&format!("Resumen: {summary}\n"));
            }
            let ran = match s(details, "ran") {
                "rerun" => "solo las pruebas por las que se revirtió",
                "affected" => "las pruebas que afecta el cambio",
                _ => "la batería completa",
            };
            out.push_str(&format!(
                "Corrió {ran}: {} (código {}).\n",
                s(details, "command"),
                details["exit_code"]
            ));
            let tail = s(details, "output_tail").trim_end();
            if !tail.is_empty() {
                out.push_str("Salida (desde la primera línea de fallo):\n");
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
            out.push_str(&format!(
                "Siguiente paso: arregla el contenido para que esas pruebas pasen y repite jig land{}. Tu carpeta contiene el tronco más tu cambio.\n",
                if by.is_empty() {
                    String::new()
                } else {
                    format!(" (el informe de la reversión: {})", by.join(", "))
                }
            ));
            (out, 4)
        }
        ("CheckFailed", reason) => {
            let mut out = if reason == "zone_failed" || details["timed_out"].as_bool() == Some(true)
            {
                format!(
                    "No entró: {message} ({}). El tronco no cambió.\n",
                    s(details, "command")
                )
            } else {
                format!(
                    "No entró: el comando check falló con código {} ({}). El tronco no cambió.\n",
                    details["exit_code"],
                    s(details, "command")
                )
            };
            let output = s(details, "output").trim_end();
            if !output.is_empty() {
                out.push_str("Salida:\n");
                out.push_str(output);
                out.push('\n');
            }
            if n(&details["batch"], "size") > 1 {
                out.push_str(&format!(
                    "Tu cambio iba en un lote de {} y es el que rompe: los demás entraron.\n",
                    n(&details["batch"], "size")
                ));
            }
            out.push_str("Tu carpeta contiene el tronco más tu cambio.\n");
            (out, 4)
        }
        // What `[scan]` refused is said by the server: field or path, line and class, never the value.
        ("BlockedPath", "scan") => {
            let texts = (details["findings"].as_array().into_iter().flatten())
                .any(|f| f["field"].is_string());
            let next = if texts {
                "Siguiente paso: quítalo del motivo, la tarea o las notas y repite ([[scan.allow]] solo vale para archivos).\n"
            } else {
                ""
            };
            (format!("{message}\n{next}"), 1)
        }
        // A server that names the rule and how to allow it says it better than this can.
        ("BlockedPath", _) if message.starts_with("Rutas bloqueadas") => {
            (format!("{message}\n"), 1)
        }
        ("BlockedPath", _) => {
            let paths: Vec<&str> = details["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            (
                format!(
                    "Rutas bloqueadas por seguridad y no ignoradas: {}. Se pueden ignorar en .gitignore, .ignore o .jigignore.\n",
                    paths.join(", ")
                ),
                1,
            )
        }
        ("InvalidArgument", _) => (format!("Argumento inválido: {message}\n"), 2),
        ("Busy" | "TooBusy" | "Unavailable", _) => {
            (format!("Ocupado: {message}. Se puede reintentar.\n"), 5)
        }
        ("NotFound", _) => {
            let next = match s(details, "next") {
                "" => {
                    "comprueba el nombre: jig status (tu carpeta), jig photos (sus fotos), jig log (los cambios), jig tree (los archivos)"
                }
                next => next,
            };
            (
                format!("No existe: {message}\nSiguiente paso: {next}.\n"),
                1,
            )
        }
        ("Unsupported", _) => (format!("No se puede: {message}\n"), 8),
        ("Forbidden", "untrusted_commands") => (format!("jig: {message}\n"), crate::EXIT_UNTRUSTED),
        ("Forbidden", _) => {
            let mut out = format!("Sin permiso: {message}\n");
            let (needed, next) = (s(details, "needed"), s(details, "next"));
            if !needed.is_empty() {
                out.push_str(&format!("Permiso que falta: {needed}.\n"));
            }
            if !next.is_empty() {
                out.push_str(&format!("Siguiente paso: {next}\n"));
            }
            (out, 10)
        }
        ("Closed", _) => (
            format!(
                "Tronco cerrado: {message}\nSiguiente paso: las lecturas siguen; para seguir trabajando crea otro tronco desde su punta (jig trunk create).\n"
            ),
            11,
        ),
        ("TrunkLimit", _) => (
            format!(
                "Demasiados troncos: {message}\nSiguiente paso: cierra uno que ya no uses (jig trunk close <nombre>).\n"
            ),
            12,
        ),
        ("QuotaExceeded", _) => (format!("Sin espacio: {message}\n"), 13),
        ("Clobber", _) => (format!("No entró: {message}\n"), 15),
        ("Unlanded", _) => (format!("jig: {message}\n"), 16),
        ("Gone", _) => (
            format!(
                "Ya no está: {message}\nSiguiente paso: vuelve a leer el estado actual y sigue desde el cursor que el error indica (jig events --json sin --after da el cursor de ahora).\n"
            ),
            9,
        ),
        ("Io", "offline") => (format!("Sin conexión: {message}\n"), 1),
        ("Io", _) => (
            format!(
                "Error: {message}\nSiguiente paso: repite el comando; si sigue, jig health y mira el log del servidor ({SERVER_LOG}).\n"
            ),
            1,
        ),
        ("Internal", _) => (
            format!(
                "Error: {message}\nSiguiente paso: repite el comando una vez; si sigue, es un fallo de jig: jig health, el log del servidor ({SERVER_LOG}) y avisa a quien lo administra.\n"
            ),
            1,
        ),
        ("Corrupt", _) => (
            format!(
                "Error: {message}\nSiguiente paso: no borres nada; jig health, el log del servidor ({SERVER_LOG}) y avisa a quien lo administra (puede hacer falta un respaldo: jig backup --list).\n"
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
            format!("tu borrador contra su base @{}", n(label, "base_tx")),
            "jig diff".to_string(),
        ),
        "approval" => (
            format!(
                "{} «{}» (pendiente, contra su base)",
                s(label, "id"),
                short(s(label, "motive").lines().next().unwrap_or(""), 70)
            ),
            format!("jig diff {}", s(label, "id")),
        ),
        "range" => (
            format!(
                "@{}..@{} (diferencia neta entre los dos árboles)",
                n(label, "from"),
                n(label, "to")
            ),
            format!("jig diff @{}..@{}", n(label, "from"), n(label, "to")),
        ),
        _ => (
            format!(
                "@{} «{}»",
                n(label, "tx"),
                short(s(label, "motive").lines().next().unwrap_or(""), 70)
            ),
            format!("jig diff @{}", n(label, "tx")),
        ),
    };
    let only = r["path"]
        .as_str()
        .map(|p| format!(" (solo {p})"))
        .unwrap_or_default();
    let matching = n(r, "matching");
    if matching == 0 {
        return format!("Diff de {what}{only}: sin cambios.\n");
    }
    let stat = r["stat_only"] == true;
    let mut out = String::new();
    if first {
        out.push_str(&format!("Diff de {what}{only}: {}.\n", files(matching)));
        if r.get("added").is_some() && (stat || n(r, "hidden") > 0) {
            out.push_str(&format!(
                "Total: +{} -{} líneas.\n",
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
        out.push_str(&format!(
            "Solo el resumen: para el texto, {cmd}{} (el tope es de {} KB) o {cmd} --all (todo, por partes).\n",
            if only.is_empty() { " <ruta>" } else { "" },
            n(r, "cap_bytes") / 1000
        ));
        return out;
    }
    let mut cut = Vec::new();
    for f in rows {
        match f["diff"].as_str() {
            Some(d) => {
                if s(f, "op") == "rename" {
                    out.push_str(&format!("renombrado {}", diff_name(f)));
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
                out.push_str(&format!("renombrado {}\n", diff_name(f)));
            }
            None => cut.push(f),
        }
    }
    if !cut.is_empty() {
        out.push_str(&format!(
            "Sin texto por el tope de {} KB ({}), con sus líneas:\n",
            n(r, "cap_bytes") / 1000,
            files(cut.len() as u64)
        ));
        for f in &cut {
            out.push_str(&diff_row(f));
        }
        out.push_str(&format!(
            "… recortado: faltan {} por el tope de {} KB. Pide todo el texto con {cmd} --all (por partes), un archivo con {cmd} <ruta>, o solo el resumen con {cmd} --stat.\n",
            files(cut.len() as u64),
            n(r, "cap_bytes") / 1000,
        ));
    }
    if r["rename_limited"] == true && r["next"].is_null() {
        out.push_str("Aviso: la búsqueda de renombres llegó a su límite de trabajo; algunos pueden salir como borrado y archivo nuevo.\n");
    }
    out
}

/// `jig resolve`.
pub fn resolve(r: &Value) -> String {
    let side = match s(r, "take") {
        "mine" => "tu versión",
        "edited" => "tu edición",
        _ => "la versión del tronco",
    };
    let mut out = format!("Resuelto {} con {side}.\n", s(r, "path"));
    let lost = &r["discarded"];
    if lost.is_object() {
        let (whose, what) = if s(lost, "side") == "mine" {
            (
                "tus",
                "Tus cambios en ese archivo se perdieron: si necesitabas algo de ellos, reaplícalo a mano",
            )
        } else {
            (
                "del tronco",
                "Lo que el tronco cambió en ese archivo no está en tu versión",
            )
        };
        if lost["hunks"].is_null() {
            out.push_str(&format!(
                "Se descartó la versión {whose} del archivo (no es texto: no se cuentan líneas).\n"
            ));
        } else {
            out.push_str(&format!(
                "Se descartaron {}: {} (+{} −{} líneas). {what}.\n",
                plural(n(lost, "hunks"), "tramo", "tramos"),
                if s(lost, "side") == "mine" {
                    "tu trabajo en este archivo"
                } else {
                    "el trabajo de otros en este archivo"
                },
                n(lost, "added"),
                n(lost, "removed")
            ));
        }
    }
    let conflicts = &r["conflicts"];
    if conflicts.as_array().is_some_and(|c| !c.is_empty()) {
        out.push_str("Quedan conflictos abiertos:\n");
        out.push_str(&conflict_lines(conflicts));
    } else {
        out.push_str("No quedan conflictos abiertos.\n");
    }
    out
}

/// `jig undo`.
pub fn undo(r: &Value) -> String {
    format!(
        "La carpeta volvió a la foto {} ({} escritos, {} borrados). Antes se guardó la foto {} con el estado anterior.\n",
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
        "Nada que descartar: ninguno de esos archivos difiere de tu base.\n".to_string()
    } else {
        format!("Devueltos a tu base: {}.\n", files(total))
    };
    let listed: Vec<&Value> = r["discarded"].as_array().into_iter().flatten().collect();
    for f in &listed {
        let what = match s(f, "change") {
            "new" => "quitado (era nuevo)",
            "deleted" => "recuperado (lo habías borrado)",
            _ => "restaurado",
        };
        out.push_str(&format!("  {}  {what}\n", s(f, "path")));
    }
    if total > listed.len() as u64 {
        out.push_str(&format!("  … y {} más\n", total - listed.len() as u64));
    }
    for (key, what) in [
        ("ignored", "Ignorados, no se tocan"),
        (
            "skipped",
            "No se pudieron cambiar (mira qué hay en esa ruta y repite)",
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
        out.push_str(&format!("Para recuperarlo: {undo}\n"));
    }
    out
}

/// `jig release`.
pub fn release(r: &Value) -> String {
    if r.get("already").and_then(Value::as_bool) == Some(true) {
        return format!(
            "La carpeta {} ya no está a tu nombre: no se cambió nada.\n",
            s(r, "folder")
        );
    }
    let pending = n(&r["unlanded"], "total");
    let mut out = format!("Carpeta {} liberada.\n", s(r, "folder"));
    if let Some(warning) = r.get("warning").and_then(Value::as_str) {
        out.push_str(&format!("Aviso: {warning}.\n"));
    }
    if pending > 0 {
        out.push_str(&format!(
            "Tenía {} sin entrar; quedan guardados en la foto {} (jig undo {} los recupera en una carpeta que tengas).\n",
            files(pending),
            n(r, "photo"),
            n(r, "photo")
        ));
    }
    out
}

/// `jig photos`.
pub fn photos(r: &Value) -> String {
    let mut out = format!("Fotos de {}:\n", s(r, "folder"));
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
    let mut out = format!("Tronco de {} en @{}:\n", s(r, "project"), n(r, "tip"));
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
                .map(|by| format!(
                    " [autor declarado: {}; unió: {by}]",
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
    out.push_str("Siguiente paso posible: jig show @N abre la ficha de un cambio; jig why <ruta>[:línea] explica una ruta.\n");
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
        ("agente", "agent"),
        ("modelo", "model"),
        ("persona", "human"),
        ("autor", "author"),
    ]
    .iter()
    .filter_map(|(label, key)| {
        let v = r["claimed"][*key].as_str()?;
        Some(format!("{label} {}", crate::term::line(v)))
    })
    .collect();
    match said.is_empty() {
        true => String::new(),
        false => format!(" [según git (sin verificar): {}]", said.join(", ")),
    }
}

/// `jig show`.
pub fn show(r: &Value) -> String {
    let mut out = format!(
        "@{} (padre @{}) · {}\nMotivo: {}\nTarea: {}\nAutor: {}{} · {}\n",
        n(r, "tx"),
        n(r, "parent"),
        s(&r["kind"], "type"),
        s(r, "motive"),
        s(r, "task"),
        s(r, "agent"),
        r.get("folder")
            .and_then(Value::as_str)
            .map(|f| format!(" en {f}"))
            .unwrap_or_default(),
        format_time(n(r, "time_unix_ms")),
    );
    // Read only because the project is public: the server leaves fields out.
    let public = r["public_view"] == true;
    if let Some(label) = responsible_label(&r["responsible"]) {
        out.push_str(&format!("Responsable del agente: {label}\n"));
    } else if public && r["responsible"].is_object() {
        let name = r["responsible"]["display"].as_str().unwrap_or("«(oculto)»");
        out.push_str(&format!("Responsable del agente: {name}\n"));
    }
    if public {
        out.push_str("Carpeta y quién lo unió: «(oculto)»\n");
    }
    if let Some(by) = r["merged_by"].as_str() {
        out.push_str(&format!(
            "Autor declarado: {} · lo unió (comprobado por el servidor): {by}\n",
            r["human"].as_str().unwrap_or("-")
        ));
    } else if let Some(human) = r["human"].as_str() {
        out.push_str(&format!("Persona (declarada): {human}\n"));
    }
    if let Some(commit) = r["git_commit"].as_str() {
        out.push_str(&format!("Confirmación de Git: {commit}\n"));
    }
    let said = according_to_git(r);
    if !said.is_empty() {
        out.push_str(&format!("Origen:{said}\n"));
    }
    let names = marker_names(r);
    if !names.is_empty() {
        out.push_str(&format!("Marcadores:{names}\n"));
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
        out.push_str(&format!("En {}:\n", crate::term::line(s(server, "url"))));
        if let Some(error) = server["error"].as_str() {
            out.push_str(&format!(
                "  no se pudo preguntar: {}\n",
                crate::term::line(error)
            ));
            continue;
        }
        let there = names(server, "  ");
        out.push_str(match there.is_empty() {
            true => "  ningún proyecto que esta sesión pueda ver\n",
            false => &there,
        });
    }
    if out.is_empty() {
        out.push_str("No hay proyectos: jig import <carpeta> --project <nombre>.\n");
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
            "  (público)"
        } else {
            ""
        };
        out.push_str(&format!("{indent}{}{mark}\n", crate::term::line(name)));
    }
    out
}

/// `jig export`.
pub fn export(r: &Value) -> String {
    format!(
        "Exportado @{} en {} ({}).\n{}",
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
        "Reglas de contenido sin comprobar (--skip-export-scan).\n".to_string()
    } else if rules["applied"] == true {
        format!("Reglas de contenido aplicadas: {}.\n", list("files"))
    } else {
        "Sin archivo de reglas de contenido: no se comprobó.\n".to_string()
    };
    if n(rules, "unread_count") > 0 {
        out.push_str(&format!(
            "Sin leer como texto ({}): {}.\n",
            n(rules, "unread_count"),
            list("unread")
        ));
    }
    out
}

/// `jig folders`.
pub fn folders(r: &Value) -> String {
    let mut out = format!(
        "Carpetas de {} (tronco @{}):\n",
        s(r, "project"),
        n(r, "tip")
    );
    for f in r["folders"].as_array().into_iter().flatten() {
        let task = f
            .get("task")
            .and_then(Value::as_str)
            .map(|t| format!(" \"{t}\""))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}  {}{}  base @{}  {} sin entrar  {}\n",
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
