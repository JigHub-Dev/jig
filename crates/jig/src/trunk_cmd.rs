//! `jig trunk` and `jig graft`: more than one trunk per project (petition P1).
//! `jig trunk create|list|show|close` and `jig graft <tronco@N> "motivo"`.

use serde_json::{Value, json};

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
    /// `jig graft <source> "motive" [--squash] [--again]`.
    Graft {
        source: String,
        motive: String,
        squash: bool,
        again: bool,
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
        } = cmd
        {
            let Some(folder) = self.folder.as_ref().map(|f| f.folder.clone()) else {
                err(
                    "jig graft se hace desde una carpeta de trabajo atada al tronco de destino (jig start \"tarea\" --trunk <destino>).\n",
                );
                return crate::EXIT_USAGE;
            };
            let r = self.request(
                "graft",
                json!({"folder": folder, "agent": agent, "source": source, "motive": motive, "squash": squash, "again": again, "author": self.cli.author, "dry_run": self.cli.dry_run}),
            );
            let conflicted = matches!(&r, Err(crate::Fail::Server { error, .. }) if error["details"]["reason"] == "graft_conflict");
            let shown = self.finish(r, grafted);
            return if conflicted { 3 } else { shown };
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
                let r = self.request(
                    "trunk_create",
                    json!({"project": project, "name": name, "origin": from, "purpose": purpose, "keep": keep, "agent": agent}),
                );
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
    if r["dry_run"] == true {
        let paths: Vec<&str> = r["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["path"].as_str())
            .collect();
        return if r["clean"] == true {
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
    }
    let n = r["grafted"].as_array().map_or(0, Vec::len);
    format!(
        "Injertado {} .. {} en {}: {} cambio(s) entrados (último @{}){}.\n{}Siguiente paso: {}\n",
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
                again: false
            }
        );
        assert!(
            p("graft", &["v1@3"], Flags::default()).is_err(),
            "el motivo es obligatorio"
        );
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
