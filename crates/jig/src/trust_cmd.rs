//! `jig trust`, and the question asked before the commands of a cloned project run here. The server's
//! `jig.toml` names them, so the person at this machine approves the exact set; `jigd` keeps the answer
//! and is the one that refuses.

use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::client::new_request_id;
use crate::{App, EXIT_OTHER, EXIT_UNTRUSTED, Fail, err, out, term};

/// A text field of a trust state, ready for the terminal.
fn field(state: &Value, name: &str) -> String {
    term::line(state[name].as_str().unwrap_or("?"))
}

/// A command longer than this once shown (six lines of 80) is read in `jig.toml`, not at the prompt.
const LONGEST_SHOWN: usize = 480;
/// And a whole set longer than this, in screen lines of 80 or in characters: its first commands
/// would have scrolled away by the time of the question.
const MOST_LINES: usize = 20;
const MOST_SHOWN: usize = 2000;

/// `value` as `term::line` would show it, with every run of blanks said by its size instead of
/// written: padding cannot push the start of a command off the screen, and nothing is dropped.
fn shown(value: &str) -> String {
    let value = value.replace("\r\n", "\n");
    let mut out = String::new();
    let mut run = String::new();
    for c in value.chars().map(Some).chain([None]) {
        if let Some(blank) = c.filter(|c| c.is_whitespace()) {
            run.push(blank);
            continue;
        }
        out.push_str(&blanks(&run));
        run.clear();
        out.extend(c);
    }
    term::line(&out)
}

fn blanks(run: &str) -> String {
    let mut chars = run.chars();
    let (Some(first), second) = (chars.next(), chars.next()) else {
        return String::new();
    };
    if second.is_none() {
        // One blank that the shell does not split on is named; the usual ones are written.
        return match first {
            ' ' | '\n' | '\t' | '\r' => first.to_string(),
            other => format!("⟨U+{:04X}⟩", other as u32),
        };
    }
    let count = |f: fn(char) -> bool| run.chars().filter(|&c| f(c)).count();
    let kinds: Vec<String> = [
        (count(|c| c == ' '), "espacios"),
        (count(|c| c == '\t'), "tabuladores"),
        (count(|c| c == '\n' || c == '\r'), "saltos de línea"),
        (
            count(|c| !matches!(c, ' ' | '\t' | '\n' | '\r')),
            "blancos de otro tipo",
        ),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, name)| format!("{n} {name}"))
    .collect();
    format!("⟨{}⟩", kinds.join(", "))
}

/// Why a set cannot be read at the prompt: a command of its own, or all of them together.
fn too_long(state: &Value) -> Option<String> {
    let items: Vec<(String, usize)> = state["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let key = shown(item[0].as_str().unwrap_or(""));
            let value = shown(item[1].as_str().unwrap_or(""));
            let length = key.chars().count() + value.chars().count();
            (key, length)
        })
        .collect();
    let long: Vec<String> = items
        .iter()
        .filter(|(_, length)| *length > LONGEST_SHOWN)
        .map(|(key, length)| {
            let name: String = key.chars().take(80).collect();
            format!("{name} ({length} caracteres)")
        })
        .collect();
    // Each is written as `  key: value`.
    let lines: usize = items.iter().map(|(_, l)| (l + 4).div_ceil(80)).sum();
    let characters: usize = items.iter().map(|(_, l)| l).sum();
    if !long.is_empty() {
        Some(long.join(", "))
    } else if lines > MOST_LINES || characters > MOST_SHOWN {
        Some(format!("{} órdenes en {lines} líneas", items.len()))
    } else {
        None
    }
}

/// Where to read what is too long for the prompt.
fn read_first(state: &Value, why: &str) -> String {
    format!(
        "Demasiado largo para revisarlo aquí: {why}. Léelo en el jig.toml del proyecto (jig --server {} --project {} cat jig.toml)",
        field(state, "server"),
        field(state, "project"),
    )
}

