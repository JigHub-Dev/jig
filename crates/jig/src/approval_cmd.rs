// lang:file
//! Commands of contract F5: `jig approvals`, `approve`, `reject`, `reclaim` and `dash`, plus the
//! text of a `land` that waits for a person.

use jig_types::{msg, tr};
use std::process::{Command as Process, Stdio};

use serde_json::{Value, json};

use crate::{App, EXIT_USAGE, err, out};

/// Exit code of a `land` that waits for a person (contract F5 §1.3).
pub const EXIT_PENDING: u8 = 6;

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum ApprovalCmd {
    /// `jig approvals [--all]`.
    List { all: bool },
    /// `jig approve <id> [--by name]`.
    Approve { id: String, by: Option<String> },
    /// `jig reject <id> "reason" [--by name]`.
    Reject {
        id: String,
        reason: String,
        by: Option<String>,
    },
    /// `jig reclaim <id>`.
    Reclaim { id: String },
    /// `jig dash [--port N] [--print-token] [--no-open]`.
    Dash {
        port: Option<u16>,
        print_token: bool,
        no_open: bool,
    },
}

/// The flags only these commands use.
#[derive(Debug, Default)]
pub struct Flags {
    all: bool,
    by: Option<String>,
    port: Option<u16>,
    print_token: bool,
    no_open: bool,
}

impl Flags {
    /// `--by`, also the dimension of `jig stats --by`.
    pub fn by(&self) -> Option<&str> {
        self.by.as_deref()
    }

    /// Whether `--all` was given (also used by `jig diff --all`).
    pub fn all(&self) -> bool {
        self.all
    }

