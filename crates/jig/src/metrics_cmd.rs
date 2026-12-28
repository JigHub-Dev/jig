// lang:file
//! `jig stats` (reversion rate by agent and by model) and `jig cuts` (the stumbles agents had with jig).

use crate::ops_cmd::decimal;
use jig_runner::remote::Remote;
use jig_types::lang::Text;
use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::client::new_request_id;
use crate::{App, EXIT_USAGE, err, style};

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum MetricsCmd {
    /// `jig stats [@A..@B] [--since 30d] [--by agent,model] [--detail] [--agent A] [--model M] [--human H] [--task T]
    /// [--recent 7d] [--previous 30d | --every N] [-n N]`.
    Stats {
        from: Option<String>,
        to: Option<String>,
        since: Option<String>,
        by: Option<String>,
        detail: bool,
        agent: Option<String>,
        model: Option<String>,
        human: Option<String>,
        task: Option<String>,
        recent: Option<String>,
        previous: Option<String>,
        every: Option<u64>,
        limit: Option<u64>,
    },
    /// `jig cuts [<id>] [--all | --resolved] [--order recent] [--since 7d] [--op OP] [-n N] [--detail]`.
    Cuts {
        state: &'static str,
        order: Option<String>,
        limit: Option<u64>,
        since: Option<String>,
        op: Option<String>,
        id: Option<String>,
        detail: bool,
    },
    /// `jig cuts resolve <id> @N [--note "texto"]`.
    CutsResolve {
        id: String,
        tx: String,
        note: Option<String>,
    },
    /// `jig cuts reopen <id>`.
    CutsReopen { id: String },
}

/// The flags only these commands use.
#[derive(Debug, Default)]
pub struct Flags {
    recent: Option<String>,
    previous: Option<String>,
    every: Option<u64>,
    resolved: bool,
    note: Option<String>,
    op: Option<String>,
}

