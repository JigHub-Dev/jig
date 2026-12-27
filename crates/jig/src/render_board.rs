// lang:file
//! Text for the zone board, the zone notices and the resolver (contract F3).

use jig_types::{msg, tr};
use serde_json::Value;
use std::collections::BTreeSet;

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn plural(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// `45 s`, `3 min`, `2 h`, `4 d`.
fn span(secs: u64) -> String {
    match secs {
        0..=89 => format!("{secs} s"),
        90..=5399 => format!("{} min", (secs + 30) / 60),
        5400..=129_599 => format!("{} h", (secs + 1800) / 3600),
        _ => format!("{} d", (secs + 43_200) / 86_400),
    }
}

fn ago(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_u64)
        .map(|s| {
            tr!(
            es: "hace {}",
            en: "{} ago",
            span(s))
        })
        .unwrap_or_else(|| msg!(es: "sin foto", en: "no snapshot").get().into())
}

fn who(o: &Value) -> String {
    let agent = o.get("agent").and_then(Value::as_str).unwrap_or("agent");
    match o.get("task").and_then(Value::as_str) {
        Some(task) => tr!(
            es: "el agente {agent} (tarea «{task}»)",
            en: "agent {agent} (task “{task}”)"),
        None => tr!(
            es: "el agente {agent}",
            en: "agent {agent}"),
    }
}

/// `jig board`.
pub fn board(r: &Value) -> String {
    let folders: Vec<&Value> = list(r, "folders").collect();
    let mut out = tr!(
        es: "Tablero de {} (tronco @{}): {} ocupada{}.\n",
        en: "Board of {} (trunk @{}): {} in use{}.\n",
        s(r, "project"),
        n(r, "tip"),
        plural(folders.len() as u64, msg!(es: "carpeta", en: "folder").get(), msg!(es: "carpetas", en: "folders").get()),
        if folders.len() == 1 { "" } else { msg!(es: "s", en: "").get() }
    );
    for f in &folders {
        let zones: Vec<String> = list(f, "zones")
            .map(|z| format!("{} ({})", s(z, "zone"), n(z, "files")))
            .collect();
        let age = f
            .get("age_s")
            .and_then(Value::as_u64)
            .map(|a| {
                tr!(
                es: "empezó hace {}",
                en: "started {} ago",
                span(a))
            })
            .unwrap_or_else(|| {
                msg!(es: "inicio desconocido", en: "start unknown")
                    .get()
                    .into()
            });
        let behind = match n(f, "behind") {
            0 => String::new(),
            b => tr!(
                es: " ({b} atrás)",
                en: " ({b} behind)"),
        };
        let files = n(f, "files");
        let what = if files == 0 {
            msg!(es: "sin cambios todavía", en: "no changes yet")
                .get()
                .to_string()
        } else {
            tr!(
                es: "lleva {} en {}",
                en: "has {} in {}",
                plural(files, msg!(es: "archivo", en: "file").get(), msg!(es: "archivos", en: "files").get()),
                zones.join(", ")
            )
        };
        out.push_str(&tr!(
            es: "  {}  agente {}{}  «{}»  base @{}{behind}  {what}  ({age}; última foto {})\n",
            en: "  {}  agent {}{}  “{}”  base @{}{behind}  {what}  ({age}; last snapshot {})\n",
            s(f, "folder"),
            s(f, "agent"),
            f["responsible"]
                .as_str()
                .map(|r| tr!(
                    es: " · responsable {r}",
                    en: " · responsible {r}"))
                .unwrap_or_default(),
            s(f, "task"),
            n(f, "base_tx"),
            ago(f, "idle_s")
        ));
    }
    let hot: Vec<&Value> = list(r, "hot_zones").collect();
    if hot.is_empty() {
        out.push_str(msg!(es: "Zonas calientes: ninguna.\n", en: "Hot zones: none.\n").get());
    } else {
        out.push_str(msg!(es: "Zonas calientes (dos o más carpetas a la vez):\n", en: "Hot zones (two or more folders at once):\n").get());
        for z in hot {
            let who: Vec<String> = list(z, "folders")
                .map(|o| {
                    format!(
                        "{} ({}, {})",
                        s(o, "folder"),
                        s(o, "agent"),
                        plural(
                            n(o, "files"),
                            msg!(es: "archivo", en: "file").get(),
                            msg!(es: "archivos", en: "files").get()
                        )
                    )
                })
                .collect();
            let shared: Vec<&str> = list(z, "shared_paths").filter_map(Value::as_str).collect();
            let same = if shared.is_empty() {
                String::new()
            } else {
                tr!(
                    es: "; el mismo archivo: {}",
                    en: "; the same file: {}",
                    shared.join(", "))
            };
            out.push_str(&format!("  {}: {}{same}\n", s(z, "zone"), who.join(", ")));
        }
    }
    let recent: Vec<&Value> = list(r, "recent").collect();
    if !recent.is_empty() {
        out.push_str(msg!(es: "Cambios recientes del tronco por zona:\n", en: "Recent trunk changes by zone:\n").get());
        for z in recent {
            out.push_str(&tr!(
                es: "  {}  {}, el último @{} «{}» (agente {})\n",
                en: "  {}  {}, the last one @{} “{}” (agent {})\n",
                s(z, "zone"),
                plural(n(z, "changes"), msg!(es: "cambio", en: "change").get(), msg!(es: "cambios", en: "changes").get()),
                n(z, "last_tx"),
                s(z, "last_motive"),
                s(z, "last_agent")
            ));
        }
    }
    out.push_str(&board_extras(r));
    out.push_str(&crate::dossier_cmd::concerns(r));
    out
}

