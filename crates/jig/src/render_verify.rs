//! What F4 says: `@verde`, incidents,
//! reversions, `jig verify`, `jig reapply`, `jig gc` (contract F4 §10).

use jig_types::{msg, tr};
use serde_json::Value;

use crate::render;
use crate::style::{self, bad, bold, detail, good, next, plain};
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
/// How many lines of it `jig verify` prints.
const VERIFY_LOG_LINES: usize = 20;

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
    let shown = jig_runner::capture::excerpt_lines(&bare, VERIFY_LOG_LINES);
    let mut out = plain(&tr!(
        es: "registro de la corrida {} sobre @{}{}:", en: "log of run {} on @{}{}:",
        n(run, "run_id"),
        n(run, "tip"),
        if shown.len() < lines.len() {
            msg!(es: " (tramo del fallo y final)", en: " (the failing part and the end)").get()
        } else {
            ""
        }
    ));
    let mut at = 0;
    for i in shown {
        if i > at {
            out.push_str(
                &tr!(es: "  [… {} líneas omitidas]\n", en: "  [… {} lines omitted]\n", i - at),
            );
        }
        let line: String = lines[i].chars().take(OUTPUT_WIDTH).collect();
        out.push_str(&format!("  {line}\n"));
        at = i + 1;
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
        "no_baseline" => msg!(es: "todavía no hay un @verde con el que comparar", en: "there is no green to compare with yet").get(),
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
    let said =
        tr!(es: "Tu cambio @{} fue revertido", en: "Your change @{} was reverted", n(r, "tx"));
    plain(&tr!(
        es: "{} en @{}: {what}{}", en: "{} in @{}: {what}{}",
        bad(&said),
        n(r, "revert_tx"),
        s(r, "summary")
    )) + &plain(&tr!(
        es: "informe: {} · recupéralo como borrador: {}",
        en: "report: {} · get it back as a draft: {}",
        s(r, "report"),
        s(r, "recover")
    )) + &repair_hint(&r["repair"])
}

/// What the notice of a reverted change adds when a repairer is on it.
fn repair_hint(repair: &Value) -> String {
    match s(repair, "status") {
        "queued" | "running" => plain(msg!(es: "un reparador lo está reintentando solo (jig verify): no lo rehagas a la vez", en: "a repairer is retrying it on its own (jig verify): do not redo it at the same time").get()),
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
    let (tx, id) = (n(who, "tx"), n(inc, "id"));
    if trunk["you_are_responsible"] == true {
        let said = tr!(es: "Tronco roto por tu cambio @{tx} (incidente #{id})", en: "Trunk broken by your change @{tx} (incident #{id})");
        plain(&tr!(
            es: "{}: mira jig verify y arréglalo con un cambio nuevo", en: "{}: see jig verify and fix it with a new change",
            bad(&said)
        ))
    } else {
        let said = tr!(es: "Tronco roto por @{tx} (incidente #{id})", en: "Trunk broken by @{tx} (incident #{id})");
        plain(&tr!(
            es: "{}: puedes seguir; no es tuyo arreglarlo", en: "{}: keep working; it is not yours to fix",
            bad(&said)
        ))
    }
}

/// The changes under suspicion that nothing reverted.
fn held_lines(trunk: &Value) -> String {
    trunk["held"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| {
            let tx = n(h, "tx");
            let state = if h["still_red"] == true {
                plain(&tr!(
                    es: "@{tx} retenido: las pruebas siguen rojas por @{tx}; una rotura nueva quedaría tapada",
                    en: "@{tx} held: the tests are still red because of @{tx}; a new break would be hidden"
                ))
            } else if let Some(green) = h["green"].as_u64() {
                plain(&tr!(es: "@{tx} retenido: las pruebas ya pasan en @{green}, nadie cerró la sospecha", en: "@{tx} held: the tests already pass at @{green}, nobody closed the suspicion"))
            } else {
                String::new()
            };
            let agent = s(h, "agent");
            if let Some(revert) = h["reverted_by"].as_u64() {
                let paths: Vec<&str> = h["back_paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let back = n(h, "back_by");
                return state
                    + &plain(&tr!(
                        es: "sospecha sin confirmar sobre @{tx} ({agent}): se revirtió en @{revert}, pero @{back} vuelve a traer parte ({})",
                        en: "unconfirmed suspicion about @{tx} ({agent}): reverted in @{revert}, but @{back} brings part of it back ({})",
                        term::line(&paths.join(", "))
                    ))
                    + &plain(&tr!(
                        es: "decide una persona (falsa alarma: jig verify --dismiss @{tx} \"motivo\") · salir: jig revert @{back}, o entra un arreglo",
                        en: "a person decides (false alarm: jig verify --dismiss @{tx} \"reason\") · way out: jig revert @{back}, or land a fix"
                    ));
            }
            state
                + &plain(&tr!(
                    es: "sospecha sin confirmar sobre @{tx} ({agent}): no se ha revertido, decide una persona",
                    en: "unconfirmed suspicion about @{tx} ({agent}): not reverted, a person decides"
                ))
                + &plain(&tr!(
                    es: "quién dijo qué: jig verify --json · falsa alarma: jig verify --dismiss @{tx} \"motivo\"",
                    en: "who said what: jig verify --json · false alarm: jig verify --dismiss @{tx} \"reason\""
                ))
                + &plain(&tr!(
                    es: "salir: jig revert @{tx}, o entra un arreglo",
                    en: "way out: jig revert @{tx}, or land a fix"
                ))
        })
        .collect()
}

/// `jig revert @N` before it does anything: what it undoes and what may depend on it.
pub fn revert_preview(r: &Value) -> String {
    let of = n(r, "reverts");
    let change = &r["change"];
    let mut out = style::head(
        good(&tr!(es: "Revertir @{of}", en: "Revert @{of}")),
        s(change, "motive"),
    );
    out.push_str(&detail(&format!(
        "{} · {}",
        s(change, "agent"),
        s(change, "task")
    )));
    for f in r["files"].as_array().into_iter().flatten() {
        out.push_str(&format!("  {} ({})\n", s(f, "path"), s(f, "op")));
    }
    let later: Vec<&Value> = r["later"].as_array().into_iter().flatten().collect();
    if later.is_empty() {
        out.push_str(&detail(msg!(es: "ningún cambio posterior toca esos archivos", en: "no later change touches those files").get()));
    } else {
        out.push_str(&plain(&tr!(
            es: "cambios posteriores en los mismos archivos (pueden chocar o depender de @{of}):",
            en: "later changes to the same files (they may clash with or depend on @{of}):"
        )));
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
    out.push_str(&warning_lines(r));
    let zones: Vec<&str> = r["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !zones.is_empty() {
        out.push_str(&plain(&tr!(
            es: "toca zonas protegidas ({}): quedará pendiente de aprobación",
            en: "touches protected zones ({}): it will wait for approval",
            zones.join(", ")
        )));
    }
    let clashes: Vec<&str> = r["conflicts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["path"].as_str())
        .collect();
    if !clashes.is_empty() {
        out.push_str(&plain(&tr!(
            es: "{}: {} cambió después de @{of}",
            en: "{}: {} changed after @{of}",
            bad(msg!(es: "No se puede revertir", en: "Cannot revert").get()),
            clashes.join(", ")
        )));
        out.push_str(&next(&tr!(
            es: "jig start \"arreglar @{of}\", edita, jig land \"por qué\" --fixes @{of}",
            en: "jig start \"fix @{of}\", edit, jig land \"why\" --fixes @{of}"
        )));
    } else if r["nothing_to_land"] == true {
        out.push_str(&plain(&tr!(
            es: "nada que revertir: @{of} ya no está en el tronco",
            en: "nothing to revert: @{of} is no longer in the trunk"
        )));
    }
    out
}

/// The answer of `jig revert @N`.
pub fn reverted(r: &Value) -> String {
    let of = n(r, "reverts");
    let person = if r["human_verified"] == true {
        String::new()
    } else {
        detail(msg!(es: "sin persona comprobada (socket local)", en: "no verified person (local socket)").get())
    };
    if r["pending"] == true {
        style::head(
            good(msg!(es: "Pendiente", en: "Pending").get()),
            &tr!(
                es: "la reversión de @{of} espera aprobación ({})",
                en: "the revert of @{of} is waiting for approval ({})",
                s(r, "approval")
            ),
        ) + &person
            + &next("jig approvals")
    } else if r["nothing_to_land"] == true {
        style::head(
            good(msg!(es: "Nada que revertir", en: "Nothing to revert").get()),
            &tr!(es: "@{of} ya no está en el tronco", en: "@{of} is no longer in the trunk"),
        )
    } else {
        style::head(
            good(&tr!(es: "Revertido @{of}", en: "Reverted @{of}")),
            &tr!(es: "como @{}", en: "as @{}", n(r, "tx")),
        ) + &render::untested(r)
            + &person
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
        msg!(es: "todavía sin verde", en: "no green yet")
            .get()
            .to_string(),
        |g| tr!(es: "el verde sigue en @{g}", en: "green stays at @{g}"),
    );
    let owner = if trunk["you_are_responsible"] == true {
        tr!(es: "tronco roto por tu cambio @{}", en: "trunk broken by your change @{}", n(who, "tx"))
    } else {
        tr!(es: "tronco roto por @{}; no es tuyo", en: "trunk broken by @{}; it is not yours", n(who, "tx"))
    };
    let folder = who
        .get("folder")
        .and_then(Value::as_str)
        .map(|f| tr!(es: " en {f}", en: " in {f}"))
        .unwrap_or_default();
    plain(&tr!(
        es: "{owner} (incidente #{}, {})", en: "{owner} (incident #{}, {})",
        n(inc, "id"),
        reason_text(s(inc, "reason"))
    )) + &plain(&tr!(
        es: "Responsable: {}{folder} · {green}", en: "Responsible: {}{folder} · {green}",
        s(who, "agent")
    )) + &plain(s(inc, "summary"))
}

/// The health of the trunk after an answer (empty when the project does not verify or all is well).
fn trunk_line(trunk: &Value, will_verify: &Value) -> String {
    if !trunk.is_object() {
        return String::new();
    }
    let line = if quiet(trunk) {
        String::new()
    } else {
        detail(&health(trunk, will_verify))
    };
    line + &notes(trunk)
}

/// The reversions of the caller's changes.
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

/// The line of a project where agents run no tests.
fn no_agent_tests(r: &Value) -> String {
    if r["agents_test"] == false {
        plain(crate::NO_AGENT_TESTS.get())
    } else {
        String::new()
    }
}

/// `jig start`.
pub fn start(r: &Value) -> String {
    let mut body = render::start(r);
    let own = own_busy_line(r);
    for w in r["warnings"].as_array().into_iter().flatten() {
        // Said by the line of the busy folders.
        if s(w, "code") == "identity_busy" && !own.is_empty() {
            continue;
        }
        body.push_str(&plain(&tr!(
            es: "aviso ({}): {} {}", en: "warning ({}): {} {}",
            s(w, "code"),
            s(w, "message"),
            s(w, "next")
        )));
    }
    body.push_str(&own);
    let step = if r["no_land"].is_object() {
        render::land_step(r)
    } else {
        msg!(es: "edita ahí y luego jig land \"por qué\"", en: "edit there, then jig land \"why\"")
            .get()
            .to_string()
    };
    after_first(r, body) + &notes(&r["trunk"]) + &next(&step)
}

/// `jig status`: also the folders of the sub-agents that work for this one.
pub fn status(r: &Value) -> String {
    let mut body = render::status(r);
    body.push_str(&no_agent_tests(r));
    if let Some(parent) = r["lineage"]["parent"].as_str() {
        body.push_str(&detail(&tr!(
            es: "carpeta hija de {parent}: su borrador es lo cambiado desde que nació",
            en: "child folder of {parent}: its draft is what changed since it was created"
        )));
    }
    let propose = jig_types::refusal::propose_step(r);
    for c in r["children"].as_array().into_iter().flatten() {
        let folder = s(c, "folder");
        let then = match &propose {
            Some(step) => tr!(es: "; después, {step}", en: "; then {step}"),
            None => {
                tr!(es: ", o jig land \"por qué\" --folder {folder}", en: ", or jig land \"why\" --folder {folder}")
            }
        };
        body.push_str(&plain(&tr!(
            es: "hija {folder} ({}): {} sin entrar · jig adopt {folder}{then}",
            en: "child {folder} ({}): {} not landed · jig adopt {folder}{then}",
            s(c, "agent"),
            render::files(n(c, "draft_total"))
        )));
    }
    after_first(r, body) + &notes(&r["trunk"]) + &render::status_next(r)
}

/// `jig split`.
pub fn split(r: &Value) -> String {
    let own = msg!(es: "la de la carpeta", en: "the folder's").get();
    if r["dry_run"] == true {
        let mut out = style::head(
            good(msg!(es: "Ensayo", en: "Dry run").get()),
            msg!(es: "no entra nada", en: "nothing lands").get(),
        );
        for (i, g) in r["groups"].as_array().into_iter().flatten().enumerate() {
            let files: Vec<&str> = g["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(&plain(&tr!(
                es: "grupo {} (tarea {}): {}", en: "group {} (task {}): {}",
                i + 1,
                g["task"].as_str().unwrap_or(own),
                files.join(", ")
            )));
        }
        return out;
    }
    let entered: Vec<&Value> = r["entered"].as_array().into_iter().flatten().collect();
    let mut out = style::head(
        good(msg!(es: "Dividido", en: "Split").get()),
        &tr!(es: "grupos que entraron: {}", en: "groups landed: {}", entered.len()),
    );
    for e in entered {
        out.push_str(&plain(&tr!(
            es: "grupo {} → @{} (tarea {})", en: "group {} → @{} (task {})",
            n(e, "group"),
            n(e, "tx"),
            e["task"].as_str().unwrap_or(own)
        )));
    }
    if !s(r, "next").is_empty() {
        out.push_str(&detail(s(r, "next")));
    }
    out
}

/// `jig adopt`.
pub fn adopt(r: &Value) -> String {
    style::head(
        good(msg!(es: "Adoptada", en: "Adopted").get()),
        &tr!(es: "{} en {}", en: "{} into {}", s(r, "adopted"), s(r, "into")),
    ) + &detail(&tr!(
        es: "{} en tu borrador",
        en: "{} in your draft",
        render::files(n(&r["files"], "total"))
    )) + &next(&render::land_step(r))
}

/// `jig sync`.
pub fn sync(r: &Value) -> String {
    after_first(r, render::sync(r))
        + &trunk_line(&r["trunk"], &r["will_verify"])
        + &render::sync_next(r)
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
        out.push_str(&plain(&tr!(
            es: "también de otros agentes (siguen como borrador; --with-shared los entra): {}",
            en: "also touched by other agents (they stay as a draft; --with-shared lands them): {}",
            shared.join(", ")
        )));
    }
    let unattributed = names("unattributed");
    if !unattributed.is_empty() {
        out.push_str(&plain(&tr!(
            es: "sin atribuir (escritos por un comando; entran con --paths): {}",
            en: "unattributed (written by a command; they land with --paths): {}",
            unattributed.join(", ")
        )));
    }
    out
}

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
            plain(&tr!(es: "aviso ({}): {message}{gap}{next}", en: "warning ({}): {message}{gap}{next}", s(w, "code")))
        })
        .collect()
}

