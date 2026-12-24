//! `jig trunk` and `jig graft`: more than one trunk per project (petition P1).
//! `jig trunk create|list|show|close` and `jig graft <tronco@N> "motivo"`.

use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use serde_json::{Value, json};

use crate::client::{Client, new_request_id};
use crate::{App, err};

/// Usage of `jig trunk`.
pub const USAGE: &str = "uso: jig trunk create <nombre> --from <tronco@N> --purpose \"para qué\" [--keep-open]\n     jig trunk list\n     jig trunk show <nombre> [--to <tronco>]\n     jig trunk close <nombre> [--grafted-to <tronco>] [--reason \"por qué\"]";

/// Usage of `jig graft`.
pub const GRAFT_USAGE: &str = "uso: jig graft <tronco@N | tronco@A..tronco@B> \"motivo\" [--squash] [--again]  (desde una carpeta atada al tronco de destino)";

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum TrunkCmd {
    /// `jig trunk create <name> --from <tronco@N> --purpose "…" [--keep-open]`.
    Create {
        name: String,
        from: Option<String>,
        purpose: String,
        keep: bool,
    },
    /// `jig trunk list`.
    List,
    /// `jig trunk show <name> [--to <trunk>]`.
    Show { name: String, to: Option<String> },
    /// `jig trunk close <name> [--grafted-to <trunk>] [--reason "…"]`.
    Close {
        name: String,
        grafted_to: Option<String>,
        reason: Option<String>,
    },
    /// `jig graft <source> "motive" [--squash] [--again] [--notes -]`.
    Graft {
        source: String,
        motive: String,
        squash: bool,
        again: bool,
        notes_file: Option<String>,
    },
}

/// The flags only these commands use.
#[derive(Debug, Default)]
pub struct Flags {
    purpose: Option<String>,
    grafted_to: Option<String>,
    pub(crate) reason: Option<String>,
    keep: bool,
    squash: bool,
    again: bool,
    /// `--notes -` or `--notes-file`, which the general parser takes.
    pub(crate) notes_file: Option<String>,
}