    /// Consumes `flag` (and its value) when it is one of ours.
    pub fn accept(
        &mut self,
        flag: &str,
        rest: &mut std::slice::Iter<'_, String>,
    ) -> Result<bool, String> {
        match flag {
            "--all" => self.all = true,
            "--print-token" => self.print_token = true,
            "--no-open" => self.no_open = true,
            "--by" => {
                self.by = Some(rest.next().cloned().ok_or_else(|| {
                    msg!(es: "--by necesita un nombre", en: "--by needs a name")
                        .get()
                        .to_string()
                })?);
            }
            "--port" => {
                self.port = Some(
                    rest.next()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| msg!(es: "--port necesita un número de puerto", en: "--port needs a port number").get().to_string())?,
                );
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Whether `name` is one of our commands.
pub fn is_ours(name: &str) -> bool {
    matches!(
        name,
        "approvals" | "approve" | "reject" | "reclaim" | "dash"
    )
}

/// Parses one of our commands.
pub fn parse(name: &str, rest: &[String], flags: &Flags) -> Result<ApprovalCmd, String> {
    match (name, rest) {
        ("approvals", []) => Ok(ApprovalCmd::List { all: flags.all }),
        ("approve", [id]) => Ok(ApprovalCmd::Approve {
            id: id.clone(),
            by: flags.by.clone(),
        }),
        ("reject", [id, reason @ ..]) if !reason.is_empty() => Ok(ApprovalCmd::Reject {
            id: id.clone(),
            reason: reason.join(" "),
            by: flags.by.clone(),
        }),
        ("reclaim", [id]) => Ok(ApprovalCmd::Reclaim { id: id.clone() }),
        ("dash", []) => Ok(ApprovalCmd::Dash {
            port: flags.port,
            print_token: flags.print_token,
            no_open: flags.no_open,
        }),
        ("approvals", _) => Err(msg!(es: "uso: jig approvals [--all]", en: "usage: jig approvals [--all]").get().into()),
        ("approve", _) => Err(msg!(es: "uso: jig approve <A3> [--by nombre]", en: "usage: jig approve <A3> [--by name]").get().into()),
        ("reject", _) => {
            Err(msg!(es: "uso: jig reject <A3> \"motivo\" [--by nombre] (el motivo es obligatorio)", en: "usage: jig reject <A3> \"reason\" [--by name] (the reason is required)").get().into())
        }
        ("reclaim", _) => Err(msg!(es: "uso: jig reclaim <A3>", en: "usage: jig reclaim <A3>").get().into()),
        _ => Err(msg!(es: "uso: jig dash [--port N] [--print-token] [--no-open]", en: "usage: jig dash [--port N] [--print-token] [--no-open]").get().into()),
    }
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn state_name(state: &str) -> &str {
    match state {
        "pending" => msg!(es: "espera a una persona", en: "waiting for a person").get(),
        "approved" => msg!(es: "aprobado, entrando", en: "approved, landing").get(),
        "landed" => msg!(es: "entró", en: "landed").get(),
        "rejected" => msg!(es: "rechazado", en: "rejected").get(),
        "blocked" => {
            msg!(es: "aprobado pero no pudo entrar", en: "approved but could not land").get()
        }
        other => other,
    }
}

fn reason_line(r: &Value) -> String {
    match s(r, "kind") {
        "zone" => {
            let paths: Vec<&str> = r["matched_paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(4)
                .collect();
            tr!(
                es: "toca la zona «{}» ({})",
                en: "touches the zone “{}” ({})",
                s(r, "zone"),
                paths.join(", ")
            )
        }
        "command" => tr!(
            es: "cambia el comando {}: «{}» pasa a «{}»",
            en: "changes the command {}: “{}” becomes “{}”",
            s(r, "what"),
            s(r, "from"),
            s(r, "to")
        ),
        "policy" => msg!(es: "cambia las reglas de aprobación del proyecto", en: "changes the approval rules of the project").get().into(),
        "review" => tr!(es: "el autor pidió revisión: «{}»", en: "the author asked for review: “{}”", s(r, "reason")),
        "config" => {
            let keys: Vec<&str> = r["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(6)
                .collect();
            tr!(
                es: "cambia ajustes de jig.toml que ejecutan algo o relajan una protección ({})",
                en: "changes jig.toml settings that run something or relax a protection ({})",
                keys.join(", ")
            )
        }
        other => other.to_string(),
    }
}

/// The answer of a `land` that waits for a person.
pub fn render_pending(r: &Value) -> String {
    let id = s(r, "approval");
    let mut text = tr!(
        es: "Pendiente de aprobación de una persona ({id}); tu cambio no entró y sigue guardado.\n",
        en: "Waiting for a person’s approval ({id}); your change did not land and is still saved.\n"
    );
    for reason in r["reasons"].as_array().into_iter().flatten() {
        text.push_str(&format!("  - {}\n", reason_line(reason)));
    }
    text.push_str(&tr!(
        es: "Tu carpeta {} quedó libre: sigue con otra cosa (jig start \"otra tarea\"). \
Cuando una persona decida, `jig approvals` te lo dice; si lo rechaza, `jig reclaim {id}` lo trae de vuelta.\n",
        en: "Your folder {} is free: carry on with something else (jig start \"another task\"). \
When a person decides, `jig approvals` tells you; if they reject it, `jig reclaim {id}` brings it back.\n",
        s(r, "folder")
    ));
    if r["requested_by_author"] == true {
        text.push_str(&tr!(
            es: "Para retirarlo: `jig reject {id} \"lo retiro\"` y, si quieres seguir con él, `jig reclaim {id}`.\n",
            en: "To withdraw it: `jig reject {id} \"withdrawn\"` and, if you want to keep working on it, `jig reclaim {id}`.\n"
        ));
    }
    text
}

/// Whether a `land` result is a pending one.
pub fn is_pending(response: &Result<Value, crate::Fail>) -> bool {
    matches!(response, Ok(r) if r["result"]["pending"] == true)
}

/// The decisions an agent has not read yet, as lines for `start` and `status`.
pub fn notices(r: &Value) -> String {
    let list = r.get("approvals").and_then(Value::as_array);
    let mut text = String::new();
    let mut decided = false;
    for a in list.into_iter().flatten() {
        let id = s(a, "id");
        let note = a.get("note").and_then(Value::as_str).unwrap_or("");
        let line = match s(a, "state") {
            "rejected" => tr!(
                es: "Una persona rechazó tu cambio {id} («{}»): {note}. `jig reclaim {id}` lo trae a tu carpeta.\n",
                en: "A person rejected your change {id} (“{}”): {note}. `jig reclaim {id}` brings it to your folder.\n",
                s(a, "motive")
            ),
            "blocked" => tr!(
                es: "Tu cambio {id} («{}») fue aprobado pero no pudo entrar: {}. `jig reclaim {id}` lo trae a tu carpeta.\n",
                en: "Your change {id} (“{}”) was approved but could not land: {}. `jig reclaim {id}` brings it to your folder.\n",
                s(a, "motive"),
                a["report"].as_str().unwrap_or(msg!(es: "mira jig approvals", en: "see jig approvals").get())
            ),
            "landed" => tr!(
                es: "Una persona aprobó tu cambio {id} («{}») y entró como @{}.\n",
                en: "A person approved your change {id} (“{}”) and it landed as @{}.\n",
                s(a, "motive"),
                n(a, "tx")
            ),
            "pending" => {
                let asked = if a["requested_by_author"] == true {
                    msg!(es: " (pediste revisión)", en: " (you asked for review)").get()
                } else {
                    ""
                };
                text.push_str(&tr!(
                    es: "Tu cambio {id} («{}») sigue esperando a una persona{asked}.\n",
                    en: "Your change {id} (“{}”) is still waiting for a person{asked}.\n",
                    s(a, "motive")
                ));
                continue;
            }
            _ => continue,
        };
        decided = true;
        text.push_str(&line);
    }
    if decided {
        text.push_str(msg!(es: "(`jig approvals` los marca como leídos.)\n", en: "(`jig approvals` marks them as read.)\n").get());
    }
    text
}

fn list_text(r: &Value) -> String {
    let list = r["approvals"].as_array().map_or(&[][..], Vec::as_slice);
    if list.is_empty() {
        return msg!(es: "No hay cambios con aprobación.\n", en: "No changes with approval.\n")
            .get()
            .into();
    }
    let mut text = String::new();
    for a in list {
        text.push_str(&tr!(
            es: "{} [{}] «{}» · {} · {} archivos\n",
            en: "{} [{}] “{}” · {} · {} files\n",
            s(a, "id"),
            state_name(s(a, "state")),
            s(a, "motive"),
            a["agent"].as_str().unwrap_or(msg!(es: "agente", en: "agent").get()),
            n(a, "files_total")
        ));
        for reason in a["reasons"].as_array().into_iter().flatten() {
            text.push_str(&format!("    {}\n", reason_line(reason)));
        }
        if let Some(d) = a["decision"].as_object()
            && let Some(by) = d.get("by").and_then(Value::as_str)
        {
            let note = d.get("reason").and_then(Value::as_str).unwrap_or("");
            text.push_str(&tr!(
                es: "    decidió {by}{}\n",
                en: "    decided by {by}{}\n",
                if note.is_empty() {
                    String::new()
                } else {
                    format!(": {note}")
                }
            ));
        }
        if let Some(tx) = a["tx"].as_u64() {
            text.push_str(&tr!(es: "    entró como @{tx}\n", en: "    landed as @{tx}\n"));
        }
        if let Some(report) = a["report"]["message"].as_str() {
            text.push_str(
                &tr!(es: "    no pudo entrar: {report}\n", en: "    could not land: {report}\n"),
            );
        }
    }
    text
}

fn who() -> String {
    std::env::var("USER")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| "persona".into())
}

impl App {
    /// Runs one of the F5 commands.
    pub(crate) fn approval(&self, cmd: &ApprovalCmd) -> u8 {
        let agent = self.agent_id();
        match cmd {
            ApprovalCmd::List { all } => {
                let project = match self.project() {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                // An agent reads (and so acknowledges) its own decisions; a person with --all sees everyone's.
                let mine = if *all { None } else { agent.clone() };
                let r = self.request(
                    "approvals",
                    json!({"project": project, "agent": mine, "ack": mine.is_some(), "state": if *all { "all" } else { "open" }}),
                );
                self.finish(r, list_text)
            }
            ApprovalCmd::Approve { id, by } => {
                let project = match self.project() {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                // An agent also says who answers for it: that party may not decide its own changes.
                let responsible = agent.as_ref().and_then(|_| self.declared_responsible());
                let r = self.request(
                    "approve",
                    json!({"project": project, "id": id, "by": by.clone().unwrap_or_else(who), "agent": agent, "responsible": responsible}),
                );
                let blocked = match &r {
                    Ok(v) if v["result"]["state"] == "blocked" => Some(
                        v["result"]["report"]["code"]
                            .as_str()
                            .unwrap_or("")
                            .to_string(),
                    ),
                    _ => None,
                };
                let shown = self.finish(r, decision_text);
                match (shown, blocked.as_deref()) {
                    (0, Some("Conflict")) => 3,
                    (0, Some("CheckFailed")) => 4,
                    (0, Some(_)) => 1,
                    (code, _) => code,
                }
            }
            ApprovalCmd::Reject { id, reason, by } => {
                let project = match self.project() {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                let r = self.request(
                    "reject",
                    json!({"project": project, "id": id, "by": by.clone().unwrap_or_else(who), "reason": reason, "agent": agent}),
                );
                self.finish(r, decision_text)
            }
            ApprovalCmd::Reclaim { id } => {
                let Some(folder) = self.folder.as_ref() else {
                    err(msg!(
                        es: "Esta carpeta no es de trabajo de jig: usa jig start \"tarea\" y desde ahí jig reclaim.\n",
                        en: "This folder is not a jig work folder: use jig start \"task\" and run jig reclaim from there.\n"
                    )
                    .get());
                    return EXIT_USAGE;
                };
                let r = self.request(
                    "reclaim",
                    json!({"folder": folder.folder, "agent": agent, "id": id}),
                );
                self.finish(r, reclaim_text)
            }
            ApprovalCmd::Dash {
                port,
                print_token,
                no_open,
            } => self.dash(*port, *print_token, *no_open),
        }
    }

    fn dash(&self, port: Option<u16>, print_token: bool, no_open: bool) -> u8 {
        let r = match self.request("dash", json!({"port": port.unwrap_or(0)})) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        let result = &r["result"];
        let url = s(result, "url").to_string();
        // The page speaks the language of whoever opens it, not of whoever started the board first.
        let full = format!(
            "{url}#token={}&lang={}",
            s(result, "token"),
            jig_types::lang::current().code()
        );
        if self.cli.json {
            out(&format!("{r}\n"));
            return 0;
        }
        let opened = !no_open
            && !print_token
            && Process::new(if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            })
            .arg(&full)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success());
        if print_token {
            out(&format!("{full}\n"));
        } else if opened {
            out(&tr!(
                es: "Tablero abierto en el navegador: {url} (solo en esta máquina).\n",
                en: "Dashboard opened in the browser: {url} (on this machine only).\n"
            ));
        } else {
            out(&tr!(
                es: "Tablero en {url} (solo en esta máquina). Para decidir cambios hace falta el token: `jig dash --print-token` imprime la dirección que lo lleva.\n",
                en: "Dashboard at {url} (on this machine only). Deciding changes needs the token: `jig dash --print-token` prints the address that carries it.\n"
            ));
        }
        0
    }
}

fn decision_text(r: &Value) -> String {
    let id = s(r, "id");
    match s(r, "state") {
        "landed" => {
            tr!(es: "{id}: aprobado y entró como @{}.\n", en: "{id}: approved and landed as @{}.\n", n(r, "tx"))
        }
        "rejected" => {
            tr!(es: "{id}: rechazado; el autor lo verá con su motivo.\n", en: "{id}: rejected; the author will see it with your reason.\n")
        }
        "blocked" => tr!(
            es: "{id}: aprobado, pero no pudo entrar ({}). Volvió a su autor con el informe.\n",
            en: "{id}: approved, but it could not land ({}). It went back to its author with the report.\n",
            r["report"]["message"].as_str().unwrap_or(msg!(es: "sin detalle", en: "no details").get())
        ),
        other => format!("{id}: {}.\n", state_name(other)),
    }
}

fn reclaim_text(r: &Value) -> String {
    let list = |key: &str| -> Vec<&str> {
        r[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let (written, skipped) = (list("written"), list("skipped"));
    let mut text = tr!(
        es: "Traído {} («{}»): {} archivos escritos en tu carpeta como borrador.\n",
        en: "Brought back {} (“{}”): {} files written to your folder as a draft.\n",
        s(r, "id"),
        s(r, "motive"),
        written.len()
    );
    if !skipped.is_empty() {
        text.push_str(&tr!(
            es: "No se pisó (tu carpeta tiene otra versión): {}.\n",
            en: "Not overwritten (your folder has another version): {}.\n",
            skipped.join(", ")
        ));
    }
    text
}
