//! Agent-facing text of F4 (Spanish, facts and the next possible step): `@verde`, incidents,
//! reversions, `jig verify`, `jig reapply`, `jig gc` (contract F4 §10).

use serde_json::Value;

use crate::render;
use crate::term;

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// How many lines of a failing output `jig show` prints.
const OUTPUT_LINES: usize = 40;

fn reason_text(reason: &str) -> &'static str {
    match reason {
        "multiple_culprits" => "más de un cambio rompe las pruebas",
        "search_exhausted" => "se agotaron las corridas de la búsqueda",
        "revert_not_clean" => "el culpable no se puede deshacer sin choque con cambios posteriores",
        "revert_needs_regeneration" => {
            "deshacer el culpable pide regenerar archivos y este servidor no ejecuta comandos: deshazlo en tu copia (jig start, deja los archivos como antes, regenera y jig land)"
        }
        "unstable_failure" => "el fallo no se repitió con el culpable",
        "no_baseline" => "todavía no hay un @verde con el que comparar",
        "tip_moving" => "el tronco avanzaba demasiado rápido para revertir",
        "auto_revert_off" => "la reversión automática está apagada",
        "culprit_not_revertible" => "el culpable no se puede revertir",
        "culprit_only_rules" => "el culpable solo cambia jig.toml: lo decide una persona",
        "interaction" => "dos cambios que pasan por separado fallan juntos; no se revierte ninguno",
        _ => "sin señal fiable",
    }
}

/// One notice of a reverted change.
fn reverted_line(r: &Value) -> String {
    // The summary already opens with the first failing test ("T y 10 más"): say it once.
    let what = r
        .get("test")
        .and_then(Value::as_str)
        .filter(|t| !s(r, "summary").starts_with(*t))
        .map(|t| format!("{t}, "))
        .unwrap_or_default();
    format!(
        "Tu cambio @{} fue revertido en @{}: {}{}. Informe: {}. Para recuperarlo como borrador: {}.\n",
        n(r, "tx"),
        n(r, "revert_tx"),
        what,
        s(r, "summary"),
        s(r, "report"),
        s(r, "recover"),
    ) + &repair_hint(&r["repair"])
}

/// What the notice of a reverted change adds when a repairer is on it.
fn repair_hint(repair: &Value) -> String {
    match s(repair, "status") {
        "queued" | "running" => {
            "Un reparador lo está reintentando solo: jig verify dice cómo va; no lo rehagas a la vez.\n".to_string()
        }
        _ => String::new(),
    }
}

/// The incident as the agents' commands (`start`, `status`, `test`, `land`, ...) say it: one short line,
/// only when there is an open incident, saying what it means for the agent (contract F9 §2.2).
fn incident_line(trunk: &Value) -> String {
    let inc = &trunk["incident"];
    if inc.is_null() {
        return String::new();
    }
    let who = &inc["responsible"];
    if trunk["you_are_responsible"] == true {
        format!(
            "El tronco está roto por tu cambio @{} (incidente #{}): mira jig verify y arréglalo con un cambio nuevo; los demás siguen entrando.\n",
            n(who, "tx"),
            n(inc, "id")
        )
    } else {
        format!(
            "Tronco roto por @{} (incidente #{}): puedes seguir trabajando y entrar cambios; no tienes que arreglarlo.\n",
            n(who, "tx"),
            n(inc, "id")
        )
    }
}

/// The changes under suspicion that nothing reverted, one line each.
fn held_lines(trunk: &Value) -> String {
    trunk["held"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| {
            let tx = n(h, "tx");
            let state = if h["still_red"] == true {
                format!(
                    "@{tx} retenido: las pruebas siguen rojas por @{tx}; una rotura nueva quedaría tapada.\n"
                )
            } else if let Some(green) = h["green"].as_u64() {
                format!("@{tx} retenido: las pruebas ya pasan en @{green}, pero nadie ha cerrado la sospecha.\n")
            } else {
                String::new()
            };
            if let Some(revert) = h["reverted_by"].as_u64() {
                let paths: Vec<&str> = h["back_paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let back = n(h, "back_by");
                return format!(
                    "{state}Sospecha sin confirmar sobre @{tx} ({}): se revirtió en @{revert}, pero @{back} vuelve a traer parte ({}); decide una persona (si es falsa alarma, jig verify --dismiss @{tx} \"motivo\"). Para salir: jig revert @{back}, o entra un arreglo.\n",
                    s(h, "agent"),
                    term::line(&paths.join(", ")),
                );
            }
            format!(
                "{state}Sospecha sin confirmar sobre @{tx} ({}): no se ha revertido; decide una persona (jig verify --json dice quién dijo qué; si es falsa alarma, jig verify --dismiss @{tx} \"motivo\"). Si el servidor no puede ejecutar pruebas y solo hay un runner, nunca se revierte solo tras un fallo que informó un runner. Para salir: jig revert @{tx}, o entra un arreglo.\n",
                s(h, "agent"),
            )
        })
        .collect()
}

/// `jig revert @N` before it does anything: what it undoes and what may depend on it.
pub fn revert_preview(r: &Value) -> String {
    let of = n(r, "reverts");
    let change = &r["change"];
    let mut out = format!(
        "Revertir @{of} (agente {}, tarea «{}»): {}\nDeshace:\n",
        s(change, "agent"),
        s(change, "task"),
        s(change, "motive")
    );
    for f in r["files"].as_array().into_iter().flatten() {
        out.push_str(&format!("  {} ({})\n", s(f, "path"), s(f, "op")));
    }
    let later: Vec<&Value> = r["later"].as_array().into_iter().flatten().collect();
    if later.is_empty() {
        out.push_str("Ningún cambio posterior toca esos archivos.\n");
    } else {
        out.push_str(&format!(
            "Cambios posteriores sobre los mismos archivos (pueden chocar o depender de @{of}):\n"
        ));
        for t in later {
            let paths: Vec<&str> = t["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(&format!(
                "  @{} ({}) {}: {}\n",
                n(t, "tx"),
                s(t, "agent"),
                s(t, "motive"),
                paths.join(", ")
            ));
        }
    }
    for w in r["warnings"].as_array().into_iter().flatten() {
        out.push_str(&format!("Aviso ({}): {}\n", s(w, "code"), s(w, "message")));
    }
    let clashes: Vec<&str> = r["conflicts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["path"].as_str())
        .collect();
    if !clashes.is_empty() {
        out.push_str(&format!(
            "No se puede revertir: {} cambió después de @{of}. Arréglalo a mano: jig start \"arreglar @{of}\", edita y jig land \"por qué\" --fixes @{of}.\n",
            clashes.join(", ")
        ));
    } else if r["nothing_to_land"] == true {
        out.push_str(&format!(
            "Nada que revertir: @{of} ya no está en el tronco.\n"
        ));
    }
    let zones: Vec<&str> = r["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !zones.is_empty() {
        out.push_str(&format!(
            "Toca zonas protegidas ({}): quedará pendiente de aprobación.\n",
            zones.join(", ")
        ));
    }
    out
}

/// The answer of `jig revert @N`.
pub fn reverted(r: &Value) -> String {
    let of = n(r, "reverts");
    let person = if r["human_verified"] == true {
        ""
    } else {
        " Sin persona comprobada (socket local)."
    };
    if r["pending"] == true {
        format!(
            "La reversión de @{of} queda pendiente de aprobación ({}): jig approvals dice cuándo se decide.{person}\n",
            s(r, "approval")
        )
    } else if r["nothing_to_land"] == true {
        format!("Nada que revertir: @{of} ya no está en el tronco.\n")
    } else {
        format!(
            "@{of} revertido en @{}.{person}\n{}",
            n(r, "tx"),
            render::unchecked_line(r)
        )
    }
}

/// The incident in full, as `jig verify` says it.
fn incident_detail(trunk: &Value) -> String {
    let inc = &trunk["incident"];
    if inc.is_null() {
        return String::new();
    }
    let who = &inc["responsible"];
    let green = trunk
        .get("green")
        .and_then(Value::as_u64)
        .map_or("todavía no hay @verde".to_string(), |g| {
            format!("@verde sigue en @{g}")
        });
    let owner = if trunk["you_are_responsible"] == true {
        format!("El tronco está roto por tu cambio @{}", n(who, "tx"))
    } else {
        format!("El tronco está roto por @{}; no es tuyo", n(who, "tx"))
    };
    format!(
        "{owner} (incidente #{}, {}). Responsable: {}{}. {green}. {}\n",
        n(inc, "id"),
        reason_text(s(inc, "reason")),
        s(who, "agent"),
        who.get("folder")
            .and_then(Value::as_str)
            .map(|f| format!(" en {f}"))
            .unwrap_or_default(),
        s(inc, "summary"),
    )
}

/// The health of the trunk in one or two lines (empty when the project does not verify).
fn trunk_line(trunk: &Value, will_verify: &Value) -> String {
    if !trunk.is_object() {
        return String::new();
    }
    if let Some(why) = trunk["unknown"].as_str() {
        return format!(
            "Verde: no puedo preguntar al servidor ({why}); no significa que no haya.\n"
        );
    }
    let green =
        trunk
            .get("green")
            .and_then(Value::as_u64)
            .map_or("sin @verde todavía".to_string(), |g| {
                let kind = s(trunk, "green_kind");
                if kind.is_empty() {
                    format!("@verde @{g} ({})", s(trunk, "green_scope"))
                } else {
                    format!("@verde @{g} ({kind})")
                }
            });
    let green = match trunk.get("green_full").and_then(Value::as_u64) {
        Some(f) if trunk.get("green").and_then(Value::as_u64) != Some(f) => {
            format!("{green}, @verde-completo @{f}")
        }
        _ => green,
    };
    let verifying = if trunk["verifying"] == true {
        ", verificando ahora"
    } else {
        ""
    };
    // Testing is only promised when the server did not say it will not happen.
    let explain = match s(trunk, "mode") {
        _ if n(trunk, "unverified") == 0 => "",
        "manual" => " (nadie los prueba hasta que alguien pida `jig verify --now`)",
        _ if *will_verify == false => " (ahora nada los prueba automáticamente)",
        "idle" => {
            " (el servidor los prueba cuando la máquina esté tranquila; tú no tienes que hacer nada)"
        }
        "continuous" => {
            " (el servidor los prueba después por su cuenta; tú no tienes que hacer nada)"
        }
        _ => "",
    };
    let mut out = format!(
        "Tronco @{}: {green}; {} sin verificar{verifying}{explain}.\n",
        n(trunk, "tip"),
        n(trunk, "unverified")
    );
    out.push_str(&blocked_line(trunk));
    out.push_str(&accepted_lines(trunk));
    out.push_str(&incident_line(trunk));
    out.push_str(&held_lines(trunk));
    out
}

/// What goes before the answer of a command: the reversions of the caller's changes.
pub fn head(r: &Value) -> String {
    r["reverted"]
        .as_array()
        .into_iter()
        .flatten()
        .map(reverted_line)
        .collect()
}

/// What goes after the answer: the health of the trunk.
pub fn tail(r: &Value) -> String {
    trunk_line(&r["trunk"], &r["will_verify"])
}

fn wrap(r: &Value, body: String) -> String {
    format!("{}{}{}", head(r), body, tail(r))
}

/// Like [`wrap`] for `start`, `land` and `sync`: the result is the first line, then the reversions, then the rest.
fn wrap_result_first(r: &Value, body: String) -> String {
    let (first, rest) = body.split_once('\n').unwrap_or((&body, ""));
    format!("{first}\n{}{rest}{}", head(r), tail(r))
}

/// The line of a project where agents run no tests.
fn no_agent_tests(r: &Value) -> String {
    if r["agents_test"] == false {
        format!("Pruebas: {}.\n", crate::NO_AGENT_TESTS)
    } else {
        String::new()
    }
}

/// `jig start`.
pub fn start(r: &Value) -> String {
    let mut body = render::start(r);
    body.push_str(&no_agent_tests(r));
    for w in r["warnings"].as_array().into_iter().flatten() {
        body.push_str(&format!(
            "Aviso ({}): {} {}\n",
            s(w, "code"),
            s(w, "message"),
            s(w, "next")
        ));
    }
    for o in r["other_busy_folders"].as_array().into_iter().flatten() {
        body.push_str(&format!(
            "  Otra carpeta tuya ocupada: {} ({}).\n",
            s(o, "folder"),
            s(o, "task")
        ));
    }
    wrap_result_first(r, body)
}

/// `jig status`: also the folders of the sub-agents that work for this one.
pub fn status(r: &Value) -> String {
    let mut body = render::status(r);
    body.push_str(&no_agent_tests(r));
    if let Some(parent) = r["lineage"]["parent"].as_str() {
        body.push_str(&format!(
            "Carpeta hija de {parent}; su borrador es solo lo que cambió después de nacer.\n"
        ));
    }
    for c in r["children"].as_array().into_iter().flatten() {
        body.push_str(&format!(
            "Hija {} ({}): {} archivo(s) sin entrar. jig adopt {} los toma como borrador tuyo, o jig land \"por qué\" --folder {}.\n",
            s(c, "folder"),
            s(c, "agent"),
            n(c, "draft_total"),
            s(c, "folder"),
            s(c, "folder")
        ));
    }
    wrap(r, body)
}

/// `jig split`.
pub fn split(r: &Value) -> String {
    let mut out = String::new();
    if r["dry_run"] == true {
        out.push_str("Ensayo: no entra nada.\n");
        for (i, g) in r["groups"].as_array().into_iter().flatten().enumerate() {
            let files: Vec<&str> = g["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(&format!(
                "Grupo {} (tarea {}): {}\n",
                i + 1,
                g["task"].as_str().unwrap_or("la de la carpeta"),
                files.join(", ")
            ));
        }
        return out;
    }
    for e in r["entered"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "Grupo {} entró como @{} (tarea {}).\n",
            n(e, "group"),
            n(e, "tx"),
            e["task"].as_str().unwrap_or("la de la carpeta")
        ));
    }
    out.push_str(&format!("{}\n", s(r, "next")));
    out
}

