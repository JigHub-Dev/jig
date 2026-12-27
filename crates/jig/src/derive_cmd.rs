// lang:file
//! Copies of a project and who may read a project without a token (P6, P11):
//! `jig copy`, `jig derivatives`, `jig project show`, `jig project public` and
//! `jig project server-exec`.

use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::App;

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum DeriveCmd {
    /// `jig copy <origen> --as <nuevo> [--until @N] [--no-notes] [--share-store=clone|link|none]`.
    Copy {
        from: String,
        to: String,
        until: Option<String>,
        no_notes: bool,
        share: Option<String>,
    },
    /// `jig derivatives [<proyecto>]`.
    Derivatives { project: Option<String> },
    /// `jig project show [<proyecto>]`.
    Show { project: Option<String> },
    /// `jig project public [<proyecto>] [--off]`: anyone may read it without a token, or no longer.
    Public { project: Option<String>, on: bool },
    /// `jig project group <proyecto> [<grupo>]`: whose runners work for it.
    Group {
        project: String,
        set: Option<String>,
    },
    /// `jig project unlink <proyecto>`: a project that received pushes takes its own changes.
    Unlink { project: String },
    /// `jig project server-exec <proyecto> on|off`: whether the server may run its commands.
    ServerExec { project: String, allow: bool },
}

/// The flags only these commands use.
#[derive(Debug, Default)]
pub struct Flags {
    to: Option<String>,
    no_notes: bool,
    share: Option<String>,
    off: bool,
}

impl Flags {
    /// The value of `--as`, read by the generic parser before our own.
    pub fn set_to(&mut self, name: String) {
        self.to = Some(name);
    }

