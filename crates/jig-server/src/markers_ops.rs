//! Markers inside the project (petition P2): resolving `@name` wherever a change is expected, the
//! operations `markers`, `mark_create`, `mark_move` and `mark_delete`, and the rules of `[markers]`
//! in `jig.toml` that move a marker by themselves (`follow`, `min_age`, `forward_only`).

// lang:begin

use jig_types::{msg, tr};
use std::collections::BTreeMap;
use std::sync::OnceLock;

use jig_types::{ErrorCode, JigError};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::markers::{self, Markers, RESERVED};
use crate::project::Project;
use crate::util::{Args, Result, now_ms};

/// The arguments that may hold a reference to a change, written as `@N`, `@name` or a range of them.
pub const REF_KEYS: [&str; 8] = [
    "tx", "from", "to", "before", "after", "since", "until", "marker",
];

/// Whether `key` of `op` names a change. The `after` of `tree` is an entry name (`@types`).
pub fn is_ref_key(op: &str, key: &str) -> bool {
    !(op == "tree" && key == "after")
}

/// One `[markers.<name>]` table of `jig.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MarkerRule {
    /// Only `moving` exists in the file: a fixed marker is created, never configured.
    pub kind: Option<String>,
    /// The marker (reserved or defined) this one follows.
    pub follow: Option<String>,
    /// How old the followed position must be before this marker takes it: `30m`, `24h`, `7d`.
    pub min_age: Option<String>,
    /// Never move backwards (default true).
    pub forward_only: Option<bool>,
    /// Moving or deleting it by hand needs the `mark_protected` permission.
    pub protected: bool,
}

impl MarkerRule {
    fn forward_only(&self) -> bool {
        self.forward_only.unwrap_or(true)
    }
}

/// The `[markers]` tables, checked as part of `jig.toml`.
pub(crate) fn validate(rules: &BTreeMap<String, MarkerRule>) -> Result<()> {
    let bad = |m: String| {
        JigError::invalid(
            tr!(es: "jig.toml inválido: [markers] {m}", en: "invalid jig.toml: [markers] {m}"),
        )
    };
    for (name, r) in rules {
        if RESERVED.contains(&name.as_str()) || !markers::valid_name(name) {
            return Err(bad(
                tr!(es: "'{name}' no es un nombre de marcador que se pueda configurar (minúsculas, dígitos, '.', '_', '-'; no verde, verde-completo ni punta)", en: "'{name}' is not a marker name that can be configured (lowercase letters, digits, '.', '_', '-'; not verde, verde-completo or punta)"
                ),
            ));
        }
        if let Some(k) = &r.kind
            && k != "moving"
        {
            return Err(bad(
                tr!(es: "[markers.{name}] kind solo puede ser \"moving\": un marcador fijo se crea con jig mark create --fixed", en: "[markers.{name}] kind can only be \"moving\": a fixed marker is created with jig mark create --fixed"
                ),
            ));
        }
        if let Some(f) = &r.follow {
            if f == name {
                return Err(bad(
                    tr!(es: "[markers.{name}] no puede seguirse a sí mismo", en: "[markers.{name}] cannot follow itself"
                    ),
                ));
            }
            if !RESERVED.contains(&f.as_str()) && !markers::valid_name(f) {
                return Err(bad(
                    tr!(es: "[markers.{name}] follow: '{f}' no es un marcador", en: "[markers.{name}] follow: '{f}' is not a marker"
                    ),
                ));
            }
            if f == "punta" && r.min_age.is_some() {
                return Err(bad(
                    tr!(es: "[markers.{name}] min_age no vale con follow = \"punta\" (la punta no guarda historia)", en: "[markers.{name}] min_age does not work with follow = \"punta\" (the tip keeps no history)"
                    ),
                ));
            }
        }
        if let Some(a) = &r.min_age {
            if r.follow.is_none() {
                return Err(bad(
                    tr!(es: "[markers.{name}] min_age necesita follow", en: "[markers.{name}] min_age needs follow"),
                ));
            }
            if markers::parse_age(a).is_none() {
                return Err(bad(
                    tr!(es: "[markers.{name}] min_age '{a}' no es una duración (30s, 90m, 24h, 7d)", en: "[markers.{name}] min_age '{a}' is not a duration (30s, 90m, 24h, 7d)"
                    ),
                ));
            }
        }
        if r.follow.is_none() && r.forward_only.is_some() {
            return Err(bad(
                tr!(es: "[markers.{name}] forward_only necesita follow", en: "[markers.{name}] forward_only needs follow"
                ),
            ));
        }
    }
    // A chain of rules must not loop.
    for start in rules.keys() {
        let mut at = start.as_str();
        for _ in 0..=rules.len() {
            match rules.get(at).and_then(|r| r.follow.as_deref()) {
                Some(next) if next == start => {
                    return Err(bad(
                        tr!(es: "[markers.{start}] se sigue a sí mismo dando vueltas", en: "[markers.{start}] follows itself in a loop"
                        ),
                    ));
                }
                Some(next) => at = next,
                None => break,
            }
        }
    }
    Ok(())
}