impl Flags {
    /// Consumes `flag` (and its value) when it is one of ours.
    pub fn accept(
        &mut self,
        flag: &str,
        rest: &mut std::slice::Iter<'_, String>,
    ) -> Result<bool, String> {
        let mut value = |what: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| tr!(es: "{flag} necesita {what}", en: "{flag} needs {what}"))
        };
        match flag {
            "--recent" => {
                self.recent = Some(value(
                    msg!(es: "una duración, por ejemplo 7d", en: "a duration, for example 7d")
                        .get(),
                )?)
            }
            "--previous" => {
                self.previous = Some(value(
                    msg!(es: "una duración, por ejemplo 30d", en: "a duration, for example 30d")
                        .get(),
                )?)
            }
            "--every" => {
                self.every = Some(
                    value(msg!(es: "un número de cambios", en: "a number of changes").get())?
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n >= 1)
                        .ok_or(msg!(es: "--every necesita un número de cambios (1 o más)", en: "--every needs a number of changes (1 or more)").get())?,
                );
            }
            "--resolved" => self.resolved = true,
            "--note" => self.note = Some(value(msg!(es: "un texto", en: "a text").get())?),
            "--op" => {
                self.op = Some(value(
                    msg!(es: "el nombre de una operación", en: "the name of an operation").get(),
                )?)
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// What the generic parser already read that these commands also use.
pub struct Inputs {
    pub flags: Flags,
    pub since: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub human: Option<String>,
    pub task: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub order: Option<String>,
    pub by: Option<String>,
    pub all: bool,
    pub detail: bool,
    pub limit: Option<u64>,
}

/// Whether `name` is one of our commands.
pub fn is_ours(name: &str) -> bool {
    matches!(name, "stats" | "cuts")
}

fn is_tx(s: &str) -> bool {
    let t = s.trim_start_matches('@');
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
}

/// Parses one of our commands.
pub fn parse(name: &str, rest: &[String], i: Inputs) -> Result<MetricsCmd, String> {
    const STATS_USAGE: Text = msg!(
        es: "uso: jig stats [@A..@B] [--since 30d] [--by agent,model|human|task] [--detail] [--agent A] [--model M] [--human H] [--task T] [--recent 7d --previous 30d | --every N] [-n N] [--json]",
        en: "usage: jig stats [@A..@B] [--since 30d] [--by agent,model|human|task] [--detail] [--agent A] [--model M] [--human H] [--task T] [--recent 7d --previous 30d | --every N] [-n N] [--json]"
    );
    const CUTS_USAGE: Text = msg!(
        es: "uso: jig cuts [<id>] [--all | --resolved] [--order recent] [--since 7d] [--op OP] [-n N] [--detail] | jig cuts resolve <id> @N [--note \"texto\"] | jig cuts reopen <id>",
        en: "usage: jig cuts [<id>] [--all | --resolved] [--order recent] [--since 7d] [--op OP] [-n N] [--detail] | jig cuts resolve <id> @N [--note \"text\"] | jig cuts reopen <id>"
    );
    if name == "stats" {
        let (mut from, mut to) = (i.from.clone(), i.to.clone());
        match rest {
            [] => {}
            [range] => {
                let (a, b) = range.split_once("..").ok_or_else(|| {
                    tr!(
                        es: "«{range}» no es un tramo; usa @A..@B. {}",
                        en: "“{range}” is not a range; use @A..@B. {}",
                        STATS_USAGE.get()
                    )
                })?;
                if !a.is_empty() {
                    from = Some(a.to_string());
                }
                if !b.is_empty() {
                    to = Some(b.to_string());
                }
            }
            _ => return Err(STATS_USAGE.get().into()),
        }
        if i.flags.every.is_some() && (i.flags.recent.is_some() || i.flags.previous.is_some()) {
            return Err(msg!(es: "--every y --recent/--previous se excluyen: o bloques de N cambios, o ventanas de tiempo", en: "--every and --recent/--previous exclude each other: either blocks of N changes or time windows").get().into());
        }
        return Ok(MetricsCmd::Stats {
            from,
            to,
            since: i.since,
            by: i.by,
            detail: i.detail,
            agent: i.agent,
            model: i.model,
            human: i.human,
            task: i.task,
            recent: i.flags.recent,
            previous: i.flags.previous,
            every: i.flags.every,
            limit: i.limit,
        });
    }
    match rest {
        [] => Ok(cuts(&i, None)),
        [verb, id, tx] if verb == "resolve" && is_tx(tx) => Ok(MetricsCmd::CutsResolve {
            id: id.clone(),
            tx: tx.clone(),
            note: i.flags.note,
        }),
        [verb, id] if verb == "reopen" => Ok(MetricsCmd::CutsReopen { id: id.clone() }),
        [verb, ..] if verb == "resolve" || verb == "reopen" => Err(CUTS_USAGE.get().into()),
        [id] => Ok(cuts(&i, Some(id.clone()))),
        _ => Err(CUTS_USAGE.get().into()),
    }
}

fn cuts(i: &Inputs, id: Option<String>) -> MetricsCmd {
    MetricsCmd::Cuts {
        state: if i.flags.resolved {
            "resolved"
        } else if i.all {
            "all"
        } else {
            "open"
        },
        order: i.order.clone(),
        limit: i.limit,
        since: i.since.clone(),
        op: i.flags.op.clone(),
        id,
        detail: i.detail,
    }
}

// ------------------------------------------------------------------------------------------------
// Text.
// ------------------------------------------------------------------------------------------------

fn n(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

/// `7,6 %`; `–` when there is no rate.
fn pct(rate: &Value) -> String {
    match rate.as_f64() {
        Some(r) => decimal(tr!(es: "{:.1} %", en: "{:.1}%", r * 100.0)),
        None => "–".into(),
    }
}

fn span_text(secs: u64) -> String {
    if secs.is_multiple_of(86_400) && secs >= 86_400 {
        format!("{} d", secs / 86_400)
    } else if secs.is_multiple_of(3600) && secs >= 3600 {
        format!("{} h", secs / 3600)
    } else {
        format!("{secs} s")
    }
}

fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    format!("{text}{}", " ".repeat(width.saturating_sub(len)))
}

fn pad_left(text: &str, width: usize) -> String {
    let len = text.chars().count();
    format!("{}{text}", " ".repeat(width.saturating_sub(len)))
}

fn table_title(by: &str, detail: bool) -> &'static str {
    match (by, detail) {
        ("agent", true) => msg!(es: "Por agente (ruta entera sesión/subagente)", en: "By agent (full session/subagent path)").get(),
        ("agent", false) => msg!(es: "Por agente (la sesión; --detail separa los subagentes)", en: "By agent (the session; --detail splits out subagents)").get(),
        ("model", _) => msg!(es: "Por modelo", en: "By model").get(),
        ("human", _) => msg!(es: "Por persona", en: "By person").get(),
        _ => msg!(es: "Por tarea", en: "By task").get(),
    }
}