/// `jig land`.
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
        let mut out = style::head(
            good(msg!(es: "Ensayo", en: "Dry run").get()),
            msg!(es: "no entra nada", en: "nothing lands").get(),
        );
        out.push_str(&plain(
            &tr!(es: "entraría: {}", en: "would land: {}", list("would_land")),
        ));
        let stays = list("stays_as_draft");
        if !stays.is_empty() {
            out.push_str(&plain(
                &tr!(es: "seguiría como borrador: {stays}", en: "would stay as a draft: {stays}"),
            ));
        }
        out.push_str(&authorship_lines(&r["authorship"]));
        out.push_str(&render::notice_lines(r));
        return out;
    }
    let mut out = after_first(r, render::land(r)) + &notes(&r["trunk"]);
    // A clone has no trunk line. Where it already says it entered untested, nothing is added to it.
    let untested = r["untested"].is_object()
        || matches!(
            r["check_skipped"].as_str(),
            Some("host_only" | "server_exec_off" | "windows")
        );
    if r["landed"] == true && !r["trunk"].is_object() && !untested && r["will_verify"] == false {
        out.push_str(&plain(msg!(es: "sin pruebas automáticas: nadie prueba este cambio", en: "no automatic tests: nobody tests this change").get()));
    }
    out.push_str(&authorship_lines(&r["authorship"]));
    out.push_str(&warning_lines(r));
    if let Some(rest) = r["stays_as_draft"].as_array().filter(|a| !a.is_empty()) {
        out.push_str(&plain(&tr!(
            es: "{} sin entrar, como borrador en la carpeta",
            en: "{} stay as a draft in the folder",
            render::files(rest.len() as u64)
        )));
    }
    // A clone's `land` leaves the folder behind when something of anyone else's entered.
    if r["landed"] == true
        && let Some(base) = r["base_tx"].as_u64()
    {
        out.push_str(&plain(&tr!(
            es: "tu carpeta sigue en @{base}; `jig sync` trae lo de los demás",
            en: "your folder is still at @{base}; `jig sync` brings the others' changes"
        )));
    }
    out.push_str(&render::land_next(r));
    out
}

/// `jig folders`.
pub fn folders(r: &Value) -> String {
    after_first(r, render::folders(r)) + &trunk_line(&r["trunk"], &r["will_verify"])
}