/// What the verifier-held marker slots look like per project: the store opened on first use.
#[derive(Debug, Default)]
pub(crate) struct MarkerSlot(OnceLock<Markers>);

impl MarkerSlot {
    pub(crate) fn get(&self, store_dir: &std::path::Path) -> &Markers {
        self.0.get_or_init(|| Markers::open(store_dir))
    }
}

/// What a rule did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RuleMove {
    pub name: String,
    /// Where it was; `None` when the rule created it.
    pub from: Option<u64>,
    pub tx: u64,
    pub by: String,
}

/// Applies the rules of `[markers]` to `markers` as of `now`. `current` says where a marker (reserved
/// or defined) is now; the history of `follow` with `min_age` comes from `markers`. A rule never
/// moves a fixed marker, never recreates a deleted name, never points at a change that was reverted
/// or does not exist yet, and with `forward_only` (the default) never goes back.
pub(crate) fn run_rules(
    markers: &Markers,
    rules: &BTreeMap<String, MarkerRule>,
    now: u64,
    tip: u64,
    reverted: &[u64],
    current: &dyn Fn(&str) -> Option<u64>,
) -> Vec<RuleMove> {
    let mut done = Vec::new();
    // A rule may follow another rule's marker: repeat until nothing changes.
    for _ in 0..=rules.len() {
        let mut changed = false;
        for (name, rule) in rules {
            let Some(follow) = rule.follow.as_deref() else {
                continue;
            };
            let candidate = match rule.min_age.as_deref().and_then(markers::parse_age) {
                None => current(follow),
                Some(age) => {
                    let limit = now.saturating_sub(age);
                    markers
                        .history_of(follow)
                        .into_iter()
                        .rev()
                        .find(|(time_ms, tx)| *time_ms <= limit && !reverted.contains(tx))
                        .map(|(_, tx)| tx)
                }
            };
            let Some(cand) = candidate.filter(|c| (1..=tip).contains(c) && !reverted.contains(c))
            else {
                continue;
            };
            let by = format!("regla:{name}");
            // Stored with the move of the marker: always the same words.
            // lang:end
            let reason = format!(
                "sigue a @{follow}{}",
                rule.min_age
                    .as_deref()
                    .map(|a| format!(" con al menos {a}"))
                    .unwrap_or_default() // lang:begin
            );
            let state = markers.state();
            match state.live.get(name) {
                None if state.deleted.contains(name) => {}
                None => {
                    if markers
                        .create(name, "moving", cand, &by, &reason, now)
                        .is_ok()
                    {
                        done.push(RuleMove {
                            name: name.clone(),
                            from: None,
                            tx: cand,
                            by,
                        });
                        changed = true;
                    }
                }
                Some(m) if m.fixed() || m.tx == cand => {}
                Some(m) if rule.forward_only() && cand < m.tx => {}
                Some(m) => {
                    let from = m.tx;
                    if markers.move_to(name, cand, &by, &reason, now).is_ok() {
                        done.push(RuleMove {
                            name: name.clone(),
                            from: Some(from),
                            tx: cand,
                            by,
                        });
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    done
}

/// Whether a string holds a reference by name (`@produccion`, `@v1.4..@v1.5`).
fn has_named_ref(s: &str) -> bool {
    s.split("..").any(|part| {
        part.trim()
            .strip_prefix('@')
            .is_some_and(markers::looks_like_name)
    })
}

impl Project {
    pub(crate) fn markers(&self) -> &Markers {
        self.ext.markers.get(self.store.dir())
    }

    /// The change `name` (without the `@`) points at. `NotFound` for a name that does not exist or a
    /// reserved one that has no value yet.
    pub(crate) fn resolve_marker(&self, name: &str) -> Result<u64> {
        match name {
            "punta" => Ok(self.store.tip().0),
            "verde" => self.vstate(|s| s.green.as_ref().map(|g| g.tx)).ok_or_else(|| {
                JigError::not_found(
                    msg!(es: "todavía no hay @verde: el servidor aún no probó ningún estado del tronco (jig verify --now --wait lo pide)", en: "there is no @verde yet: the server has not tested any state of the trunk (jig verify --now --wait asks for it)").get(),
                )
            }),
            "verde-completo" => self
                .vstate(|s| s.green_full.as_ref().map(|g| g.tx))
                .ok_or_else(|| {
                    JigError::not_found(
                        msg!(es: "todavía no hay @verde-completo: ninguna prueba completa pasó (jig verify --now --full --wait la pide)", en: "there is no @verde-completo yet: no full test has passed (jig verify --now --full --wait asks for it)").get(),
                    )
                }),
            _ => {
                let state = self.markers().state();
                state
                    .live
                    .get(name)
                    .map(|m| m.tx)
                    .ok_or_else(|| markers::unknown(name, &state))
            }
        }
    }

    /// Replaces every `@name` in the reference arguments of a request by the `@N` it points at.
    /// `Ok(None)` when there is nothing to resolve. The second value says what each name resolved to.
    pub(crate) fn resolve_refs(
        &self,
        op: &str,
        args: &Value,
    ) -> Result<Option<(Value, Map<String, Value>)>> {
        let Some(map) = args.as_object() else {
            return Ok(None);
        };
        let keys: Vec<&str> = REF_KEYS.into_iter().filter(|k| is_ref_key(op, k)).collect();
        if !keys.iter().any(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .is_some_and(has_named_ref)
        }) {
            return Ok(None);
        }
        let mut out = map.clone();
        let mut resolved = Map::new();
        for key in keys {
            let Some(text) = map.get(key).and_then(Value::as_str) else {
                continue;
            };
            if !has_named_ref(text) {
                continue;
            }
            let mut parts: Vec<String> = Vec::new();
            for part in text.split("..") {
                let p = part.trim();
                match p.strip_prefix('@').filter(|n| markers::looks_like_name(n)) {
                    Some(name) => {
                        let tx = self.resolve_marker(name)?;
                        resolved.insert(format!("@{name}"), json!(tx));
                        parts.push(format!("@{tx}"));
                    }
                    None => parts.push(part.to_string()),
                }
            }
            let joined = parts.join("..");
            // `from`, `to`, `before` and `after` of `log` are numbers; the others read `@N`.
            let value =
                if matches!(key, "from" | "to" | "before" | "after") && !joined.contains("..") {
                    json!(joined.trim_start_matches('@').parse::<u64>().unwrap_or(0))
                } else {
                    json!(joined)
                };
            out.insert(key.to_string(), value);
        }
        Ok(Some((Value::Object(out), resolved)))
    }

    /// Adds `markers: [{name, kind}]` to each record of a `log` answer, and to a `show` answer.
    pub(crate) fn annotate_markers(&self, result: &mut Value) {
        let state = self.markers().state();
        let (green, full) = (
            self.resolve_marker("verde").ok(),
            self.resolve_marker("verde-completo").ok(),
        );
        let at = |tx: u64| -> Vec<Value> {
            let mut v = Vec::new();
            if green == Some(tx) {
                v.push(json!({"name": "verde", "kind": "reserved"}));
            }
            if full == Some(tx) {
                v.push(json!({"name": "verde-completo", "kind": "reserved"}));
            }
            for m in state.live.values().filter(|m| m.tx == tx) {
                v.push(json!({"name": m.name, "kind": m.kind}));
            }
            v
        };
        if let Some(records) = result.get_mut("records").and_then(Value::as_array_mut) {
            for r in records {
                if let Some(tx) = r["tx"].as_u64() {
                    r["markers"] = Value::Array(at(tx));
                }
            }
        } else if let Some(tx) = result["tx"].as_u64() {
            result["markers"] = Value::Array(at(tx));
        }
    }

    fn marker_json(
        &self,
        m: &markers::Marker,
        rule: Option<&MarkerRule>,
        with_history: bool,
    ) -> Value {
        let reverted_by = self
            .revert_list()
            .ok()
            .and_then(|l| l.iter().find(|(_, of)| *of == m.tx).map(|(rev, _)| *rev));
        let mut v = json!({
            "name": m.name,
            "kind": m.kind,
            "tx": m.tx,
            "created_by": m.created_by,
            "created_ms": m.created_ms,
            "reason": m.reason,
            "protected": rule.is_some_and(|r| r.protected),
            "rule": rule.and_then(|r| r.follow.as_ref().map(|f| json!({
                "follow": f,
                "min_age": r.min_age,
                "forward_only": r.forward_only(),
            }))),
            "reverted_by": reverted_by,
        });
        if let Some(by) = reverted_by {
            v["warning"] = json!(
                tr!(es: "apunta a un cambio revertido por @{by}: no se mueve solo; muévelo con jig mark move {} @N \"motivo\"", en: "points to a change reverted by @{by}: it does not move by itself; move it with jig mark move {} @N \"reason\"",
                    m.name
                )
            );
        }
        if with_history {
            v["history"] = json!(m.history);
        }
        v
    }

    /// `markers(project, name?)`: every marker, or one with its history.
    pub(crate) fn markers_op(&self, name: Option<&str>) -> Result<Value> {
        self.markers_tick();
        let state = self.markers().state();
        let cfg = self.cfg_cached().ok();
        let rule = |n: &str| cfg.as_ref().and_then(|c| c.markers.get(n).cloned());
        let reserved: Vec<Value> = ["verde", "verde-completo", "punta"]
            .iter()
            .map(|n| json!({"name": n, "tx": self.resolve_marker(n).ok()}))
            .collect();
        if let Some(name) = name {
            let name = name.trim_start_matches('@');
            if RESERVED.contains(&name) {
                let history: Vec<Value> = self
                    .markers()
                    .history_of(name)
                    .into_iter()
                    .map(|(time_ms, tx)| json!({"time_ms": time_ms, "tx": tx}))
                    .collect();
                return Ok(json!({
                    "project": self.name,
                    "marker": {"name": name, "kind": "reserved", "tx": self.resolve_marker(name).ok(), "history": history},
                }));
            }
            let m = state
                .live
                .get(name)
                .ok_or_else(|| markers::unknown(name, &state))?;
            return Ok(json!({
                "project": self.name,
                "marker": self.marker_json(m, rule(name).as_ref(), true),
            }));
        }
        let list: Vec<Value> = state
            .live
            .values()
            .map(|m| self.marker_json(m, rule(&m.name).as_ref(), false))
            .collect();
        Ok(json!({
            "project": self.name,
            "tip": self.store.tip().0,
            "reserved": reserved,
            "markers": list,
            "deleted": state.deleted,
        }))
    }

    fn check_exists(&self, tx: u64) -> Result<()> {
        let tip = self.store.tip().0;
        if tx == 0 || tx > tip {
            return Err(JigError::new(
                ErrorCode::NotFound,
                tr!(es: "@{tx} no existe en el tronco (la punta es @{tip}): un marcador solo apunta a un cambio que existe", en: "@{tx} does not exist on the trunk (the tip is @{tip}): a marker only points to a change that exists"
                ),
            ));
        }
        Ok(())
    }

    fn mark_by(args: &Args<'_>) -> Result<String> {
        Ok(args
            .opt_str("agent")?
            .or(args.opt_str("by")?)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| JigError::invalid(msg!(es: "falta quién crea o mueve el marcador ('agent')", en: "missing who creates or moves the marker ('agent')").get()))?
            .to_string())
    }

    fn mark_reason(args: &Args<'_>) -> Result<String> {
        let reason = args.str("reason")?.trim();
        if reason.is_empty() {
            return Err(JigError::invalid(msg!(es: "el motivo es obligatorio: di por qué", en: "the reason is required: say why").get()));
        }
        Ok(reason.to_string())
    }

    /// Whether the request carries the permission to move or delete a protected marker. A network
    /// request gets this argument from its token's scopes; on the local socket the caller is trusted
    /// and says it (`jig mark ... --allow-protected`).
    fn permit_protected(args: &Args<'_>) -> bool {
        args.flag("permit_protected")
    }

    fn protected_gate(&self, name: &str, args: &Args<'_>, what: &str) -> Result<()> {
        let protected = self
            .cfg_cached()
            .ok()
            .is_some_and(|c| c.markers.get(name).is_some_and(|r| r.protected));
        if protected && !Self::permit_protected(args) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "@{name} está protegido ([markers.{name}] protected = true): {what} exige el permiso mark_protected (alcance project:{}:mark_protected, o admin). Por el socket local, --allow-protected lo declara quien ya lo tiene", en: "@{name} is protected ([markers.{name}] protected = true): {what} requires the mark_protected permission (scope project:{}:mark_protected, or admin). Over the local socket, --allow-protected is how someone who already has it declares it",
                    self.name
                ),
            )
            .with_details(json!({"reason": "protected", "needed": "mark_protected"})));
        }
        Ok(())
    }

    /// `mark_create(project, name, tx, kind, reason)`.
    pub(crate) fn mark_create_op(&self, args: &Args<'_>) -> Result<Value> {
        self.ensure_open()?;
        let name = args.str("name")?.trim_start_matches('@');
        let tx = args.u64("tx").or_else(|_| {
            crate::server::tx_arg(args)?.ok_or_else(|| JigError::invalid("falta 'tx'"))
        })?;
        self.check_exists(tx)?;
        let kind = args.str("kind")?;
        let reason = Self::mark_reason(args)?;
        let by = Self::mark_by(args)?;
        let m = self
            .markers()
            .create(name, kind, tx, &by, &reason, now_ms())?;
        self.emit(
            "marker_created",
            json!({"name": name, "kind": kind, "tx": tx, "by": by}),
        );
        self.markers_tick();
        Ok(json!({"project": self.name, "marker": self.marker_json(&m, None, true)}))
    }

    /// `mark_move(project, name, tx, reason)`.
    pub(crate) fn mark_move_op(&self, args: &Args<'_>) -> Result<Value> {
        self.ensure_open()?;
        let name = args.str("name")?.trim_start_matches('@');
        let tx = args.u64("tx").or_else(|_| {
            crate::server::tx_arg(args)?.ok_or_else(|| JigError::invalid("falta 'tx'"))
        })?;
        self.check_exists(tx)?;
        let reason = Self::mark_reason(args)?;
        let by = Self::mark_by(args)?;
        if !RESERVED.contains(&name) {
            self.protected_gate(
                name,
                args,
                msg!(es: "moverlo a mano", en: "moving it by hand").get(),
            )?;
        }
        let before = self.markers().state().live.get(name).map(|m| m.tx);
        let m = self.markers().move_to(name, tx, &by, &reason, now_ms())?;
        if before != Some(m.tx) {
            self.emit(
                "marker_moved",
                json!({"name": name, "from": before, "tx": m.tx, "by": by}),
            );
        }
        Ok(json!({"project": self.name, "marker": self.marker_json(&m, None, true)}))
    }

    /// `mark_delete(project, name, reason)`.
    pub(crate) fn mark_delete_op(&self, args: &Args<'_>) -> Result<Value> {
        self.ensure_open()?;
        let name = args.str("name")?.trim_start_matches('@');
        let reason = Self::mark_reason(args)?;
        let by = Self::mark_by(args)?;
        if !RESERVED.contains(&name) {
            self.protected_gate(name, args, msg!(es: "borrarlo", en: "deleting it").get())?;
        }
        let m = self.markers().delete(name, &by, &reason, now_ms())?;
        self.emit(
            "marker_deleted",
            json!({"name": name, "tx": m.tx, "by": by}),
        );
        Ok(
            json!({"project": self.name, "deleted": name, "tx": m.tx, "note": msg!(es: "la historia queda y el nombre no se reutiliza", en: "the history stays and the name is not reused").get()}),
        )
    }

    /// Notes where `@verde` and `@verde-completo` are, for the rules with `min_age`, and runs the rules.
    pub(crate) fn note_green_moved(&self) {
        let now = now_ms();
        let (green, full) = self.vstate(|s| (s.green.clone(), s.green_full.clone()));
        if let Some(g) = green {
            self.markers()
                .record_green("verde", g.tx, g.time_ms.min(now));
        }
        if let Some(g) = full {
            self.markers()
                .record_green("verde-completo", g.tx, g.time_ms.min(now));
        }
        self.markers_tick();
    }

    /// Runs the `[markers]` rules at the current time.
    pub(crate) fn markers_tick(&self) -> usize {
        self.markers_tick_at(now_ms())
    }

    /// Runs the `[markers]` rules as of `now`; returns how many markers moved or were created.
    pub(crate) fn markers_tick_at(&self, now: u64) -> usize {
        let Ok(cfg) = self.cfg_cached() else {
            return 0;
        };
        if cfg.markers.is_empty() {
            return 0;
        }
        let reverted: Vec<u64> = self
            .revert_list()
            .map(|l| l.into_iter().map(|(_, of)| of).collect())
            .unwrap_or_default();
        let current = |name: &str| -> Option<u64> {
            if RESERVED.contains(&name) {
                self.resolve_marker(name).ok()
            } else {
                self.markers().state().live.get(name).map(|m| m.tx)
            }
        };
        let moves = run_rules(
            self.markers(),
            &cfg.markers,
            now,
            self.store.tip().0,
            &reverted,
            &current,
        );
        for m in &moves {
            match m.from {
                None => self.emit(
                    "marker_created",
                    json!({"name": m.name, "kind": "moving", "tx": m.tx, "by": m.by}),
                ),
                Some(from) => self.emit(
                    "marker_moved",
                    json!({"name": m.name, "from": from, "tx": m.tx, "by": m.by}),
                ),
            }
        }
        moves.len()
    }
}
// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(toml_text: &str) -> BTreeMap<String, MarkerRule> {
        #[derive(Deserialize)]
        struct T {
            markers: BTreeMap<String, MarkerRule>,
        }
        toml::from_str::<T>(toml_text).unwrap().markers
    }

    #[test]
    fn rules_parse_and_validate() {
        let ok = rules(
            r#"
[markers.staging]
kind = "moving"
follow = "verde-completo"

[markers.produccion]
follow = "verde-completo"
min_age = "24h"
forward_only = true
protected = true
"#,
        );
        validate(&ok).unwrap();
        assert!(ok["produccion"].protected && ok["produccion"].forward_only());
        assert!(
            !rules("[markers.a]\nfollow = \"verde\"\nforward_only = false\n")["a"].forward_only()
        );
        for bad in [
            "[markers.verde]\nfollow = \"punta\"\n",
            "[markers.A]\nfollow = \"verde\"\n",
            "[markers.a]\nkind = \"fixed\"\n",
            "[markers.a]\nmin_age = \"1h\"\n",
            "[markers.a]\nfollow = \"verde\"\nmin_age = \"1 hora\"\n",
            "[markers.a]\nfollow = \"a\"\n",
            "[markers.a]\nfollow = \"b\"\n[markers.b]\nfollow = \"a\"\n",
            "[markers.a]\nfollow = \"punta\"\nmin_age = \"1h\"\n",
            "[markers.a]\nforward_only = true\n",
        ] {
            assert!(validate(&rules(bad)).is_err(), "{bad}");
        }
        assert!(
            toml::from_str::<BTreeMap<String, BTreeMap<String, MarkerRule>>>(
                "[markers.a]\nfollows = \"verde\"\n"
            )
            .is_err()
        );
    }

    /// `produccion` follows `verde-completo` with `min_age = "24h"`: with a simulated clock it takes
    /// only the last full green that is old enough, and never goes back.
    #[test]
    fn a_rule_with_min_age_takes_the_last_old_enough_green_and_never_goes_back() {
        const H: u64 = 3_600_000;
        let dir = tempfile::tempdir().unwrap();
        let m = Markers::open(dir.path());
        let r = rules(
            "[markers.produccion]\nfollow = \"verde-completo\"\nmin_age = \"24h\"\n[markers.staging]\nfollow = \"verde-completo\"\n",
        );
        validate(&r).unwrap();
        // Full greens: @10 at t=1h, @20 at t=30h, @30 at t=50h.
        m.record_green("verde-completo", 10, H);
        m.record_green("verde-completo", 20, 30 * H);
        m.record_green("verde-completo", 30, 50 * H);
        let at = |m: &Markers, now: u64, green: u64| {
            let cur = |n: &str| match n {
                "verde-completo" => Some(green),
                other => m.state().live.get(other).map(|x| x.tx),
            };
            run_rules(m, &r, now, 100, &[], &cur)
        };
        let tx = |m: &Markers, n: &str| m.state().live.get(n).map(|x| x.tx);
        // At 10h nothing is 24 h old yet: produccion does not exist; staging follows the green at once.
        at(&m, 10 * H, 10);
        assert_eq!(tx(&m, "produccion"), None);
        assert_eq!(tx(&m, "staging"), Some(10));
        // At 25h @10 is old enough.
        let moved = at(&m, 25 * H, 10);
        assert_eq!(tx(&m, "produccion"), Some(10), "{moved:?}");
        assert_eq!(moved[0].by, "regla:produccion");
        // At 40h @20 (30h) is not 24 h old yet: produccion stays.
        at(&m, 40 * H, 30);
        assert_eq!(tx(&m, "produccion"), Some(10));
        // At 55h @20 is old enough (25 h), @30 is not (5 h).
        at(&m, 55 * H, 30);
        assert_eq!(tx(&m, "produccion"), Some(20));
        // Never backwards: pointing produccion at @25 by hand and re-running keeps @25 (the candidate @20 is older).
        m.move_to("produccion", 25, "ana", "a mano", 55 * H)
            .unwrap();
        at(&m, 56 * H, 30);
        assert_eq!(tx(&m, "produccion"), Some(25));
        // At 80h @30 is old enough: it moves forward.
        at(&m, 80 * H, 30);
        assert_eq!(tx(&m, "produccion"), Some(30));
        let hist = &m.state().live["produccion"].history;
        assert!(hist.iter().filter(|l| l.by == "regla:produccion").count() >= 3);
        // A change that was reverted is never a target; a fixed marker never moves; a deleted name is not recreated.
        m.record_green("verde-completo", 40, 100 * H);
        let cur = |n: &str| {
            if n == "verde-completo" {
                Some(40)
            } else {
                None
            }
        };
        run_rules(&m, &r, 200 * H, 100, &[40], &cur);
        assert_eq!(tx(&m, "produccion"), Some(30), "@40 está revertido");
        m.delete("staging", "ana", "fuera", 1).unwrap();
        run_rules(&m, &r, 200 * H, 100, &[], &cur);
        assert_eq!(tx(&m, "staging"), None, "un nombre borrado no vuelve");
    }

    #[test]
    fn a_rule_without_forward_only_may_go_back() {
        let dir = tempfile::tempdir().unwrap();
        let m = Markers::open(dir.path());
        let r = rules("[markers.s]\nfollow = \"verde\"\nforward_only = false\n");
        let green = std::cell::Cell::new(9);
        let cur = |n: &str| (n == "verde").then(|| green.get());
        run_rules(&m, &r, 1, 100, &[], &cur);
        assert_eq!(m.state().live["s"].tx, 9);
        green.set(4);
        run_rules(&m, &r, 2, 100, &[], &cur);
        assert_eq!(m.state().live["s"].tx, 4);
        // The default never goes back.
        let r = rules("[markers.t]\nfollow = \"verde\"\n");
        green.set(9);
        run_rules(&m, &r, 3, 100, &[], &cur);
        green.set(4);
        run_rules(&m, &r, 4, 100, &[], &cur);
        assert_eq!(m.state().live["t"].tx, 9);
    }

    #[test]
    fn named_references_are_told_from_numbers() {
        for yes in ["@v1.4", "@produccion..@verde", "@v1.4..", "@5..@verde"] {
            assert!(has_named_ref(yes), "{yes}");
        }
        for no in ["@5", "5", "@tip", "tip", "@5..@6", "@5..", ""] {
            assert!(!has_named_ref(no), "{no}");
        }
    }
}