/// The commands of a trust state, one per line.
fn listing(state: &Value) -> String {
    let mut text = format!(
        "{} viene de {}. Su jig.toml declara estas órdenes, que correrían en esta máquina con tus permisos y sobre los archivos de ese proyecto (huella {}):\n",
        field(state, "project"),
        field(state, "server"),
        field(state, "hash"),
    );
    for item in state["commands"].as_array().into_iter().flatten() {
        let part = |i: usize| shown(item[i].as_str().unwrap_or(""));
        text.push_str(&format!("  {}: {}\n", part(0), part(1)));
    }
    text.push_str(
        "La aprobación cubre estas líneas, no los scripts ni archivos que llamen (p. ej. «sh ci.sh»): el servidor puede cambiarlos después sin que se vuelva a preguntar.\n",
    );
    text
}

/// Writes `question` to the terminal; only an explicit yes counts.
pub(crate) fn confirm(question: &str) -> bool {
    err(question);
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).is_ok()
        && matches!(
            answer.trim().to_lowercase().as_str(),
            "s" | "si" | "sí" | "y" | "yes"
        )
}

impl App {
    /// Only a person at a terminal is asked: never an agent, a hook, `--json` or a pipe.
    pub(crate) fn can_ask(&self) -> bool {
        !self.cli.json
            && self.client.remote.is_none()
            && self.agent_id().is_none()
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
            && std::io::stderr().is_terminal()
    }

    /// What this machine's `jigd` says about the set in use: the only source of what is shown and
    /// approved. `None` against a server that is not cloned here.
    pub(crate) fn local_trust(&self) -> Option<Value> {
        if self.client.remote.is_some() {
            return None;
        }
        let project = self.project().ok()?;
        let args = json!({"project": project});
        let response = self
            .request_with_id(&new_request_id(), "trust", args)
            .ok()?;
        Some(response["result"].clone())
    }

    /// A refusal that says the commands wait for approval. Nothing it carries is believed: the local
    /// state decides, and a person at a terminal is asked about that one.
    pub(crate) fn untrusted(&self, op: &str, args: Value, response: Value) -> Result<Value, Fail> {
        let waiting = self.local_trust().filter(|s| s["trusted"] == false);
        let error = match &waiting {
            Some(state) => {
                if self.ask_trust(state, false) {
                    return self.request_with_id(&new_request_id(), op, args);
                }
                json!({"code": "Forbidden", "message": state["ask"], "details": {"reason": "untrusted_commands"}})
            }
            None => json!({"code": "Forbidden", "details": null,
                "message": "llegó un error que imita la aprobación de órdenes de esta máquina: se ignoró"}),
        };
        let mut response = response;
        response["error"] = error.clone();
        Err(Fail::Server { error, response })
    }