    /// Consumes `flag` (and its value) when it is one of ours.
    pub fn accept(
        &mut self,
        flag: &str,
        rest: &mut std::slice::Iter<'_, String>,
    ) -> Result<bool, String> {
        if let Some(mode) = flag.strip_prefix("--share-store=") {
            self.share = Some(mode.to_string());
            return Ok(true);
        }
        match flag {
            "--as" => {
                self.to = Some(rest.next().cloned().ok_or(
                    msg!(es: "--as necesita el nombre nuevo", en: "--as needs the new name").get(),
                )?);
            }
            "--share-store" => {
                self.share = Some(
                    rest.next()
                        .cloned()
                        .ok_or(msg!(es: "--share-store necesita clone, link o none", en: "--share-store needs clone, link or none").get())?,
                );
            }
            "--no-notes" => self.no_notes = true,
            "--off" => self.off = true,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Whether `name` starts one of our commands.
pub fn is_ours(name: &str, rest: &[String]) -> bool {
    match name {
        "copy" | "derivatives" => true,
        "project" => rest.first().is_some_and(|s| {
            matches!(
                s.as_str(),
                "show" | "public" | "server-exec" | "group" | "unlink"
            )
        }),
        _ => false,
    }
}

/// Parses one of our commands; `until` is the `--until` the general parser already took.
pub fn parse(
    name: &str,
    rest: &[String],
    flags: Flags,
    until: Option<String>,
) -> Result<DeriveCmd, String> {
    match (name, rest) {
        ("copy", [from]) => match flags.to {
            Some(to) => Ok(DeriveCmd::Copy {
                from: from.clone(),
                to,
                until,
                no_notes: flags.no_notes,
                share: flags.share,
            }),
            None => Err(msg!(es: "falta --as <nombre nuevo>: jig copy <origen> --as <nuevo>", en: "missing --as <new name>: jig copy <source> --as <new>").get().into()),
        },
        ("derivatives", []) => Ok(DeriveCmd::Derivatives { project: None }),
        ("derivatives", [p]) => Ok(DeriveCmd::Derivatives {
            project: Some(p.clone()),
        }),
        ("project", [sub]) if sub == "show" => Ok(DeriveCmd::Show { project: None }),
        ("project", [sub, p]) if sub == "show" => Ok(DeriveCmd::Show {
            project: Some(p.clone()),
        }),
        ("project", [sub]) if sub == "public" => Ok(DeriveCmd::Public {
            project: None,
            on: !flags.off,
        }),
        ("project", [sub, p]) if sub == "public" => Ok(DeriveCmd::Public {
            project: Some(p.clone()),
            on: !flags.off,
        }),
        ("project", [sub, p, v]) if sub == "server-exec" && (v == "on" || v == "off") => {
            Ok(DeriveCmd::ServerExec {
                project: p.clone(),
                allow: v == "on",
            })
        }
        ("project", [sub, p]) if sub == "unlink" => Ok(DeriveCmd::Unlink { project: p.clone() }),
        ("project", [sub, p]) if sub == "group" => Ok(DeriveCmd::Group {
            project: p.clone(),
            set: None,
        }),
        ("project", [sub, p, group]) if sub == "group" => Ok(DeriveCmd::Group {
            project: p.clone(),
            set: Some(group.clone()),
        }),
        ("copy", _) => Err(msg!(es: "uso: jig copy <origen> --as <nuevo> [--until @N] [--no-notes] [--share-store=clone|link|none]", en: "usage: jig copy <source> --as <new> [--until @N] [--no-notes] [--share-store=clone|link|none]").get().into()),
        ("derivatives", _) => Err(msg!(es: "uso: jig derivatives [<proyecto>]", en: "usage: jig derivatives [<project>]").get().into()),
        _ => Err(msg!(es: "uso: jig project show [<proyecto>] | jig project public [<proyecto>] [--off] | jig project server-exec <proyecto> on|off | jig project group <proyecto> [<grupo>] | jig project unlink <proyecto>", en: "usage: jig project show [<project>] | jig project public [<project>] [--off] | jig project server-exec <project> on|off | jig project group <project> [<group>] | jig project unlink <project>").get().into()),
    }
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn copy_text(r: &Value) -> String {
    let d = &r["derived_from"];
    let rep = &r["report"];
    tr!(
        es: "Copiado {} @1..@{} como {} ({} registros).\n\
         Contenidos: {} compartidos, {} copiados ({} bytes nuevos), {} paquetes compartidos. Modo {}.\n\
         Notas: {}. El derivado nace sin verificar y sin carpetas.\n\
         Siguiente paso: {}\n",
        en: "Copied {} @1..@{} as {} ({} records).\n\
             Contents: {} shared, {} copied ({} new bytes), {} packs shared. Mode {}.\n\
             Notes: {}. The fork starts unverified and with no folders.\n\
             Next step: {}\n",
        s(d, "project"),
        d["tx"],
        s(r, "project"),
        rep["records"],
        rep["blobs_shared"],
        rep["blobs_copied"],
        rep["bytes_copied"],
        rep["packs_shared"],
        s(r, "share_store"),
        if r["notes_copied"] == true {
            msg!(es: "copiadas", en: "copied").get()
        } else {
            msg!(es: "no copiadas (solo su hash)", en: "not copied (only their hash)").get()
        },
        s(r, "next"),
    )
}

fn info_text(r: &Value) -> String {
    let mut text = tr!(
        es: "{} · punta @{} · {}\n",
        en: "{} · tip @{} · {}\n",
        s(r, "project"),
        r["tip"],
        if r["public"] == true {
            msg!(es: "pública (se lee sin token)", en: "public (readable without a token)").get()
        } else {
            msg!(es: "privada", en: "private").get()
        }
    );
    if let Some(o) = r.get("origin").filter(|o| o["private"] == true) {
        text.push_str(&tr!(es: "Es {}.\n", en: "It is {}.\n", s(o, "text")));
    } else if let Some(o) = r.get("origin").filter(|o| !o.is_null()) {
        text.push_str(&tr!(
            es: "Copia de {}:{} hasta @{} (los @N hasta ahí son los mismos cambios), por {}, modo {}.\n",
            en: "Copy of {}:{} up to @{} (the @N up to there are the same changes), by {}, mode {}.\n",
            s(o, "project"),
            s(o, "trunk"),
            o["cut_tx"],
            s(o, "copied_by"),
            s(o, "share_store"),
        ));
    }
    let list = |key: &str| -> String {
        r[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    };
    for (label, key) in [
        (msg!(es: "Derivados", en: "Forks").get(), "derivatives"),
        (
            msg!(es: "Comparte contenidos con", en: "Shares contents with").get(),
            "shares_store_with",
        ),
    ] {
        let names = list(key);
        if !names.is_empty() {
            text.push_str(&format!("{label}: {names}\n"));
        }
    }
    text
}

impl App {
    fn derive_project(&self, given: &Option<String>) -> Result<String, u8> {
        match given {
            Some(p) => Ok(p.clone()),
            None => self.project(),
        }
    }

    /// Runs one of the P6 or P11 commands.
    pub(crate) fn derive(&self, cmd: &DeriveCmd) -> u8 {
        match cmd {
            DeriveCmd::Copy {
                from,
                to,
                until,
                no_notes,
                share,
            } => {
                let mut args = json!({"project": from, "as": to, "agent": self.agent_id()});
                if let Some(u) = until {
                    args["until"] = json!(u);
                }
                if *no_notes {
                    args["no_notes"] = json!(true);
                }
                if let Some(mode) = share {
                    args["share_store"] = json!(mode);
                }
                let r = self.request("project_copy", args);
                self.finish(r, copy_text)
            }
            DeriveCmd::Derivatives { project } => {
                let project = match self.derive_project(project) {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                let r = self.request("derivatives", json!({"project": project}));
                self.finish(r, |r| {
                    let list = r["derivatives"].as_array().map_or(&[][..], Vec::as_slice);
                    if list.is_empty() {
                        return tr!(es: "{} no tiene derivados.\n", en: "{} has no forks.\n", s(r, "project"));
                    }
                    list.iter()
                        .map(|d| {
                            tr!(es: "{} (hasta @{})\n", en: "{} (up to @{})\n", s(d, "project"), d["origin"]["cut_tx"])
                        })
                        .collect()
                })
            }
            DeriveCmd::Show { project } => {
                let project = match self.derive_project(project) {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                let r = self.request("project_info", json!({"project": project}));
                self.finish(r, info_text)
            }
            DeriveCmd::ServerExec { project, allow } => {
                let r = self.request(
                    "project_server_exec",
                    json!({"project": project, "allow": allow}),
                );
                self.finish(r, |r| {
                    if r["server_exec"] == true {
                        tr!(
                            es: "{}: el servidor ejecuta sus comandos.\nOjo: {}.\n",
                            en: "{}: the server runs its commands.\nCareful: {}.\n",
                            s(r, "project"),
                            s(r, "note")
                        )
                    } else {
                        tr!(
                            es: "{}: el servidor no ejecuta sus comandos.\n",
                            en: "{}: the server does not run its commands.\n",
                            s(r, "project")
                        )
                    }
                })
            }
            DeriveCmd::Unlink { project } => {
                let r = self.request(
                    "push_unlink",
                    json!({"project": project, "confirm": project}),
                );
                self.finish(r, |r| {
                    tr!(
                        es: "{}: desenlazado en @{} (último @ del origen: {}). Ya admite cambios propios y \
                             no más subidas; server_exec sigue apagado.\n",
                        en: "{}: unlinked at @{} (last @ of the source: {}). It now takes its own changes and \
                             no more pushes; server_exec stays off.\n",
                        s(r, "project"),
                        r["tip"],
                        r["last_origin_tx"]
                    )
                })
            }
            DeriveCmd::Group { project, set } => {
                let mut args = json!({"project": project});
                if let Some(group) = set {
                    args["group"] = json!(group);
                }
                let r = self.request("project_group", args);
                self.finish(r, |r| match r["group"].as_str() {
                    Some(group) => tr!(
                        es: "{}: {group}; sus trabajos van a los runners de ese grupo.\n",
                        en: "{}: {group}; its jobs go to the runners of that group.\n",
                        s(r, "project")
                    ),
                    None => tr!(
                        es: "{p} no tiene grupo. Para darle uno: jig project group {p} <grupo>\n",
                        en: "{p} has no group. To give it one: jig project group {p} <group>\n",
                        p = s(r, "project")
                    ),
                })
            }
            DeriveCmd::Public { project, on } => {
                let project = match self.derive_project(project) {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                let r = self.request("project_access", json!({"project": project, "public": on}));
                self.finish(r, |r| {
                    if r["public"] == true {
                        tr!(
                            es: "{} es pública: cualquiera la lee sin token (solo lectura).\n",
                            en: "{} is public: anyone can read it without a token (read only).\n",
                            s(r, "project")
                        )
                    } else {
                        tr!(es: "{} es privada.\n", en: "{} is private.\n", s(r, "project"))
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::{Command, parse};

    fn p(args: &[&str]) -> Result<Command, String> {
        let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(&v).map(|c| c.command)
    }

    #[test]
    fn copy_and_access_commands_parse() {
        let Ok(Command::Derive(super::DeriveCmd::Copy {
            from,
            to,
            until,
            no_notes,
            share,
        })) = p(&[
            "copy",
            "a",
            "--as",
            "b",
            "--until",
            "@3",
            "--no-notes",
            "--share-store=link",
        ])
        else {
            panic!("no es una copia");
        };
        assert_eq!((from.as_str(), to.as_str()), ("a", "b"));
        assert_eq!(
            (until.as_deref(), no_notes, share.as_deref()),
            (Some("@3"), true, Some("link"))
        );
        assert!(p(&["copy", "a"]).is_err());
        assert!(matches!(
            p(&["project", "public", "x", "--off"]),
            Ok(Command::Derive(super::DeriveCmd::Public { on: false, .. }))
        ));
        assert!(matches!(
            p(&["project", "show"]),
            Ok(Command::Derive(super::DeriveCmd::Show { project: None }))
        ));
        assert!(matches!(
            p(&["runner", "revoke", "https://one.test", "runner:mini"]),
            Ok(Command::RunnerRevoke { .. })
        ));
        assert!(p(&["runner", "revoke", "", "runner:mini"]).is_err());
        assert!(p(&["derivatives", "a", "b"]).is_err());
        assert!(matches!(
            p(&["project", "group", "x", "g-acme"]),
            Ok(Command::Derive(super::DeriveCmd::Group {
                set: Some(_),
                ..
            }))
        ));
        assert!(matches!(
            p(&["project", "group", "x"]),
            Ok(Command::Derive(super::DeriveCmd::Group { set: None, .. }))
        ));
        assert!(p(&["project", "group", "x", "a", "b"]).is_err());
    }
}