fn trend_word(t: &Value) -> &'static str {
    match s(t, "direction") {
        "up" => msg!(es: "sube", en: "up").get(),
        "down" => msg!(es: "baja", en: "down").get(),
        "flat" => msg!(es: "igual", en: "flat").get(),
        _ => msg!(es: "pocos datos", en: "too little data").get(),
    }
}

pub(crate) fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let (mut value, mut unit) = (bytes as f64 / 1024.0, 0);
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    decimal(format!("{value:.1} {}", UNITS[unit]))
}

/// The disk a project takes against its quota, from what `usage` answered.
fn space_text(u: &Value) -> String {
    // A server from before `used_bytes` gives only its parts.
    let used = u["used_bytes"].as_u64().unwrap_or_else(|| {
        (n(u, "bytes").saturating_sub(n(u, "unreferenced_bytes")))
            + n(u, "upload_bytes")
            + n(u, "mirror_bytes")
            + n(u, "entry_bytes")
    });
    let place = match s(u, "server") {
        "" => msg!(es: "este equipo", en: "this computer")
            .get()
            .to_string(),
        url => tr!(es: "el servidor {url}", en: "server {url}"),
    };
    let quota = u["quota_bytes"].as_u64();
    let mut out = match quota {
        Some(q) => tr!(
            es: "Espacio en {place}: {} de {} ({} %)\n",
            en: "Space on {place}: {} of {} ({}%)\n",
            size_text(used),
            size_text(q),
            used.saturating_mul(100) / q.max(1)
        ),
        None => {
            tr!(es: "Espacio en {place}: {} (sin tope)\n", en: "Space on {place}: {} (no limit)\n", size_text(used))
        }
    };
    if n(u, "upload_bytes") > 0 {
        out.push_str(&tr!(
            es: "  incluye {} de subidas a medias, que caducan al cabo de una hora\n",
            en: "  includes {} of unfinished uploads, which expire after an hour\n",
            size_text(n(u, "upload_bytes"))
        ));
    }
    if n(u, "unreferenced_bytes") > 0 {
        out.push_str(&tr!(
            es: "  hay además {} sin referencias pendientes de recoger (ya no cuentan)\n",
            en: "  there are also {} unreferenced, waiting to be collected (they no longer count)\n",
            size_text(n(u, "unreferenced_bytes"))
        ));
    }
    if quota.is_some_and(|q| used >= q - q / 10) {
        out.push_str(msg!(
            es: "  lo que dejó una subida que falló cuenta hasta que el servidor lo recoge (unos minutos)\n",
            en: "  what a failed upload left behind counts until the server collects it (a few minutes)\n"
        )
        .get());
    }
    out
}