    /// `jig test` found commands it may not run.
    pub(crate) fn refused_test(&self, state: Option<&Value>) -> u8 {
        let ask = state
            .filter(|s| s["trusted"] == false)
            .and_then(|s| s["ask"].as_str());
        let (message, code) = match ask {
            Some(ask) => (ask, EXIT_UNTRUSTED),
            None => (
                "no se ejecutó nada: jigd no confirma que estas órdenes estén aprobadas (repite; si sigue, reinicia jigd)",
                EXIT_OTHER,
            ),
        };
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": false, "error": {"code": "Forbidden", "message": message}})
            ));
        } else {
            err(&format!("jig: {message}\n"));
        }
        code
    }

    /// Shows the set and asks; true when it is now approved. A set with a command too long for the
    /// screen is only asked about when the person names its hash (`pinned`).
    pub(crate) fn ask_trust(&self, state: &Value, pinned: bool) -> bool {
        if !self.can_ask() {
            return false;
        }
        let mut question = listing(state);
        if let Some(why) = too_long(state) {
            if !pinned {
                err(&format!(
                    "{question}{} y, si estás de acuerdo, aprueba con: jig --server {} --project {} trust --hash {}\n",
                    read_first(state, &why),
                    field(state, "server"),
                    field(state, "project"),
                    field(state, "hash"),
                ));
                return false;
            }
            question.push_str(&format!(
                "{} antes de responder.\n",
                read_first(state, &why)
            ));
        }
        if !confirm(&format!("{question}¿Permitirlas? [s/N] ")) {
            return false;
        }
        let approve = json!({"project": state["project"], "approve": state["hash"]});
        match self.request("trust", approve) {
            Ok(_) => true,
            Err(fail) => {
                self.report(fail);
                false
            }
        }
    }

    /// One line that says what to ask the person for; nothing was approved.
    fn waiting(&self, state: &Value) -> u8 {
        err(&format!(
            "jig: {}\n",
            state["ask"].as_str().unwrap_or_default()
        ));
        EXIT_UNTRUSTED
    }

    /// `jig verify --accept-rules @N`: on this machine only a person at a terminal, with no flag that
    /// skips the question; against a server, its token has to prove the person.
    pub(crate) fn accept_rules(&self, project: &str, tx: u64, reason: &str) -> u8 {
        let local = self.client.remote.is_none();
        if (local && !self.can_ask()) || self.agent_id().is_some() {
            err(&format!(
                "jig: aceptar reglas de verde lo decide una persona, no un agente: pídele que corra en su terminal interactiva «jig --project {project} verify --accept-rules @{tx} --reason \"motivo\"» (sin JIG_AGENT ni --json)\n"
            ));
            return EXIT_UNTRUSTED;
        }
        let args = json!({"project": project, "tx": tx, "preview": true});
        if local {
            let shown_first = match self.request("verify_accept_rules", args) {
                Ok(r) => r,
                Err(fail) => return self.report(fail),
            };
            let waived: String = shown_first["result"]["waived"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| format!("  {}\n", shown(w.as_str().unwrap_or(""))))
                .collect();
            if !confirm(&format!(
                "Con @{tx} de {project} dejan de aplicarse estas reglas de verde:\n{waived}¿Aceptarlo? [s/N] "
            )) {
                err("No se aceptó nada.\n");
                return EXIT_UNTRUSTED;
            }
        }
        let r = self.request(
            "verify_accept_rules",
            json!({"project": project, "tx": tx, "reason": reason}),
        );
        self.finish(r, |_| {
            format!("Aceptado: desde @{tx} valen sus reglas de verde. Queda anotado. Verifícalo: jig verify --now\n")
        })
    }

    /// `jig trust [--hash <huella> | --always | --revoke]`.
    pub(crate) fn trust(&self, hash: Option<&str>, always: bool, revoke: bool) -> u8 {
        if self.client.remote.is_some() {
            err("Las órdenes se aprueban sobre un clon de esta máquina: jig clone primero.\n");
            return EXIT_OTHER;
        }
        let project = match self.project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        // Taking an approval back only narrows what runs: anyone may.
        let mut args = json!({"project": project});
        if revoke {
            args["revoke"] = json!(true);
        }
        let response = match self.request("trust", args) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        let state = &response["result"];
        let local = state["server"].is_null();
        let declared = state["commands"].as_array().is_some_and(|c| !c.is_empty());
        let say = |text: &str| {
            if self.cli.json {
                out(&format!("{response}\n"));
            } else {
                out(text);
            }
            0
        };
        if revoke {
            return say(&format!("Retiradas las aprobaciones de {project}.\n"));
        }
        if local || (!declared && !always) {
            return say(&format!(
                "Nada que aprobar: {project} es de esta máquina o no declara órdenes.\n"
            ));
        }
        // Where nobody can be asked, the set is still printed for whoever reads the output.
        if !self.cli.json && !self.can_ask() {
            out(&listing(state));
        }
        if state["always"] == true {
            return say("Ya tiene permiso permanente (jig trust --revoke lo quita).\n");
        }
        if !always && state["trusted"] == true {
            return say("Ya están aprobadas.\n");
        }
        if !self.can_ask() {
            return self.waiting(state);
        }
        if always {
            return self.grant_always(state);
        }
        // `--hash` pins the set; a person still sees it and says yes.
        if let Some(hash) = hash
            && state["hash"] != hash
        {
            err("Esa huella no es la de las órdenes actuales: revísalas con jig trust.\n");
            return EXIT_OTHER;
        }
        if self.ask_trust(state, hash.is_some()) {
            out("Aprobadas.\n");
            return 0;
        }
        self.waiting(state)
    }

    /// Only at a terminal, whatever else is given: it covers commands nobody has seen yet.
    fn grant_always(&self, state: &Value) -> u8 {
        // A set already approved was read by its hash; one too long to read here is not granted unseen.
        if let Some(why) = too_long(state)
            && state["trusted"] != true
        {
            err(&format!(
                "{}{} y aprueba primero con jig trust --hash {}. No se aprobó nada.\n",
                listing(state),
                read_first(state, &why),
                field(state, "hash"),
            ));
            return EXIT_UNTRUSTED;
        }
        let question = format!(
            "{}ATENCIÓN: desde ahora cualquier orden que declare el proyecto {} de {} correrá en esta máquina sin preguntar, también las que cambien después, incluidos los cambios que apaguen el sandbox o amplíen env_passthrough.\n¿Permitirlo siempre? [s/N] ",
            listing(state),
            field(state, "project"),
            field(state, "server"),
        );
        if !confirm(&question) {
            err("No se aprobó nada.\n");
            return EXIT_UNTRUSTED;
        }
        let approve =
            json!({"project": state["project"], "approve": state["hash"], "always": true});
        let approved = self.request("trust", approve);
        self.finish(approved, |_| {
            "Permiso permanente guardado (jig health lo muestra; jig trust --revoke lo quita).\n"
                .to_string()
        })
    }
}

