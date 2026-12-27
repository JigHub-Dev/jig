//! Agent-facing text of F4 (facts and the next possible step): `@verde`, incidents,
//! reversions, `jig verify`, `jig reapply`, `jig gc` (contract F4 §10).

use jig_types::{msg, tr};
use serde_json::Value;

use crate::render;
use crate::term;

// lang:begin

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// How many lines of a failing output `jig show` and `jig verify` print.
const OUTPUT_LINES: usize = 40;
/// The longest line of it `jig verify` prints.
const OUTPUT_WIDTH: usize = 300;

/// The tip whose failing run explains a red trunk: the open incident's, or else the last run's when it
/// failed and nothing turned green since. `None` when the trunk is not red.
pub fn red_tip(panel: &Value) -> Option<u64> {
    if let Some(tip) = panel["incident"]["tip"].as_u64() {
        return Some(tip);
    }
    let last = &panel["last_run"];
    let tip = last["tip"].as_u64()?;
    let green_since = panel["green"]["tx"].as_u64().is_some_and(|g| g >= tip);
    (last["ok"] == false && !green_since).then_some(tip)
}

/// What `jig verify` shows of the output of a failing run (one of `runs` with `output`): the stretch of
/// the failure and the end. The answer arrives with its lines already escaped and marked (`term`).
pub fn failure_log(run: &Value) -> String {
    let lines: Vec<&str> = s(run, "output").trim_end().lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let bare: Vec<&str> = lines.iter().map(|l| l.trim_start_matches("│ ")).collect();
    let shown = jig_runner::capture::excerpt_lines(&bare, OUTPUT_LINES);
    let mut out = tr!(
        es: "Registro de la corrida {} sobre @{}, que falló (lo que imprimió la orden{}):\n", en: "Log of run {} on @{}, which failed (what the command printed{}):\n",
        n(run, "run_id"),
        n(run, "tip"),
        if shown.len() < lines.len() {
            msg!(es: ": tramo del fallo y final", en: ": the failing part and the end").get()
        } else {
            ""
        }
    );
    let mut next = 0;
    for i in shown {
        if i > next {
            out.push_str(
                &tr!(es: "  [… {} líneas omitidas]\n", en: "  [… {} lines omitted]\n", i - next),
            );
        }
        let line: String = lines[i].chars().take(OUTPUT_WIDTH).collect();
        out.push_str(&format!("  {line}\n"));
        next = i + 1;
    }
    out
}

fn reason_text(reason: &str) -> &'static str {
    match reason {
        "multiple_culprits" => msg!(es: "más de un cambio rompe las pruebas", en: "more than one change breaks the tests").get(),
        "search_exhausted" => msg!(es: "se agotaron las corridas de la búsqueda", en: "the search ran out of runs").get(),
        "revert_not_clean" => msg!(es: "el culpable no se puede deshacer sin choque con cambios posteriores", en: "the culprit cannot be undone without clashing with later changes").get(),
        "revert_needs_regeneration" => {
            msg!(es: "deshacer el culpable pide regenerar archivos y este servidor no ejecuta comandos: deshazlo en tu copia (jig start, deja los archivos como antes, regenera y jig land)", en: "undoing the culprit requires regenerating files and this server runs no commands: undo it in your copy (jig start, put the files back as they were, regenerate and jig land)").get()
        }
        "unstable_failure" => msg!(es: "el fallo no se repitió con el culpable", en: "the failure did not repeat with the culprit").get(),
        "no_baseline" => msg!(es: "todavía no hay un @verde con el que comparar", en: "there is no @verde to compare with yet").get(),
        "tip_moving" => msg!(es: "el tronco avanzaba demasiado rápido para revertir", en: "the trunk was moving too fast to revert").get(),
        "auto_revert_off" => msg!(es: "la reversión automática está apagada", en: "automatic revert is off").get(),
        "culprit_not_revertible" => msg!(es: "el culpable no se puede revertir", en: "the culprit cannot be reverted").get(),
        "culprit_only_rules" => msg!(es: "el culpable solo cambia jig.toml: lo decide una persona", en: "the culprit only changes jig.toml: a person decides").get(),
        "interaction" => msg!(es: "dos cambios que pasan por separado fallan juntos; no se revierte ninguno", en: "two changes that pass on their own fail together; neither is reverted").get(),
        _ => msg!(es: "sin señal fiable", en: "no reliable signal").get(),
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
    tr!(
        es: "Tu cambio @{} fue revertido en @{}: {}{}. Informe: {}. Para recuperarlo como borrador: {}.\n", en: "Your change @{} was reverted in @{}: {}{}. Report: {}. To get it back as a draft: {}.\n",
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
            msg!(es: "Un reparador lo está reintentando solo: jig verify dice cómo va; no lo rehagas a la vez.\n", en: "A repairer is retrying it on its own: jig verify says how it goes; do not redo it at the same time.\n").get().to_string()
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
        tr!(
            es: "El tronco está roto por tu cambio @{} (incidente #{}): mira jig verify y arréglalo con un cambio nuevo; los demás siguen entrando.\n", en: "The trunk is broken by your change @{} (incident #{}): look at jig verify and fix it with a new change; the others keep landing.\n",
            n(who, "tx"),
            n(inc, "id")
        )
    } else {
        tr!(
            es: "Tronco roto por @{} (incidente #{}): puedes seguir trabajando y entrar cambios; no tienes que arreglarlo.\n", en: "Trunk broken by @{} (incident #{}): you can keep working and landing changes; you do not have to fix it.\n",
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
                tr!(
                    es: "@{tx} retenido: las pruebas siguen rojas por @{tx}; una rotura nueva quedaría tapada.\n", en: "@{tx} held: the tests are still red because of @{tx}; a new break would be hidden.\n"
                )
            } else if let Some(green) = h["green"].as_u64() {
                tr!(es: "@{tx} retenido: las pruebas ya pasan en @{green}, pero nadie ha cerrado la sospecha.\n", en: "@{tx} held: the tests already pass at @{green}, but nobody has closed the suspicion.\n")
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
                return tr!(
                    es: "{state}Sospecha sin confirmar sobre @{tx} ({}): se revirtió en @{revert}, pero @{back} vuelve a traer parte ({}); decide una persona (si es falsa alarma, jig verify --dismiss @{tx} \"motivo\"). Para salir: jig revert @{back}, o entra un arreglo.\n", en: "{state}Unconfirmed suspicion about @{tx} ({}): it was reverted in @{revert}, but @{back} brings part of it back ({}); a person decides (if it is a false alarm, jig verify --dismiss @{tx} \"reason\"). To get out: jig revert @{back}, or land a fix.\n",
                    s(h, "agent"),
                    term::line(&paths.join(", ")),
                );
            }
            tr!(
                es: "{state}Sospecha sin confirmar sobre @{tx} ({}): no se ha revertido; decide una persona (jig verify --json dice quién dijo qué; si es falsa alarma, jig verify --dismiss @{tx} \"motivo\"). Si el servidor no puede ejecutar pruebas y solo hay un runner, nunca se revierte solo tras un fallo que informó un runner. Para salir: jig revert @{tx}, o entra un arreglo.\n", en: "{state}Unconfirmed suspicion about @{tx} ({}): it has not been reverted; a person decides (jig verify --json says who said what; if it is a false alarm, jig verify --dismiss @{tx} \"reason\"). If the server cannot run tests and there is only one runner, nothing is ever reverted on its own after a failure reported by a runner. To get out: jig revert @{tx}, or land a fix.\n",
                s(h, "agent"),
            )
        })
        .collect()
}

