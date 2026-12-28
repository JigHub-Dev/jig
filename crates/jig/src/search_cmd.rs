// lang:file
//! Agent-facing text of `jig search` (contract F10). The snippets and motives are text an agent wrote or
//! that lives in the project: they reach the terminal through `out()`, which neutralizes control characters.

use jig_types::{msg, tr};
use serde_json::Value;

use crate::render::format_time;
use crate::style;

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The answer of the `search` operation as text.
pub fn render(r: &Value) -> String {
    let engine = &r["engine"];
    let index = &r["index"];
    let query = s(r, "query");
    let semantic = engine["semantic"].as_bool().unwrap_or(false);
    if query.trim().is_empty() {
        let mut out = style::head(
            style::good(
                &tr!(es: "Índice de búsqueda: {}", en: "Search index: {}", s(index, "state")),
            ),
            &tr!(
                es: "{} filas ({} trozos de código en {} archivos, {} cambios) · hasta @{} de @{}",
                en: "{} rows ({} code chunks in {} files, {} changes) · up to @{} of @{}",
                n(index, "rows"),
                n(index, "code_rows"),
                n(index, "files"),
                n(index, "change_rows"),
                n(index, "tip"),
                n(index, "trunk_tip"),
            ),
        );
        out.push_str(&engine_lines(engine, semantic));
        if let Some(b) = index.get("building").filter(|b| !b.is_null()) {
            out.push_str(&style::plain(&tr!(
                es: "construyéndose: {}/{}",
                en: "building: {}/{}",
                n(b, "done"),
                n(b, "total")
            )));
        }
        if let Some(e) = index["last_error"].as_str() {
            out.push_str(&style::plain(
                &tr!(es: "último error del indexador: {e}", en: "last indexer error: {e}"),
            ));
        }
        out.push_str(&style::detail(
            msg!(es: "jig search --reindex reconstruye el índice", en: "jig search --reindex rebuilds the index").get(),
        ));
        out.push_str(&style::next(
            msg!(es: "jig search \"tu pregunta\"", en: "jig search \"your question\"").get(),
        ));
        return out;
    }
    let code = r["code"].as_array().cloned().unwrap_or_default();
    let changes = r["changes"].as_array().cloned().unwrap_or_default();
    let mut out = if code.is_empty() && changes.is_empty() {
        style::head(
            style::good(msg!(es: "Nada parecido", en: "Nothing similar").get()),
            msg!(es: "en el índice", en: "in the index").get(),
        )
    } else {
        style::head(
            style::good(msg!(es: "Encontrado", en: "Found").get()),
            &tr!(es: "{} en código · {} cambios", en: "{} in code · {} changes", code.len(), changes.len()),
        )
    };
    out.push_str(&engine_lines(engine, semantic));
    if r["reindexed"].as_bool() == Some(true) {
        out.push_str(&style::detail(
            msg!(es: "índice reconstruido desde cero", en: "index rebuilt from scratch").get(),
        ));
    }
    match s(index, "state") {
        "stale" => out.push_str(&style::plain(&tr!(
            es: "aviso: el índice llega a @{} y el tronco a @{}; se pone al día en segundo plano",
            en: "note: the index reaches @{} and the trunk @{}; it catches up in the background",
            n(index, "tip"),
            n(index, "trunk_tip")
        ))),
        "building" => out.push_str(&style::plain(msg!(es: "aviso: el índice se está actualizando en segundo plano", en: "note: the index is being updated in the background").get())),
        "missing" => out.push_str(&style::plain(
            msg!(es: "todavía no hay índice; se construye en segundo plano: repite en un momento", en: "there is no index yet; it is being built in the background: try again in a moment").get(),
        )),
        _ => {}
    }
    if !code.is_empty() {
        out.push_str(&style::detail(
            msg!(es: "código (archivo:líneas, parecido)", en: "code (file:lines, similarity)")
                .get(),
        ));
        for hit in &code {
            out.push_str(&style::plain(&format!(
                "{}:{}-{}  {:.2}",
                s(hit, "path"),
                n(hit, "start"),
                n(hit, "end"),
                hit["score"].as_f64().unwrap_or(0.0)
            )));
            for line in hit["snippet"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                out.push_str(&format!("      {}\n", flat(line)));
            }
        }
    }
    if !changes.is_empty() {
        out.push_str(&style::detail(msg!(es: "cambios", en: "changes").get()));
        for hit in &changes {
            out.push_str(&style::plain(&format!(
                "@{}  {:.2}  {} · {} · {}",
                n(hit, "tx"),
                hit["score"].as_f64().unwrap_or(0.0),
                flat(s(hit, "motive")),
                s(hit, "agent"),
                format_time(n(hit, "time_unix_ms")),
            )));
        }
    }
    if !code.is_empty() || !changes.is_empty() {
        out.push_str(&style::next(
            msg!(es: "jig cat <ruta> · jig show @N", en: "jig cat <path> · jig show @N").get(),
        ));
    }
    out
}

fn engine_lines(engine: &Value, semantic: bool) -> String {
    let mut lines = style::detail(&tr!(
        es: "motor {} ({})",
        en: "engine {} ({})",
        s(engine, "id"),
        if semantic {
            msg!(es: "por significado", en: "by meaning").get()
        } else {
            msg!(es: "léxico, sin modelo", en: "lexical, no model").get()
        }
    ));
    if let Some(note) = engine["note"].as_str() {
        lines.push_str(&style::plain(&tr!(es: "nota: {note}", en: "note: {note}")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_hits_and_says_when_the_engine_is_lexical() {
        let r = json!({
            "query": "ip", "reindexed": false,
            "engine": {"id": "hash-v1-256", "semantic": false, "note": "no hay modelo instalado"},
            "index": {"state": "fresh", "tip": 5, "trunk_tip": 5},
            "code": [{"path": "src/net.rs", "start": 3, "end": 9, "score": 0.5, "snippet": ["fn client_ip()"]}],
            "changes": [{"tx": 4, "score": 0.4, "motive": "ip del cliente", "agent": "ana", "time_unix_ms": 0}],
        });
        let t = render(&r);
        assert!(t.contains("léxico, sin modelo") && t.contains("no hay modelo instalado"));
        assert!(t.contains("src/net.rs:3-9  0.50") && t.contains("fn client_ip()"));
        assert!(t.contains("@4  0.40"));
    }

    #[test]
    fn an_empty_answer_says_so() {
        let r = json!({"query": "x", "engine": {"id": "h", "semantic": false}, "index": {"state": "fresh"}, "code": [], "changes": []});
        assert!(render(&r).contains("Nada parecido"));
    }
}