/// `jig adopt`.
pub fn adopt(r: &Value) -> String {
    format!(
        "{} adoptada en {}. {}\n",
        s(r, "adopted"),
        s(r, "into"),
        s(r, "next")
    )
}

/// `jig sync`.
pub fn sync(r: &Value) -> String {
    wrap_result_first(r, render::sync(r))
}

/// What `land --mine` left out (shared mode): files several agents touched, files nobody recorded.
fn authorship_lines(a: &Value) -> String {
    let mut out = String::new();
    let names = |k: &str| -> Vec<String> {
        a[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().or_else(|| v["path"].as_str()))
            .map(str::to_string)
            .collect()
    };
    let shared = names("shared");
    if !shared.is_empty() {
        out.push_str(&format!(
            "Tocados también por otros agentes (siguen como borrador; --with-shared los entra): {}\n",
            shared.join(", ")
        ));
    }
    let unattributed = names("unattributed");
    if !unattributed.is_empty() {
        out.push_str(&format!(
            "Sin atribuir (los escribió un comando, no un editor; entran con --paths): {}\n",
            unattributed.join(", ")
        ));
    }
    out
}

/// `jig land`.
/// The `warnings` of a change that entered (or would), one line each.
pub(crate) fn warning_lines(r: &Value) -> String {
    (r["warnings"].as_array().into_iter().flatten())
        .map(|w| {
            let (message, next) = (s(w, "message"), s(w, "next"));
            let gap = match () {
                _ if next.is_empty() => "",
                _ if message.ends_with('.') => " ",
                _ => ". ",
            };
            format!("Aviso ({}): {message}{gap}{next}\n", s(w, "code"))
        })
        .collect()
}