/// `jig log`; `cut` is [`log_cut`]'s line.
pub fn log(r: &Value, cut: &str) -> String {
    let mut out = render::log(r);
    if let Some(total) = r.get("total_matching") {
        out.push_str(&detail(
            &tr!(es: "coinciden en total: {total}", en: "total matching: {total}"),
        ));
    }
    if let Some(before) = r["next_before"].as_u64() {
        out.push_str(&next(&tr!(
            es: "el mismo comando con --before @{before}",
            en: "the same command with --before @{before}"
        )));
    } else if let Some(after) = r["next_after"].as_u64() {
        out.push_str(&next(&tr!(
            es: "el mismo comando con --after @{after}",
            en: "the same command with --after @{after}"
        )));
    } else if !cut.is_empty() {
        out.push_str(cut);
    } else if r["records"].as_array().is_some_and(|a| !a.is_empty()) {
        out.push_str(&next(msg!(es: "jig show @N · jig why <ruta>:<línea>", en: "jig show @N · jig why <path>:<line>").get()));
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
    next(&tr!(
        es: "el mismo comando con --before @{oldest} (cortado en {most}, lo máximo por petición)",
        en: "the same command with --before @{oldest} (cut at {most}, the most one request gives)"
    ))
}

/// `jig events`: one page of the diary.
pub fn events(r: &Value) -> String {
    let list: Vec<&Value> = r["events"].as_array().into_iter().flatten().collect();
    let mut out = String::new();
    for e in &list {
        out.push_str(&event_line(e));
    }
    if list.is_empty() {
        out.push_str(&style::head(
            good(msg!(es: "Sin eventos nuevos", en: "No new events").get()),
            &tr!(
                es: "cursor {} · último del diario {}",
                en: "cursor {} · last of the journal {}",
                n(r, "cursor"),
                n(r, "head")
            ),
        ));
    }
    out.push_str(&next(&tr!(
        es: "jig events --after {} (--wait-ms 25000 espera uno; --follow no termina)",
        en: "jig events --after {} (--wait-ms 25000 waits for one; --follow does not end)",
        n(r, "cursor")
    )));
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
    let mut out = style::head(
        good(&format!("{}/", s(r, "path"))),
        &tr!(es: "en @{}", en: "at @{}", n(r, "tx")),
    );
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
    out.push_str(&next(msg!(es: "jig tree @N <carpeta> · jig cat @N <ruta> --inline", en: "jig tree @N <folder> · jig cat @N <path> --inline").get()));
    out
}

/// `jig blame`: the ranges of a file with who wrote them.
pub fn blame(r: &Value) -> String {
    let mut out = style::head(
        good(s(r, "path")),
        &tr!(es: "@{} · {} líneas", en: "@{} · {} lines", n(r, "tx"), n(r, "lines")),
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
    out.push_str(&next(
        msg!(es: "jig show @N · jig diff @N <ruta>", en: "jig show @N · jig diff @N <path>").get(),
    ));
    out
}

/// `jig show`: the report of a reversion, in full.
pub fn show(r: &Value) -> String {
    let mut out = render::show(r);
    if let Some(by) = r.get("reverted_by").and_then(Value::as_u64) {
        let said = tr!(es: "revertido por @{by}", en: "reverted by @{by}");
        out.push_str(&plain(&bad(&said)));
    }
    // Said once: the links below name the reverted change, with who and why.
    let linked = r["links"]["out"]
        .as_array()
        .is_some_and(|l| l.iter().any(|l| l["kind"] == "reverts"));
    if let Some(of) = r
        .get("revert_of")
        .and_then(Value::as_u64)
        .filter(|_| !linked)
    {
        out.push_str(&plain(&tr!(es: "revierte @{of}", en: "reverts @{of}")));
    }
    let report = &r["report"];
    if report.is_object() {
        let tests: Vec<&str> = report["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&plain(&tr!(
            es: "informe de la reversión de @{}: {}", en: "report of the revert of @{}: {}",
            n(report, "of"),
            s(report, "summary")
        )));
        if !tests.is_empty() {
            out.push_str(&plain(
                &tr!(es: "pruebas que fallaron: {}", en: "failed tests: {}", tests.join(", ")),
            ));
        }
        out.push_str(&plain(&tr!(
            es: "corridas gastadas: {} · recuperar el trabajo: jig reapply @{}", en: "runs spent: {} · get the work back: jig reapply @{}",
            n(report, "runs"),
            n(report, "of")
        )));
        let tail = s(report, "output_tail");
        if !tail.is_empty() {
            let lines: Vec<&str> = tail.lines().collect();
            let from = lines.len().saturating_sub(OUTPUT_LINES);
            out.push_str(&detail(msg!(es: "salida de las pruebas (tramo del fallo y final):", en: "test output (the failing part and the end):").get()));
            for l in &lines[from..] {
                out.push_str(&format!("  {l}\n"));
            }
        }
    }
    out
}

/// `jig git export`: what the mirror gained, and the green note of `--green`.
pub fn git_export(r: &Value) -> String {
    let commit = r["head"].as_str().unwrap_or("");
    let commit = &commit[..commit.len().min(12)];
    let mut out = if n(r, "commits") == 0 {
        style::head(
            good(msg!(es: "Espejo Git", en: "Git mirror").get()),
            &tr!(
                es: "{} ya estaba al día en @{} ({commit})",
                en: "{} was already up to date at @{} ({commit})",
                s(r, "dest"),
                n(r, "tx")
            ),
        )
    } else {
        style::head(
            good(msg!(es: "Espejo Git", en: "Git mirror").get()),
            &tr!(
                es: "{} · confirmaciones nuevas: {} (@{}..@{}) · main {commit}",
                en: "{} · new commits: {} (@{}..@{}) · main {commit}",
                s(r, "dest"),
                n(r, "commits"),
                n(r, "from_tx") + 1,
                n(r, "tx")
            ),
        )
    };
    if let Some(remote) = r["pushed"].as_str() {
        out.push_str(&plain(
            &tr!(es: "empujado a {remote} (main)", en: "pushed to {remote} (main)"),
        ));
    }
    out.push_str(&render::export_rules(r));
    if r["green"] == true {
        out.push_str(&plain(&tr!(
            es: "solo hasta el último verde @{}, no hasta la punta @{}",
            en: "only up to the last green @{}, not up to the tip @{}",
            n(r, "tx"),
            n(r, "tip")
        )));
        if let Some(kind) = r["green_kind"].as_str().filter(|k| !k.is_empty()) {
            out.push_str(&detail(
                &tr!(es: "este verde prueba: {kind}", en: "this green proves: {kind}"),
            ));
        }
    }
    out
}

