// lang:file
//! The warning about files of a server's tree that tools outside jig may run.

use jig_types::{msg, tr};
use serde_json::Value;

use crate::term::line;

/// The warning for an answer that carries `client_config`, safe to print.
fn warning(result: &Value) -> Option<String> {
    let found = &result["client_config"];
    let paths: Vec<&str> = found["paths"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if paths.is_empty() {
        return None;
    }
    let mut text = tr!(
        es: "Aviso: el árbol de {} trae, nuevos o cambiados, archivos que tu editor, tu agente o tu shell pueden ejecutar por su cuenta, fuera del control de jig:\n",
        en: "Notice: the tree of {} brings, new or changed, files that your editor, your agent or your shell may run on their own, outside jig's control:\n",
        line(found["server"].as_str().unwrap_or(msg!(es: "el servidor", en: "the server").get()))
    );
    for path in &paths {
        text.push_str(&format!("  {}\n", line(path)));
    }
    if let Some(more) = found["more"].as_u64().filter(|&n| n > 0) {
        text.push_str(&tr!(
            es: "  y faltan {more}: ejecuta `jig sync` en tu carpeta de trabajo (sin carpeta, `jig start \"tarea\"`) para ver los siguientes, hasta que este aviso no salga.\n",
            en: "  and {more} more: run `jig sync` in your work folder (without one, `jig start \"task\"`) to see the next ones, until this notice stops showing.\n"
        ));
    }
    text.push_str(
        msg!(es: "Revísalos antes de abrir la carpeta con esas herramientas. jig no los bloquea.\n", en: "Review them before opening the folder with those tools. jig does not block them.\n").get(),
    );
    Some(text)
}

/// Says it, on the standard error so that `--json` output stays whole.
pub fn warn(result: &Value) {
    if let Some(text) = warning(result) {
        crate::err(&text);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::warning;

    #[test]
    fn the_warning_names_the_files_without_letting_them_write_on_the_terminal() {
        let text = warning(&json!({"client_config": {"server": "https://a.dev",
            "paths": [".claude/commands/a\u{1b}[2J\nb.md", ".envrc"]}}))
        .unwrap();
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(
            text.contains(".claude/commands/a\\u{1b}[2J ⏎ b.md\n"),
            "{text}"
        );
        assert!(text.contains("  .envrc\n"), "{text}");
        assert!(warning(&json!({"tx": 1})).is_none());
    }
}