/// `jig revert @N` before it does anything: what it undoes and what may depend on it.
pub fn revert_preview(r: &Value) -> String {
    let of = n(r, "reverts");
    let change = &r["change"];
    let mut out = tr!(
        es: "Revertir @{of} (agente {}, tarea «{}»): {}\nDeshace:\n", en: "Revert @{of} (agent {}, task “{}”): {}\nUndoes:\n",
        s(change, "agent"),
        s(change, "task"),
        s(change, "motive")
    );
    for f in r["files"].as_array().into_iter().flatten() {
        out.push_str(&format!("  {} ({})\n", s(f, "path"), s(f, "op")));
    }
    let later: Vec<&Value> = r["later"].as_array().into_iter().flatten().collect();
    if later.is_empty() {
        out.push_str(msg!(es: "Ningún cambio posterior toca esos archivos.\n", en: "No later change touches those files.\n").get());
    } else {
        out.push_str(&tr!(
            es: "Cambios posteriores sobre los mismos archivos (pueden chocar o depender de @{of}):\n", en: "Later changes to the same files (they may clash with or depend on @{of}):\n"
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
        out.push_str(
            &tr!(es: "Aviso ({}): {}\n", en: "Warning ({}): {}\n", s(w, "code"), s(w, "message")),
        );
    }
    let clashes: Vec<&str> = r["conflicts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["path"].as_str())
        .collect();
    if !clashes.is_empty() {
        out.push_str(&tr!(
            es: "No se puede revertir: {} cambió después de @{of}. Arréglalo a mano: jig start \"arreglar @{of}\", edita y jig land \"por qué\" --fixes @{of}.\n", en: "Cannot revert: {} changed after @{of}. Fix it by hand: jig start \"fix @{of}\", edit and jig land \"why\" --fixes @{of}.\n",
            clashes.join(", ")
        ));
    } else if r["nothing_to_land"] == true {
        out.push_str(&tr!(
            es: "Nada que revertir: @{of} ya no está en el tronco.\n", en: "Nothing to revert: @{of} is no longer in the trunk.\n"
        ));
    }
    let zones: Vec<&str> = r["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !zones.is_empty() {
        out.push_str(&tr!(
            es: "Toca zonas protegidas ({}): quedará pendiente de aprobación.\n", en: "Touches protected zones ({}): it will wait for approval.\n",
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
        msg!(es: " Sin persona comprobada (socket local).", en: " No verified person (local socket).").get()
    };
    if r["pending"] == true {
        tr!(
            es: "La reversión de @{of} queda pendiente de aprobación ({}): jig approvals dice cuándo se decide.{person}\n", en: "The revert of @{of} is waiting for approval ({}): jig approvals says when it is decided.{person}\n",
            s(r, "approval")
        )
    } else if r["nothing_to_land"] == true {
        tr!(es: "Nada que revertir: @{of} ya no está en el tronco.\n", en: "Nothing to revert: @{of} is no longer in the trunk.\n")
    } else {
        tr!(
            es: "@{of} revertido en @{}.{person}\n{}", en: "@{of} reverted in @{}.{person}\n{}",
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
    let green = trunk.get("green").and_then(Value::as_u64).map_or(
        msg!(es: "todavía no hay @verde", en: "there is no @verde yet")
            .get()
            .to_string(),
        |g| tr!(es: "@verde sigue en @{g}", en: "@verde is still at @{g}"),
    );
    let owner = if trunk["you_are_responsible"] == true {
        tr!(es: "El tronco está roto por tu cambio @{}", en: "The trunk is broken by your change @{}", n(who, "tx"))
    } else {
        tr!(es: "El tronco está roto por @{}; no es tuyo", en: "The trunk is broken by @{}; it is not yours", n(who, "tx"))
    };
    tr!(
        es: "{owner} (incidente #{}, {}). Responsable: {}{}. {green}. {}\n", en: "{owner} (incident #{}, {}). Responsible: {}{}. {green}. {}\n",
        n(inc, "id"),
        reason_text(s(inc, "reason")),
        s(who, "agent"),
        who.get("folder")
            .and_then(Value::as_str)
            .map(|f| tr!(es: " en {f}", en: " in {f}"))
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
        return tr!(
            es: "Verde: no puedo preguntar al servidor ({why}); no significa que no haya.\n", en: "Green: cannot ask the server ({why}); this does not mean there is none.\n"
        );
    }
    let green = trunk.get("green").and_then(Value::as_u64).map_or(
        msg!(es: "sin @verde todavía", en: "no @verde yet")
            .get()
            .to_string(),
        |g| {
            let kind = s(trunk, "green_kind");
            if kind.is_empty() {
                tr!(es: "@verde @{g} ({})", en: "@verde @{g} ({})", s(trunk, "green_scope"))
            } else {
                tr!(es: "@verde @{g} ({kind})", en: "@verde @{g} ({kind})")
            }
        },
    );
    let green = match trunk.get("green_full").and_then(Value::as_u64) {
        Some(f) if trunk.get("green").and_then(Value::as_u64) != Some(f) => {
            tr!(es: "{green}, @verde-completo @{f}", en: "{green}, @verde-completo @{f}")
        }
        _ => green,
    };
    let verifying = if trunk["verifying"] == true {
        msg!(es: ", verificando ahora", en: ", verifying now").get()
    } else {
        ""
    };
    // Testing is only promised when the server did not say it will not happen.
    let explain = match s(trunk, "mode") {
        _ if n(trunk, "unverified") == 0 => "",
        "manual" => msg!(es: " (nadie los prueba hasta que alguien pida `jig verify --now`)", en: " (nobody tests them until someone asks for `jig verify --now`)").get(),
        _ if *will_verify == false => msg!(es: " (ahora nada los prueba automáticamente)", en: " (nothing tests them automatically right now)").get(),
        "idle" => {
            msg!(es: " (el servidor los prueba cuando la máquina esté tranquila; tú no tienes que hacer nada)", en: " (the server tests them when the machine is quiet; you do not have to do anything)").get()
        }
        "continuous" => {
            msg!(es: " (el servidor los prueba después por su cuenta; tú no tienes que hacer nada)", en: " (the server tests them later on its own; you do not have to do anything)").get()
        }
        _ => "",
    };
    let mut out = tr!(
        es: "Tronco @{}: {green}; {} sin verificar{verifying}{explain}.\n", en: "Trunk @{}: {green}; {} unverified{verifying}{explain}.\n",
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
        tr!(es: "Pruebas: {}.\n", en: "Tests: {}.\n", crate::NO_AGENT_TESTS.get())
    } else {
        String::new()
    }
}

/// `jig start`.
pub fn start(r: &Value) -> String {
    let mut body = render::start(r);
    body.push_str(&no_agent_tests(r));
    for w in r["warnings"].as_array().into_iter().flatten() {
        body.push_str(&tr!(
            es: "Aviso ({}): {} {}\n", en: "Warning ({}): {} {}\n",
            s(w, "code"),
            s(w, "message"),
            s(w, "next")
        ));
    }
    for o in r["other_busy_folders"].as_array().into_iter().flatten() {
        body.push_str(&tr!(
            es: "  Otra carpeta tuya ocupada: {} ({}).\n", en: "  Another busy folder of yours: {} ({}).\n",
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
        body.push_str(&tr!(
            es: "Carpeta hija de {parent}; su borrador es solo lo que cambió después de nacer.\n", en: "Child folder of {parent}; its draft is only what changed after it was created.\n"
        ));
    }
    for c in r["children"].as_array().into_iter().flatten() {
        body.push_str(&tr!(
            es: "Hija {} ({}): {} archivo(s) sin entrar. jig adopt {} los toma como borrador tuyo, o jig land \"por qué\" --folder {}.\n", en: "Child {} ({}): {} file(s) not landed. jig adopt {} takes them as your draft, or jig land \"why\" --folder {}.\n",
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
        out.push_str(msg!(es: "Ensayo: no entra nada.\n", en: "Dry run: nothing lands.\n").get());
        for (i, g) in r["groups"].as_array().into_iter().flatten().enumerate() {
            let files: Vec<&str> = g["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(&tr!(
                es: "Grupo {} (tarea {}): {}\n", en: "Group {} (task {}): {}\n",
                i + 1,
                g["task"].as_str().unwrap_or(msg!(es: "la de la carpeta", en: "the folder's").get()),
                files.join(", ")
            ));
        }
        return out;
    }
    for e in r["entered"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "Grupo {} entró como @{} (tarea {}).\n", en: "Group {} landed as @{} (task {}).\n",
            n(e, "group"),
            n(e, "tx"),
            e["task"].as_str().unwrap_or(msg!(es: "la de la carpeta", en: "the folder's").get())
        ));
    }
    out.push_str(&format!("{}\n", s(r, "next")));
    out
}

/// `jig adopt`.
pub fn adopt(r: &Value) -> String {
    tr!(
        es: "{} adoptada en {}. {}\n", en: "{} adopted into {}. {}\n",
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
        out.push_str(&tr!(
            es: "Tocados también por otros agentes (siguen como borrador; --with-shared los entra): {}\n", en: "Also touched by other agents (they stay as a draft; --with-shared lands them): {}\n",
            shared.join(", ")
        ));
    }
    let unattributed = names("unattributed");
    if !unattributed.is_empty() {
        out.push_str(&tr!(
            es: "Sin atribuir (los escribió un comando, no un editor; entran con --paths): {}\n", en: "Unattributed (written by a command, not an editor; they land with --paths): {}\n",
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
            tr!(es: "Aviso ({}): {message}{gap}{next}\n", en: "Warning ({}): {message}{gap}{next}\n", s(w, "code"))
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
        let mut out = tr!(
            es: "Ensayo: no entra nada.\nEntraría: {}\nSeguiría como borrador: {}\n", en: "Dry run: nothing lands.\nWould land: {}\nWould stay as draft: {}\n",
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
                out.push_str(msg!(es: "El servidor lo prueba después, según el modo del proyecto.\n", en: "The server tests it later, according to the project's mode.\n").get())
            }
            Some(false) => out.push_str(
                msg!(es: "Este proyecto no tiene pruebas automáticas: nadie prueba este cambio por ti.\n", en: "This project has no automatic tests: nobody tests this change for you.\n").get(),
            ),
            None => {}
        }
    }
    out.push_str(&authorship_lines(&r["authorship"]));
    out.push_str(&warning_lines(r));
    if let Some(rest) = r["stays_as_draft"].as_array().filter(|a| !a.is_empty()) {
        out.push_str(&tr!(
            es: "{} archivo(s) siguen como borrador en la carpeta.\n", en: "{} file(s) stay as a draft in the folder.\n",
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
        out.push_str(
            &tr!(es: "@verde @{}: {kind}.\n", en: "@verde @{}: {kind}.\n", n(&r["verde"], "tx")),
        );
    }
    if let Some(total) = r.get("total_matching") {
        out.push_str(&tr!(es: "Coinciden en total: {total}.\n", en: "Total matching: {total}.\n"));
    }
    if let Some(before) = r["next_before"].as_u64() {
        out.push_str(&tr!(
            es: "Hay más: repite el mismo comando con --before @{before}.\n", en: "There are more: repeat the same command with --before @{before}.\n"
        ));
    }
    if let Some(after) = r["next_after"].as_u64() {
        out.push_str(&tr!(
            es: "Hay más: repite el mismo comando con --after @{after}.\n", en: "There are more: repeat the same command with --after @{after}.\n"
        ));
    }
    for t in r["records"].as_array().into_iter().flatten() {
        if let Some(by) = t.get("reverted_by").and_then(Value::as_u64) {
            out.push_str(&tr!(es: "@{} fue revertido por @{by}.\n", en: "@{} was reverted by @{by}.\n", n(t, "tx")));
        }
    }
    out
}

/// What the server gives at most of a `jig log` it answers without a cursor: by itself, and
/// filtered by path, agent or time.
const LOG_MOST: usize = 1000;
const LOG_MOST_FILTERED: usize = 200;

/// The line that says such an answer stopped short of what was `asked`, and how to go on. Empty
/// when it did not, and when the answer brings its own cursor.
pub fn log_cut(r: &Value, asked: u64, filtered: bool) -> String {
    let most = if filtered {
        LOG_MOST_FILTERED
    } else {
        LOG_MOST
    };
    let records = r["records"].as_array().map_or(&[][..], Vec::as_slice);
    let oldest = records.last().map_or(0, |t| n(t, "tx"));
    if r.get("next_before").is_some() || asked <= most as u64 || records.len() < most || oldest <= 1
    {
        return String::new();
    }
    tr!(es: "Cortado en {most} cambios, lo máximo por petición: sigue con el mismo comando y --before @{oldest}.\n", en: "Cut at {most} changes, the most one request gives: go on with the same command and --before @{oldest}.\n")
}

/// `jig events`: one page of the diary.
pub fn events(r: &Value) -> String {
    let list: Vec<&Value> = r["events"].as_array().into_iter().flatten().collect();
    let mut out = String::new();
    for e in &list {
        out.push_str(&event_line(e));
    }
    if list.is_empty() {
        out.push_str(&tr!(
            es: "Sin eventos nuevos. Cursor {} (último evento del diario: {}).\n", en: "No new events. Cursor {} (last event of the journal: {}).\n",
            n(r, "cursor"),
            n(r, "head")
        ));
    }
    out.push_str(&tr!(
        es: "Siguiente paso: jig events --after {} (--wait-ms 25000 espera a que haya uno; --follow no termina).\n", en: "Next step: jig events --after {} (--wait-ms 25000 waits for one; --follow does not end).\n",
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
    let mut out = tr!(es: "{}/ en @{}:\n", en: "{}/ at @{}:\n", s(r, "path"), n(r, "tx"));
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
    out.push_str(msg!(es: "Siguiente paso: jig tree @N <carpeta> baja un nivel; jig cat @N <ruta> --inline lee un archivo.\n", en: "Next step: jig tree @N <folder> goes down one level; jig cat @N <path> --inline reads a file.\n").get());
    out
}

/// `jig blame`: the ranges of a file with who wrote them.
pub fn blame(r: &Value) -> String {
    let mut out = tr!(
        es: "{} en @{}: {} líneas.\n", en: "{} at @{}: {} lines.\n",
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
            None => {
                out.push_str(&tr!(es: "{at}\tsin origen conocido\n", en: "{at}\tunknown origin\n"))
            }
        }
    }
    out.push_str(msg!(es: "Siguiente paso: jig show @N abre la ficha de un cambio; jig diff @N <ruta> muestra lo que hizo.\n", en: "Next step: jig show @N opens the record of a change; jig diff @N <path> shows what it did.\n").get());
    out
}

/// `jig show`: the report of a reversion, in full.
pub fn show(r: &Value) -> String {
    let mut out = render::show(r);
    if let Some(by) = r.get("reverted_by").and_then(Value::as_u64) {
        out.push_str(&tr!(es: "Revertido por @{by}.\n", en: "Reverted by @{by}.\n"));
    }
    if let Some(of) = r.get("revert_of").and_then(Value::as_u64) {
        out.push_str(&tr!(es: "Revierte @{of}.\n", en: "Reverts @{of}.\n"));
    }
    let report = &r["report"];
    if report.is_object() {
        let tests: Vec<&str> = report["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&tr!(
            es: "Informe de la reversión de @{}: {}\n", en: "Report of the revert of @{}: {}\n",
            n(report, "of"),
            s(report, "summary")
        ));
        if !tests.is_empty() {
            out.push_str(&tr!(es: "Pruebas que fallaron: {}\n", en: "Tests that failed: {}\n", tests.join(", ")));
        }
        out.push_str(&tr!(
            es: "Corridas gastadas: {}. Para recuperar el trabajo: jig reapply @{}\n", en: "Runs spent: {}. To get the work back: jig reapply @{}\n",
            n(report, "runs"),
            n(report, "of")
        ));
        let tail = s(report, "output_tail");
        if !tail.is_empty() {
            let lines: Vec<&str> = tail.lines().collect();
            let from = lines.len().saturating_sub(OUTPUT_LINES);
            out.push_str(msg!(es: "Salida de las pruebas (tramo del fallo y final):\n", en: "Test output (the failing part and the end):\n").get());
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
        tr!(
            es: "El espejo Git de {} ya estaba al día en @{} ({}).\n", en: "The Git mirror of {} was already up to date at @{} ({}).\n",
            s(r, "dest"),
            n(r, "tx"),
            &head[..head.len().min(12)]
        )
    } else {
        tr!(
            es: "Espejo Git de {}: {} confirmaciones nuevas (@{}..@{}), main en {}.\n", en: "Git mirror of {}: {} new commits (@{}..@{}), main at {}.\n",
            s(r, "dest"),
            n(r, "commits"),
            n(r, "from_tx") + 1,
            n(r, "tx"),
            &head[..head.len().min(12)]
        )
    };
    if let Some(remote) = r["pushed"].as_str() {
        out.push_str(&tr!(es: "Empujado a {remote} (main).\n", en: "Pushed to {remote} (main).\n"));
    }
    out.push_str(&render::export_rules(r));
    if r["green"] == true {
        out.push_str(&tr!(
            es: "Solo hasta el último verde (@{}), no hasta la punta (@{}).\n", en: "Only up to the last green (@{}), not up to the tip (@{}).\n",
            n(r, "tx"),
            n(r, "tip")
        ));
        if let Some(kind) = r["green_kind"].as_str().filter(|k| !k.is_empty()) {
            out.push_str(&tr!(es: "Lo que prueba este verde: {kind}.\n", en: "What this green proves: {kind}.\n"));
        }
    }
    out
}

/// `jig git import`: what the new project holds and what did not match.
pub fn git_import(r: &Value) -> String {
    let head = r["head"].as_str().unwrap_or("");
    let project = s(r, "project");
    let mut out = if r["history"] == true {
        tr!(
            es: "Proyecto {project} creado desde la rama {} ({}): {} cambios (@1..@{}), {} archivos en la punta, en {} ms.\n", en: "Project {project} created from branch {} ({}): {} changes (@1..@{}), {} files at the tip, in {} ms.\n",
            s(r, "branch"),
            &head[..head.len().min(12)],
            n(r, "commits"),
            n(r, "tx"),
            n(r, "files"),
            n(r, "ms"),
        )
    } else {
        tr!(
            es: "Proyecto {project} creado desde la rama {} ({}) sin historia: @1 con {} archivos.\n", en: "Project {project} created from branch {} ({}) without history: @1 with {} files.\n",
            s(r, "branch"),
            &head[..head.len().min(12)],
            n(r, "files"),
        )
    };
    if n(r, "manifest_checked") > 0 {
        let bad = n(r, "manifest_mismatch_count");
        if bad == 0 {
            out.push_str(&tr!(
                es: "Jig-Manifest comprobado en {} cambios: todos coinciden.\n", en: "Jig-Manifest checked on {} changes: all match.\n",
                n(r, "manifest_checked")
            ));
        } else {
            out.push_str(&tr!(
                es: "AVISO: Jig-Manifest no coincide en {bad} de {} cambios (el espejo no guarda carpetas vacías ni permisos finos): {}.\n", en: "WARNING: Jig-Manifest does not match in {bad} of {} changes (the mirror does not keep empty folders or fine-grained permissions): {}.\n",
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
        out.push_str(&tr!(
            es: "AVISO: submódulos omitidos (jig no los guarda): {}.\n", en: "WARNING: submodules skipped (jig does not store them): {}.\n",
            skipped
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push_str(&tr!(
        es: "Para trabajar: jig start \"tarea\" --project {project}\n", en: "To work: jig start \"task\" --project {project}\n"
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
        out.push_str(&tr!(es: "Lo que prueba este verde: {kind}.\n", en: "What this green proves: {kind}.\n"));
    }
    out.push_str(&not_run_lines(&r["not_run"]));
    if r["level"] == "full" {
        out.push_str(&tr!(
            es: "Es el último verde completo (@verde-completo @{tx}), no la punta del tronco.\n", en: "This is the last full green (@verde-completo @{tx}), not the tip of the trunk.\n"
        ));
        if tip > tx {
            let fast = r["green_tx"].as_u64().filter(|g| *g > tx);
            out.push_str(&tr!(
                es: "El tronco está en @{tip}: {} cambios desde ese completo{}. Para exportar la punta, pide un verde completo con jig verify --now --full --wait o usa jig export --green --verify <carpeta>.\n", en: "The trunk is at @{tip}: {} changes since that full one{}. To export the tip, ask for a full green with jig verify --now --full --wait or use jig export --green --verify <folder>.\n",
                tip - tx,
                fast.map(|g| tr!(es: " (el verde rápido llega a @{g}, pero no se exporta)", en: " (the fast green reaches @{g}, but it is not exported)"))
                    .unwrap_or_default()
            ));
        }
    } else {
        out.push_str(&tr!(
            es: "Es el último verde que vale para este pedido (@{tx}, {}), no la punta del tronco.\n", en: "This is the last green that counts for this request (@{tx}, {}), not the tip of the trunk.\n",
            s(r, "green_scope")
        ));
        if r["level"] == "any" && r["green_full_tx"].as_u64() != Some(tx) {
            out.push_str(msg!(es: "Ojo: no es un verde completo.\n", en: "Note: this is not a full green.\n").get());
        }
    }
    out
}

/// What `jig verify --now [--full]` answers.
pub fn verify_queued(full: bool) -> String {
    if full {
        msg!(es: "Verificación completa pedida: el servidor correrá la batería entera sobre la punta del tronco aunque ya esté en verde rápido, en cuanto pueda. Siguiente paso posible: jig verify --now --full --wait espera el resultado; jig verify muestra el avance.\n", en: "Full verification requested: the server will run the whole test suite on the tip of the trunk even if it is already fast green, as soon as it can. Possible next step: jig verify --now --full --wait waits for the result; jig verify shows the progress.\n").get().to_string()
    } else {
        msg!(es: "Verificación pedida: el servidor probará la punta del tronco en cuanto pueda. Siguiente paso posible: jig verify muestra el avance y el resultado.\n", en: "Verification requested: the server will test the tip of the trunk as soon as it can. Possible next step: jig verify shows the progress and the result.\n").get().to_string()
    }
}

/// `jig verify --cancel`.
pub fn cancelled(r: &Value) -> String {
    if r["cancelled"] == true {
        tr!(
            es: "Corrida cancelada (fase {}, @{}): se mata su comando; no se culpa ni se revierte a nadie. No vuelve a arrancar sola ahora: en modo manual, jig verify --now; en idle, la próxima vez que la máquina esté tranquila tras haber estado ocupada, o con el próximo cambio.\n", en: "Run cancelled (phase {}, @{}): its command is killed; nobody is blamed or reverted. It does not start again on its own now: in manual mode, jig verify --now; in idle, the next time the machine is quiet after being busy, or with the next change.\n",
            s(r, "phase"),
            n(r, "tip")
        )
    } else {
        msg!(es: "El verificador no tiene ninguna corrida en marcha: nada que cancelar.\n", en: "The verifier has no run in progress: nothing to cancel.\n").get().to_string()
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
            tr!(es: "Verde completo: @verde-completo está en @{tip}.\n", en: "Full green: @verde-completo is at @{tip}.\n")
        } else {
            tr!(es: "Verde: @verde está en @{tip}.\n", en: "Green: @verde is at @{tip}.\n")
        }
    } else if panel["incident"].is_object() {
        msg!(es: "La verificación terminó con un incidente abierto; el tronco no está en verde.\n", en: "Verification ended with an open incident; the trunk is not green.\n").get()
            .to_string()
    } else {
        msg!(es: "La verificación terminó sin dejar la punta en verde (revisa las reversiones y el último resultado).\n", en: "Verification ended without leaving the tip green (check the reverts and the last result).\n").get().to_string()
    };
    head + &verify(panel)
}

/// `jig verify --dismiss <n> "reason"`.
pub fn dismissed(r: &Value) -> String {
    tr!(
        es: "Incidente #{} descartado: {}. Queda anotado en jig verify; @verde no se movió y el tronco se verifica de nuevo con el próximo cambio o con jig verify --now.\n", en: "Incident #{} dismissed: {}. It stays noted in jig verify; @verde did not move and the trunk is verified again with the next change or with jig verify --now.\n",
        n(r, "dismissed"),
        s(r, "reason")
    )
}

pub fn dismissed_held(r: &Value) -> String {
    let who = if r["human_verified"] == true {
        ""
    } else {
        msg!(es: " (sin persona comprobada)", en: " (no verified person)").get()
    };
    tr!(
        es: "Sospecha sobre @{} cerrada{who}; queda anotada en el registro del verificador. El cambio se queda.\n", en: "Suspicion about @{} closed{who}; it stays noted in the verifier's log. The change stays.\n",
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
            tr!(
                es: "Reglas de @{} aceptadas sin persona verificada: {}\n", en: "Rules of @{} accepted without a verified person: {}\n",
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
    let mut out = tr!(
        es: "Corridas de la última verificación con fallo (@{}): {} en {:.1} s.\n", en: "Runs of the last verification with a failure (@{}): {} in {:.1} s.\n",
        n(b, "tip"),
        runs.len(),
        total as f64 / 1000.0
    );
    for (i, r) in runs.iter().enumerate() {
        out.push_str(&tr!(
            es: "  {}. {}: {} en {:.1} s ({}).\n", en: "  {}. {}: {} in {:.1} s ({}).\n",
            i + 1,
            s(r, "why"),
            if r["ok"] == true { msg!(es: "pasó", en: "passed").get() } else { msg!(es: "falló", en: "failed").get() },
            n(r, "ms") as f64 / 1000.0,
            if r["scope"] == "narrow" {
                msg!(es: "solo lo que falló", en: "only what failed").get()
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
            tr!(
                es: "Sin verde en @{}: {}\n", en: "No green at @{}: {}\n",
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
        .map(|n| tr!(es: "  No corrió {}: {}.\n", en: "  {} did not run: {}.\n", s(n, "what"), s(n, "why")))
        .collect()
}

/// `@verde-completo` and how far the trunk has moved from it.
fn full_lines(r: &Value) -> String {
    let rule = s(r, "green_rule");
    let partial = matches!(rule, "affected" | "check");
    let required = if partial {
        tr!(es: "jig export --green sigue [verify] green = \"{rule}\"", en: "jig export --green follows [verify] green = \"{rule}\"")
    } else {
        msg!(es: "jig export --green solo exporta este", en: "jig export --green only exports this one").get().to_string()
    };
    match r.get("green_full").filter(|g| g.is_object()) {
        Some(g) => tr!(
            es: "@verde-completo: @{} ({}), verificado el {}. {} cambios desde el último completo; {required}. Pedir uno: jig verify --now --full --wait.\n", en: "@verde-completo: @{} ({}), verified on {}. {} changes since the last full one; {required}. Ask for one: jig verify --now --full --wait.\n",
            n(g, "tx"),
            s(g, "scope"),
            render::format_time(n(g, "time_ms")),
            n(r, "unfull"),
        ),
        None => tr!(
            es: "Todavía no hay @verde-completo ({} cambios sin verde completo); {}. Pedir uno: jig verify --now --full --wait.\n", en: "There is no @verde-completo yet ({} changes without a full green); {}. Ask for one: jig verify --now --full --wait.\n",
            n(r, "unfull"),
            if partial {
                required.as_str()
            } else {
                msg!(es: "mientras tanto jig export --green se niega (--green=fast exporta el rápido)", en: "meanwhile jig export --green refuses (--green=fast exports the fast one)").get()
            },
        ),
    }
}

/// `jig verify`.
pub fn verify(r: &Value) -> String {
    let mode = match s(r, "mode") {
        "manual" => {
            msg!(es: "activada en modo manual (solo corre cuando alguien la pide: jig verify --now; antes de entregar, jig export --green --verify <carpeta>)", en: "on in manual mode (it only runs when someone asks: jig verify --now; before handing over, jig export --green --verify <folder>)").get()
        }
        "idle" => {
            msg!(es: "activada en modo idle (corre en segundo plano, con prioridad baja, solo cuando la máquina está tranquila)", en: "on in idle mode (runs in the background, at low priority, only when the machine is quiet)").get()
        }
        "continuous" => msg!(es: "activada en modo continuo (corre tras cada cambio)", en: "on in continuous mode (runs after every change)").get(),
        _ if r["enabled"] == true => msg!(es: "activada", en: "on").get(),
        _ => msg!(es: "apagada", en: "off").get(),
    };
    let mut out = tr!(es: "Verificación de {}: {mode}.\n", en: "Verification of {}: {mode}.\n", s(r, "project"));
    match r.get("green").filter(|g| g.is_object()) {
        Some(g) => {
            out.push_str(&tr!(
                es: "@verde: @{} ({}), verificado el {}. El tronco está en @{}, {} sin verificar.\n", en: "@verde: @{} ({}), verified on {}. The trunk is at @{}, {} unverified.\n",
                n(g, "tx"),
                s(g, "scope"),
                render::format_time(n(g, "time_ms")),
                n(r, "tip"),
                n(r, "unverified"),
            ));
            if !s(g, "kind").is_empty() {
                out.push_str(&tr!(es: "Es: {}.\n", en: "It is: {}.\n", s(g, "kind")));
            }
            out.push_str(&not_run_lines(&g["not_run"]));
            out.push_str(&full_lines(r));
            if s(g, "scope") == "receipt" {
                out.push_str(&tr!(
                    es: "Ese verde es por comprobante: no corrió pruebas ahora; se reutilizó la corrida del {}. Si no te fías: jig verify --forget-receipts @{}.\n", en: "That green is by receipt: it ran no tests now; the run of {} was reused. If you do not trust it: jig verify --forget-receipts @{}.\n",
                    match g["receipt_ms"].as_u64() {
                        Some(ms) => render::format_time(ms),
                        None => msg!(es: "una fecha desconocida", en: "an unknown date").get().to_string(),
                    },
                    n(g, "tx")
                ));
            }
        }
        None => out.push_str(&tr!(
            es: "Todavía no hay @verde. El tronco está en @{}.\n", en: "There is no @verde yet. The trunk is at @{}.\n",
            n(r, "tip")
        )),
    }
    out.push_str(&blocked_line(r));
    if let Some(run) = r.get("running").filter(|g| g.is_object()) {
        out.push_str(&tr!(
            es: "Ahora: {} sobre @{} (corridas {}).\n", en: "Now: {} on @{} (runs {}).\n",
            s(run, "phase"),
            n(run, "tip"),
            n(run, "runs")
        ));
    }
    if r["untested"].is_object() {
        let why = if r["untested"]["reason"] == "server_exec_off" {
            msg!(es: "el servidor no ejecuta comandos de este proyecto (jig project server-exec) y no hay ningún runner conectado que pueda probarlos", en: "the server runs no commands of this project (jig project server-exec) and no connected runner can test them").get()
        } else {
            msg!(es: "no hay ningún runner conectado que pueda probarlos", en: "no connected runner can test them").get()
        };
        out.push_str(&tr!(
            es: "Sin probar: {} cambios; {why}.\n", en: "Untested: {} changes; {why}.\n",
            n(&r["untested"], "changes")
        ));
    }
    if let Some(hint) = r["runner_hint"].as_str() {
        out.push_str(&tr!(es: "Runners: {hint}.\n", en: "Runners: {hint}.\n"));
    }
    if let Some(last) = r.get("last_run").filter(|g| g.is_object()) {
        out.push_str(&tr!(
            es: "Última corrida: @{} {} en {:.1} s ({}).\n", en: "Last run: @{} {} in {:.1} s ({}).\n",
            n(last, "tip"),
            if last["ok"] == true {
                msg!(es: "pasó", en: "passed").get()
            } else {
                msg!(es: "falló", en: "failed").get()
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
        out.push_str(&tr!(
            es: "Última verificación sin resultado: @{} (no terminó o no se pudo ejecutar; no es un fallo de pruebas, no se culpa a nadie y @verde simplemente no avanzó). Se vuelve a intentar sola o con jig verify --now.\n", en: "Last verification without a result: @{} (it did not finish or could not run; it is not a test failure, nobody is blamed and @verde simply did not move). It is retried on its own or with jig verify --now.\n",
            n(i, "tip")
        ));
    }
    let reverts = r["reverts"].as_array().cloned().unwrap_or_default();
    if !reverts.is_empty() {
        out.push_str(msg!(es: "Reversiones recientes:\n", en: "Recent reverts:\n").get());
        for v in &reverts {
            out.push_str(&tr!(
                es: "  @{} revirtió @{} ({}): {}\n", en: "  @{} reverted @{} ({}): {}\n",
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
        out.push_str(&tr!(
            es: "Incidente #{} descartado a mano por {}: {}\n", en: "Incident #{} dismissed by hand by {}: {}\n",
            n(h, "id"),
            s(&h["dismissed"], "agent"),
            s(&h["dismissed"], "reason")
        ));
    }
    let flaky = r["flaky"].as_array().cloned().unwrap_or_default();
    if !flaky.is_empty() {
        out.push_str(msg!(es: "Pruebas inestables (fallaron una vez y pasaron al repetir):\n", en: "Unstable tests (failed once and passed on retry):\n").get());
        for f in &flaky {
            let tests: Vec<&str> = f["tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(
                &tr!(es: "  en @{}: {}\n", en: "@  at @{}: {}\n", n(f, "tip"), tests.join(", ")),
            );
        }
    }
    let history = r["test_history"].as_array().cloned().unwrap_or_default();
    if !history.is_empty() {
        out.push_str(msg!(es: "Historial de pruebas (inestables = fallaron y pasaron al repetir):\n", en: "Test history (unstable = failed and passed on retry):\n").get());
        for h in &history {
            out.push_str(&tr!(
                es: "  {}: {} fallos, {} veces pasó al repetir, {} rondas seguidas fallando{}\n", en: "  {}: {} failures, passed on retry {} times, {} rounds in a row failing{}\n",
                s(h, "test"),
                n(h, "fails"),
                n(h, "flaky_passes"),
                n(h, "consecutive"),
                if h["unstable"] == true {
                    msg!(es: " (inestable)", en: " (unstable)").get()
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
        out.push_str(&tr!(
            es: "Sin buscar culpable en @{}: {} (inestable conocida; falla de nuevo hasta el umbral y se busca).\n", en: "No culprit search at @{}: {} (known unstable; it searches once it fails again up to the threshold).\n",
            n(q, "tip"),
            tests.join(", ")
        ));
    }
    let st = &r["stats"];
    if n(st, "narrow_runs") > 0 {
        out.push_str(&tr!(
            es: "Corridas acotadas a lo que falló: {} de {}.\n", en: "Runs narrowed to what failed: {} of {}.\n",
            n(st, "narrow_runs"),
            n(st, "runs")
        ));
    }
    out.push_str(&tr!(
        es: "Cifras: {} corridas ({} verdes, {} por comprobante), {} inestables, {} reversiones, {} incidentes.\n", en: "Totals: {} runs ({} green, {} by receipt), {} unstable, {} reverts, {} incidents.\n",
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
        Some(tx) => tr!(
            es: "Los comprobantes del árbol de @{tx} ya no cuentan: la próxima verificación de ese contenido corre las pruebas de verdad.\n", en: "The receipts of the tree of @{tx} no longer count: the next verification of that content really runs the tests.\n"
        ),
        None => tr!(
            es: "Los comprobantes de {} árboles ya no cuentan: la próxima verificación de cada contenido corre las pruebas de verdad.\n", en: "The receipts of {} trees no longer count: the next verification of each content really runs the tests.\n",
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
    let mut out = String::from(
        msg!(es: "Reparaciones (el reparador, F11):\n", en: "Repairs (the repairer, F11):\n").get(),
    );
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
    let mut out = tr!(
        es: "{indent}Falló la comprobación `{}` del servidor: `{}` {how}.\n", en: "{indent}The server check `{}` failed: `{}` {how}.\n",
        s(c, "name"),
        s(c, "command"),
    );
    if !rest.is_empty() {
        out.push_str(&tr!(es: "{indent}Final de su salida:\n", en: "{indent}End of its output:\n"));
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
        Some(c) => tr!(es: "costo {c:.2} USD", en: "cost {c:.2} USD"),
        None => msg!(es: "costo no informado", en: "cost not reported")
            .get()
            .to_string(),
    };
    let mut out = tr!(
        es: "{indent}Diagnóstico del comando: código {}, {:.1} s{}, {cost}.\n", en: "{indent}Command diagnosis: code {}, {:.1} s{}, {cost}.\n",
        d["exit_code"],
        d["duration_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        if d["timed_out"] == true {
            msg!(es: " (plazo agotado)", en: " (timed out)").get()
        } else {
            ""
        },
    );
    let tail = s(d, "output_tail").trim_end();
    if !tail.is_empty() {
        let lines: Vec<&str> = tail.lines().collect();
        let from = lines.len().saturating_sub(8);
        out.push_str(&tr!(
            es: "{indent}Final de su salida (secretos tachados):\n", en: "{indent}End of its output (secrets redacted):\n"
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
        return tr!(
            es: "Recomprobación de @{of} en cola (intento {} conservado): el servidor vuelve a correr check, las pruebas que fallaron, las afectadas y las reglas antitrampa sobre ese resultado, sin llamar al modelo; si pasa, entra como una reparación normal. jig repair @{of} --recheck --wait espera el resultado; jig verify dice cómo va.\n", en: "Recheck of @{of} queued (attempt {} kept): the server runs check, the tests that failed, the affected ones and the anti-cheat rules again on that result, without calling the model; if it passes, it lands like a normal repair. jig repair @{of} --recheck --wait waits for the result; jig verify says how it goes.\n",
            n(r, "attempt")
        );
    }
    if r["queued"] == true {
        return tr!(
            es: "Reparación de @{of} en cola ({}, hasta {} intento{}). Corre en segundo plano y no frena a nadie; jig verify dice cómo va y jig repair @{of} --wait espera el resultado. Si falla queda como estaba: jig reapply @{of} lo trae a mano.\n", en: "Repair of @{of} queued ({}, up to {} attempt{}). It runs in the background and holds nobody up; jig verify says how it goes and jig repair @{of} --wait waits for the result. If it fails, it stays as it was: jig reapply @{of} brings it back by hand.\n",
            match s(r, "trigger") {
                "once" => msg!(es: "intento puntual, [repair] apagado", en: "one-off attempt, [repair] off").get(),
                _ => "manual",
            },
            n(r, "max_attempts"),
            if n(r, "max_attempts") == 1 { "" } else { "s" },
        );
    }
    tr!(
        es: "Ya hay una reparación de @{of} en marcha ({}): no se lanza otra a la vez. jig verify dice cómo va.\n", en: "There is already a repair of @{of} in progress ({}): another one is not started at the same time. jig verify says how it goes.\n",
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
        out.push_str(&tr!(
            es: "Ficha del cambio nuevo: jig show @{}.\n", en: "Record of the new change: jig show @{}.\n",
            n(job, "tx")
        ));
    }
    out
}

/// `jig reapply`.
pub fn reapply(r: &Value) -> String {
    let mut out = tr!(
        es: "El cambio @{} (\"{}\") quedó como borrador en {} ({}): {} aplicados sobre el tronco actual.\n", en: "Change @{} (\"{}\") is now a draft in {} ({}): {} applied on the current trunk.\n",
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
        out.push_str(&tr!(
            es: "No se pudieron aplicar sobre el tronco actual (tienen la versión del tronco): {}. El cambio original está en jig show @{}.\n", en: "Could not be applied on the current trunk (they have the trunk's version): {}. The original change is in jig show @{}.\n",
            conflicts.join(", "),
            n(r, "tx")
        ));
    }
    out.push_str(&tr!(
        es: "Revertido por @{}. Cuando lo arregles: jig land \"motivo\" desde esa carpeta.\n", en: "Reverted by @{}. Once you fix it: jig land \"reason\" from that folder.\n",
        n(r, "reverted_by")
    ));
    out
}

/// `jig gc`.
pub fn leftovers(r: &Value) -> String {
    let line = |x: &Value| {
        tr!(
            es: "{} contenidos sin referencia ({} bytes) y {} subidas viejas ({} bytes)", en: "{} unreferenced contents ({} bytes) and {} old uploads ({} bytes)",
            n(x, "blobs"),
            n(x, "blob_bytes"),
            n(x, "bundles"),
            n(x, "bundle_bytes")
        )
    };
    let mut out = tr!(es: "Hay {}.\n", en: "There are {}.\n", line(r));
    for project in r["projects"].as_array().into_iter().flatten() {
        let name = project["project"].as_str().unwrap_or("?");
        out.push_str(&format!("  {name}: {}.\n", line(project)));
    }
    out
}

pub fn gc(r: &Value) -> String {
    let verb = if r["dry_run"] == true {
        msg!(es: "Se borrarían", en: "Would remove").get()
    } else {
        msg!(es: "Se borraron", en: "Removed").get()
    };
    let mut out = tr!(
        es: "{verb} {} de {} contenidos ({} bytes) y {} comprobantes viejos; {} se conservan ({} raíces).\n", en: "{verb} {} of {} contents ({} bytes) and {} old receipts; {} are kept ({} roots).\n",
        n(r, "blobs_removed"),
        n(r, "blobs_total"),
        n(r, "bytes_removed"),
        n(r, "receipts_removed"),
        n(r, "blobs_kept"),
        n(r, "roots"),
    );
    for f in r["folders_removed"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "  carpeta sin uso: {} ({})\n", en: "  unused folder: {} ({})\n",
            s(f, "folder"),
            s(f, "path")
        ));
    }
    if r["packs"]["objects"].as_u64().unwrap_or(0) > 0 || r["repack"].is_object() {
        let p = &r["packs"];
        out.push_str(&tr!(
            es: "Paquetes: {} con {} contenidos ({} bytes de contenido en {} bytes); {} empaquetados ya sin referencia.\n", en: "Packs: {} with {} contents ({} bytes of content in {} bytes); {} packed ones now unreferenced.\n",
            n(p, "packs"),
            n(p, "objects"),
            n(p, "content_bytes"),
            n(p, "pack_bytes"),
            n(r, "packed_unreferenced"),
        ));
    }
    let rp = &r["repack"];
    if rp["nothing_to_do"] == true {
        out.push_str(
            msg!(es: "Reempaquetado: nada que hacer.\n", en: "Repack: nothing to do.\n").get(),
        );
    } else if rp.is_object() {
        out.push_str(&tr!(
            es: "Reempaquetado{}: {} contenidos sueltos ({} bytes) pasaron al paquete {}: {} deltas y {} enteros (cadena máxima {}), {} bytes en el paquete; se quitaron {} sueltos y {} paquetes viejos, {} sin referencia descartados, {} ilegibles omitidos.\n", en: "Repack{}: {} loose contents ({} bytes) moved into pack {}: {} deltas and {} full (longest chain {}), {} bytes in the pack; removed {} loose ones and {} old packs, discarded {} unreferenced, skipped {} unreadable.\n",
            if rp["dry_run"] == true { msg!(es: " (simulado)", en: " (simulated)").get() } else { "" },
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
        out.push_str(&tr!(
            es: "Comprobación del almacén: {} sueltos, {} paquetes, {} contenidos empaquetados, {} bytes, {} problemas.\n", en: "Store check: {} loose, {} packs, {} packed contents, {} bytes, {} problems.\n",
            n(pc, "loose"),
            n(pc, "packs"),
            n(pc, "objects"),
            n(pc, "bytes"),
            problems
        ));
        for p in pc["problems"].as_array().into_iter().flatten().take(20) {
            out.push_str(
                &tr!(es: "  problema: {}\n", en: "  problem: {}\n", p.as_str().unwrap_or("?")),
            );
        }
    }
    for p in r["pack_problems"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "  paquete ilegible: {}\n", en: "  unreadable pack: {}\n",
            p.as_str().unwrap_or("?")
        ));
    }
    out.push_str(&tr!(es: "Tardó {} ms.\n", en: "Took {} ms.\n", n(r, "ms")));
    out
}

// lang:end

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_log_that_was_cut_says_how_to_go_on() {
        let page = |from: u64, count: u64| {
            let records: Vec<Value> = (0..count).map(|i| json!({"tx": from - i})).collect();
            json!({"records": records})
        };
        assert!(log_cut(&page(1500, 1000), 5000, false).contains("--before @501."));
        assert!(log_cut(&page(1500, 200), 500, true).contains("--before @1301."));
        // What was asked, everything there is, or an answer with its own cursor: nothing to say.
        for (r, asked, filtered) in [
            (page(1500, 20), 20, false),
            (page(1500, 1000), 1000, false),
            (page(1000, 1000), 5000, false),
            (page(1500, 30), 500, true),
        ] {
            assert_eq!(log_cut(&r, asked, filtered), "", "{asked} {filtered}");
        }
        let mut with_cursor = page(1500, 1000);
        with_cursor["next_before"] = json!(501);
        assert_eq!(log_cut(&with_cursor, 5000, false), "");
    }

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

// lang:begin
/// `jig queue`: who waits, the batch in flight and the last ones (P4.3).
pub fn queue(r: &Value) -> String {
    let mut out = tr!(es: "Cola de {} (tronco @{}):\n", en: "Queue of {} (trunk @{}):\n", s(r, "project"), n(r, "tip"));
    let waiting = r["waiting"].as_array().cloned().unwrap_or_default();
    if waiting.is_empty() {
        out.push_str(msg!(es: "  Nadie espera.\n", en: "  Nobody is waiting.\n").get());
    }
    for w in &waiting {
        let zones: Vec<&str> = w["zones"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&tr!(
            es: "  espera {}  {}  «{}»  {} ms  {}{}\n", en: "  waiting {}  {}  “{}”  {} ms  {}{}\n",
            s(w, "agent"),
            s(w, "folder"),
            s(w, "task"),
            n(w, "since_ms"),
            render::files(n(w, "files")),
            if zones.is_empty() {
                String::new()
            } else {
                tr!(es: "  zonas: {}", en: "  zones: {}", zones.join(", "))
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
        out.push_str(&tr!(
            es: "  lote {} en {} desde hace {} ms: {}\n", en: "  batch {} in {} for {} ms: {}\n",
            n(run, "batch_id"),
            match s(run, "phase") {
                "check" => msg!(es: "comprobación", en: "check").get(),
                _ => msg!(es: "unión", en: "merge").get(),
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
        out.push_str(&tr!(
            es: "  lote {}: {} de {} en {} ms{}\n", en: "  batch {}: {} of {} in {} ms{}\n",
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
    out.push_str(msg!(es: "Siguiente paso: jig events --follow cuenta cada cambio de la cola; jig show @N dice el lote de uno que entró.\n", en: "Next step: jig events --follow reports every change of the queue; jig show @N says the batch of one that landed.\n").get());
    out
}

fn counts_text(c: &Value) -> String {
    tr!(es: "{} fallos", en: "{} failures", n(c, "fail"))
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
                msg!(es: "  (inestable)", en: "  (unstable)").get()
            } else {
                ""
            }
        ));
    }
}

/// `jig tests`: how the verifier covered one change (P4.5).
pub fn tests(r: &Value) -> String {
    let position = match s(r, "position") {
        "before_green" => msg!(es: "cubierto por una corrida que pasó", en: "covered by a run that passed").get(),
        "reverted" => "revertido",
        _ => msg!(es: "posterior al último verde: todavía sin corrida que pase", en: "after the last green: no passing run yet").get(),
    };
    let mut out = format!("@{}: {position}.\n", n(r, "tx"));
    if let Some(run) = r["covered_by"].as_object() {
        let run = Value::Object(run.clone());
        out.push_str(&tr!(
            es: "  corrida {} ({}) en @{}, cubre @{}..@{}, {} ms\n", en: "  run {} ({}) at @{}, covers @{}..@{}, {} ms\n",
            n(&run, "run_id"),
            s(&run, "scope"),
            n(&run, "tip"),
            n(&run["covers"], "from"),
            n(&run["covers"], "to"),
            n(&run, "finished_ms").saturating_sub(n(&run, "started_ms"))
        ));
    }
    if let Some(by) = r["reverted_by"].as_u64() {
        out.push_str(&tr!(es: "  revertido por @{by}\n", en: "  reverted by @{by}\n"));
    }
    if r["failed_in"].is_object() {
        out.push_str(&tr!(
            es: "  falló en la corrida {} ({})\n", en: "  failed in run {} ({})\n",
            n(&r["failed_in"], "run_id"),
            counts_text(&r["counts"])
        ));
    }
    failure_lines(&r["failures"], &mut out);
    // `flatten` marks what a server says, this word too.
    if s(r, "detail").ends_with("unavailable") {
        out.push_str(&tr!(
            es: "Detalle por prueba no disponible: {}\n", en: "Per-test detail not available: {}\n",
            s(r, "detail_reason")
        ));
    }
    out.push_str(
        msg!(es: "Siguiente paso: jig runs lista las corridas; jig show @N abre la ficha del cambio.\n", en: "Next step: jig runs lists the runs; jig show @N opens the record of the change.\n").get(),
    );
    out
}

/// `jig runs`.
pub fn runs(r: &Value) -> String {
    let mut out = tr!(
        es: "Corridas del verificador de {} (tronco @{}):\n", en: "Verifier runs of {} (trunk @{}):\n",
        s(r, "project"),
        n(r, "tip")
    );
    for run in r["runs"].as_array().into_iter().flatten() {
        out.push_str(&tr!(
            es: "  {}  {}  @{}  cubre @{}..@{}  {}  {}\n", en: "  {}  {}  @{}  covers @{}..@{}  {}  {}\n",
            n(run, "run_id"),
            s(run, "scope"),
            n(run, "tip"),
            n(&run["covers"], "from"),
            n(&run["covers"], "to"),
            if run["ok"] == true { msg!(es: "pasó", en: "passed").get() } else { msg!(es: "falló", en: "failed").get() },
            counts_text(&run["counts"])
        ));
    }
    if let Some(next) = r["next_before"].as_u64() {
        out.push_str(&tr!(es: "Hay más: jig runs --before {next}.\n", en: "There are more: jig runs --before {next}.\n"));
    }
    out.push_str(msg!(es: "Siguiente paso: jig tests @N dice qué corrida cubrió un cambio.\n", en: "Next step: jig tests @N says which run covered a change.\n").get());
    out
}

/// `jig zones` without a path: the approval policy (P4.6).
pub fn policy(r: &Value) -> String {
    let mut out = tr!(
        es: "Política de aprobación de {} (leída de jig.toml en @{}):\n", en: "Approval policy of {} (read from jig.toml at @{}):\n",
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
        out.push_str(&tr!(
            es: "  zona «{}»: {}\n", en: "  zone “{}”: {}\n",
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
        out.push_str(&tr!(es: "  comandos sensibles: {}\n", en: "  sensitive commands: {}\n", cmds.join(", ")));
    }
    if r["enabled"] != true {
        out.push_str(msg!(es: "  Sin zonas ni comandos sensibles: todo entra sin aprobación.\n", en: "  No zones or sensitive commands: everything lands without approval.\n").get());
    }
    out.push_str(msg!(es: "Siguiente paso: jig zones <ruta> dice si una ruta cae en una zona.\n", en: "Next step: jig zones <path> says whether a path falls in a zone.\n").get());
    out
}

/// `jig zones <path>`.
pub fn zone_for(r: &Value) -> String {
    let zones: Vec<String> = r["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|z| {
            tr!(
                es: "«{}» ({})", en: "“{}” ({})",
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
        tr!(
            es: "{}: ninguna zona la cubre; un cambio que la toque entra sin aprobación.\n", en: "{}: no zone covers it; a change that touches it lands without approval.\n",
            s(r, "path")
        )
    } else {
        tr!(
            es: "{}: cae en {}; un cambio que la toque espera a una persona (A3).\n", en: "{}: falls in {}; a change that touches it waits for a person (A3).\n",
            s(r, "path"),
            zones.join(msg!(es: " y ", en: " and ").get())
        )
    }
}

/// `jig git mirror`.
pub fn git_mirror(r: &Value) -> String {
    match r["head_commit"].as_str() {
        None => msg!(es: "El espejo Git de este proyecto todavía no existe. Siguiente paso: jig git mirror --sync lo crea.\n", en: "The Git mirror of this project does not exist yet. Next step: jig git mirror --sync creates it.\n").get().to_string(),
        Some(head) => tr!(
            es: "Espejo Git de {}: {} en @{} ({} detrás de la punta @{}), rama main{}.\nSiguiente paso: jig git index dice la confirmación de cada @N; jig git mirror --sync lo pone al día.\n", en: "Git mirror of {}: {} at @{} ({} behind the tip @{}), main branch{}.\nNext step: jig git index gives the commit of each @N; jig git mirror --sync brings it up to date.\n",
            s(r, "project"),
            head,
            n(r, "exported_up_to"),
            n(r, "lag"),
            n(r, "tip"),
            // Only the local socket says where it is.
            r["path"]
                .as_str()
                .map_or_else(String::new, |p| tr!(es: ", en {p}", en: ", at {p}")),
        ),
    }
}

/// `jig git index`.
pub fn git_index(r: &Value) -> String {
    let mut out = tr!(
        es: "Confirmaciones de @{}..@{} (el espejo llega a @{}):\n", en: "Commits of @{}..@{} (the mirror reaches @{}):\n",
        n(r, "from"),
        n(r, "to"),
        n(r, "exported_up_to")
    );
    for e in r["entries"].as_array().into_iter().flatten() {
        match e["commit"].as_str() {
            Some(c) => out.push_str(&format!("  @{}  {c}\n", n(e, "tx"))),
            None => out.push_str(
                &tr!(es: "  @{}  sin exportar\n", en: "  @{}  not exported\n", n(e, "tx")),
            ),
        }
    }
    if let Some(next) = r["next_from"].as_u64() {
        out.push_str(&tr!(es: "Hay más: jig git index --from @{next}.\n", en: "There are more: jig git index --from @{next}.\n"));
    }
    out
}
// lang:end