/// `jig git import`: what the new project holds and what did not match.
pub fn git_import(r: &Value) -> String {
    let commit = r["head"].as_str().unwrap_or("");
    let commit = &commit[..commit.len().min(12)];
    let project = s(r, "project");
    let mut out = if r["history"] == true {
        style::head(
            good(&tr!(es: "Importado @{}", en: "Imported @{}", n(r, "tx"))),
            &tr!(
                es: "{project} · rama {} ({commit}) · {} cambios (@1..@{}) · {} en la punta · {} ms",
                en: "{project} · branch {} ({commit}) · {} changes (@1..@{}) · {} at the tip · {} ms",
                s(r, "branch"),
                n(r, "commits"),
                n(r, "tx"),
                render::files(n(r, "files")),
                n(r, "ms")
            ),
        )
    } else {
        style::head(
            good(msg!(es: "Importado @1", en: "Imported @1").get()),
            &tr!(
                es: "{project} · rama {} ({commit}) sin historia · {}",
                en: "{project} · branch {} ({commit}) without history · {}",
                s(r, "branch"),
                render::files(n(r, "files"))
            ),
        )
    };
    if n(r, "manifest_checked") > 0 {
        let wrong = n(r, "manifest_mismatch_count");
        if wrong == 0 {
            out.push_str(&detail(&tr!(
                es: "Jig-Manifest coincide en los {} cambios comprobados", en: "Jig-Manifest matches in all {} changes checked",
                n(r, "manifest_checked")
            )));
        } else {
            // The trailer is a hash of the exact tree: it says that something differs, never what.
            out.push_str(&plain(&format!(
                "{}: {}",
                bad(msg!(es: "AVISO", en: "WARNING").get()),
                tr!(
                    es: "Jig-Manifest no coincide en {wrong} de {} cambios: {}", en: "Jig-Manifest does not match in {wrong} of {} changes: {}",
                    n(r, "manifest_checked"),
                    r["manifest_mismatch"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_u64)
                        .map(|t| format!("@{t}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            )));
            out.push_str(&detail(msg!(
                es: "causa probable, si el origen los tiene: permisos que git no guarda (p. ej. 664) o carpetas vacías",
                en: "likely cause, if the source has them: permissions git does not keep (e.g. 664) or empty folders"
            ).get()));
            let left_out = n(r, "excluded_count") > 0
                || r["submodules_skipped"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty());
            if left_out {
                out.push_str(&detail(msg!(
                    es: "además, hay archivos del repositorio que no entraron: eso solo ya da este aviso",
                    en: "also, some files of the repository did not go in: that alone gives this warning"
                ).get()));
            }
            out.push_str(&plain(msg!(
                es: "El contenido no se ha comprobado: un archivo cambiado en el espejo da este mismo aviso.",
                en: "The content was not checked: a file changed in the mirror gives this same warning."
            ).get()));
        }
    }
    if let Some(skipped) = r["submodules_skipped"].as_array().filter(|a| !a.is_empty()) {
        out.push_str(&plain(&tr!(
            es: "AVISO: submódulos omitidos (jig no los guarda): {}", en: "WARNING: submodules skipped (jig does not store them): {}",
            skipped
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    out.push_str(&next(&tr!(
        es: "jig start \"tarea\" --project {project}", en: "jig start \"task\" --project {project}"
    )));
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
        out.push_str(&detail(
            &tr!(es: "este verde prueba: {kind}", en: "this green proves: {kind}"),
        ));
    }
    out.push_str(&not_run_lines(&r["not_run"]));
    if r["level"] == "full" {
        out.push_str(&plain(&tr!(
            es: "es el último verde completo (@{tx}), no la punta del tronco",
            en: "this is the last full green (@{tx}), not the tip of the trunk"
        )));
        if tip > tx {
            let fast = r["green_tx"].as_u64().filter(|g| *g > tx);
            out.push_str(&plain(&tr!(
                es: "el tronco está en @{tip}: {} cambios desde ese completo{}", en: "the trunk is at @{tip}: {} changes since that full one{}",
                tip - tx,
                fast.map(|g| tr!(es: " (el verde rápido llega a @{g}, pero no se exporta)", en: " (the fast green reaches @{g}, but it is not exported)"))
                    .unwrap_or_default()
            )));
            out.push_str(&next(msg!(es: "para la punta, jig verify --now --full --wait o jig export --green --verify <carpeta>", en: "for the tip, jig verify --now --full --wait or jig export --green --verify <folder>").get()));
        }
    } else {
        out.push_str(&plain(&tr!(
            es: "es el último verde que vale para este pedido (@{tx}, {}), no la punta del tronco",
            en: "this is the last green that counts for this request (@{tx}, {}), not the tip of the trunk",
            s(r, "green_scope")
        )));
        if r["level"] == "any" && r["green_full_tx"].as_u64() != Some(tx) {
            out.push_str(&plain(
                msg!(es: "ojo: no es un verde completo", en: "note: this is not a full green")
                    .get(),
            ));
        }
    }
    out
}

/// What `jig verify --now [--full]` answers.
pub fn verify_queued(full: bool) -> String {
    let word = good(msg!(es: "Pedida", en: "Requested").get());
    if full {
        style::head(word, msg!(es: "verificación completa de la punta, aunque ya esté en verde rápido", en: "full verification of the tip, even if already fast green").get())
            + &next("jig verify --now --full --wait")
    } else {
        style::head(
            word,
            msg!(es: "verificación de la punta", en: "verification of the tip").get(),
        ) + &next("jig verify")
    }
}

/// `jig verify --cancel`.
pub fn cancelled(r: &Value) -> String {
    if r["cancelled"] == true {
        style::head(
            good(msg!(es: "Cancelada", en: "Cancelled").get()),
            &tr!(
                es: "{} @{} · no se culpa ni se revierte a nadie", en: "{} @{} · nobody is blamed or reverted",
                s(r, "phase"),
                n(r, "tip")
            ),
        ) + &detail(msg!(es: "no vuelve a arrancar sola ahora (en modo manual: jig verify --now)", en: "it does not start again on its own now (in manual mode: jig verify --now)").get())
    } else {
        style::head(
            good(msg!(es: "Nada que cancelar", en: "Nothing to cancel").get()),
            msg!(es: "no hay corrida en marcha", en: "no run in progress").get(),
        )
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
    if verify_reached_tip(panel, full) || red_tip(panel).is_some() || reverted_now(panel) {
        return verify(panel);
    }
    let tip = n(panel, "tip");
    let word = if full {
        tr!(es: "Sin verde completo @{tip}", en: "No full green @{tip}")
    } else {
        tr!(es: "Sin verde @{tip}", en: "No green @{tip}")
    };
    style::head(
        bad(&word),
        msg!(es: "la verificación terminó sin dejar la punta en verde", en: "verification ended without leaving the tip green").get(),
    ) + &verify(panel)
}

/// `jig verify --dismiss <n> "reason"`.
pub fn dismissed(r: &Value) -> String {
    style::head(
        good(msg!(es: "Descartado", en: "Dismissed").get()),
        &tr!(
            es: "incidente #{}: {}", en: "incident #{}: {}",
            n(r, "dismissed"),
            s(r, "reason")
        ),
    ) + &detail(msg!(es: "el verde no se movió; se verifica con el próximo cambio o jig verify --now", en: "green did not move; it is verified with the next change or jig verify --now").get())
}

pub fn dismissed_held(r: &Value) -> String {
    let who = if r["human_verified"] == true {
        ""
    } else {
        msg!(es: " (sin persona comprobada)", en: " (no verified person)").get()
    };
    style::head(
        good(msg!(es: "Descartada", en: "Dismissed").get()),
        &tr!(
            es: "sospecha sobre @{}{who}; el cambio se queda", en: "suspicion about @{}{who}; the change stays",
            n(r, "dismissed_held")
        ),
    )
}

/// Rules replaced lately with no verified person behind it.
fn accepted_lines(r: &Value) -> String {
    r["unverified_accepted"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            plain(&tr!(
                es: "reglas de @{} aceptadas sin persona verificada: {}", en: "rules of @{} accepted without a verified person: {}",
                n(a, "tx"),
                term::line(a["reason"].as_str().unwrap_or_default())
            ))
        })
        .collect()
}

/// How many runs the last verification with a failure took, and how long.
fn breakdown_lines(b: &Value) -> String {
    let Some(runs) = b["runs"].as_array().filter(|r| !r.is_empty()) else {
        return String::new();
    };
    let total: u64 = runs.iter().map(|r| n(r, "ms")).sum();
    let word = match runs.len() {
        1 => msg!(es: "corrida", en: "run"),
        _ => msg!(es: "corridas", en: "runs"),
    };
    detail(&tr!(
        es: "{} {} en {:.1} s", en: "{} {} in {:.1} s",
        runs.len(),
        word.get(),
        total as f64 / 1000.0
    ))
}

/// Why the tip can have no green, when the verifier says so.
fn blocked_line(r: &Value) -> String {
    r["blocked"]["why"]
        .as_str()
        .map_or_else(String::new, |why| {
            plain(&tr!(
                es: "sin verde en @{}: {}", en: "no green at @{}: {}",
                n(&r["blocked"], "tip"),
                term::line(why)
            ))
        })
}

/// What a green did not run, one line each.
fn not_run_lines(list: &Value) -> String {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            plain(&tr!(es: "no corrió {}: {}", en: "{} did not run: {}", s(n, "what"), s(n, "why")))
        })
        .collect()
}

/// The last full green and how far the trunk has moved from it.
fn full_lines(r: &Value) -> String {
    let rule = s(r, "green_rule");
    let partial = matches!(rule, "affected" | "check");
    let required = if partial {
        tr!(es: "jig export --green sigue [verify] green = \"{rule}\"", en: "jig export --green follows [verify] green = \"{rule}\"")
    } else {
        msg!(es: "jig export --green solo exporta este", en: "jig export --green only exports this one").get().to_string()
    };
    let ask = plain(msg!(es: "pedir uno completo: jig verify --now --full --wait", en: "ask for a full one: jig verify --now --full --wait").get());
    let line = match r.get("green_full").filter(|g| g.is_object()) {
        Some(g) => tr!(
            es: "verde completo @{} ({}) del {} · cambios desde él: {} · {required}",
            en: "full green @{} ({}) of {} · changes since it: {} · {required}",
            n(g, "tx"),
            s(g, "scope"),
            render::format_time(n(g, "time_ms")),
            n(r, "unfull")
        ),
        None => tr!(
            es: "sin verde completo todavía (cambios sin él: {}) · {}",
            en: "no full green yet (changes without one: {}) · {}",
            n(r, "unfull"),
            if partial {
                required.as_str()
            } else {
                msg!(es: "mientras, jig export --green se niega (--green=fast exporta el rápido)", en: "meanwhile jig export --green refuses (--green=fast exports the fast one)").get()
            }
        ),
    };
    plain(&line) + &ask
}

/// `jig verify`. [`verify_next`] closes the answer.
pub fn verify(r: &Value) -> String {
    let mut out = verdict(r);
    let green = r.get("green").filter(|g| g.is_object());
    let tip = n(r, "tip");
    let red = r["incident"].is_object() || current_revert(r).is_some() || red_tip(r).is_some();
    let mut facts = vec![s(r, "project").to_string()];
    facts.push(tr!(es: "tronco @{tip}", en: "trunk @{tip}"));
    if let Some(g) = green {
        let (scope, time) = (s(g, "scope"), render::format_time(n(g, "time_ms")));
        // A first line that is not red already says which change is green.
        facts.push(if red {
            tr!(es: "verde @{} ({scope}) del {time}", en: "green @{} ({scope}) of {time}", n(g, "tx"))
        } else {
            tr!(es: "verificado el {time} ({scope})", en: "verified {time} ({scope})")
        });
    }
    let unverified = n(r, "unverified");
    facts.push(if unverified == 0 {
        msg!(es: "nada sin verificar", en: "nothing unverified")
            .get()
            .to_string()
    } else {
        tr!(es: "{unverified} sin verificar", en: "{unverified} unverified")
    });
    match s(r, "mode") {
        "manual" => facts.push(msg!(es: "modo manual", en: "manual mode").get().to_string()),
        "idle" | "continuous" => facts.push(tr!(es: "modo {}", en: "{} mode", s(r, "mode"))),
        _ if r["enabled"] == false => facts.push(
            msg!(es: "verificación apagada", en: "verification off")
                .get()
                .to_string(),
        ),
        _ => {}
    }
    out.push_str(&detail(&facts.join(" · ")));
    if let Some(g) = green {
        // A green by receipt says so itself, below, with the run it reuses.
        if !s(g, "kind").is_empty() && !matches!(s(g, "scope"), "full" | "receipt") {
            out.push_str(&detail(&tr!(es: "es: {}", en: "it is: {}", s(g, "kind"))));
        }
        out.push_str(&not_run_lines(&g["not_run"]));
        if r["green_full"]["tx"].as_u64() != g["tx"].as_u64() {
            out.push_str(&full_lines(r));
        }
        if s(g, "scope") == "receipt" {
            out.push_str(&plain(&tr!(
                es: "verde por comprobante: la corrida del {} probó este mismo árbol · vale, no hace falta repetirla",
                en: "green by receipt: the run of {} tested this very tree · it counts, no need to run again",
                match g["receipt_ms"].as_u64() {
                    Some(ms) => render::format_time(ms),
                    None => msg!(es: "una fecha desconocida", en: "an unknown date").get().to_string(),
                }
            )));
        }
    }
    out.push_str(&blocked_line(r));
    if let Some(run) = r.get("running").filter(|g| g.is_object()) {
        out.push_str(&plain(&tr!(
            es: "ahora: {} sobre @{} (corridas {})", en: "now: {} on @{} (runs {})",
            s(run, "phase"),
            n(run, "tip"),
            n(run, "runs")
        )));
    }
    if r["untested"].is_object() {
        let why = if r["untested"]["reason"] == "server_exec_off" {
            msg!(es: "el servidor no ejecuta comandos de este proyecto (jig project server-exec) y no hay ningún runner conectado que pueda probarlos", en: "the server runs no commands of this project (jig project server-exec) and no connected runner can test them").get()
        } else {
            msg!(es: "no hay ningún runner conectado que pueda probarlos", en: "no connected runner can test them").get()
        };
        out.push_str(&plain(&tr!(
            es: "cambios sin probar: {}; {why}", en: "untested changes: {}; {why}",
            n(&r["untested"], "changes")
        )));
    }
    if let Some(hint) = r["runner_hint"].as_str() {
        out.push_str(&plain(&tr!(es: "runners: {hint}", en: "runners: {hint}")));
    }
    // The first line already tells of a last run on a green tip, and a failure that a later green
    // left behind is told by its reversion.
    if let Some(last) = r.get("last_run").filter(|g| g.is_object())
        && !(last["ok"] == true && last["tip"].as_u64() == Some(tip))
        && (red || last["ok"] == true || green.is_none_or(|g| n(last, "tip") >= n(g, "tx")))
    {
        out.push_str(&detail(&tr!(
            es: "última corrida: @{} {} en {:.1} s ({})", en: "last run: @{} {} in {:.1} s ({})",
            n(last, "tip"),
            if last["ok"] == true {
                msg!(es: "pasó", en: "passed").get()
            } else {
                msg!(es: "falló", en: "failed").get()
            },
            n(last, "duration_ms") as f64 / 1000.0,
            s(last, "scope")
        )));
    }
    // The failure behind a green trunk is over: only its reversions are still told.
    if red {
        out.push_str(&breakdown_lines(&r["breakdown"]));
    }
    let trunk = serde_json::json!({
        "incident": r["incident"],
        "green": r["green"]["tx"],
        "you_are_responsible": false,
    });
    out.push_str(&incident_detail(&trunk));
    out.push_str(&held_lines(r));
    if let Some(i) = r.get("inconclusive").filter(|i| i.is_object()) {
        out.push_str(&plain(&tr!(
            es: "última verificación sin resultado: @{} (no terminó o no se pudo ejecutar; no se culpa a nadie; se reintenta sola o con jig verify --now)",
            en: "last verification without a result: @{} (it did not finish or could not run; nobody is blamed; it is retried on its own or with jig verify --now)",
            n(i, "tip")
        )));
    }
    // The first lines already tell of the current one.
    let told = current_revert(r).filter(|_| !r["incident"].is_object());
    let reverts: Vec<&Value> = r["reverts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| told != Some(*v))
        .collect();
    if !reverts.is_empty() {
        out.push_str(&plain(
            msg!(es: "reversiones recientes:", en: "recent reverts:").get(),
        ));
        for v in reverts {
            out.push_str(&tr!(
                es: "    @{} revirtió @{} ({}): {}\n", en: "    @{} reverted @{} ({}): {}\n",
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
        out.push_str(&detail(&tr!(
            es: "Incidente #{} descartado a mano por {}: {}", en: "Incident #{} dismissed by hand by {}: {}",
            n(h, "id"),
            s(&h["dismissed"], "agent"),
            s(&h["dismissed"], "reason")
        )));
    }
    for f in r["flaky"].as_array().into_iter().flatten() {
        let tests: Vec<&str> = f["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&detail(&tr!(
            es: "inestables en @{} (pasaron al repetir): {}", en: "unstable at @{} (passed on retry): {}",
            n(f, "tip"),
            tests.join(", ")
        )));
    }
    for h in r["test_history"].as_array().into_iter().flatten() {
        out.push_str(&detail(&tr!(
            es: "historial: {} · fallos {}, pasó al repetir {}, rondas seguidas fallando {}{}",
            en: "history: {} · failures {}, passed on retry {}, rounds in a row failing {}{}",
            s(h, "test"),
            n(h, "fails"),
            n(h, "flaky_passes"),
            n(h, "consecutive"),
            if h["unstable"] == true {
                msg!(es: " (inestable)", en: " (unstable)").get()
            } else {
                ""
            }
        )));
    }
    for q in r["suppressed"].as_array().into_iter().flatten().take(3) {
        let tests: Vec<&str> = q["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&detail(&tr!(
            es: "sin buscar culpable en @{}: {} (inestable conocida; se busca si falla hasta el umbral)",
            en: "no culprit search at @{}: {} (known unstable; it searches if it fails up to the threshold)",
            n(q, "tip"),
            tests.join(", ")
        )));
    }
    out
}

/// `jig verify --forget-receipts [@N]`.
pub fn forgotten(r: &Value) -> String {
    let what = match r["tx"].as_u64() {
        Some(tx) => tr!(es: "comprobantes del árbol de @{tx}", en: "receipts of the tree of @{tx}"),
        None => {
            tr!(es: "comprobantes de {} árboles", en: "receipts of {} trees", n(r, "forgotten"))
        }
    };
    style::head(
        good(msg!(es: "Olvidados", en: "Forgotten").get()),
        &tr!(
            es: "{what}: la próxima verificación corre las pruebas de verdad",
            en: "{what}: the next verification really runs the tests"
        ),
    )
}

/// The repairer's jobs, one line each (what became of them and what to do next).
pub fn repairs_lines(repairs: &Value) -> String {
    let jobs = repairs.as_array().cloned().unwrap_or_default();
    if jobs.is_empty() {
        return String::new();
    }
    let mut out = plain(msg!(es: "Reparaciones:", en: "Repairs:").get());
    for j in jobs.iter().take(5) {
        out.push_str(&format!("    {}\n", flat_line(s(j, "line"))));
        if s(j, "status") == "failed" {
            out.push_str(&failed_check_lines(j, "      "));
            out.push_str(&diag_lines(j, "      "));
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
        es: "{indent}Falló la comprobación `{}` del servidor: `{}` {how}\n", en: "{indent}The server check `{}` failed: `{}` {how}\n",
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
        es: "{indent}Diagnóstico del comando: código {}, {:.1} s{}, {cost}\n", en: "{indent}Command diagnosis: code {}, {:.1} s{}, {cost}\n",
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
        return style::head(
            good(msg!(es: "En cola", en: "Queued").get()),
            &tr!(
                es: "Recomprobación de @{of} (intento {} conservado), sin llamar al modelo; si pasa, entra",
                en: "recheck of @{of} (attempt {} kept), without calling the model; if it passes, it lands",
                n(r, "attempt")
            ),
        ) + &next(&format!("jig repair @{of} --recheck --wait"));
    }
    if r["queued"] == true {
        return style::head(
            good(msg!(es: "En cola", en: "Queued").get()),
            &tr!(
                es: "reparación de @{of} ({}, intentos: hasta {})", en: "repair of @{of} ({}, attempts: up to {})",
                match s(r, "trigger") {
                    "once" => msg!(es: "intento puntual, [repair] apagado", en: "one-off attempt, [repair] off").get(),
                    _ => "manual",
                },
                n(r, "max_attempts")
            ),
        ) + &detail(&tr!(
            es: "en segundo plano; si falla queda como estaba: jig reapply @{of}",
            en: "in the background; if it fails it stays as it was: jig reapply @{of}"
        )) + &next(&format!("jig repair @{of} --wait"));
    }
    style::head(
        bad(msg!(es: "No se lanza otra", en: "Not started").get()),
        &tr!(
            es: "ya hay una reparación de @{of} en marcha ({})", en: "a repair of @{of} is already in progress ({})",
            s(r, "status")
        ),
    ) + &next("jig verify")
}

/// `jig repair @N --wait`, once the job has ended.
pub fn repaired(job: &Value) -> String {
    let mut out = format!("{}\n", flat_line(s(job, "line")));
    if s(job, "status") == "failed" {
        out.push_str(&failed_check_lines(job, "  "));
        out.push_str(&diag_lines(job, "  "));
    }
    if s(job, "status") == "entered" {
        out.push_str(&next(&format!("jig show @{}", n(job, "tx"))));
    }
    out
}

/// `jig reapply`: the folder's path is in the first line.
pub fn reapply(r: &Value) -> String {
    let mut out = style::head(
        good(&tr!(es: "Reaplicado @{}", en: "Reapplied @{}", n(r, "tx"))),
        s(r, "path"),
    );
    out.push_str(&plain(&tr!(
        es: "borrador en {} sobre el tronco actual · aplicados: {} · \"{}\"",
        en: "draft in {} on the current trunk · applied: {} · \"{}\"",
        s(r, "folder"),
        n(r, "applied"),
        s(r, "motive")
    )));
    let conflicts: Vec<&str> = r["conflicts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !conflicts.is_empty() {
        out.push_str(&plain(&tr!(
            es: "sin aplicar (tienen la versión del tronco): {} · el original: jig show @{}",
            en: "not applied (they have the trunk's version): {} · the original: jig show @{}",
            conflicts.join(", "),
            n(r, "tx")
        )));
    }
    out.push_str(&detail(
        &tr!(es: "revertido por @{}", en: "reverted by @{}", n(r, "reverted_by")),
    ));
    out.push_str(&next(msg!(es: "arréglalo y jig land \"motivo\" desde esa carpeta", en: "fix it, then jig land \"reason\" from that folder").get()));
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
    let mut out = style::head(good(msg!(es: "Sobrantes", en: "Leftovers").get()), &line(r));
    for project in r["projects"].as_array().into_iter().flatten() {
        let name = project["project"].as_str().unwrap_or("?");
        out.push_str(&format!("  {name}: {}\n", line(project)));
    }
    out
}

pub fn gc(r: &Value) -> String {
    let verb = if r["dry_run"] == true {
        msg!(es: "Se borrarían", en: "Would remove").get()
    } else {
        msg!(es: "Borrado", en: "Removed").get()
    };
    let mut out = style::head(
        good(verb),
        &tr!(
            es: "contenidos: {} de {} ({} bytes) · comprobantes viejos: {} · se conservan {} ({} raíces)",
            en: "contents: {} of {} ({} bytes) · old receipts: {} · kept {} ({} roots)",
            n(r, "blobs_removed"),
            n(r, "blobs_total"),
            n(r, "bytes_removed"),
            n(r, "receipts_removed"),
            n(r, "blobs_kept"),
            n(r, "roots")
        ),
    );
    for f in r["folders_removed"].as_array().into_iter().flatten() {
        out.push_str(&plain(&tr!(
            es: "carpeta sin uso: {} ({})", en: "unused folder: {} ({})",
            s(f, "folder"),
            s(f, "path")
        )));
    }
    if r["packs"]["objects"].as_u64().unwrap_or(0) > 0 || r["repack"].is_object() {
        let p = &r["packs"];
        out.push_str(&detail(&tr!(
            es: "paquetes: {} con {} contenidos ({} bytes en {}); empaquetados sin referencia: {}",
            en: "packs: {} with {} contents ({} bytes in {}); packed and unreferenced: {}",
            n(p, "packs"),
            n(p, "objects"),
            n(p, "content_bytes"),
            n(p, "pack_bytes"),
            n(r, "packed_unreferenced")
        )));
    }
    let rp = &r["repack"];
    if rp["nothing_to_do"] == true {
        out.push_str(&detail(
            msg!(es: "reempaquetado: nada que hacer", en: "repack: nothing to do").get(),
        ));
    } else if rp.is_object() {
        out.push_str(&plain(&tr!(
            es: "reempaquetado{}: {} sueltos ({} bytes) al paquete {}: {} deltas y {} enteros (cadena máxima {}), {} bytes; quitados {} sueltos y {} paquetes viejos, {} sin referencia descartados, {} ilegibles omitidos",
            en: "repack{}: {} loose ({} bytes) into pack {}: {} deltas and {} full (longest chain {}), {} bytes; removed {} loose and {} old packs, discarded {} unreferenced, skipped {} unreadable",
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
            n(rp, "skipped_corrupt")
        )));
    }
    let pc = &r["pack_check"];
    if pc.is_object() {
        let problems = pc["problems"].as_array().map_or(0, Vec::len);
        out.push_str(&plain(&tr!(
            es: "comprobación del almacén: {} sueltos, {} paquetes, {} contenidos empaquetados, {} bytes, problemas: {}",
            en: "store check: {} loose, {} packs, {} packed contents, {} bytes, problems: {}",
            n(pc, "loose"),
            n(pc, "packs"),
            n(pc, "objects"),
            n(pc, "bytes"),
            problems
        )));
        for p in pc["problems"].as_array().into_iter().flatten().take(20) {
            out.push_str(&plain(
                &tr!(es: "problema: {}", en: "problem: {}", p.as_str().unwrap_or("?")),
            ));
        }
    }
    for p in r["pack_problems"].as_array().into_iter().flatten() {
        out.push_str(&plain(&tr!(
            es: "paquete ilegible: {}", en: "unreadable pack: {}",
            p.as_str().unwrap_or("?")
        )));
    }
    out.push_str(&detail(&format!("{} ms", n(r, "ms"))));
    out
}

/// The state of the trunk in one line, without indent; empty when the project does not verify.
pub(crate) fn health(trunk: &Value, will_verify: &Value) -> String {
    if !trunk.is_object() {
        return String::new();
    }
    if let Some(why) = trunk["unknown"].as_str() {
        return tr!(
            es: "verde desconocido: no puedo preguntar al servidor ({why})",
            en: "green unknown: cannot ask the server ({why})"
        );
    }
    let green = trunk["green"].as_u64();
    let full = trunk["green_full"].as_u64();
    let mut out = match green {
        None => msg!(es: "sin verde todavía", en: "no green yet")
            .get()
            .to_string(),
        Some(g) if g == n(trunk, "tip") => msg!(es: "verde", en: "green").get().to_string(),
        Some(g) => tr!(es: "verde en @{g}", en: "green at @{g}"),
    };
    if green.is_some() && full != green {
        let (kind, scope) = (s(trunk, "green_kind"), s(trunk, "green_scope"));
        if !kind.is_empty() {
            out.push_str(&format!(" ({kind})"));
        } else if matches!(scope, "affected" | "check") {
            out.push_str(&format!(" ({scope})"));
        }
        if let Some(f) = full {
            out.push_str(&tr!(es: " · completo en @{f}", en: " · full at @{f}"));
        }
    }
    let unverified = n(trunk, "unverified");
    if unverified > 0 {
        out.push_str(&tr!(es: " · {unverified} sin verificar", en: " · {unverified} unverified"));
        if s(trunk, "mode") == "manual" {
            out.push_str(
                msg!(es: " hasta jig verify --now --wait", en: " until jig verify --now --wait")
                    .get(),
            );
        } else if *will_verify == false {
            out.push_str(
                msg!(es: " (nada los prueba solo)", en: " (nothing tests them on its own)").get(),
            );
        }
    }
    if trunk["verifying"] == true {
        out.push_str(msg!(es: " · verificando ahora", en: " · verifying now").get());
    }
    out
}

/// Whether the trunk's health says nothing: the tip is green and nothing is being tested.
fn quiet(trunk: &Value) -> bool {
    let green = trunk["green"].as_u64();
    trunk["unknown"].is_null()
        && green == Some(n(trunk, "tip"))
        && n(trunk, "unverified") == 0
        && trunk["verifying"] != true
        && trunk["green_full"]
            .as_u64()
            .is_none_or(|f| green == Some(f))
}

/// What is wrong with the trunk, for the answers that say its health in their own line.
fn notes(trunk: &Value) -> String {
    if !trunk.is_object() || trunk["unknown"].is_string() {
        return String::new();
    }
    blocked_line(trunk) + &accepted_lines(trunk) + &incident_line(trunk) + &held_lines(trunk)
}

/// The result is the first line, then the reversions, then the rest.
fn after_first(r: &Value, body: String) -> String {
    let (first, rest) = body.split_once('\n').unwrap_or((&body, ""));
    format!("{first}\n{}{rest}", head(r))
}

/// The other folders this identity keeps busy, in one line.
fn own_busy_line(r: &Value) -> String {
    let others: Vec<String> = r["other_busy_folders"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|o| format!("{} ({})", s(o, "folder"), render::short(s(o, "task"), 40)))
        .collect();
    if others.is_empty() {
        return String::new();
    }
    let mut list = others[..others.len().min(3)].join(", ");
    if others.len() > 3 {
        list.push_str(&tr!(es: " y {} más", en: " and {} more", others.len() - 3));
    }
    plain(&tr!(
        es: "aviso: tienes otra carpeta ocupada: {list}; entra o suelta su trabajo al terminar",
        en: "warning: you have another busy folder: {list}; land or release its work when done"
    ))
}

/// The revert the tip is red for: the newest one since the last green.
fn current_revert(r: &Value) -> Option<&Value> {
    let green = r["green"]["tx"].as_u64().unwrap_or(0);
    r["reverts"]
        .as_array()?
        .iter()
        .filter(|v| n(v, "revert_tx") > green)
        .max_by_key(|v| n(v, "revert_tx"))
}

/// Whether a change was reverted after the current green.
fn reverted_now(panel: &Value) -> bool {
    current_revert(panel).is_some()
}

/// The first lines of `jig verify`: red or green, and what that rests on.
fn verdict(r: &Value) -> String {
    let tip = n(r, "tip");
    let green = r["green"]["tx"].as_u64();
    let unverified = n(r, "unverified");
    let red = bad(msg!(es: "Rojo", en: "Red").get());
    if r["incident"].is_object() {
        return style::head(
            red,
            &tr!(
                es: "@{} rompió una prueba · incidente #{}", en: "@{} broke a test · incident #{}",
                n(&r["incident"]["responsible"], "tx"),
                n(&r["incident"], "id")
            ),
        );
    }
    if let Some(v) = current_revert(r) {
        let mut out = style::head(
            red,
            &bold(&tr!(
                es: "@{} rompió una prueba · revertido como @{}", en: "@{} broke a test · reverted as @{}",
                n(v, "tx"),
                n(v, "revert_tx")
            )),
        );
        let motive = s(v, "motive");
        out.push_str(&plain(&if motive.is_empty() {
            s(v, "agent").to_string()
        } else {
            format!("{}, \"{}\"", s(v, "agent"), render::short(motive, 60))
        }));
        out.push_str(&plain(s(v, "summary")));
        return out;
    }
    if let Some(at) = red_tip(r) {
        return style::head(red, &tr!(es: "falló @{at}", en: "@{at} failed"));
    }
    match green {
        Some(g) if g == tip => {
            let scope = s(&r["green"], "scope");
            let what = match scope {
                "full" => msg!(es: "pasaron todas las pruebas", en: "all tests passed").get(),
                "affected" => {
                    msg!(es: "pasaron las pruebas afectadas", en: "the affected tests passed").get()
                }
                "check" => msg!(es: "pasó check", en: "check passed").get(),
                "receipt" => msg!(es: "por comprobante", en: "by receipt").get(),
                _ => scope,
            };
            let last = &r["last_run"];
            let took = match last["duration_ms"].as_u64() {
                Some(ms) if last["tip"].as_u64() == Some(tip) && scope != "receipt" => {
                    tr!(es: " en {:.1} s", en: " in {:.1} s", ms as f64 / 1000.0)
                }
                _ => String::new(),
            };
            style::head(
                good(&tr!(es: "Verde @{tip}", en: "Green @{tip}")),
                &format!("{what}{took}"),
            )
        }
        Some(g) => style::head(
            good(&tr!(es: "Verde @{g}", en: "Green @{g}")),
            &tr!(es: "{unverified} sin verificar", en: "{unverified} unverified"),
        ),
        None => style::head(
            msg!(es: "Sin verde todavía", en: "No green yet")
                .get()
                .to_string(),
            &tr!(es: "tronco en @{tip}", en: "trunk at @{tip}"),
        ),
    }
}

/// The end of `jig verify`, after the log of what failed.
pub fn verify_next(panel: &Value) -> String {
    if panel["incident"].is_object() {
        return next(&format!(
            "jig show @{}",
            n(&panel["incident"]["responsible"], "tx")
        ));
    }
    if let Some(v) = current_revert(panel) {
        return next(&format!("jig show @{}", n(v, "tx")));
    }
    if s(panel, "mode") == "manual" && n(panel, "unverified") > 0 {
        return next(msg!(es: "jig verify --now (antes de entregar: jig export --green --verify <carpeta>)", en: "jig verify --now (before handing over: jig export --green --verify <folder>)").get());
    }
    String::new()
}

// lang:end

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What a pipe gets: no color marks.
    fn bare(text: String) -> String {
        crate::style::paint(&text, false, str::to_string)
    }

    #[test]
    fn a_log_that_was_cut_says_how_to_go_on() {
        let page = |from: u64, count: u64| {
            let records: Vec<Value> = (0..count).map(|i| json!({"tx": from - i})).collect();
            json!({"records": records})
        };
        assert!(log_cut(&page(1500, 1000), 5000, false).contains("--before @501"));
        assert!(log_cut(&page(1500, 200), 500, true).contains("--before @1301"));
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
        let text = bare(trunk_line(&trunk, &json!(true)));
        assert!(text.contains("verde (affected) · completo en @4"), "{text}");
        let same =
            json!({"tip": 9, "green": 9, "green_scope": "full", "green_full": 9, "unverified": 0});
        assert!(!trunk_line(&same, &json!(true)).contains("completo"));
        let exported = bare(export(
            &json!({"tx": 4, "dest": "/d", "files": 3, "green": true, "level": "full",
            "tip": 9, "green_tx": 9, "green_full_tx": 4, "green_scope": "full"}),
        ));
        assert!(exported.starts_with("Exportado @4  /d"), "{exported}");
        assert!(
            exported.contains("último verde completo (@4)"),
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
        let text = bare(head(&r));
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
            bare(head(&r)).contains("@9: TestValidation y 10 más: boom"),
            "{}",
            head(&r)
        );
        assert_eq!(head(&r).matches("TestValidation").count(), 1);
        let empty = json!({"landed": false, "nothing_to_land": true, "tip": 9, "base_moved": true,
            "base_tx_before": 5, "base_tx": 9});
        let text = bare(land(&empty));
        assert!(
            text.starts_with("No entró  nada cambió desde tu base\n"),
            "{text}"
        );
        assert!(text.contains("tu base pasó de @5 a @9"), "{text}");
    }

    #[test]
    fn the_trunk_line_explains_what_unverified_means_and_land_leads_with_its_result() {
        let mut trunk = json!({"tip": 28, "green": 25, "green_scope": "affected", "unverified": 7, "verifying": false});
        trunk["mode"] = json!("manual");
        let manual = bare(trunk_line(&trunk, &json!(true)));
        assert!(
            manual.contains("7 sin verificar hasta jig verify --now --wait"),
            "{manual}"
        );
        trunk["mode"] = json!("continuous");
        let line = bare(trunk_line(&trunk, &json!(true)));
        assert!(
            line.contains("verde en @25 (affected) · 7 sin verificar"),
            "{line}"
        );
        assert!(trunk_line(&trunk, &json!(false)).contains("nada los prueba solo"));
        assert_eq!(
            trunk_line(
                &json!({"tip": 3, "green": 3, "green_scope": "full", "unverified": 0, "verifying": false}),
                &json!(true)
            ),
            ""
        );
        let landed = json!({"landed": true, "will_verify": true, "tx": 9, "changes": {"total": 1, "modified": 1},
            "check": {"command": "cargo check --workspace -j 4", "duration_ms": 12300},
            "reverted": [{"tx": 4, "revert_tx": 8, "test": "t", "summary": "boom", "report": "jig show @8", "recover": "jig reapply @4"}],
            "trunk": trunk});
        let text = bare(land(&landed));
        assert!(text.starts_with("Entró @9"), "{text}");
        assert!(text.contains("\n  1 archivo modificado · "), "{text}");
        assert!(
            text.contains("check pasó en 12,3 s: cargo check --workspace -j 4"),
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
        let text = bare(land(&landed));
        let last = text.lines().last().unwrap();
        assert!(last.starts_with("  siguiente: jig release"), "{text}");
        assert!(text.find("Tronco roto").unwrap() < text.find("jig release").unwrap());
        // Not landed: no next-step line.
        assert!(!land(&json!({"landed": false, "tip": 3})).contains("jig release"));
    }

    #[test]
    fn a_held_change_names_its_ways_out_and_warns_while_the_tests_are_red() {
        let red = bare(held_lines(
            &json!({"held": [{"tx": 2, "agent": "a", "still_red": true}]}),
        ));
        assert!(
            red.contains("@2 retenido: las pruebas siguen rojas por @2"),
            "{red}"
        );
        assert!(
            red.trim_end()
                .ends_with("jig revert @2, o entra un arreglo"),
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
            bare(dismissed(
                &json!({"dismissed": 1, "reason": "candado ajeno"})
            ))
            .starts_with("Descartado  incidente #1: candado ajeno\n")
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
        assert!(!text.contains("Rojo"), "{text}");
    }

    #[test]
    fn the_incident_line_says_whose_it_is() {
        let mut trunk = json!({"tip": 9, "green": 3, "green_scope": "full", "unverified": 6, "verifying": false,
            "incident": {"id": 2, "reason": "multiple_culprits", "summary": "x falló",
                "responsible": {"agent": "a1", "folder": "p-02", "tx": 5}},
            "you_are_responsible": false});
        let text = bare(trunk_line(&trunk, &json!(true)));
        assert!(text.contains("Tronco roto por @5 (incidente #2)"), "{text}");
        assert!(
            text.contains("puedes seguir; no es tuyo arreglarlo"),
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
        let detail = bare(incident_detail(
            &json!({"incident": trunk["incident"], "green": 3, "you_are_responsible": false}),
        ));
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
        assert!(text.contains("reparación de @39") && text.contains("[repair] apagado"));
        assert!(text.contains("jig repair @39 --wait") && text.contains("jig reapply @39"));
        let busy = json!({"of": 39, "queued": false, "already": true, "status": "running"});
        assert!(repair(&busy).contains("ya hay una reparación de @39 en marcha"));
        let failed = json!({"status": "failed", "of": 39,
            "line": "reparación de @39 falló: las pruebas siguen fallando; para retomarlo a mano: jig reapply @39"});
        assert!(repaired(&failed).starts_with("reparación de @39 falló"));
        let entered = json!({"status": "entered", "of": 39, "tx": 50, "line": "reparación de @39 entró como @50"});
        assert!(bare(repaired(&entered)).contains("siguiente: jig show @50"));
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
            text.contains("Falló la comprobación `affected` del servidor: `sh run.sh 'a'` terminó con código 3"),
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
        assert!(head(&r).contains("un reparador lo está reintentando solo"));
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
            text.contains("Entró @8 sin probar: este servidor no ejecuta pruebas"),
            "{text}"
        );
    }

    #[test]
    fn each_run_of_a_failed_verification_says_what_it_was_for() {
        let text = breakdown_lines(&json!({"tip": 9, "runs": [
            {"why": "batería", "scope": "full", "ok": false, "ms": 30000},
            {"why": "sin el culpable", "scope": "narrow", "ok": true, "ms": 1500},
        ]}));
        assert!(text.contains("2 corridas en 31.5 s"), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert_eq!(breakdown_lines(&Value::Null), "");
    }

    #[test]
    fn a_red_verify_leads_with_the_revert_and_ends_with_how_to_see_it() {
        let panel = json!({"project": "p", "tip": 6, "green": {"tx": 3, "scope": "full", "time_ms": 0},
            "unverified": 3, "mode": "manual",
            "reverts": [{"tx": 4, "revert_tx": 6, "agent": "dan", "motive": "round tax", "summary": "t: boom"}]});
        let text = bare(verify(&panel) + &verify_next(&panel));
        assert!(
            text.starts_with("Rojo  @4 rompió una prueba · revertido como @6\n"),
            "{text}"
        );
        assert!(text.ends_with("  siguiente: jig show @4\n"), "{text}");
        assert!(!text.contains("reversiones recientes"), "{text}");
    }
}

// lang:begin
/// `jig queue`: who waits, the batch in flight and the last ones (P4.3).
pub fn queue(r: &Value) -> String {
    let mut out = style::head(
        good(msg!(es: "Cola", en: "Queue").get()),
        &tr!(es: "{} · tronco @{}", en: "{} · trunk @{}", s(r, "project"), n(r, "tip")),
    );
    let waiting = r["waiting"].as_array().cloned().unwrap_or_default();
    if waiting.is_empty() {
        out.push_str(&plain(
            msg!(es: "nadie espera", en: "nobody is waiting").get(),
        ));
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
    out.push_str(&next("jig events --follow · jig show @N"));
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
        "reverted" => msg!(es: "revertido", en: "reverted").get(),
        _ => msg!(es: "posterior al último verde: todavía sin corrida que pase", en: "after the last green: no passing run yet").get(),
    };
    let mut out = style::head(good(&format!("@{}", n(r, "tx"))), position);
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
        out.push_str(&plain(&tr!(
            es: "detalle por prueba no disponible: {}", en: "per-test detail not available: {}",
            s(r, "detail_reason")
        )));
    }
    out.push_str(&next("jig runs · jig show @N"));
    out
}

/// `jig runs`.
pub fn runs(r: &Value) -> String {
    let mut out = style::head(
        good(msg!(es: "Corridas", en: "Runs").get()),
        &tr!(es: "{} · tronco @{}", en: "{} · trunk @{}", s(r, "project"), n(r, "tip")),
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
    if let Some(before) = r["next_before"].as_u64() {
        out.push_str(&plain(&tr!(es: "hay más: jig runs --before {before}", en: "there are more: jig runs --before {before}")));
    }
    out.push_str(&next("jig tests @N"));
    out
}

/// `jig zones` without a path: the approval policy (P4.6).
pub fn policy(r: &Value) -> String {
    let mut out = style::head(
        good(msg!(es: "Aprobación", en: "Approval").get()),
        &tr!(
            es: "{} · jig.toml en @{}", en: "{} · jig.toml at @{}",
            s(r, "project"),
            n(&r["source"], "tx")
        ),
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
        out.push_str(&plain(msg!(es: "sin zonas ni comandos sensibles: todo entra sin aprobación", en: "no zones or sensitive commands: everything lands without approval").get()));
    }
    out.push_str(&next(
        msg!(es: "jig zones <ruta>", en: "jig zones <path>").get(),
    ));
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
    let said = if zones.is_empty() {
        msg!(es: "ninguna zona la cubre: entra sin aprobación", en: "no zone covers it: it lands without approval").get().to_string()
    } else {
        tr!(
            es: "cae en {}: espera a una persona (A3)", en: "falls in {}: it waits for a person (A3)",
            zones.join(msg!(es: " y ", en: " and ").get())
        )
    };
    style::head(good(s(r, "path")), &said)
}

/// `jig git mirror`.
pub fn git_mirror(r: &Value) -> String {
    match r["head_commit"].as_str() {
        None => {
            style::head(
                good(msg!(es: "Sin espejo Git", en: "No Git mirror").get()),
                msg!(es: "todavía no existe", en: "it does not exist yet").get(),
            ) + &next("jig git mirror --sync")
        }
        Some(commit) => {
            style::head(
                good(msg!(es: "Espejo Git", en: "Git mirror").get()),
                &tr!(
                    es: "{}: {commit} en @{} ({} detrás de la punta @{}), rama main{}",
                    en: "{}: {commit} at @{} ({} behind the tip @{}), main branch{}",
                    s(r, "project"),
                    n(r, "exported_up_to"),
                    n(r, "lag"),
                    n(r, "tip"),
                    // Only the local socket says where it is.
                    r["path"]
                        .as_str()
                        .map_or_else(String::new, |p| tr!(es: ", en {p}", en: ", at {p}"))
                ),
            ) + &next("jig git index · jig git mirror --sync")
        }
    }
}

/// `jig git index`.
pub fn git_index(r: &Value) -> String {
    let mut out = style::head(
        good(msg!(es: "Confirmaciones", en: "Commits").get()),
        &tr!(
            es: "@{}..@{} (el espejo llega a @{})", en: "@{}..@{} (the mirror reaches @{})",
            n(r, "from"),
            n(r, "to"),
            n(r, "exported_up_to")
        ),
    );
    for e in r["entries"].as_array().into_iter().flatten() {
        match e["commit"].as_str() {
            Some(c) => out.push_str(&format!("  @{}  {c}\n", n(e, "tx"))),
            None => out.push_str(
                &tr!(es: "  @{}  sin exportar\n", en: "  @{}  not exported\n", n(e, "tx")),
            ),
        }
    }
    if let Some(from) = r["next_from"].as_u64() {
        out.push_str(&next(&format!("jig git index --from @{from}")));
    }
    out
}
// lang:end