pub fn land(r: &Value) -> String {
    if r["dry_run"] == true {
        let list = |k: &str| -> String {
            r[k].as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut out = format!(
            "Ensayo: no entra nada.\nEntraría: {}\nSeguiría como borrador: {}\n",
            list("would_land"),
            list("stays_as_draft")
        );
        out.push_str(&authorship_lines(&r["authorship"]));
        return out;
    }
    let mut out = wrap_result_first(r, render::land(r));
    // With a trunk line, that line already says it; a clone has none.
    // Where it already says it entered untested, nothing is added to it.
    let untested = r["untested"].is_object()
        || matches!(
            r["check_skipped"].as_str(),
            Some("host_only" | "server_exec_off")
        );
    if r["landed"] == true && !r["trunk"].is_object() && !untested {
        match r["will_verify"].as_bool() {
            Some(true) => {
                out.push_str("El servidor lo prueba después, según el modo del proyecto.\n")
            }
            Some(false) => out.push_str(
                "Este proyecto no tiene pruebas automáticas: nadie prueba este cambio por ti.\n",
            ),
            None => {}
        }
    }
    out.push_str(&authorship_lines(&r["authorship"]));
    out.push_str(&warning_lines(r));
    if let Some(rest) = r["stays_as_draft"].as_array().filter(|a| !a.is_empty()) {
        out.push_str(&format!(
            "{} archivo(s) siguen como borrador en la carpeta.\n",
            rest.len()
        ));
    }
    out.push_str(&render::land_next(r));
    out
}

/// `jig folders`.
pub fn folders(r: &Value) -> String {
    wrap(r, render::folders(r))
}

/// `jig log`: the reversions are listed after the records.
pub fn log(r: &Value) -> String {
    let mut out = render::log(r);
    if let Some(kind) = r["verde"]["kind"].as_str().filter(|k| !k.is_empty()) {
        out.push_str(&format!("@verde @{}: {kind}.\n", n(&r["verde"], "tx")));
    }
    if let Some(total) = r.get("total_matching") {
        out.push_str(&format!("Coinciden en total: {total}.\n"));
    }
    if let Some(before) = r["next_before"].as_u64() {
        out.push_str(&format!(
            "Hay más: repite el mismo comando con --before @{before}.\n"
        ));
    }
    if let Some(after) = r["next_after"].as_u64() {
        out.push_str(&format!(
            "Hay más: repite el mismo comando con --after @{after}.\n"
        ));
    }
    for t in r["records"].as_array().into_iter().flatten() {
        if let Some(by) = t.get("reverted_by").and_then(Value::as_u64) {
            out.push_str(&format!("@{} fue revertido por @{by}.\n", n(t, "tx")));
        }
    }
    out
}

/// `jig events`: one page of the diary.
pub fn events(r: &Value) -> String {
    let list: Vec<&Value> = r["events"].as_array().into_iter().flatten().collect();
    let mut out = String::new();
    for e in &list {
        out.push_str(&event_line(e));
    }
    if list.is_empty() {
        out.push_str(&format!(
            "Sin eventos nuevos. Cursor {} (último evento del diario: {}).\n",
            n(r, "cursor"),
            n(r, "head")
        ));
    }
    out.push_str(&format!(
        "Siguiente paso: jig events --after {} (--wait-ms 25000 espera a que haya uno; --follow no termina).\n",
        n(r, "cursor")
    ));
    out
}

/// One event of the diary as a line.
pub fn event_line(e: &Value) -> String {
    let mut line = format!("#{} {}", n(e, "seq"), s(e, "type"));
    for key in ["tx", "folder", "agent", "task", "reason", "code"] {
        match &e[key] {
            Value::Null => {}
            Value::String(t) if t.is_empty() => {}
            Value::String(t) => line.push_str(&format!(" {key}={t}")),
            other => line.push_str(&format!(" {key}={other}")),
        }
    }
    line.push('\n');
    line
}

/// `jig tree`: the entries of a folder.
pub fn tree(r: &Value) -> String {
    let mut out = format!("{}/ en @{}:\n", s(r, "path"), n(r, "tx"));
    for e in r["entries"].as_array().into_iter().flatten() {
        let last = e["last_tx"]
            .as_u64()
            .map_or("-".to_string(), |t| format!("@{t}"));
        out.push_str(&format!(
            "{}\t{}\t{} B\t{}\t{}\n",
            s(e, "kind"),
            s(e, "name"),
            n(e, "size"),
            last,
            s(e, "mode")
        ));
    }
    out.push_str("Siguiente paso: jig tree @N <carpeta> baja un nivel; jig cat @N <ruta> --inline lee un archivo.\n");
    out
}

/// `jig blame`: the ranges of a file with who wrote them.
pub fn blame(r: &Value) -> String {
    let mut out = format!(
        "{} en @{}: {} líneas.\n",
        s(r, "path"),
        n(r, "tx"),
        n(r, "lines")
    );
    for range in r["ranges"].as_array().into_iter().flatten() {
        let (from, to) = (n(range, "from"), n(range, "to"));
        let at = if from == to {
            format!("{from}")
        } else {
            format!("{from}-{to}")
        };
        match range["tx"].as_u64() {
            Some(tx) => out.push_str(&format!(
                "{at}\t@{tx}\t{}\t{}\n",
                s(range, "agent"),
                s(range, "motive")
            )),
            None => out.push_str(&format!("{at}\tsin origen conocido\n")),
        }
    }
    out.push_str("Siguiente paso: jig show @N abre la ficha de un cambio; jig diff @N <ruta> muestra lo que hizo.\n");
    out
}

/// `jig show`: the report of a reversion, in full.
pub fn show(r: &Value) -> String {
    let mut out = render::show(r);
    if let Some(by) = r.get("reverted_by").and_then(Value::as_u64) {
        out.push_str(&format!("Revertido por @{by}.\n"));
    }
    if let Some(of) = r.get("revert_of").and_then(Value::as_u64) {
        out.push_str(&format!("Revierte @{of}.\n"));
    }
    let report = &r["report"];
    if report.is_object() {
        let tests: Vec<&str> = report["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&format!(
            "Informe de la reversión de @{}: {}\n",
            n(report, "of"),
            s(report, "summary")
        ));
        if !tests.is_empty() {
            out.push_str(&format!("Pruebas que fallaron: {}\n", tests.join(", ")));
        }
        out.push_str(&format!(
            "Corridas gastadas: {}. Para recuperar el trabajo: jig reapply @{}\n",
            n(report, "runs"),
            n(report, "of")
        ));
        let tail = s(report, "output_tail");
        if !tail.is_empty() {
            let lines: Vec<&str> = tail.lines().collect();
            let from = lines.len().saturating_sub(OUTPUT_LINES);
            out.push_str("Salida de las pruebas (tramo del fallo y final):\n");
            for l in &lines[from..] {
                out.push_str(&format!("  {l}\n"));
            }
        }
    }
    out
}

/// `jig git export`: what the mirror gained, and the green note of `--green`.
pub fn git_export(r: &Value) -> String {
    let head = r["head"].as_str().unwrap_or("");
    let mut out = if n(r, "commits") == 0 {
        format!(
            "El espejo Git de {} ya estaba al día en @{} ({}).\n",
            s(r, "dest"),
            n(r, "tx"),
            &head[..head.len().min(12)]
        )
    } else {
        format!(
            "Espejo Git de {}: {} confirmaciones nuevas (@{}..@{}), main en {}.\n",
            s(r, "dest"),
            n(r, "commits"),
            n(r, "from_tx") + 1,
            n(r, "tx"),
            &head[..head.len().min(12)]
        )
    };
    if let Some(remote) = r["pushed"].as_str() {
        out.push_str(&format!("Empujado a {remote} (main).\n"));
    }
    out.push_str(&render::export_rules(r));
    if r["green"] == true {
        out.push_str(&format!(
            "Solo hasta el último verde (@{}), no hasta la punta (@{}).\n",
            n(r, "tx"),
            n(r, "tip")
        ));
        if let Some(kind) = r["green_kind"].as_str().filter(|k| !k.is_empty()) {
            out.push_str(&format!("Lo que prueba este verde: {kind}.\n"));
        }
    }
    out
}