/// What `jig start` says about zones other folders occupy.
pub fn occupied(r: &Value) -> String {
    let mut out = String::new();
    let zones: Vec<&Value> = list(r, "occupied_zones").collect();
    if zones.is_empty() {
        return out;
    }
    out.push_str(msg!(es: "Zonas ocupadas por otros:\n", en: "Zones occupied by others:\n").get());
    for z in zones {
        for o in list(z, "folders") {
            out.push_str(&tr!(
                es: "  {} — {} está cambiando {} allí (según su última foto, {}).\n",
                en: "  {} — {} is changing {} there (as of its last snapshot, {}).\n",
                s(z, "zone"),
                who(o),
                plural(n(o, "files"), msg!(es: "archivo", en: "file").get(), msg!(es: "archivos", en: "files").get()),
                ago(o, "idle_s")
            ));
        }
    }
    out
}

/// The lines of `jig board` that come from F4 and F5: the trunk's health and the reversions, the
/// changes waiting for a person, and what the resolver has spent.
fn board_extras(r: &Value) -> String {
    let mut out = String::new();
    if r["trunk"].is_object() {
        out.push_str(&crate::render_verify::tail(r));
    }
    let a = &r["approvals"];
    let (pending, approved, blocked) = (n(a, "pending"), n(a, "approved"), n(a, "blocked"));
    if pending + approved + blocked > 0 {
        out.push_str(&tr!(
            es: "Cambios que esperan a una persona: {pending} pendiente{}, {approved} aprobado{} entrando, {blocked} sin poder entrar (`jig approvals`).\n",
            en: "Changes waiting for a person: {pending} pending{}, {approved} approved{} landing, {blocked} unable to land (`jig approvals`).\n",
            if pending == 1 { "" } else { msg!(es: "s", en: "").get() },
            if approved == 1 { "" } else { msg!(es: "s", en: "").get() },
        ));
    }
    for rv in list(r, "reverts") {
        out.push_str(&tr!(
            es: "Revertido @{} en @{} («{}», agente {}).\n",
            en: "Reverted @{} in @{} (“{}”, agent {}).\n",
            n(rv, "tx"),
            n(rv, "revert_tx"),
            s(rv, "motive"),
            s(rv, "agent")
        ));
    }
    out.push_str(&crate::render_verify::repairs_lines(&r["repairs"]));
    let rs = &r["resolver"];
    if rs.is_object() {
        let b = &rs["budget"];
        out.push_str(&tr!(
            es: "Resolutor: {} de {} corridas hoy; {} choque{} ya no se reintentan solos, {} en enfriamiento; {}, {}.\n",
            en: "Resolver: {} of {} runs today; {} clash{} no longer retried on their own, {} cooling down; {}, {}.\n",
            n(b, "runs_today"),
            n(b, "max_runs_per_day"),
            n(b, "clashes_spent"),
            if n(b, "clashes_spent") == 1 { "" } else { msg!(es: "s", en: "es").get() },
            n(b, "clashes_cooling"),
            if rs["network"] == true { msg!(es: "con red", en: "with network").get() } else { msg!(es: "sin red", en: "no network").get() },
            if rs["sandbox"] == false { msg!(es: "sin sandbox", en: "no sandbox").get() } else { msg!(es: "con sandbox", en: "with sandbox").get() },
        ));
    }
    out
}

