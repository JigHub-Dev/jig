// lang:file
//! `jig trunk` and `jig graft`: more than one trunk per project (petition P1).
//! `jig trunk create|list|show|close` and `jig graft <tronco@N> "motivo"`.

use jig_types::lang::Text;
use jig_types::{msg, tr};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use serde_json::{Value, json};

use crate::client::{Client, new_request_id};
use crate::{App, err, style};

/// Usage of `jig trunk`.
pub const USAGE: Text = msg!(
    es: "uso: jig trunk create <nombre> --from <tronco@N> --purpose \"para qué\" [--keep-open]\n     jig trunk list\n     jig trunk show <nombre> [--to <tronco>]\n     jig trunk close <nombre> [--grafted-to <tronco>] [--reason \"por qué\"]",
    en: "usage: jig trunk create <name> --from <trunk@N> --purpose \"what for\" [--keep-open]\n     jig trunk list\n     jig trunk show <name> [--to <trunk>]\n     jig trunk close <name> [--grafted-to <trunk>] [--reason \"why\"]"
);

/// Usage of `jig graft`.
pub const GRAFT_USAGE: Text = msg!(
    es: "uso: jig graft <tronco@N | tronco@A..tronco@B> \"motivo\" [--squash] [--again]  (desde una carpeta atada al tronco de destino)",
    en: "usage: jig graft <trunk@N | trunk@A..trunk@B> \"reason\" [--squash] [--again]  (from a folder tied to the destination trunk)"
);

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
                self.purpose = Some(rest.next().cloned().ok_or(
                    msg!(es: "--purpose necesita un texto", en: "--purpose needs a text").get(),
                )?);
            }
            "--grafted-to" => {
                self.grafted_to = Some(
                    rest.next()
                        .cloned()
                        .ok_or(msg!(es: "--grafted-to necesita un tronco", en: "--grafted-to needs a trunk").get())?,
                );
            }
            "--reason" => {
                self.reason = Some(rest.next().cloned().ok_or(
                    msg!(es: "--reason necesita un texto", en: "--reason needs a text").get(),
                )?);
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
        ("graft", _) => Err(GRAFT_USAGE.get().into()),
        ("trunk", [sub, n]) if sub == "create" => {
            match flags.purpose.filter(|p| !p.trim().is_empty()) {
                Some(purpose) => Ok(TrunkCmd::Create {
                    name: n.clone(),
                    from,
                    purpose,
                    keep: flags.keep,
                }),
                None => Err(tr!(
                    es: "un tronco tiene un propósito: pasa --purpose \"para qué sirve\"\n{}",
                    en: "a trunk has a purpose: pass --purpose \"what it is for\"\n{}",
                    USAGE.get()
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
        _ => Err(USAGE.get().into()),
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
                let word = msg!(es: "No injertado", en: "Not grafted").get();
                let why = msg!(es: "se hace desde una carpeta de trabajo atada al tronco de destino", en: "it runs from a work folder tied to the destination trunk").get();
                let how = msg!(es: "jig start \"tarea\" --trunk <destino>", en: "jig start \"task\" --trunk <destination>").get();
                err(&(style::head(style::bad(word), why) + &style::next(how)));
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
    tr!(
        es: "Primer tronco extra de este proyecto: antes se copia su almacén, una sola vez ({files} archivos, {} MiB) a {dest}. Puede tardar varios minutos.\n",
        en: "First extra trunk of this project: its store is copied first, only once ({files} files, {} MiB) to {dest}. It can take several minutes.\n",
        bytes.div_ceil(1 << 20)
    )
}

/// The line for a running copy; `None` when the answer says of none.
fn copy_line(state: &Value) -> Option<String> {
    let n = |key: &str| state[key].as_u64();
    let (copied, files) = (n("copied")?, n("files")?);
    let (checked, manifests) = (n("manifests_checked")?, n("manifests")?);
    Some(if manifests == 0 {
        tr!(es: "Copiando el almacén: {copied} de {files} archivos.\n", en: "Copying the store: {copied} of {files} files.\n")
    } else {
        tr!(es: "Comprobando la copia: {checked} de {manifests} manifiestos.\n", en: "Checking the copy: {checked} of {manifests} manifests.\n")
    })
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The server's next order, when it names one.
fn next_of(r: &Value) -> String {
    match s(r, "next") {
        "" => String::new(),
        command => style::next(command),
    }
}

fn created(r: &Value) -> String {
    let word = msg!(es: "Tronco creado", en: "Trunk created").get();
    let mut out = style::head(
        style::good(word),
        &tr!(
            es: "{} desde {}@{} (su @1 tiene ese árbol)",
            en: "{} from {}@{} (its @1 has that tree)",
            s(r, "trunk"),
            s(&r["origin"], "trunk"),
            r["origin"]["tx"].as_u64().unwrap_or(0),
        ),
    );
    if let Some(b) = r["backup"].as_str() {
        out.push_str(&style::plain(&tr!(
            es: "primer tronco extra: el proyecto pasó al formato 3 (un jigd anterior ya no lo abre); copia previa en {b}",
            en: "first extra trunk: the project moved to format 3 (an older jigd no longer opens it); previous copy in {b}"
        )));
    }
    if let Some(i) = r["info_before"].as_str() {
        out.push_str(&style::plain(
            &tr!(es: "project.json anterior en {i}", en: "previous project.json in {i}"),
        ));
    }
    out + &next_of(r)
}

fn state_word(row: &Value) -> String {
    if s(row, "state") == "cerrado" {
        tr!(
            es: "cerrado ({}{})",
            en: "closed ({}{})",
            row["closed_reason"].as_str().unwrap_or("done"),
            row["grafted_to"]
                .as_str()
                .map(|t| tr!(es: " en {t}", en: " into {t}"))
                .unwrap_or_default()
        )
    } else {
        msg!(es: "abierto", en: "open").get().to_string()
    }
}

fn list(r: &Value) -> String {
    let word = msg!(es: "Troncos", en: "Trunks").get();
    let mut out = style::head(
        style::good(word),
        &tr!(es: "{} abiertos de {} permitidos", en: "{} open of {} allowed", r["open"], r["max"]),
    );
    for t in r["trunks"].as_array().into_iter().flatten() {
        let origin = match t["origin"].as_object() {
            Some(o) => tr!(
                es: "desde {}@{}",
                en: "from {}@{}",
                o.get("trunk").and_then(Value::as_str).unwrap_or(""),
                o.get("tx").and_then(Value::as_u64).unwrap_or(0)
            ),
            None => msg!(es: "el tronco del proyecto", en: "the project trunk")
                .get()
                .to_string(),
        };
        out.push_str(&style::plain(&tr!(
            es: "{}\t{}\tpunta @{}\t@verde {}\t{}\t{}",
            en: "{}\t{}\ttip @{}\t@verde {}\t{}\t{}",
            s(t, "name"),
            state_word(t),
            t["tip"].as_u64().unwrap_or(0),
            t["green"]
                .as_u64()
                .map_or("-".to_string(), |g| format!("@{g}")),
            origin,
            s(t, "purpose"),
        )));
    }
    out + &next_of(r)
}

fn show(r: &Value) -> String {
    let t = &r["trunk_detail"];
    let mut out = style::head(
        style::good(&tr!(es: "Tronco {}", en: "Trunk {}", s(t, "name"))),
        &tr!(es: "{} · punta @{}", en: "{} · tip @{}", state_word(t), t["tip"].as_u64().unwrap_or(0)),
    );
    if !s(t, "purpose").is_empty() {
        out.push_str(&style::plain(s(t, "purpose")));
    }
    if let Some(by) = t["created_by"].as_str() {
        out.push_str(&style::detail(
            &tr!(es: "creado por {by}", en: "created by {by}"),
        ));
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
    out.push_str(&style::plain(&tr!(
        es: "pendiente de injertar en {}: {}",
        en: "pending graft into {}: {}",
        s(p, "to"),
        if ranges.is_empty() {
            msg!(es: "nada", en: "nothing").get().to_string()
        } else {
            ranges.join(", ")
        }
    )));
    for g in r["grafted_to"].as_array().into_iter().flatten() {
        out.push_str(&style::plain(&tr!(
            es: "injertado en {}@{} ({}@{}..{}{}{})",
            en: "grafted into {}@{} ({}@{}..{}{}{})",
            s(g, "trunk"),
            g["tx"].as_u64().unwrap_or(0),
            s(t, "name"),
            g["from"].as_u64().unwrap_or(0),
            g["to"].as_u64().unwrap_or(0),
            if g["squash"] == true { msg!(es: ", en uno", en: ", squashed").get() } else { "" },
            if g["exact"] == true { msg!(es: ", exacto", en: ", exact").get() } else { "" },
        )));
    }
    out + &next_of(r)
}

fn closed(r: &Value) -> String {
    let freed = r["freed_folders"].as_array().map_or(0, Vec::len);
    let word = msg!(es: "Cerrado", en: "Closed").get();
    style::head(
        style::good(word),
        &tr!(
            es: "tronco {} ({}{}) · las lecturas siguen · {} carpeta(s) liberadas",
            en: "trunk {} ({}{}) · reads still work · {} folder(s) released",
            s(r, "trunk"),
            s(r, "reason"),
            r["grafted_to"]
                .as_str()
                .map(|t| tr!(es: ", injertado en {t}", en: ", grafted into {t}"))
                .unwrap_or_default(),
            freed,
        ),
    ) + &next_of(r)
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
            let word = msg!(es: "Prueba", en: "Dry run").get();
            style::head(
                style::good(word),
                &tr!(
                    es: "{} .. {} entraría en {} sin chocar; no se tocó nada",
                    en: "{} .. {} would land in {} without clashing; nothing was touched",
                    s(r, "from"),
                    s(r, "to"),
                    s(r, "trunk")
                ),
            )
        } else {
            let word = msg!(es: "Chocaría", en: "Would clash").get();
            style::head(
                style::bad(word),
                &tr!(
                    es: "en {} ({}); no se tocó nada",
                    en: "at {} ({}); nothing was touched",
                    s(r, "clashes_at"),
                    paths.join(", ")
                ),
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
    let word = tr!(es: "Injertado @{}", en: "Grafted @{}", r["tx"].as_u64().unwrap_or(0));
    let head = style::head(
        style::good(&word),
        &tr!(
            es: "{} .. {} en {} · {} cambio(s){}",
            en: "{} .. {} into {} · {} change(s){}",
            s(r, "from"),
            s(r, "to"),
            s(r, "trunk"),
            n,
            if r["exact"] == true {
                msg!(es: ", exactos", en: ", exact").get()
            } else {
                msg!(es: ", con ediciones tuyas", en: ", with your edits").get()
            },
        ),
    );
    head + &crate::render::unchecked_line(r) + &warnings + &next_of(r)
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
        let line = crate::render_verify::warning_lines(&serde_json::json!({"warnings": [warning]}));
        for r in [
            serde_json::json!({"grafted": [{"tx": 8}], "warnings": [warning]}),
            serde_json::json!({"grafted": [{"tx": 8, "warnings": [warning]}]}),
            serde_json::json!({"dry_run": true, "clean": true, "warnings": [warning]}),
        ] {
            let text = grafted(&r);
            assert_eq!(text.matches(&line).count(), 1, "{text}");
        }
    }

    #[test]
    fn a_graft_says_it_entered_untested() {
        let answer = serde_json::json!({
            "grafted": [{"tx": 8}], "tx": 8, "checked": false, "check_skipped": "server_exec_off"
        });
        let text = grafted(&answer);
        let line = crate::render::unchecked_line(&answer);
        assert!(!line.is_empty() && text.contains(&line), "{text}");
    }
}