/// `jig git import`: what the new project holds and what did not match.
pub fn git_import(r: &Value) -> String {
    let head = r["head"].as_str().unwrap_or("");
    let project = s(r, "project");
    let mut out = if r["history"] == true {
        format!(
            "Proyecto {project} creado desde la rama {} ({}): {} cambios (@1..@{}), {} archivos en la punta, en {} ms.\n",
            s(r, "branch"),
            &head[..head.len().min(12)],
            n(r, "commits"),
            n(r, "tx"),
            n(r, "files"),
            n(r, "ms"),
        )
    } else {
        format!(
            "Proyecto {project} creado desde la rama {} ({}) sin historia: @1 con {} archivos.\n",
            s(r, "branch"),
            &head[..head.len().min(12)],
            n(r, "files"),
        )
    };
    if n(r, "manifest_checked") > 0 {
        let bad = n(r, "manifest_mismatch_count");
        if bad == 0 {
            out.push_str(&format!(
                "Jig-Manifest comprobado en {} cambios: todos coinciden.\n",
                n(r, "manifest_checked")
            ));
        } else {
            out.push_str(&format!(
                "AVISO: Jig-Manifest no coincide en {bad} de {} cambios (el espejo no guarda carpetas vacías ni permisos finos): {}.\n",
                n(r, "manifest_checked"),
                r["manifest_mismatch"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_u64)
                    .map(|t| format!("@{t}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if let Some(skipped) = r["submodules_skipped"].as_array().filter(|a| !a.is_empty()) {
        out.push_str(&format!(
            "AVISO: submódulos omitidos (jig no los guarda): {}.\n",
            skipped
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push_str(&format!(
        "Para trabajar: jig start \"tarea\" --project {project}\n"
    ));
    out
}

/// `jig export` (`--green` says so).
pub fn export(r: &Value) -> String {
    let mut out = render::export(r);
    if r["green"] != true {
        return out;
    }
    let (tx, tip) = (n(r, "tx"), n(r, "tip"));
    if let Some(kind) = r["green_kind"].as_str().filter(|k| !k.is_empty()) {
        out.push_str(&format!("Lo que prueba este verde: {kind}.\n"));
    }
    out.push_str(&not_run_lines(&r["not_run"]));
    if r["level"] == "full" {
        out.push_str(&format!(
            "Es el último verde completo (@verde-completo @{tx}), no la punta del tronco.\n"
        ));
        if tip > tx {
            let fast = r["green_tx"].as_u64().filter(|g| *g > tx);
            out.push_str(&format!(
                "El tronco está en @{tip}: {} cambios desde ese completo{}. Para exportar la punta, pide un verde completo con jig verify --now --full --wait o usa jig export --green --verify <carpeta>.\n",
                tip - tx,
                fast.map(|g| format!(" (el verde rápido llega a @{g}, pero no se exporta)"))
                    .unwrap_or_default()
            ));
        }
    } else {
        out.push_str(&format!(
            "Es el último verde que vale para este pedido (@{tx}, {}), no la punta del tronco.\n",
            s(r, "green_scope")
        ));
        if r["level"] == "any" && r["green_full_tx"].as_u64() != Some(tx) {
            out.push_str("Ojo: no es un verde completo.\n");
        }
    }
    out
}

/// What `jig verify --now [--full]` answers.
pub fn verify_queued(full: bool) -> String {
    if full {
        "Verificación completa pedida: el servidor correrá la batería entera sobre la punta del tronco aunque ya esté en verde rápido, en cuanto pueda. Siguiente paso posible: jig verify --now --full --wait espera el resultado; jig verify muestra el avance.\n".to_string()
    } else {
        "Verificación pedida: el servidor probará la punta del tronco en cuanto pueda. Siguiente paso posible: jig verify muestra el avance y el resultado.\n".to_string()
    }
}

/// `jig verify --cancel`.
pub fn cancelled(r: &Value) -> String {
    if r["cancelled"] == true {
        format!(
            "Corrida cancelada (fase {}, @{}): se mata su comando; no se culpa ni se revierte a nadie. No vuelve a arrancar sola ahora: en modo manual, jig verify --now; en idle, la próxima vez que la máquina esté tranquila tras haber estado ocupada, o con el próximo cambio.\n",
            s(r, "phase"),
            n(r, "tip")
        )
    } else {
        "El verificador no tiene ninguna corrida en marcha: nada que cancelar.\n".to_string()
    }
}

/// Whether the marker the request was about reached the tip of the trunk.
pub fn verify_reached_tip(panel: &Value, full: bool) -> bool {
    let key = if full { "green_full" } else { "green" };
    panel[key]["tx"]
        .as_u64()
        .is_some_and(|g| g >= n(panel, "tip"))
}

/// The end of `jig verify --now [--wait]`: the verdict first, then the usual status.
pub fn verify_done(panel: &Value, full: bool) -> String {
    let tip = n(panel, "tip");
    let head = if verify_reached_tip(panel, full) {
        if full {
            format!("Verde completo: @verde-completo está en @{tip}.\n")
        } else {
            format!("Verde: @verde está en @{tip}.\n")
        }
    } else if panel["incident"].is_object() {
        "La verificación terminó con un incidente abierto; el tronco no está en verde.\n"
            .to_string()
    } else {
        "La verificación terminó sin dejar la punta en verde (revisa las reversiones y el último resultado).\n".to_string()
    };
    head + &verify(panel)
}

/// `jig verify --dismiss <n> "reason"`.
pub fn dismissed(r: &Value) -> String {
    format!(
        "Incidente #{} descartado: {}. Queda anotado en jig verify; @verde no se movió y el tronco se verifica de nuevo con el próximo cambio o con jig verify --now.\n",
        n(r, "dismissed"),
        s(r, "reason")
    )
}

pub fn dismissed_held(r: &Value) -> String {
    let who = if r["human_verified"] == true {
        ""
    } else {
        " (sin persona comprobada)"
    };
    format!(
        "Sospecha sobre @{} cerrada{who}; queda anotada en el registro del verificador. El cambio se queda.\n",
        n(r, "dismissed_held")
    )
}

/// Rules replaced lately with no verified person behind it.
fn accepted_lines(r: &Value) -> String {
    r["unverified_accepted"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            format!(
                "Reglas de @{} aceptadas sin persona verificada: {}\n",
                n(a, "tx"),
                term::line(a["reason"].as_str().unwrap_or_default())
            )
        })
        .collect()
}

/// What each run of the last verification with a failure was for, and what it took.
fn breakdown_lines(b: &Value) -> String {
    let Some(runs) = b["runs"].as_array().filter(|r| !r.is_empty()) else {
        return String::new();
    };
    let total: u64 = runs.iter().map(|r| n(r, "ms")).sum();
    let mut out = format!(
        "Corridas de la última verificación con fallo (@{}): {} en {:.1} s.\n",
        n(b, "tip"),
        runs.len(),
        total as f64 / 1000.0
    );
    for (i, r) in runs.iter().enumerate() {
        out.push_str(&format!(
            "  {}. {}: {} en {:.1} s ({}).\n",
            i + 1,
            s(r, "why"),
            if r["ok"] == true { "pasó" } else { "falló" },
            n(r, "ms") as f64 / 1000.0,
            if r["scope"] == "narrow" {
                "solo lo que falló"
            } else {
                s(r, "scope")
            }
        ));
    }
    out
}

/// Why the tip can have no green, when the verifier says so.
fn blocked_line(r: &Value) -> String {
    r["blocked"]["why"]
        .as_str()
        .map_or_else(String::new, |why| {
            format!(
                "Sin verde en @{}: {}\n",
                n(&r["blocked"], "tip"),
                term::line(why)
            )
        })
}

/// What a green did not run, one line each.
fn not_run_lines(list: &Value) -> String {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|n| format!("  No corrió {}: {}.\n", s(n, "what"), s(n, "why")))
        .collect()
}

/// `@verde-completo` and how far the trunk has moved from it.
fn full_lines(r: &Value) -> String {
    let rule = s(r, "green_rule");
    let partial = matches!(rule, "affected" | "check");
    let required = if partial {
        format!("jig export --green sigue [verify] green = \"{rule}\"")
    } else {
        "jig export --green solo exporta este".to_string()
    };
    match r.get("green_full").filter(|g| g.is_object()) {
        Some(g) => format!(
            "@verde-completo: @{} ({}), verificado el {}. {} cambios desde el último completo; {required}. Pedir uno: jig verify --now --full --wait.\n",
            n(g, "tx"),
            s(g, "scope"),
            render::format_time(n(g, "time_ms")),
            n(r, "unfull"),
        ),
        None => format!(
            "Todavía no hay @verde-completo ({} cambios sin verde completo); {}. Pedir uno: jig verify --now --full --wait.\n",
            n(r, "unfull"),
            if partial {
                required.as_str()
            } else {
                "mientras tanto jig export --green se niega (--green=fast exporta el rápido)"
            },
        ),
    }
}

/// `jig verify`.
pub fn verify(r: &Value) -> String {
    let mode = match s(r, "mode") {
        "manual" => {
            "activada en modo manual (solo corre cuando alguien la pide: jig verify --now; antes de entregar, jig export --green --verify <carpeta>)"
        }
        "idle" => {
            "activada en modo idle (corre en segundo plano, con prioridad baja, solo cuando la máquina está tranquila)"
        }
        "continuous" => "activada en modo continuo (corre tras cada cambio)",
        _ if r["enabled"] == true => "activada",
        _ => "apagada",
    };
    let mut out = format!("Verificación de {}: {mode}.\n", s(r, "project"));
    match r.get("green").filter(|g| g.is_object()) {
        Some(g) => {
            out.push_str(&format!(
                "@verde: @{} ({}), verificado el {}. El tronco está en @{}, {} sin verificar.\n",
                n(g, "tx"),
                s(g, "scope"),
                render::format_time(n(g, "time_ms")),
                n(r, "tip"),
                n(r, "unverified"),
            ));
            if !s(g, "kind").is_empty() {
                out.push_str(&format!("Es: {}.\n", s(g, "kind")));
            }
            out.push_str(&not_run_lines(&g["not_run"]));
            out.push_str(&full_lines(r));
            if s(g, "scope") == "receipt" {
                out.push_str(&format!(
                    "Ese verde es por comprobante: no corrió pruebas ahora; se reutilizó la corrida del {}. Si no te fías: jig verify --forget-receipts @{}.\n",
                    match g["receipt_ms"].as_u64() {
                        Some(ms) => render::format_time(ms),
                        None => "una fecha desconocida".to_string(),
                    },
                    n(g, "tx")
                ));
            }
        }
        None => out.push_str(&format!(
            "Todavía no hay @verde. El tronco está en @{}.\n",
            n(r, "tip")
        )),
    }
    out.push_str(&blocked_line(r));
    if let Some(run) = r.get("running").filter(|g| g.is_object()) {
        out.push_str(&format!(
            "Ahora: {} sobre @{} (corridas {}).\n",
            s(run, "phase"),
            n(run, "tip"),
            n(run, "runs")
        ));
    }
    if r["untested"].is_object() {
        let why = if r["untested"]["reason"] == "server_exec_off" {
            "el servidor no ejecuta comandos de este proyecto (jig project server-exec) y no hay ningún runner conectado que pueda probarlos"
        } else {
            "no hay ningún runner conectado que pueda probarlos"
        };
        out.push_str(&format!(
            "Sin probar: {} cambios; {why}.\n",
            n(&r["untested"], "changes")
        ));
    }
    if let Some(hint) = r["runner_hint"].as_str() {
        out.push_str(&format!("Runners: {hint}.\n"));
    }
    if let Some(last) = r.get("last_run").filter(|g| g.is_object()) {
        out.push_str(&format!(
            "Última corrida: @{} {} en {:.1} s ({}).\n",
            n(last, "tip"),
            if last["ok"] == true {
                "pasó"
            } else {
                "falló"
            },
            n(last, "duration_ms") as f64 / 1000.0,
            s(last, "scope")
        ));
    }
    out.push_str(&breakdown_lines(&r["breakdown"]));
    let trunk = serde_json::json!({
        "incident": r["incident"],
        "green": r["green"]["tx"],
        "you_are_responsible": false,
    });
    out.push_str(&incident_detail(&trunk));
    out.push_str(&held_lines(r));
    if let Some(i) = r.get("inconclusive").filter(|i| i.is_object()) {
        out.push_str(&format!(
            "Última verificación sin resultado: @{} (no terminó o no se pudo ejecutar; no es un fallo de pruebas, no se culpa a nadie y @verde simplemente no avanzó). Se vuelve a intentar sola o con jig verify --now.\n",
            n(i, "tip")
        ));
    }
    let reverts = r["reverts"].as_array().cloned().unwrap_or_default();
    if !reverts.is_empty() {
        out.push_str("Reversiones recientes:\n");
        for v in &reverts {
            out.push_str(&format!(
                "  @{} revirtió @{} ({}): {}\n",
                n(v, "revert_tx"),
                n(v, "tx"),
                s(v, "agent"),
                s(v, "summary")
            ));
        }
    }
    out.push_str(&repairs_lines(&r["repairs"]));
    let history_closed = r["history"].as_array().cloned().unwrap_or_default();
    for h in history_closed.iter().filter(|h| h["dismissed"].is_object()) {
        out.push_str(&format!(
            "Incidente #{} descartado a mano por {}: {}\n",
            n(h, "id"),
            s(&h["dismissed"], "agent"),
            s(&h["dismissed"], "reason")
        ));
    }
    let flaky = r["flaky"].as_array().cloned().unwrap_or_default();
    if !flaky.is_empty() {
        out.push_str("Pruebas inestables (fallaron una vez y pasaron al repetir):\n");
        for f in &flaky {
            let tests: Vec<&str> = f["tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(&format!("  en @{}: {}\n", n(f, "tip"), tests.join(", ")));
        }
    }
    let history = r["test_history"].as_array().cloned().unwrap_or_default();
    if !history.is_empty() {
        out.push_str("Historial de pruebas (inestables = fallaron y pasaron al repetir):\n");
        for h in &history {
            out.push_str(&format!(
                "  {}: {} fallos, {} veces pasó al repetir, {} rondas seguidas fallando{}\n",
                s(h, "test"),
                n(h, "fails"),
                n(h, "flaky_passes"),
                n(h, "consecutive"),
                if h["unstable"] == true {
                    " (inestable)"
                } else {
                    ""
                }
            ));
        }
    }
    for q in r["suppressed"].as_array().into_iter().flatten().take(3) {
        let tests: Vec<&str> = q["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&format!(
            "Sin buscar culpable en @{}: {} (inestable conocida; falla de nuevo hasta el umbral y se busca).\n",
            n(q, "tip"),
            tests.join(", ")
        ));
    }
    let st = &r["stats"];
    if n(st, "narrow_runs") > 0 {
        out.push_str(&format!(
            "Corridas acotadas a lo que falló: {} de {}.\n",
            n(st, "narrow_runs"),
            n(st, "runs")
        ));
    }
    out.push_str(&format!(
        "Cifras: {} corridas ({} verdes, {} por comprobante), {} inestables, {} reversiones, {} incidentes.\n",
        n(st, "runs"),
        n(st, "green_runs"),
        n(st, "receipts_reused"),
        n(st, "flaky"),
        n(st, "reverts"),
        n(st, "incidents"),
    ));
    out
}

/// `jig verify --forget-receipts [@N]`.
pub fn forgotten(r: &Value) -> String {
    match r["tx"].as_u64() {
        Some(tx) => format!(
            "Los comprobantes del árbol de @{tx} ya no cuentan: la próxima verificación de ese contenido corre las pruebas de verdad.\n"
        ),
        None => format!(
            "Los comprobantes de {} árboles ya no cuentan: la próxima verificación de cada contenido corre las pruebas de verdad.\n",
            n(r, "forgotten")
        ),
    }
}

/// The repairer's jobs, one line each (what became of them and what to do next).
pub fn repairs_lines(repairs: &Value) -> String {
    let jobs = repairs.as_array().cloned().unwrap_or_default();
    if jobs.is_empty() {
        return String::new();
    }
    let mut out = String::from("Reparaciones (el reparador, F11):\n");
    for j in jobs.iter().take(5) {
        out.push_str(&format!("  {}\n", flat_line(s(j, "line"))));
        if s(j, "status") == "failed" {
            out.push_str(&failed_check_lines(j, "    "));
            out.push_str(&diag_lines(j, "    "));
        }
    }
    out
}

/// The comprobación of the server that refused the last attempt (`check`, `rerun`, `affected`): the command
/// that ran, how it ended and the end of its output (contract F12.1 §2).
pub fn failed_check_lines(job: &Value, indent: &str) -> String {
    let Some(a) = job["attempts"].as_array().and_then(|a| a.last()) else {
        return String::new();
    };
    let Some(c) = a["checks"]
        .as_array()
        .and_then(|cs| cs.iter().find(|c| c["ok"] == false && c["skipped"] != true))
    else {
        return String::new();
    };
    let note = s(c, "note").trim_end();
    let mut lines = note.lines();
    let how = lines.next().unwrap_or("");
    let rest: Vec<&str> = lines.collect();
    let mut out = format!(
        "{indent}Falló la comprobación `{}` del servidor: `{}` {how}.\n",
        s(c, "name"),
        s(c, "command"),
    );
    if !rest.is_empty() {
        out.push_str(&format!("{indent}Final de su salida:\n"));
        for l in &rest[rest.len().saturating_sub(10)..] {
            out.push_str(&format!(
                "{indent}  {}\n",
                l.chars().take(200).collect::<String>()
            ));
        }
    }
    out
}

/// What the last attempt's command left behind (exit code, time, cost, the end of its output): kept even
/// when the package is gone (contract F12 §5).
pub fn diag_lines(job: &Value, indent: &str) -> String {
    let Some(d) = job["attempts"]
        .as_array()
        .and_then(|a| a.last())
        .map(|a| &a["diag"])
        .filter(|d| d.is_object())
    else {
        return String::new();
    };
    let cost = match d["cost_usd"].as_f64() {
        Some(c) => format!("costo {c:.2} USD"),
        None => "costo no informado".to_string(),
    };
    let mut out = format!(
        "{indent}Diagnóstico del comando: código {}, {:.1} s{}, {cost}.\n",
        d["exit_code"],
        d["duration_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        if d["timed_out"] == true {
            " (plazo agotado)"
        } else {
            ""
        },
    );
    let tail = s(d, "output_tail").trim_end();
    if !tail.is_empty() {
        let lines: Vec<&str> = tail.lines().collect();
        let from = lines.len().saturating_sub(8);
        out.push_str(&format!(
            "{indent}Final de su salida (secretos tachados):\n"
        ));
        for l in &lines[from..] {
            out.push_str(&format!(
                "{indent}  {}\n",
                l.chars().take(200).collect::<String>()
            ));
        }
    }
    out
}

fn flat_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `jig repair @N`.
pub fn repair(r: &Value) -> String {
    let of = n(r, "of");
    if r["queued"] == true && r["recheck"] == true {
        return format!(
            "Recomprobación de @{of} en cola (intento {} conservado): el servidor vuelve a correr check, las pruebas que fallaron, las afectadas y las reglas antitrampa sobre ese resultado, sin llamar al modelo; si pasa, entra como una reparación normal. jig repair @{of} --recheck --wait espera el resultado; jig verify dice cómo va.\n",
            n(r, "attempt")
        );
    }
    if r["queued"] == true {
        return format!(
            "Reparación de @{of} en cola ({}, hasta {} intento{}). Corre en segundo plano y no frena a nadie; jig verify dice cómo va y jig repair @{of} --wait espera el resultado. Si falla queda como estaba: jig reapply @{of} lo trae a mano.\n",
            match s(r, "trigger") {
                "once" => "intento puntual, [repair] apagado",
                _ => "manual",
            },
            n(r, "max_attempts"),
            if n(r, "max_attempts") == 1 { "" } else { "s" },
        );
    }
    format!(
        "Ya hay una reparación de @{of} en marcha ({}): no se lanza otra a la vez. jig verify dice cómo va.\n",
        s(r, "status")
    )
}

/// `jig repair @N --wait`, once the job has ended.
pub fn repaired(job: &Value) -> String {
    let mut out = format!("{}\n", flat_line(s(job, "line")));
    if s(job, "status") == "failed" {
        out.push_str(&failed_check_lines(job, "  "));
        out.push_str(&diag_lines(job, "  "));
    }
    if s(job, "status") == "entered" {
        out.push_str(&format!(
            "Ficha del cambio nuevo: jig show @{}.\n",
            n(job, "tx")
        ));
    }
    out
}

/// `jig reapply`.
pub fn reapply(r: &Value) -> String {
    let mut out = format!(
        "El cambio @{} (\"{}\") quedó como borrador en {} ({}): {} aplicados sobre el tronco actual.\n",
        n(r, "tx"),
        s(r, "motive"),
        s(r, "folder"),
        s(r, "path"),
        n(r, "applied"),
    );
    let conflicts: Vec<&str> = r["conflicts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !conflicts.is_empty() {
        out.push_str(&format!(
            "No se pudieron aplicar sobre el tronco actual (tienen la versión del tronco): {}. El cambio original está en jig show @{}.\n",
            conflicts.join(", "),
            n(r, "tx")
        ));
    }
    out.push_str(&format!(
        "Revertido por @{}. Cuando lo arregles: jig land \"motivo\" desde esa carpeta.\n",
        n(r, "reverted_by")
    ));
    out
}

/// `jig gc`.
pub fn leftovers(r: &Value) -> String {
    let line = |x: &Value| {
        format!(
            "{} contenidos sin referencia ({} bytes) y {} subidas viejas ({} bytes)",
            n(x, "blobs"),
            n(x, "blob_bytes"),
            n(x, "bundles"),
            n(x, "bundle_bytes")
        )
    };
    let mut out = format!("Hay {}.\n", line(r));
    for project in r["projects"].as_array().into_iter().flatten() {
        let name = project["project"].as_str().unwrap_or("?");
        out.push_str(&format!("  {name}: {}.\n", line(project)));
    }
    out
}

pub fn gc(r: &Value) -> String {
    let verb = if r["dry_run"] == true {
        "Se borrarían"
    } else {
        "Se borraron"
    };
    let mut out = format!(
        "{verb} {} de {} contenidos ({} bytes) y {} comprobantes viejos; {} se conservan ({} raíces).\n",
        n(r, "blobs_removed"),
        n(r, "blobs_total"),
        n(r, "bytes_removed"),
        n(r, "receipts_removed"),
        n(r, "blobs_kept"),
        n(r, "roots"),
    );
    for f in r["folders_removed"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  carpeta sin uso: {} ({})\n",
            s(f, "folder"),
            s(f, "path")
        ));
    }
    if r["packs"]["objects"].as_u64().unwrap_or(0) > 0 || r["repack"].is_object() {
        let p = &r["packs"];
        out.push_str(&format!(
            "Paquetes: {} con {} contenidos ({} bytes de contenido en {} bytes); {} empaquetados ya sin referencia.\n",
            n(p, "packs"),
            n(p, "objects"),
            n(p, "content_bytes"),
            n(p, "pack_bytes"),
            n(r, "packed_unreferenced"),
        ));
    }
    let rp = &r["repack"];
    if rp["nothing_to_do"] == true {
        out.push_str("Reempaquetado: nada que hacer.\n");
    } else if rp.is_object() {
        out.push_str(&format!(
            "Reempaquetado{}: {} contenidos sueltos ({} bytes) pasaron al paquete {}: {} deltas y {} enteros (cadena máxima {}), {} bytes en el paquete; se quitaron {} sueltos y {} paquetes viejos, {} sin referencia descartados, {} ilegibles omitidos.\n",
            if rp["dry_run"] == true { " (simulado)" } else { "" },
            n(rp, "loose_packed"),
            n(rp, "loose_bytes"),
            s(rp, "pack"),
            n(rp, "deltas"),
            n(rp, "fulls"),
            n(rp, "max_depth_seen"),
            n(rp, "pack_bytes"),
            n(rp, "loose_removed"),
            n(rp, "old_packs_removed"),
            n(rp, "dropped_unreferenced"),
            n(rp, "skipped_corrupt"),
        ));
    }
    let pc = &r["pack_check"];
    if pc.is_object() {
        let problems = pc["problems"].as_array().map_or(0, Vec::len);
        out.push_str(&format!(
            "Comprobación del almacén: {} sueltos, {} paquetes, {} contenidos empaquetados, {} bytes, {} problemas.\n",
            n(pc, "loose"),
            n(pc, "packs"),
            n(pc, "objects"),
            n(pc, "bytes"),
            problems
        ));
        for p in pc["problems"].as_array().into_iter().flatten().take(20) {
            out.push_str(&format!("  problema: {}\n", p.as_str().unwrap_or("?")));
        }
    }
    for p in r["pack_problems"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  paquete ilegible: {}\n",
            p.as_str().unwrap_or("?")
        ));
    }
    out.push_str(&format!("Tardó {} ms.\n", n(r, "ms")));
    out
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_two_markers_and_the_full_export_are_told_apart() {
        let trunk = json!({"tip": 9, "green": 9, "green_scope": "affected", "green_full": 4, "unverified": 0});
        let text = trunk_line(&trunk, &json!(true));
        assert!(
            text.contains("@verde @9 (affected), @verde-completo @4"),
            "{text}"
        );
        let same =
            json!({"tip": 9, "green": 9, "green_scope": "full", "green_full": 9, "unverified": 0});
        assert!(!trunk_line(&same, &json!(true)).contains("completo"));
        let exported = export(
            &json!({"tx": 4, "dest": "/d", "files": 3, "green": true, "level": "full",
            "tip": 9, "green_tx": 9, "green_full_tx": 4, "green_scope": "full"}),
        );
        assert!(
            exported.contains("último verde completo (@verde-completo @4)"),
            "{exported}"
        );
        assert!(
            exported.contains("5 cambios desde ese completo"),
            "{exported}"
        );
        assert!(
            exported.contains("jig verify --now --full --wait"),
            "{exported}"
        );
        let panel = json!({"tip": 9, "green": {"tx": 9}, "green_full": {"tx": 4}});
        assert!(!verify_reached_tip(&panel, true));
        assert!(verify_reached_tip(&panel, false));
        assert!(verify_queued(true).contains("--wait"));
    }

    #[test]
    fn a_reverted_change_is_told_with_the_test_and_how_to_recover_it() {
        let r = json!({"reverted": [{"tx": 4, "revert_tx": 9, "test": "c::t", "summary": "boom",
            "report": "jig show @9", "recover": "jig reapply @4"}]});
        let text = head(&r);
        assert!(
            text.contains("Tu cambio @4 fue revertido en @9: c::t, boom"),
            "{text}"
        );
        assert!(text.contains("jig show @9") && text.contains("jig reapply @4"));
        assert_eq!(head(&json!({})), "");
    }

    #[test]
    fn the_first_failing_test_is_not_said_twice_and_an_empty_land_says_where_the_base_went() {
        let r = json!({"reverted": [{"tx": 4, "revert_tx": 9, "test": "TestValidation",
            "summary": "TestValidation y 10 más: boom", "report": "jig show @9", "recover": "jig reapply @4"}]});
        assert!(
            head(&r).contains("@9: TestValidation y 10 más: boom"),
            "{}",
            head(&r)
        );
        assert_eq!(head(&r).matches("TestValidation").count(), 1);
        let empty = json!({"landed": false, "nothing_to_land": true, "tip": 9, "base_moved": true,
            "base_tx_before": 5, "base_tx": 9});
        let text = land(&empty);
        assert!(
            text.contains("Nada que entrar") && text.contains("Tu base pasó de @5 a @9"),
            "{text}"
        );
        assert!(text.contains("No se registró ningún cambio"));
    }

    #[test]
    fn the_trunk_line_explains_what_unverified_means_and_land_leads_with_its_result() {
        let mut trunk = json!({"tip": 28, "green": 25, "green_scope": "affected", "unverified": 7, "verifying": false});
        trunk["mode"] = json!("manual");
        let manual = trunk_line(&trunk, &json!(true));
        assert!(
            manual.contains("nadie los prueba hasta que alguien pida `jig verify --now`"),
            "{manual}"
        );
        trunk["mode"] = json!("idle");
        let idle = trunk_line(&trunk, &json!(true));
        assert!(idle.contains("cuando la máquina esté tranquila"), "{idle}");
        trunk["mode"] = json!("continuous");
        let line = trunk_line(&trunk, &json!(true));
        assert!(
            line.contains("@verde @25 (affected); 7 sin verificar"),
            "{line}"
        );
        assert!(
            line.contains(
                "el servidor los prueba después por su cuenta; tú no tienes que hacer nada"
            ),
            "{line}"
        );
        assert!(!trunk_line(&trunk, &json!(false)).contains("los prueba después"));
        assert!(!trunk_line(&json!({"tip": 3, "green": 3, "green_scope": "full", "unverified": 0, "verifying": false}), &json!(true)).contains("tú no tienes"));
        let landed = json!({"landed": true, "will_verify": true, "tx": 9, "changes": {"total": 1, "modified": 1},
            "check": {"command": "cargo check --workspace -j 4", "duration_ms": 12300},
            "reverted": [{"tx": 4, "revert_tx": 8, "test": "t", "summary": "boom", "report": "jig show @8", "recover": "jig reapply @4"}],
            "trunk": trunk});
        let text = land(&landed);
        assert!(
            text.starts_with("Entró @9 (1 archivo: 1 modificado).\n"),
            "{text}"
        );
        assert!(
            text.contains("check: pasó «cargo check --workspace -j 4» en 12,3 s"),
            "{text}"
        );
        assert!(text.find("Entró @9").unwrap() < text.find("fue revertido").unwrap());
    }

    #[test]
    fn land_ends_with_what_to_do_next_even_when_the_trunk_is_broken() {
        let landed = json!({"landed": true, "tx": 9, "changes": {"total": 1, "modified": 1},
            "next_step": "¿Terminaste la tarea? Ejecuta jig release (jig land no libera tu carpeta). ¿Sigues? Sigue editando y entra con jig land. Ficha: jig show @9.",
            "trunk": {"tip": 9, "green": 3, "green_scope": "full", "unverified": 6, "verifying": false,
                "incident": {"id": 2, "reason": "x", "responsible": {"agent": "a1", "tx": 5}},
                "you_are_responsible": false}});
        let text = land(&landed);
        let last = text.lines().last().unwrap();
        assert!(
            last.contains("jig release") && last.contains("Sigue editando"),
            "{text}"
        );
        assert!(text.find("Tronco roto").unwrap() < text.find("jig release").unwrap());
        // Not landed: no next-step line.
        assert!(!land(&json!({"landed": false, "tip": 3})).contains("jig release"));
    }

    #[test]
    fn a_held_change_names_its_ways_out_and_warns_while_the_tests_are_red() {
        let red = held_lines(&json!({"held": [{"tx": 2, "agent": "a", "still_red": true}]}));
        assert!(
            red.contains("@2 retenido: las pruebas siguen rojas por @2"),
            "{red}"
        );
        assert!(
            red.trim_end()
                .ends_with("jig revert @2, o entra un arreglo."),
            "{red}"
        );
        let fixed =
            held_lines(&json!({"held": [{"tx": 2, "agent": "a", "still_red": false, "green": 3}]}));
        assert!(!fixed.contains("rojas"), "{fixed}");
        let back = held_lines(&json!({"held": [{"tx": 4, "agent": "a", "still_red": true,
            "reverted_by": 5, "back_by": 6, "back_paths": ["src/comun.txt"]}]}));
        assert!(
            back.contains("se revirtió en @5, pero @6 vuelve a traer parte (src/comun.txt)"),
            "{back}"
        );
        assert!(!back.contains("no se ha revertido"), "{back}");
    }

    #[test]
    fn dismissing_says_it_and_verify_lists_it_and_an_inconclusive_run_blames_nobody() {
        assert!(
            dismissed(&json!({"dismissed": 1, "reason": "candado ajeno"}))
                .contains("Incidente #1 descartado: candado ajeno")
        );
        let text = verify(
            &json!({"project": "p", "enabled": true, "mode": "manual", "tip": 34,
            "unverified": 9, "green": {"tx": 25, "scope": "affected", "time_ms": 0},
            "inconclusive": {"tip": 34, "time_ms": 1, "runs": 1},
            "history": [{"id": 1, "dismissed": {"agent": "owner", "reason": "candado ajeno"}}]}),
        );
        assert!(
            text.contains("sin resultado") && text.contains("no se culpa a nadie"),
            "{text}"
        );
        assert!(
            text.contains("Incidente #1 descartado a mano por owner: candado ajeno"),
            "{text}"
        );
        assert!(!text.contains("roto"), "{text}");
    }

    #[test]
    fn the_incident_line_says_whose_it_is() {
        let mut trunk = json!({"tip": 9, "green": 3, "green_scope": "full", "unverified": 6, "verifying": false,
            "incident": {"id": 2, "reason": "multiple_culprits", "summary": "x falló",
                "responsible": {"agent": "a1", "folder": "p-02", "tx": 5}},
            "you_are_responsible": false});
        let text = trunk_line(&trunk, &json!(true));
        assert!(text.contains("Tronco roto por @5 (incidente #2)"), "{text}");
        assert!(
            text.contains("puedes seguir trabajando y entrar cambios; no tienes que arreglarlo"),
            "{text}"
        );
        // One short line, no reason code, no output of the project's test command.
        assert_eq!(text.lines().filter(|l| l.contains("roto")).count(), 1);
        assert!(
            !text.contains("multiple")
                && !text.contains("x falló")
                && !text.contains("Responsable")
        );
        trunk["you_are_responsible"] = json!(true);
        assert!(trunk_line(&trunk, &json!(true)).contains("roto por tu cambio @5"));
        // `jig verify` keeps the detail.
        let detail = incident_detail(
            &json!({"incident": trunk["incident"], "green": 3, "you_are_responsible": false}),
        );
        assert!(
            detail.contains("Responsable: a1 en p-02") && detail.contains("x falló"),
            "{detail}"
        );
        assert_eq!(trunk_line(&Value::Null, &Value::Null), "");
    }
    #[test]
    fn a_repair_is_told_with_how_it_ended_and_how_to_go_on() {
        let queued = json!({"of": 39, "queued": true, "trigger": "once", "max_attempts": 1});
        let text = repair(&queued);
        assert!(text.contains("Reparación de @39 en cola") && text.contains("[repair] apagado"));
        assert!(text.contains("jig repair @39 --wait") && text.contains("jig reapply @39"));
        let busy = json!({"of": 39, "queued": false, "already": true, "status": "running"});
        assert!(repair(&busy).contains("no se lanza otra a la vez"));
        let failed = json!({"status": "failed", "of": 39,
            "line": "reparación de @39 falló: las pruebas siguen fallando; para retomarlo a mano: jig reapply @39"});
        assert!(repaired(&failed).starts_with("reparación de @39 falló"));
        let entered = json!({"status": "entered", "of": 39, "tx": 50, "line": "reparación de @39 entró como @50"});
        assert!(repaired(&entered).contains("jig show @50"));
    }

    #[test]
    fn a_failed_repair_shows_what_its_command_left_behind() {
        let job = json!({"status": "failed", "of": 39, "line": "reparación de @39 falló: auth",
            "attempts": [{"diag": {"exit_code": 0, "duration_ms": 5200, "timed_out": false,
                "cost_usd": null, "output_tail": "x\nNot logged in · Please run /login\n"}}]});
        let text = repairs_lines(&json!([job.clone()]));
        assert!(
            text.contains("código 0, 5.2 s, costo no informado"),
            "{text}"
        );
        assert!(text.contains("Not logged in"), "{text}");
        assert!(repaired(&job).contains("Diagnóstico del comando"));
    }

    #[test]
    fn a_failed_repair_says_which_server_check_refused_it_with_its_command_and_output() {
        let job = json!({"of": 39, "status": "failed", "line": "reparación de @39 falló: x",
            "attempts": [{"checks": [
                {"name": "check", "command": "true", "ok": true, "skipped": false, "note": ""},
                {"name": "affected", "command": "sh run.sh 'a'", "ok": false, "skipped": false,
                 "note": "terminó con código 3\nuno\nENTORNO CAIDO"}]}]});
        let text = repaired(&job);
        assert!(
            text.contains("Falló la comprobación `affected` del servidor: `sh run.sh 'a'` terminó con código 3."),
            "{text}"
        );
        assert!(text.contains("ENTORNO CAIDO"), "{text}");
        assert!(
            !text.contains("`check`"),
            "only the check that failed: {text}"
        );
        let r = json!({"of": 39, "queued": true, "recheck": true, "attempt": 1});
        let q = repair(&r);
        assert!(
            q.contains("Recomprobación de @39") && q.contains("sin llamar al modelo"),
            "{q}"
        );
    }

    #[test]
    fn jig_verify_lists_the_repairs_and_the_notice_says_one_is_on_it() {
        let v = json!({"project": "p", "enabled": true, "mode": "manual", "tip": 9, "unverified": 1,
            "repairs": [{"of": 39, "status": "failed",
                "line": "reparación de @39 falló: x; para retomarlo a mano: jig reapply @39"}],
            "stats": {}});
        let text = verify(&v);
        assert!(text.contains("Reparaciones"), "{text}");
        assert!(
            text.contains("reparación de @39 falló: x; para retomarlo a mano: jig reapply @39")
        );
        let none = json!({"project": "p", "tip": 1, "unverified": 0, "stats": {}});
        assert!(!verify(&none).contains("Reparaciones"));
        let r = json!({"reverted": [{"tx": 4, "revert_tx": 9, "test": "t", "summary": "boom",
            "report": "jig show @9", "recover": "jig reapply @4",
            "repair": {"status": "running", "line": "en curso"}}]});
        assert!(head(&r).contains("Un reparador lo está reintentando solo"));
        let done = json!({"reverted": [{"tx": 4, "revert_tx": 9, "test": "t", "summary": "boom",
            "report": "jig show @9", "recover": "jig reapply @4", "repair": {"status": "failed"}}]});
        assert!(!head(&done).contains("reparador"));
    }

    #[test]
    fn a_revert_says_it_entered_untested() {
        let text = reverted(
            &json!({"reverts": 3, "tx": 8, "checked": false, "check_skipped": "host_only"}),
        );
        assert!(
            text.contains("\nEntró @8 sin probar: este servidor no ejecuta pruebas"),
            "{text}"
        );
    }

    #[test]
    fn each_run_of_a_failed_verification_says_what_it_was_for() {
        let text = breakdown_lines(&json!({"tip": 9, "runs": [
            {"why": "batería", "scope": "full", "ok": false, "ms": 30000},
            {"why": "sin el culpable", "scope": "narrow", "ok": true, "ms": 1500},
        ]}));
        assert!(text.contains("(@9): 2 en 31.5 s"), "{text}");
        assert!(
            text.contains("1. batería: falló en 30.0 s (full)"),
            "{text}"
        );
        assert!(
            text.contains("2. sin el culpable: pasó en 1.5 s (solo lo que falló)"),
            "{text}"
        );
        assert_eq!(breakdown_lines(&Value::Null), "");
    }
}

/// `jig queue`: who waits, the batch in flight and the last ones (P4.3).
pub fn queue(r: &Value) -> String {
    let mut out = format!("Cola de {} (tronco @{}):\n", s(r, "project"), n(r, "tip"));
    let waiting = r["waiting"].as_array().cloned().unwrap_or_default();
    if waiting.is_empty() {
        out.push_str("  Nadie espera.\n");
    }
    for w in &waiting {
        let zones: Vec<&str> = w["zones"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&format!(
            "  espera {}  {}  «{}»  {} ms  {}{}\n",
            s(w, "agent"),
            s(w, "folder"),
            s(w, "task"),
            n(w, "since_ms"),
            render::files(n(w, "files")),
            if zones.is_empty() {
                String::new()
            } else {
                format!("  zonas: {}", zones.join(", "))
            }
        ));
    }
    if r["running"].is_object() {
        let run = &r["running"];
        let who: Vec<&str> = run["members"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["agent"].as_str())
            .collect();
        out.push_str(&format!(
            "  lote {} en {} desde hace {} ms: {}\n",
            n(run, "batch_id"),
            match s(run, "phase") {
                "check" => "comprobación",
                _ => "unión",
            },
            n(run, "elapsed_ms"),
            who.join(", ")
        ));
    }
    for b in r["recent"].as_array().into_iter().flatten().take(10) {
        let txs: Vec<String> = b["txs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|t| format!("@{t}"))
            .collect();
        out.push_str(&format!(
            "  lote {}: {} de {} en {} ms{}\n",
            n(b, "batch_id"),
            s(b, "outcome"),
            n(b, "size"),
            n(b, "took_ms"),
            if txs.is_empty() {
                String::new()
            } else {
                format!(" ({})", txs.join(" "))
            }
        ));
    }
    out.push_str("Siguiente paso: jig events --follow cuenta cada cambio de la cola; jig show @N dice el lote de uno que entró.\n");
    out
}

fn counts_text(c: &Value) -> String {
    format!("{} fallos", n(c, "fail"))
}

fn failure_lines(list: &Value, out: &mut String) {
    for f in list.as_array().into_iter().flatten() {
        let at = match (f["file"].as_str(), f["line"].as_u64()) {
            (Some(file), Some(line)) => format!("  {file}:{line}"),
            (Some(file), None) => format!("  {file}"),
            _ => String::new(),
        };
        out.push_str(&format!(
            "    {}{}{}\n",
            s(f, "test"),
            at,
            if f["flaky"] == true {
                "  (inestable)"
            } else {
                ""
            }
        ));
    }
}

/// `jig tests`: how the verifier covered one change (P4.5).
pub fn tests(r: &Value) -> String {
    let position = match s(r, "position") {
        "before_green" => "cubierto por una corrida que pasó",
        "reverted" => "revertido",
        _ => "posterior al último verde: todavía sin corrida que pase",
    };
    let mut out = format!("@{}: {position}.\n", n(r, "tx"));
    if let Some(run) = r["covered_by"].as_object() {
        let run = Value::Object(run.clone());
        out.push_str(&format!(
            "  corrida {} ({}) en @{}, cubre @{}..@{}, {} ms\n",
            n(&run, "run_id"),
            s(&run, "scope"),
            n(&run, "tip"),
            n(&run["covers"], "from"),
            n(&run["covers"], "to"),
            n(&run, "finished_ms").saturating_sub(n(&run, "started_ms"))
        ));
    }
    if let Some(by) = r["reverted_by"].as_u64() {
        out.push_str(&format!("  revertido por @{by}\n"));
    }
    if r["failed_in"].is_object() {
        out.push_str(&format!(
            "  falló en la corrida {} ({})\n",
            n(&r["failed_in"], "run_id"),
            counts_text(&r["counts"])
        ));
    }
    failure_lines(&r["failures"], &mut out);
    // `flatten` marks what a server says, this word too.
    if s(r, "detail").ends_with("unavailable") {
        out.push_str(&format!(
            "Detalle por prueba no disponible: {}\n",
            s(r, "detail_reason")
        ));
    }
    out.push_str(
        "Siguiente paso: jig runs lista las corridas; jig show @N abre la ficha del cambio.\n",
    );
    out
}

/// `jig runs`.
pub fn runs(r: &Value) -> String {
    let mut out = format!(
        "Corridas del verificador de {} (tronco @{}):\n",
        s(r, "project"),
        n(r, "tip")
    );
    for run in r["runs"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  {}  {}  @{}  cubre @{}..@{}  {}  {}\n",
            n(run, "run_id"),
            s(run, "scope"),
            n(run, "tip"),
            n(&run["covers"], "from"),
            n(&run["covers"], "to"),
            if run["ok"] == true { "pasó" } else { "falló" },
            counts_text(&run["counts"])
        ));
    }
    if let Some(next) = r["next_before"].as_u64() {
        out.push_str(&format!("Hay más: jig runs --before {next}.\n"));
    }
    out.push_str("Siguiente paso: jig tests @N dice qué corrida cubrió un cambio.\n");
    out
}

/// `jig zones` without a path: the approval policy (P4.6).
pub fn policy(r: &Value) -> String {
    let mut out = format!(
        "Política de aprobación de {} (leída de jig.toml en @{}):\n",
        s(r, "project"),
        n(&r["source"], "tx")
    );
    for z in r["zones"].as_array().into_iter().flatten() {
        let paths: Vec<&str> = z["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&format!(
            "  zona «{}»: {}\n",
            s(z, "name"),
            paths.join(", ")
        ));
    }
    let cmds: Vec<&str> = r["sensitive_commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !cmds.is_empty() {
        out.push_str(&format!("  comandos sensibles: {}\n", cmds.join(", ")));
    }
    if r["enabled"] != true {
        out.push_str("  Sin zonas ni comandos sensibles: todo entra sin aprobación.\n");
    }
    out.push_str("Siguiente paso: jig zones <ruta> dice si una ruta cae en una zona.\n");
    out
}