/// What `jig sync`, `jig status` and `jig test` say when your draft touches what another folder changes.
pub fn overlaps(r: &Value) -> String {
    let entries: usize = list(r, "overlaps").map(|z| list(z, "others").count()).sum();
    if entries > OVERLAPS_IN_FULL && r["detail"] != true {
        return overlaps_summary(r);
    }
    let mut out = String::new();
    for z in list(r, "overlaps") {
        for o in list(z, "others") {
            let same: Vec<&str> = list(o, "same_paths").filter_map(Value::as_str).collect();
            let agent = s(o, "agent");
            let seen = tr!(
                es: "según su última foto, {}",
                en: "as of its last snapshot, {}",
                ago(o, "idle_s"));
            if same.is_empty() {
                out.push_str(&tr!(
                    es: "El agente {agent} también está cambiando la zona {} ({}; {seen}).\n",
                    en: "Agent {agent} is also changing zone {} ({}; {seen}).\n",
                    s(z, "zone"),
                    plural(n(o, "files"), msg!(es: "archivo", en: "file").get(), msg!(es: "archivos", en: "files").get())
                ));
            } else {
                out.push_str(&tr!(
                    es: "El agente {agent} también está cambiando {} (misma ruta; {seen}).\n",
                    en: "Agent {agent} is also changing {} (same path; {seen}).\n",
                    same.join(", ")
                ));
            }
        }
    }
    out
}

/// Up to here the notices are read one by one; past it they bury the rest of the answer.
const OVERLAPS_IN_FULL: usize = 3;

/// One line for many notices: how many agents, the zones most of them are in and the files both
/// sides change.
fn overlaps_summary(r: &Value) -> String {
    let mut agents = BTreeSet::new();
    let mut zones: Vec<(&str, usize)> = Vec::new();
    let mut same = BTreeSet::new();
    for z in list(r, "overlaps") {
        zones.push((s(z, "zone"), list(z, "others").count()));
        for o in list(z, "others") {
            agents.insert(s(o, "agent"));
            same.extend(list(o, "same_paths").filter_map(Value::as_str));
        }
    }
    zones.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let top: Vec<String> = zones
        .iter()
        .take(3)
        .map(|(zone, n)| format!("{zone} {n}"))
        .collect();
    let mut line = tr!(
        es: "{} también están cambiando tus zonas ({}{})",
        en: "{} are also changing your zones ({}{})",
        plural(agents.len() as u64, msg!(es: "agente", en: "agent").get(), msg!(es: "agentes", en: "agents").get()),
        top.join(", "),
        if zones.len() > 3 { ", …" } else { "" },
    );
    if !same.is_empty() {
        let shown: Vec<&str> = same.iter().take(3).copied().collect();
        line.push_str(&tr!(
            es: "; los mismos archivos: {}{}",
            en: "; the same files: {}{}",
            shown.join(", "),
            if same.len() > 3 {
                tr!(
                    es: " y {} más",
                    en: " and {} more",
                    same.len() - 3)
            } else {
                String::new()
            }
        ));
    }
    line.push_str(msg!(es: ". Quién y cuándo: jig status --detail.\n", en: ". Who and when: jig status --detail.\n").get());
    line
}