/// The text of `jig stats`.
pub fn stats_text(r: &Value) -> String {
    let t = &r["totals"];
    let word = msg!(es: "Reversiones", en: "Reverts").get();
    let mut out = style::head(
        style::good(word),
        &format!(
            "{} (@{}..@{})",
            s(r, "project"),
            n(&r["range"], "from"),
            n(&r["range"], "to")
        ),
    );
    out.push_str(&style::plain(&tr!(
        es: "{} cambios entrados, {} revertidos ({}), {} incidentes con culpable, {} reaplicados",
        en: "{} changes landed, {} reverted ({}), {} incidents with a culprit, {} reapplied",
        n(t, "entered"),
        n(t, "reverted"),
        pct(&t["rate"]),
        n(t, "incidents"),
        n(t, "reapplied"),
    )));
    let w = &r["window"];
    let every = s(w, "mode") == "every";
    if every {
        out.push_str(&style::detail(&tr!(
            es: "tendencia: bloques de {} cambios, el más nuevo primero",
            en: "trend: blocks of {} changes, newest first",
            n(w, "every")
        )));
    } else {
        out.push_str(&style::detail(&tr!(
            es: "tendencia: los últimos {} contra los {} anteriores",
            en: "trend: the last {} against the previous {}",
            span_text(n(w, "recent_s")),
            span_text(n(w, "previous_s"))
        )));
    }
    if n(r, "incidents_known") == 0 {
        out.push_str(&style::detail(msg!(es: "aún no hay incidentes anotados con culpable: el verificador los anota desde esta versión", en: "no incidents with a culprit recorded yet: the verifier records them from this version on").get()));
    }
    let detail = r["detail"] == true;
    let by: Vec<&str> = r["by"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for dim in by {
        let table = &r["tables"][dim];
        let groups = table["groups"].as_array().cloned().unwrap_or_default();
        out.push_str(&style::plain(&style::bold(table_title(dim, detail))));
        if groups.is_empty() {
            out.push_str(&style::plain(msg!(es: "  (ningún cambio entrado en ese tramo)", en: "  (no change landed in that range)").get()));
            continue;
        }
        let key_w = groups
            .iter()
            .map(|g| s(g, "key").chars().count())
            .max()
            .unwrap_or(5)
            .clamp(5, 48);
        let mut header = format!(
            "    {}  {}  {}  {}  {}  {}",
            pad("", key_w),
            pad_left(msg!(es: "entrados", en: "landed").get(), 8),
            pad_left(msg!(es: "revert.", en: "revert.").get(), 7),
            pad_left(msg!(es: "tasa", en: "rate").get(), 7),
            pad_left(msg!(es: "incid.", en: "incid.").get(), 6),
            pad_left(msg!(es: "reaplic.", en: "reapp.").get(), 8)
        );
        if every {
            header.push_str(
                msg!(es: "  por bloque (revertidos/entrados)", en: "  per block (reverted/landed)")
                    .get(),
            );
        } else {
            header.push_str(&tr!(
                es: "  {}  {}  tendencia",
                en: "  {}  {}  trend",
                pad_left(msg!(es: "reciente", en: "recent").get(), 14),
                pad_left(msg!(es: "anterior", en: "previous").get(), 14)
            ));
        }
        out.push_str(&header);
        out.push('\n');
        for g in &groups {
            let key: String = s(g, "key").chars().take(key_w).collect();
            let mut line = format!(
                "    {}  {}  {}  {}  {}  {}",
                pad(&key, key_w),
                pad_left(&n(g, "entered").to_string(), 8),
                pad_left(&n(g, "reverted").to_string(), 7),
                pad_left(&pct(&g["rate"]), 7),
                pad_left(&n(g, "incidents").to_string(), 6),
                pad_left(&n(g, "reapplied").to_string(), 8)
            );
            if every {
                let series: Vec<String> = g["series"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|b| format!("{}/{}", n(b, "reverted"), n(b, "entered")))
                    .collect();
                line.push_str(&format!("  {}", series.join("  ")));
            } else {
                let cell = |c: &Value| format!("{} · {}", n(c, "entered"), pct(&c["rate"]));
                line.push_str(&format!(
                    "  {}  {}  {}",
                    pad_left(&cell(&g["recent"]), 14),
                    pad_left(&cell(&g["previous"]), 14),
                    trend_word(&g["trend"])
                ));
            }
            out.push_str(&line);
            out.push('\n');
        }
        let hidden = n(table, "total_groups").saturating_sub(n(table, "shown"));
        if hidden > 0 {
            out.push_str(&style::plain(
                &tr!(es: "  … y {hidden} más (sube -n)", en: "  … and {hidden} more (raise -n)"),
            ));
        }
    }
    if r["space"].is_object() {
        for line in space_text(&r["space"]).lines() {
            out.push_str(&style::plain(line));
        }
    }
    out
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `hace 3 h`, `hace 2 d`.
fn ago(ms: u64) -> String {
    let secs = now_ms().saturating_sub(ms) / 1000;
    match secs {
        0..=59 => msg!(es: "hace un momento", en: "just now").get().into(),
        60..=3599 => tr!(es: "hace {} min", en: "{} min ago", secs / 60),
        3600..=86_399 => tr!(es: "hace {} h", en: "{} h ago", secs / 3600),
        _ => tr!(es: "hace {} d", en: "{} d ago", secs / 86_400),
    }
}

/// The text of `jig cuts`.
pub fn cuts_text(r: &Value) -> String {
    let list = r["cuts"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        let word = msg!(es: "Sin tropiezos", en: "No stumbles").get();
        return style::head(
            style::good(word),
            msg!(es: "en este filtro", en: "match this filter").get(),
        );
    }
    let single = list.len() == 1 && r["total"] == 1 && r["open"].is_null();
    let mut out = String::new();
    if !single {
        let word = msg!(es: "Tropiezos", en: "Stumbles").get();
        let counted = tr!(
            es: "({}): {} abiertos, {} resueltos; mostrando {} de {}, {}",
            en: "({}): {} open, {} resolved; showing {} of {}, {}",
            s(r, "state"),
            n(r, "open"),
            n(r, "resolved"),
            list.len(),
            n(r, "total"),
            if s(r, "order") == "recent" {
                msg!(es: "los más recientes", en: "most recent").get()
            } else {
                msg!(es: "los más frecuentes", en: "most frequent").get()
            }
        );
        out.push_str(&style::head(style::good(word), &counted));
    }
    for c in &list {
        let state = match s(c, "state") {
            "resuelto" => tr!(
                es: " [resuelto por @{}{}]",
                en: " [resolved by @{}{}]",
                n(&c["resolved"], "tx"),
                if n(c, "since_resolved") > 0 {
                    tr!(
                        es: ", {} veces desde entonces en builds sin el arreglo",
                        en: ", {} times since then in builds without the fix",
                        n(c, "since_resolved")
                    )
                } else {
                    String::new()
                }
            ),
            "reabierto" => tr!(
                es: " [REABIERTO {} vez(es); el arreglo de @{} no bastó]",
                en: " [REOPENED {} time(s); the fix in @{} was not enough]",
                n(c, "reopened"),
                n(c, "failed_fix")
            ),
            _ => String::new(),
        };
        let said = tr!(
            es: "×{}  {} {}  «{}»{}",
            en: "×{}  {} {}  “{}”{}",
            n(c, "count"),
            s(c, "code"),
            s(c, "op"),
            s(c, "message"),
            state
        );
        // One alone is the answer itself; in a list each one is a line under the count.
        out.push_str(&if single {
            style::head(style::good(s(c, "id")), &said)
        } else {
            style::plain(&format!("{}  {said}", s(c, "id")))
        });
        let agents: Vec<String> = c["agents"]
            .as_array()
            .into_iter()
            .flatten()
            .take(3)
            .map(|a| format!("{} ({})", s(a, "agent"), n(a, "count")))
            .collect();
        out.push_str(&style::plain(&tr!(
            es: "    primera {}, última {}; agentes: {}",
            en: "    first {}, last {}; agents: {}",
            ago(n(c, "first_ms")),
            ago(n(c, "last_ms")),
            if agents.is_empty() {
                "?".into()
            } else {
                agents.join(", ")
            }
        )));
        for e in c["examples"].as_array().into_iter().flatten() {
            out.push_str(&style::plain(&tr!(
                es: "    ej. {}: {}{}",
                en: "    e.g. {}: {}{}",
                ago(n(e, "ms")),
                s(e, "message"),
                if s(e, "source") == "client" {
                    msg!(es: "  (visto por el cliente)", en: "  (seen by the client)").get()
                } else {
                    ""
                }
            )));
        }
        if let Some(note) = c["resolved"]["note"].as_str() {
            out.push_str(&style::plain(
                &tr!(es: "    nota del arreglo: {note}", en: "    fix note: {note}"),
            ));
        }
    }
    if !single {
        out.push_str(&style::next(msg!(es: "jig cuts <id> (detalle) · jig cuts resolve <id> @N (el @N que lo arregló)", en: "jig cuts <id> (detail) · jig cuts resolve <id> @N (the @N that fixed it)").get()));
    }
    out
}

impl App {
    /// What `usage` says of `project` where its quota is: the server, also from a clone of it.
    /// `None` when it cannot be asked (no permission, no connection): `stats` goes without it.
    fn space(&self, project: &str) -> Option<Value> {
        let args = json!({"project": project});
        let cloned = crate::saved_server(&self.client.home);
        let (mut space, server) = match (&self.client.remote, cloned) {
            (None, Some(url)) => {
                let remote = Remote::open_reader(&self.client.home, &url).ok()?;
                let mut reply = remote.request(&new_request_id(), "usage", &args).ok()?;
                (reply["result"].take(), Some(url))
            }
            (remote, _) => {
                let mut reply = self.request("usage", args).ok()?;
                let url = remote.as_ref().map(|r| r.url().to_string());
                (reply["result"].take(), url)
            }
        };
        space["bytes"].as_u64()?;
        space["server"] = json!(server);
        Some(space)
    }

    /// Runs one of our commands.
    pub fn metrics(&self, cmd: &MetricsCmd) -> u8 {
        match cmd {
            MetricsCmd::Stats {
                from,
                to,
                since,
                by,
                detail,
                agent,
                model,
                human,
                task,
                recent,
                previous,
                every,
                limit,
            } => {
                let project = match self.project() {
                    Ok(p) => p,
                    Err(code) => return code,
                };
                let r = self.request(
                    "stats",
                    json!({
                        "project": project, "from": from, "to": to, "since": since, "by": by,
                        "detail": detail, "agent": agent, "model": model, "human": human, "task": task,
                        "recent": recent, "previous": previous, "every": every, "limit": limit,
                    }),
                );
                let r = r.map(|mut r| {
                    if let Some(space) = self.space(&project) {
                        r["result"]["space"] = space;
                    }
                    r
                });
                self.finish(r, stats_text)
            }
            MetricsCmd::Cuts {
                state,
                order,
                limit,
                since,
                op,
                id,
                detail,
            } => {
                let order = order
                    .as_deref()
                    .map(|o| if o == "recent" { "recent" } else { "count" });
                let r = self.request(
                    "cuts",
                    json!({
                        "state": state, "order": order, "limit": limit, "since": since, "op": op,
                        "id": id, "detail": detail, "project": self.cli.project,
                    }),
                );
                self.finish(r, cuts_text)
            }
            MetricsCmd::CutsResolve { id, tx, note } => {
                let project = self
                    .cli
                    .project
                    .clone()
                    .or_else(|| self.folder.as_ref().map(|f| f.project.clone()));
                if project.is_none() {
                    err(msg!(
                        es: "jig cuts resolve necesita saber en qué proyecto está el @N: usa --project o corre el comando dentro de una carpeta de jig.\n",
                        en: "jig cuts resolve needs to know which project the @N is in: use --project or run the command inside a jig folder.\n"
                    )
                    .get());
                    return EXIT_USAGE;
                }
                let r = self.request(
                    "cuts_resolve",
                    json!({"id": id, "tx": tx, "project": project, "note": note, "agent": self.agent_id()}),
                );
                self.finish(r, |v| cuts_text(&json!({"cuts": [v], "total": 1})))
            }
            MetricsCmd::CutsReopen { id } => {
                let r = self.request(
                    "cuts_resolve",
                    json!({"id": id, "reopen": true, "agent": self.agent_id()}),
                );
                self.finish(r, |v| cuts_text(&json!({"cuts": [v], "total": 1})))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> Inputs {
        Inputs {
            flags: Flags::default(),
            since: None,
            agent: None,
            model: None,
            human: None,
            task: None,
            from: None,
            to: None,
            order: None,
            by: None,
            all: false,
            detail: false,
            limit: None,
        }
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn stats_takes_a_range_and_refuses_both_kinds_of_window() {
        let MetricsCmd::Stats { from, to, .. } =
            parse("stats", &words(&["@10..@40"]), inputs()).unwrap()
        else {
            panic!("not stats");
        };
        assert_eq!((from.as_deref(), to.as_deref()), (Some("@10"), Some("@40")));
        let MetricsCmd::Stats { from, to, .. } =
            parse("stats", &words(&["@10.."]), inputs()).unwrap()
        else {
            panic!("not stats");
        };
        assert_eq!((from.as_deref(), to), (Some("@10"), None));
        assert!(parse("stats", &words(&["nada"]), inputs()).is_err());
        let mut both = inputs();
        both.flags.every = Some(5);
        both.flags.recent = Some("7d".into());
        assert!(parse("stats", &[], both).is_err());
    }

    #[test]
    fn cuts_has_a_list_a_detail_a_resolve_and_a_reopen() {
        assert!(matches!(
            parse("cuts", &[], inputs()).unwrap(),
            MetricsCmd::Cuts {
                state: "open",
                id: None,
                ..
            }
        ));
        let mut all = inputs();
        all.all = true;
        assert!(matches!(
            parse("cuts", &[], all).unwrap(),
            MetricsCmd::Cuts { state: "all", .. }
        ));
        assert!(matches!(
            parse("cuts", &words(&["ab12cd34"]), inputs()).unwrap(),
            MetricsCmd::Cuts { id: Some(_), .. }
        ));
        let MetricsCmd::CutsResolve { id, tx, .. } =
            parse("cuts", &words(&["resolve", "ab12cd34", "@118"]), inputs()).unwrap()
        else {
            panic!("not resolve");
        };
        assert_eq!((id.as_str(), tx.as_str()), ("ab12cd34", "@118"));
        assert!(matches!(
            parse("cuts", &words(&["reopen", "ab12cd34"]), inputs()).unwrap(),
            MetricsCmd::CutsReopen { .. }
        ));
        assert!(parse("cuts", &words(&["resolve", "ab12cd34"]), inputs()).is_err());
        assert!(parse("cuts", &words(&["resolve", "ab12cd34", "pronto"]), inputs()).is_err());
    }

    #[test]
    fn the_text_of_stats_shows_rates_trends_and_the_two_tables() {
        let r = json!({
            "project": "demo", "range": {"from": 1, "to": 60}, "detail": false, "by": ["agent", "model"],
            "totals": {"entered": 50, "reverted": 4, "rate": 0.08, "incidents": 1, "reapplied": 2},
            "incidents_known": 1,
            "window": {"mode": "time", "recent_s": 604800, "previous_s": 2592000},
            "tables": {
                "agent": {"groups": [{"key": "s1", "entered": 30, "reverted": 3, "rate": 0.1, "incidents": 1, "reapplied": 2,
                    "recent": {"entered": 10, "reverted": 2, "rate": 0.2}, "previous": {"entered": 20, "reverted": 1, "rate": 0.05},
                    "trend": {"delta": 0.15, "direction": "up"}}], "total_groups": 1, "shown": 1},
                "model": {"groups": [], "total_groups": 0, "shown": 0},
            },
        });
        let text = stats_text(&r);
        assert!(
            text.contains("50 cambios entrados, 4 revertidos (8,0 %)"),
            "{text}"
        );
        assert!(
            text.contains("los últimos 7 d contra los 30 d anteriores"),
            "{text}"
        );
        assert!(text.contains("Por agente"), "{text}");
        assert!(
            text.contains("s1") && text.contains("10,0 %") && text.contains("sube"),
            "{text}"
        );
        assert!(
            text.contains("Por modelo") && text.contains("ningún cambio entrado"),
            "{text}"
        );
    }

    #[test]
    fn the_text_of_cuts_says_what_is_open_resolved_or_reopened() {
        let r = json!({
            "state": "all", "order": "count", "open": 1, "resolved": 1, "total": 2,
            "cuts": [
                {"id": "ab12cd34", "op": "land", "code": "Io", "message": "Too many open files", "count": 42,
                 "first_ms": 1, "last_ms": 2, "state": "reabierto", "reopened": 1, "failed_fix": 118,
                 "agents": [{"agent": "s1", "count": 40}], "examples": [{"ms": 2, "message": "Too many open files (os error 24)", "source": "client"}]},
                {"id": "ee00ff11", "op": "status", "code": "Unavailable", "message": "jigd no responde", "count": 3,
                 "first_ms": 1, "last_ms": 2, "state": "resuelto", "resolved": {"tx": 120}, "since_resolved": 0,
                 "agents": [], "examples": []},
            ],
        });
        let text = cuts_text(&r);
        assert!(
            text.contains("ab12cd34  ×42  Io land  «Too many open files»"),
            "{text}"
        );
        assert!(
            text.contains("REABIERTO") && text.contains("@118"),
            "{text}"
        );
        assert!(text.contains("[resuelto por @120]"), "{text}");
        assert!(text.contains("visto por el cliente"), "{text}");
        assert_eq!(
            crate::style::paint(&cuts_text(&json!({"cuts": []})), false, str::to_string),
            "Sin tropiezos  en este filtro\n"
        );
    }
}