/// `jig zones <path>`.
pub fn zone_for(r: &Value) -> String {
    let zones: Vec<String> = r["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|z| {
            format!(
                "«{}» ({})",
                s(z, "zone"),
                z["rule"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    if zones.is_empty() {
        format!(
            "{}: ninguna zona la cubre; un cambio que la toque entra sin aprobación.\n",
            s(r, "path")
        )
    } else {
        format!(
            "{}: cae en {}; un cambio que la toque espera a una persona (A3).\n",
            s(r, "path"),
            zones.join(" y ")
        )
    }
}

/// `jig git mirror`.
pub fn git_mirror(r: &Value) -> String {
    match r["head_commit"].as_str() {
        None => "El espejo Git de este proyecto todavía no existe. Siguiente paso: jig git mirror --sync lo crea.\n".to_string(),
        Some(head) => format!(
            "Espejo Git de {}: {} en @{} ({} detrás de la punta @{}), rama main{}.\nSiguiente paso: jig git index dice la confirmación de cada @N; jig git mirror --sync lo pone al día.\n",
            s(r, "project"),
            head,
            n(r, "exported_up_to"),
            n(r, "lag"),
            n(r, "tip"),
            // Only the local socket says where it is.
            r["path"]
                .as_str()
                .map_or_else(String::new, |p| format!(", en {p}")),
        ),
    }
}

/// `jig git index`.
pub fn git_index(r: &Value) -> String {
    let mut out = format!(
        "Confirmaciones de @{}..@{} (el espejo llega a @{}):\n",
        n(r, "from"),
        n(r, "to"),
        n(r, "exported_up_to")
    );
    for e in r["entries"].as_array().into_iter().flatten() {
        match e["commit"].as_str() {
            Some(c) => out.push_str(&format!("  @{}  {c}\n", n(e, "tx"))),
            None => out.push_str(&format!("  @{}  sin exportar\n", n(e, "tx"))),
        }
    }
    if let Some(next) = r["next_from"].as_u64() {
        out.push_str(&format!("Hay más: jig git index --from @{next}.\n"));
    }
    out
}