/// A `land` or `sync` response that held a resolution by the resolver.
pub fn resolved(r: &Value) -> String {
    let res = &r["resolved"];
    if !res.is_object() {
        return String::new();
    }
    let paths: Vec<&str> = list(res, "paths").filter_map(Value::as_str).collect();
    let theirs: Vec<String> = list(res, "theirs")
        .map(|c| match c.get("tx").and_then(Value::as_u64) {
            Some(tx) => tr!(
                es: "@{tx} «{}» (agente {})",
                en: "@{tx} “{}” (agent {})",
                s(c, "motive"), s(c, "agent")),
            None => tr!(
                es: "«{}» (agente {})",
                en: "“{}” (agent {})",
                s(c, "motive"), s(c, "agent")),
        })
        .collect();
    let explanation = match s(res, "explanation") {
        "" => String::new(),
        e => format!(": {e}"),
    };
    let clean = if res["clean_copy"] == true {
        msg!(es: " (el resultado del resolutor se verificó en una copia limpia)", en: " (the resolver's result was verified on a clean copy)").get()
    } else {
        ""
    };
    tr!(
        es: "El choque en {} lo resolvió el resolutor (intento {} de {}){explanation}. Chocaba con {}. Pasaron las pruebas de los dos cambios{clean}.\n",
        en: "The resolver solved the clash in {} (attempt {} of {}){explanation}. It clashed with {}. The tests of both changes passed{clean}.\n",
        paths.join(", "),
        n(res, "attempts"),
        n(res, "max_attempts"),
        theirs.join("; ")
    )
}