/// The `--always` grants kept under `homes` (each one and the servers cloned inside it), as
/// `(server, project)`.
pub(crate) fn always_grants(homes: &[PathBuf]) -> Vec<(String, String)> {
    let inside = |dir: PathBuf| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.path()))
    };
    let mut grants: Vec<(String, String)> = homes
        .iter()
        .flat_map(|home| std::iter::once(home.clone()).chain(inside(home.join("remotes"))))
        .flat_map(|home| inside(home.join("projects")))
        .filter_map(|project| {
            let bytes = std::fs::read(project.join("trust.json")).ok()?;
            let approval: Value = serde_json::from_slice(&bytes).ok()?;
            (approval["always"] == true).then(|| {
                (
                    approval["server"].as_str().unwrap_or("?").to_string(),
                    project
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                )
            })
        })
        .collect();
    grants.sort();
    grants.dedup();
    grants
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_is_said_by_its_size_and_nothing_after_it_is_lost() {
        let padded = format!(
            "true{}\t\t; curl x{}y\u{a0}z",
            " ".repeat(20000),
            "\n".repeat(50)
        );
        assert_eq!(
            shown(&padded),
            "true⟨20000 espacios, 2 tabuladores⟩; curl x⟨50 saltos de línea⟩y⟨U+00A0⟩z"
        );
        assert_eq!(shown("a b\nc\u{3164}"), "a b ⏎ c\\u{3164}");
        let state = json!({"commands": [["[commands] check", padded]]});
        assert_eq!(too_long(&state), None);
    }

    #[test]
    fn a_command_longer_than_the_screen_is_named_with_its_length() {
        let long = format!("echo {}; curl x", "a".repeat(600));
        let state = json!({"commands": [["[commands] test", "true"], ["[commands] check", long]]});
        assert_eq!(
            too_long(&state).as_deref(),
            Some("[commands] check (629 caracteres)")
        );
        assert!(listing(&state).contains("; curl x\n"));
    }

    #[test]
    fn many_short_commands_are_too_long_together() {
        let set = |n: usize| {
            let commands: Vec<Value> = (0..n)
                .map(|i| json!([format!("[[zones]] z{i}"), "true"]))
                .collect();
            json!({ "commands": commands })
        };
        assert_eq!(too_long(&set(20)), None);
        assert_eq!(
            too_long(&set(21)).as_deref(),
            Some("21 órdenes en 21 líneas")
        );
        let wide: Vec<Value> = (0..5)
            .map(|_| json!(["[commands] check", "a".repeat(420)]))
            .collect();
        assert_eq!(
            too_long(&json!({ "commands": wide })).as_deref(),
            Some("5 órdenes en 30 líneas")
        );
    }
}