impl Flags {
    /// Consumes `flag` (and its value) when it is one of ours.
    pub fn accept(
        &mut self,
        flag: &str,
        rest: &mut std::slice::Iter<'_, String>,
    ) -> Result<bool, String> {
        match flag {
            "--purpose" => {
                self.purpose = Some(rest.next().cloned().ok_or("--purpose necesita un texto")?);
            }
            "--grafted-to" => {
                self.grafted_to = Some(
                    rest.next()
                        .cloned()
                        .ok_or("--grafted-to necesita un tronco")?,
                );
            }
            "--reason" => {
                self.reason = Some(rest.next().cloned().ok_or("--reason necesita un texto")?);
            }
            // `--keep` already means "how many backups" for `jig backup`: this one takes no value.
            "--keep-open" => self.keep = true,
            "--squash" => self.squash = true,
            "--again" => self.again = true,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Whether `name` starts one of our commands.
pub fn is_ours(name: &str) -> bool {
    matches!(name, "trunk" | "graft")
}

/// Parses one of our commands; `from` and `to` are the `--from` and `--to` the general parser took.
pub fn parse(
    name: &str,
    rest: &[String],
    flags: Flags,
    from: Option<String>,
    to: Option<String>,
) -> Result<TrunkCmd, String> {
    match (name, rest) {
        ("graft", [source, motive @ ..]) if !motive.is_empty() => Ok(TrunkCmd::Graft {
            source: source.clone(),
            motive: motive.join(" "),
            squash: flags.squash,
            again: flags.again,
            notes_file: flags.notes_file,
        }),
        ("graft", _) => Err(GRAFT_USAGE.into()),
        ("trunk", [sub, n]) if sub == "create" => {
            match flags.purpose.filter(|p| !p.trim().is_empty()) {
                Some(purpose) => Ok(TrunkCmd::Create {
                    name: n.clone(),
                    from,
                    purpose,
                    keep: flags.keep,
                }),
                None => Err(format!(
                    "un tronco tiene un propósito: pasa --purpose \"para qué sirve\"\n{USAGE}"
                )),
            }
        }
        ("trunk", [sub]) if sub == "list" => Ok(TrunkCmd::List),
        ("trunk", [sub, n]) if sub == "show" => Ok(TrunkCmd::Show {
            name: n.clone(),
            to,
        }),
        ("trunk", [sub, n]) if sub == "close" => Ok(TrunkCmd::Close {
            name: n.clone(),
            grafted_to: flags.grafted_to,
            reason: flags.reason,
        }),
        _ => Err(USAGE.into()),
    }
}

impl App {
    /// Runs `jig trunk` or `jig graft`.
    pub(crate) fn trunk(&self, cmd: &TrunkCmd) -> u8 {
        let agent = self.agent_id();
        if let TrunkCmd::Graft {
            source,
            motive,
            squash,
            again,
            notes_file,
        } = cmd
        {
            let Some(folder) = self.folder.as_ref().map(|f| f.folder.clone()) else {
                err(
                    "jig graft se hace desde una carpeta de trabajo atada al tronco de destino (jig start \"tarea\" --trunk <destino>).\n",
                );
                return crate::EXIT_USAGE;
            };
            let read = |f: &str| {
                crate::notes_source(f, self.folder.as_ref())
                    .and_then(|f| crate::dossier_cmd::read_notes(&f))
            };
            let notes = match notes_file.as_deref().map(read).transpose() {
                Ok(notes) => notes,
                Err(message) => {
                    err(&format!("{message}\n"));
                    return crate::EXIT_USAGE;
                }
            };
            let r = self.request(
                "graft",
                json!({"folder": folder, "agent": agent, "source": source, "motive": motive, "squash": squash, "again": again, "notes": notes, "author": self.cli.author, "dry_run": self.cli.dry_run, "review": self.cli.review, "review_reason": self.cli.review_reason}),
            );
            let conflicted = matches!(&r, Err(crate::Fail::Server { error, .. }) if error["details"]["reason"] == "graft_conflict");
            let pending = crate::approval_cmd::is_pending(&r);
            let shown = self.finish(r, grafted);
            return if conflicted {
                3
            } else if shown == 0 && pending {
                crate::approval_cmd::EXIT_PENDING
            } else {
                shown
            };
        }
        let project = match self.project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        match cmd {
            TrunkCmd::Create {
                name,
                from,
                purpose,
                keep,
            } => {
                // Said on stderr, so `--json` stays whole.
                let watch = self.announce_first_trunk_copy(&project);
                let r = self.request(
                    "trunk_create",
                    json!({"project": project, "name": name, "origin": from, "purpose": purpose, "keep": keep, "agent": agent}),
                );
                drop(watch);
                self.finish(r, created)
            }
            TrunkCmd::List => {
                let r = self.request("trunks", json!({"project": project}));
                self.finish(r, list)
            }
            TrunkCmd::Show { name, to } => {
                let r = self.request(
                    "trunks",
                    json!({"project": project, "name": name, "to": to}),
                );
                self.finish(r, show)
            }
            TrunkCmd::Close {
                name,
                grafted_to,
                reason,
            } => {
                let r = self.request(
                    "trunk_close",
                    json!({"project": project, "name": name, "grafted_to": grafted_to, "reason": reason, "agent": agent}),
                );
                self.finish(r, closed)
            }
            TrunkCmd::Graft { .. } => crate::EXIT_USAGE,
        }
    }
}

impl App {
    /// Before the first extra trunk of a project: says what the one-time copy is, and keeps saying
    /// how far it is until what it returns is dropped. Nothing when there is no copy to take.
    fn announce_first_trunk_copy(&self, project: &str) -> Option<Sender<()>> {
        // With `--server` written the trunk is the server's, and nothing of the copy here is touched.
        if self.client.remote.is_some() || self.client.upstream.is_some() {
            return None;
        }
        let args = json!({"project": project, "plan": true});
        let reply = self
            .client
            .call(&new_request_id(), "trunks", args.clone())
            .ok()?;
        let plan = reply["result"]["first_trunk_copy"].as_object()?;
        let dest = self.client.home.join("backups-before-trunks");
        err(&copy_warning(
            plan.get("files").and_then(Value::as_u64).unwrap_or(0),
            plan.get("bytes").and_then(Value::as_u64).unwrap_or(0),
            &dest.display().to_string(),
        ));
        let (socket, home) = (self.client.socket.clone(), self.client.home.clone());
        let (stop, stopped) = channel::<()>();
        std::thread::spawn(move || {
            // A connection of its own: the main one is waiting for the answer of `trunk_create`.
            let client = Client {
                socket,
                home,
                autostart: false,
                remote: None,
                upstream: None,
            };
            while stopped.recv_timeout(EVERY) == Err(RecvTimeoutError::Timeout) {
                let Ok(reply) = client.call_once(&new_request_id(), "trunks", args.clone()) else {
                    continue;
                };
                if let Some(line) = copy_line(&reply["result"]["first_trunk_copy"]) {
                    err(&line);
                }
            }
        });
        Some(stop)
    }
}

/// How often the progress of the copy is said.
const EVERY: Duration = Duration::from_secs(3);

fn copy_warning(files: u64, bytes: u64, dest: &str) -> String {
    format!(
        "Primer tronco extra de este proyecto: antes se copia su almacén, una sola vez ({files} archivos, {} MiB) a {dest}. Puede tardar varios minutos.\n",
        bytes.div_ceil(1 << 20)
    )
}

/// The line for a running copy; `None` when the answer says of none.
fn copy_line(state: &Value) -> Option<String> {
    let n = |key: &str| state[key].as_u64();
    let (copied, files) = (n("copied")?, n("files")?);
    let (checked, manifests) = (n("manifests_checked")?, n("manifests")?);
    Some(if manifests == 0 {
        format!("Copiando el almacén: {copied} de {files} archivos.\n")
    } else {
        format!("Comprobando la copia: {checked} de {manifests} manifiestos.\n")
    })
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn created(r: &Value) -> String {
    let mut out = format!(
        "Tronco {} creado desde {}@{} (su @1 tiene el árbol de ese cambio; no se copió contenido).\n",
        s(r, "trunk"),
        s(&r["origin"], "trunk"),
        r["origin"]["tx"].as_u64().unwrap_or(0),
    );
    if let Some(b) = r["backup"].as_str() {
        out.push_str(&format!(
            "Primer tronco extra: el proyecto pasó al formato 3 (un jigd anterior ya no lo abre). Copia previa en {b}.\n"
        ));
    }
    if let Some(i) = r["info_before"].as_str() {
        out.push_str(&format!("El project.json anterior quedó en {i}.\n"));
    }
    out.push_str(&format!("Siguiente paso: {}\n", s(r, "next")));
    out
}

fn state_word(row: &Value) -> String {
    if s(row, "state") == "cerrado" {
        format!(
            "cerrado ({}{})",
            row["closed_reason"].as_str().unwrap_or("done"),
            row["grafted_to"]
                .as_str()
                .map(|t| format!(" en {t}"))
                .unwrap_or_default()
        )
    } else {
        "abierto".to_string()
    }
}

fn list(r: &Value) -> String {
    let mut out = String::new();
    for t in r["trunks"].as_array().into_iter().flatten() {
        let origin = match t["origin"].as_object() {
            Some(o) => format!(
                "desde {}@{}",
                o.get("trunk").and_then(Value::as_str).unwrap_or(""),
                o.get("tx").and_then(Value::as_u64).unwrap_or(0)
            ),
            None => "el tronco del proyecto".to_string(),
        };
        out.push_str(&format!(
            "{}\t{}\tpunta @{}\t@verde {}\t{}\t{}\n",
            s(t, "name"),
            state_word(t),
            t["tip"].as_u64().unwrap_or(0),
            t["green"]
                .as_u64()
                .map_or("-".to_string(), |g| format!("@{g}")),
            origin,
            s(t, "purpose"),
        ));
    }
    out.push_str(&format!(
        "{} abiertos de {} permitidos.\nSiguiente paso: {}\n",
        r["open"],
        r["max"],
        s(r, "next")
    ));
    out
}

fn show(r: &Value) -> String {
    let t = &r["trunk_detail"];
    let mut out = format!(
        "{}\t{}\tpunta @{}\t{}\n",
        s(t, "name"),
        state_word(t),
        t["tip"].as_u64().unwrap_or(0),
        s(t, "purpose")
    );
    if let Some(by) = t["created_by"].as_str() {
        out.push_str(&format!("Creado por {by}.\n"));
    }
    let p = &r["pending_graft"];
    let ranges: Vec<String> = p["ranges"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| {
            let (a, b) = (
                x["from"].as_u64().unwrap_or(0),
                x["to"].as_u64().unwrap_or(0),
            );
            if a == b {
                format!("@{a}")
            } else {
                format!("@{a}..@{b}")
            }
        })
        .collect();
    out.push_str(&format!(
        "Pendiente de injertar en {}: {}.\n",
        s(p, "to"),
        if ranges.is_empty() {
            "nada".to_string()
        } else {
            ranges.join(", ")
        }
    ));
    for g in r["grafted_to"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  injertado en {}@{} ({}@{}..{}{}{})\n",
            s(g, "trunk"),
            g["tx"].as_u64().unwrap_or(0),
            s(t, "name"),
            g["from"].as_u64().unwrap_or(0),
            g["to"].as_u64().unwrap_or(0),
            if g["squash"] == true { ", en uno" } else { "" },
            if g["exact"] == true { ", exacto" } else { "" },
        ));
    }
    out.push_str(&format!("Siguiente paso: {}\n", s(r, "next")));
    out
}

fn closed(r: &Value) -> String {
    let freed = r["freed_folders"].as_array().map_or(0, Vec::len);
    format!(
        "Tronco {} cerrado ({}{}). Las lecturas siguen; {} carpeta(s) liberadas.\nSiguiente paso: {}\n",
        s(r, "trunk"),
        s(r, "reason"),
        r["grafted_to"]
            .as_str()
            .map(|t| format!(", injertado en {t}"))
            .unwrap_or_default(),
        freed,
        s(r, "next"),
    )
}

fn grafted(r: &Value) -> String {
    if r["pending"] == true {
        return crate::approval_cmd::render_pending(r);
    }
    if r["dry_run"] == true {
        let paths: Vec<&str> = r["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["path"].as_str())
            .collect();
        let verdict = if r["clean"] == true {
            format!(
                "Prueba: {} .. {} entraría en {} sin chocar. No se tocó nada.\n",
                s(r, "from"),
                s(r, "to"),
                s(r, "trunk")
            )
        } else {
            format!(
                "Prueba: chocaría en {} ({}). No se tocó nada.\n",
                s(r, "clashes_at"),
                paths.join(", ")
            )
        };
        return verdict + &crate::render_verify::warning_lines(r);
    }
    let n = r["grafted"].as_array().map_or(0, Vec::len);
    // A range that entered one step at a time says its warnings on each step.
    let mut warnings = crate::render_verify::warning_lines(r);
    for step in r["grafted"].as_array().into_iter().flatten() {
        warnings.push_str(&crate::render_verify::warning_lines(step));
    }
    format!(
        "Injertado {} .. {} en {}: {} cambio(s) entrados (último @{}){}.\n{}{warnings}Siguiente paso: {}\n",
        s(r, "from"),
        s(r, "to"),
        s(r, "trunk"),
        n,
        r["tx"].as_u64().unwrap_or(0),
        if r["exact"] == true {
            ", exactos"
        } else {
            ", con ediciones tuyas"
        },
        crate::render::unchecked_line(r),
        s(r, "next"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str, args: &[&str], flags: Flags) -> Result<TrunkCmd, String> {
        let rest: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(name, &rest, flags, Some("principal@50".into()), None)
    }

    #[test]
    fn the_copy_before_the_first_trunk_is_announced_and_followed() {
        assert_eq!(
            copy_warning(1200, (5 << 20) + 1, "/h/backups-before-trunks"),
            "Primer tronco extra de este proyecto: antes se copia su almacén, una sola vez (1200 archivos, 6 MiB) a /h/backups-before-trunks. Puede tardar varios minutos.\n"
        );
        let state = |checked: u64, manifests: u64| serde_json::json!({"files": 10, "bytes": 1, "copied": 4, "manifests": manifests, "manifests_checked": checked});
        assert_eq!(
            copy_line(&state(0, 0)).unwrap(),
            "Copiando el almacén: 4 de 10 archivos.\n"
        );
        assert_eq!(
            copy_line(&state(2, 7)).unwrap(),
            "Comprobando la copia: 2 de 7 manifiestos.\n"
        );
        assert_eq!(
            copy_line(&serde_json::json!({"files": 10, "bytes": 1})),
            None
        );
        assert_eq!(copy_line(&Value::Null), None);
    }

    #[test]
    fn the_subcommands_parse() {
        let flags = Flags {
            purpose: Some("mantenimiento 1.x".into()),
            ..Flags::default()
        };
        assert_eq!(
            p("trunk", &["create", "v1"], flags).unwrap(),
            TrunkCmd::Create {
                name: "v1".into(),
                from: Some("principal@50".into()),
                purpose: "mantenimiento 1.x".into(),
                keep: false
            }
        );
        assert!(
            p("trunk", &["create", "v1"], Flags::default()).is_err(),
            "falta --purpose"
        );
        assert_eq!(
            p("trunk", &["list"], Flags::default()).unwrap(),
            TrunkCmd::List
        );
        assert!(matches!(
            p("trunk", &["close", "v1"], Flags::default()),
            Ok(TrunkCmd::Close { .. })
        ));
        assert!(p("trunk", &[], Flags::default()).is_err());
        assert_eq!(
            p(
                "graft",
                &["v1@3", "arreglo", "de", "v1"],
                Flags {
                    squash: true,
                    ..Flags::default()
                }
            )
            .unwrap(),
            TrunkCmd::Graft {
                source: "v1@3".into(),
                motive: "arreglo de v1".into(),
                squash: true,
                again: false,
                notes_file: None
            }
        );
        assert!(
            p("graft", &["v1@3"], Flags::default()).is_err(),
            "el motivo es obligatorio"
        );
    }

    #[test]
    fn a_graft_says_its_warnings_as_a_land_does() {
        let warning = serde_json::json!({"code": "scan_warn", "message": "notas, línea 1: keys", "next": "x"});
        let line = "Aviso (scan_warn): notas, línea 1: keys. x\n";
        for r in [
            serde_json::json!({"grafted": [{"tx": 8}], "warnings": [warning]}),
            serde_json::json!({"grafted": [{"tx": 8, "warnings": [warning]}]}),
            serde_json::json!({"dry_run": true, "clean": true, "warnings": [warning]}),
        ] {
            let text = grafted(&r);
            assert_eq!(text.matches(line).count(), 1, "{text}");
        }
    }

    #[test]
    fn a_graft_says_it_entered_untested() {
        let text = grafted(&serde_json::json!({
            "grafted": [{"tx": 8}], "tx": 8, "checked": false, "check_skipped": "server_exec_off"
        }));
        assert!(
            text.contains("\nEntró @8 sin probar: este proyecto no puede ejecutar"),
            "{text}"
        );
    }
}