fn reason_text(a: &Value) -> String {
    let side = a
        .get("side")
        .and_then(Value::as_str)
        .map(|sd| match sd {
            "mine" => msg!(es: " del lado tuyo", en: " on your side")
                .get()
                .to_string(),
            "theirs" => msg!(es: " del lado del tronco", en: " on the trunk side")
                .get()
                .to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    match s(a, "reason") {
        "markers" => msg!(es: "dejó marcas de choque", en: "left clash marks").get().into(),
        "tests_failed" => tr!(
            es: "fallaron las pruebas{side}",
            en: "the tests{side} failed"),
        "check_failed" => msg!(es: "falló el check", en: "the check failed").get().into(),
        "timeout" => msg!(es: "se pasó del tiempo", en: "timed out").get().into(),
        "command_failed" => msg!(es: "su comando falló", en: "its command failed").get().into(),
        "no_verdict" => msg!(es: "no dejó veredicto", en: "left no verdict").get().into(),
        "contradictory" => msg!(es: "dijo que las intenciones se contradicen", en: "said the intentions contradict each other").get().into(),
        "cannot" => msg!(es: "dijo que no puede", en: "said it cannot").get().into(),
        "no_tests" => msg!(es: "ninguna prueba verifica la resolución", en: "no test verifies the resolution").get().into(),
        "missing_path" => msg!(es: "borró un archivo que los dos cambios conservan", en: "deleted a file that both changes keep").get().into(),
        "not_a_file" => msg!(es: "dejó un enlace simbólico u otra cosa que no es un archivo", en: "left a symbolic link or something else that is not a file").get().into(),
        "mode_changed" => msg!(es: "cambió el bit de ejecución de un archivo", en: "changed the executable bit of a file").get().into(),
        "changed_during_tests" => msg!(es: "los archivos cambiaron mientras corrían las pruebas", en: "the files changed while the tests ran").get().into(),
        "infrastructure" => msg!(es: "no se pudo construir la copia para verificar su resultado", en: "the copy to verify its result could not be built").get().into(),
        other => other.to_string(),
    }
}

/// The part of a `Conflict` report about what the resolver tried (`details.resolver`).
pub fn resolver_failure(details: &Value) -> String {
    let r = &details["resolver"];
    let attempts: Vec<&Value> = list(r, "attempts").collect();
    let b = &r["budget"];
    let spend = tr!(
        es: "Hoy el resolutor corrió {} de {} veces en el proyecto y {} de {} para ti.",
        en: "Today the resolver ran {} of {} times in the project and {} of {} for you.",
        n(b, "runs_today"),
        n(b, "max_runs_per_day"),
        n(b, "agent_runs_today"),
        n(b, "max_runs_per_agent_per_day")
    );
    let brake = match s(r, "gave_up") {
        "already_tried" => tr!(
            es: "El resolutor ya intentó este mismo choque y no pudo; no se vuelve a lanzar solo. Edita los archivos en choque, o repite con `jig land --retry-resolver` (cuenta en el presupuesto). {spend}\n",
            en: "The resolver already tried this same clash and could not; it is not launched again on its own. Edit the clashing files, or repeat with `jig land --retry-resolver` (it counts in the budget). {spend}\n"
        ),
        "cooldown" => tr!(
            es: "El resolutor falló hace poco con este choque; espera {} s antes de volver a intentarlo. {spend}\n",
            en: "The resolver failed recently on this clash; wait {} s before trying again. {spend}\n",
            n(r, "retry_after_s")
        ),
        "budget" => {
            tr!(
                es: "El resolutor no se lanzó: se agotó su presupuesto de corridas. {spend}\n",
                en: "The resolver was not launched: its run budget is used up. {spend}\n")
        }
        _ => String::new(),
    };
    if attempts.is_empty() {
        if !brake.is_empty() {
            return brake;
        }
        return match s(r, "gave_up") {
            "disabled_for_kind" => {
                msg!(es: "El resolutor no se lanzó: este choque no es de contenido de archivos de texto.\n", en: "The resolver was not launched: this clash is not about the content of text files.\n").get()
                    .into()
            }
            "resolvers_busy" => {
                msg!(es: "El resolutor no se lanzó: había demasiados resolutores en marcha.\n", en: "The resolver was not launched: there were too many resolvers running.\n").get().into()
            }
            _ => String::new(),
        };
    }
    if s(r, "gave_up") == "infrastructure" {
        let detail = attempts.last().map_or("", |a| s(a, "detail"));
        return tr!(
            es: "El resolutor corrió, pero su resultado no se pudo verificar; no cuenta como intento fallido. {detail}\nArregla la causa y repite `jig land`.\n",
            en: "The resolver ran, but its result could not be verified; it does not count as a failed attempt. {detail}\nFix the cause and run `jig land` again.\n"
        );
    }
    let steps: Vec<String> = attempts
        .iter()
        .map(|a| {
            let explanation = match s(a, "explanation") {
                "" => String::new(),
                e => tr!(
                    es: " («{e}»)",
                    en: " (“{e}”)"),
            };
            tr!(
                es: "intento {}: {}{explanation}",
                en: "attempt {}: {}{explanation}",
                n(a, "attempt"),
                reason_text(a)
            )
        })
        .collect();
    let mut out = tr!(
        es: "El resolutor lo intentó ({}) y no pudo: {}.\n",
        en: "The resolver tried ({}) and could not: {}.\n",
        plural(attempts.len() as u64, msg!(es: "intento", en: "attempt").get(), msg!(es: "intentos", en: "attempts").get()),
        steps.join("; ")
    );
    out.push_str(&brake);
    for a in &attempts {
        let ignored: Vec<&str> = list(a, "ignored_paths").filter_map(Value::as_str).collect();
        if !ignored.is_empty() {
            out.push_str(&tr!(
                es: "  (en el intento {} escribió fuera de las rutas en choque; se ignoró: {})\n",
                en: "  (in attempt {} it wrote outside the clashing paths; ignored: {})\n",
                n(a, "attempt"),
                ignored.join(", ")
            ));
        }
        let detail = s(a, "detail").trim();
        if !detail.is_empty()
            && matches!(s(a, "reason"), "tests_failed" | "check_failed" | "markers")
        {
            let last: Vec<&str> = detail
                .lines()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            // The note on where it ran opens the detail, which the last lines may not reach.
            let note = detail
                .strip_prefix('(')
                .and_then(|d| d.split_once(") "))
                .filter(|(note, _)| note.contains("copia limpia") || note.contains("clean copy"))
                .map_or(String::new(), |(note, _)| format!(" ({note})"));
            out.push_str(&tr!(
                es: "  intento {}{note}: {}\n",
                en: "  attempt {}{note}: {}\n",
                n(a, "attempt"),
                last.join(" | ")
            ));
        }
    }
    if s(r, "gave_up") == "resolved_then_failed" {
        out.push_str(
            msg!(es: "El resolutor había resuelto el choque; lo que falló fue el resto de la entrada.\n", en: "The resolver had solved the clash; what failed was the rest of the land.\n").get(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spans_read_naturally() {
        assert_eq!(span(12), "12 s");
        assert_eq!(span(300), "5 min");
        assert_eq!(span(7200), "2 h");
        assert_eq!(span(3 * 86_400), "3 d");
    }

    #[test]
    fn the_board_lists_folders_hot_zones_and_recent_changes() {
        let r = json!({
            "project": "jig", "tip": 12,
            "folders": [{"folder": "jig-02", "agent": "f3", "task": "resolutor", "base_tx": 10, "behind": 2,
                         "age_s": 340, "idle_s": 12, "files": 4, "zones": [{"zone": "crates/jig-server", "files": 3}, {"zone": "docs", "files": 1}]}],
            "hot_zones": [{"zone": "crates/jig-server",
                           "folders": [{"folder": "jig-02", "agent": "f3", "files": 3}, {"folder": "jig-03", "agent": "f2b", "files": 2}],
                           "shared_paths": ["crates/jig-server/src/land.rs"]}],
            "recent": [{"zone": "docs", "changes": 3, "last_tx": 11, "last_motive": "contrato", "last_agent": "f3"}],
        });
        let text = board(&r);
        for needle in [
            "Tablero de jig (tronco @12): 1 carpeta ocupada.",
            "jig-02  agente f3  «resolutor»  base @10 (2 atrás)  lleva 4 archivos en crates/jig-server (3), docs (1)",
            "empezó hace 6 min; última foto hace 12 s",
            "crates/jig-server: jig-02 (f3, 3 archivos), jig-03 (f2b, 2 archivos); el mismo archivo: crates/jig-server/src/land.rs",
            "docs  3 cambios, el último @11 «contrato» (agente f3)",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
    }

    #[test]
    fn many_notices_take_one_line_unless_the_detail_is_asked_for() {
        let others: Vec<Value> = (0..40)
            .map(|i| {
                let same = if i == 0 { vec!["docs/B.md"] } else { vec![] };
                json!({"agent": format!("a{i}"), "files": 1, "same_paths": same, "idle_s": 1})
            })
            .collect();
        let mut r = json!({"overlaps": [{"zone": "docs", "mine": 1, "others": others}]});
        let text = overlaps(&r);
        assert_eq!(text.lines().count(), 1, "{text}");
        for needle in ["40 agentes", "docs 40", "docs/B.md", "--detail"] {
            assert!(text.contains(needle), "missing {needle:?} in: {text}");
        }
        r["detail"] = json!(true);
        assert_eq!(overlaps(&r).lines().count(), 40);
    }

    #[test]
    fn notices_name_the_other_agent_and_never_command() {
        let r = json!({"overlaps": [{"zone": "crates/x", "mine": 1, "others": [
            {"agent": "b", "files": 2, "same_paths": ["crates/x/a.rs"], "idle_s": 5},
            {"agent": "c", "files": 1, "same_paths": [], "idle_s": 100}]}]});
        let text = overlaps(&r);
        assert!(text.contains("El agente b también está cambiando crates/x/a.rs (misma ruta; según su última foto, hace 5 s)."), "{text}");
        assert!(text.contains("El agente c también está cambiando la zona crates/x (1 archivo; según su última foto, hace 2 min)."), "{text}");
        assert_eq!(overlaps(&json!({"overlaps": []})), "");
    }

    #[test]
    fn a_failed_resolver_is_reported_with_each_attempt() {
        let d = json!({"resolver": {"attempts": [
            {"attempt": 1, "reason": "markers", "explanation": "listo", "detail": "quedaron marcas de choque en: a.rs"},
            {"attempt": 2, "reason": "tests_failed", "side": "mine", "explanation": "", "detail": "x", "ignored_paths": ["NOTES.md"]}],
            "max_attempts": 2, "gave_up": "attempts_exhausted"}});
        let text = resolver_failure(&d);
        assert!(text.contains("lo intentó (2 intentos) y no pudo: intento 1: dejó marcas de choque («listo»); intento 2: fallaron las pruebas del lado tuyo."), "{text}");
        assert!(text.contains("se ignoró: NOTES.md"), "{text}");
    }

    #[test]
    fn a_resolution_checked_on_a_clean_copy_says_so() {
        let mut r =
            serde_json::json!({"resolved": {"paths": ["a"], "attempts": 1, "max_attempts": 2}});
        assert!(!resolved(&r).contains("copia limpia"));
        r["resolved"]["clean_copy"] = true.into();
        assert!(
            resolved(&r).contains("el resultado del resolutor se verificó en una copia limpia")
        );
    }
}
