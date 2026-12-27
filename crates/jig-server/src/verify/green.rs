//! What a green means (D114): the rules in force for a verification, and how each green is told apart so
//! that nobody takes "compiled" or "only what was touched" for "everything passed".

use jig_types::tr;
use jig_types::{ErrorCode, JigError, TxId, TxKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::settings::{Commands, Raised, Rules};
use super::state::{self, Acceptance, Blocked, clip};
use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::project::Project;
use crate::util::{Result, lock, now_ms};

/// Something a verification did not run, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotRun {
    pub what: String,
    pub why: String,
}

impl NotRun {
    pub fn new(what: impl Into<String>, why: impl Into<String>) -> NotRun {
        NotRun {
            what: what.into(),
            why: why.into(),
        }
    }
}

/// What a round ran under and left out; it goes into the green it records.
#[derive(Debug, Clone, Default)]
pub(crate) struct RoundInfo {
    /// The rules the round was verified under.
    pub rules: Rules,
    /// The rules the tip's `jig.toml` asks for. Once a green satisfies `rules`, what they do not loosen
    /// is in force (see [`Rules::adopt`]).
    pub asked: Rules,
    pub not_run: Vec<NotRun>,
    /// The packages `affected` picked.
    pub selected: Vec<String>,
    /// Why `[verify] full_every` does nothing here, when it is written and ignored.
    pub ignored_full_every: Option<String>,
    /// The round repeats the proof of a green that ran no test.
    pub untested: bool,
}

impl RoundInfo {
    /// What the green records as not run: the round's own list and the periodic full runs, when
    /// `full_every` is written but ignored.
    pub fn all_not_run(&self) -> Vec<NotRun> {
        let mut list = self.not_run.clone();
        if let Some(why) = &self.ignored_full_every {
            let note = NotRun::new("los completos periódicos", why.clone());
            list.retain(|n| n.what != note.what);
            list.push(note);
        }
        list
    }

    /// Whether the round ran under rules stricter than the ones the tip asks for.
    pub fn previous_rules(&self) -> bool {
        self.rules != self.asked
    }
}

/// The one line that says what a green proves.
pub(crate) fn kind_text(scope: &str, info: &RoundInfo) -> String {
    let mut text = match scope {
        "full" => "verde completo (batería entera)".to_string(),
        "receipt" => "verde completo por comprobante (no corrió ahora)".to_string(),
        "affected" if info.selected.is_empty() => "verde por lo tocado".to_string(),
        "affected" if info.selected.len() == 1 => "verde por lo tocado: 1 paquete".to_string(),
        "affected" => format!("verde por lo tocado: {} paquetes", info.selected.len()),
        "check" => "verde por compilar (no corrió ninguna prueba)".to_string(),
        "unchanged" => "verde sin nada nuevo que probar".to_string(),
        other => format!("verde ({other})"),
    };
    let skipped: Vec<&str> = info
        .not_run
        .iter()
        .filter_map(|n| n.what.strip_prefix("grupo "))
        .collect();
    if !skipped.is_empty() {
        text.push_str(&format!("; saltado: {}", skipped.join(", ")));
    }
    if info.previous_rules() {
        text.push_str(" [verificado con las reglas anteriores al cambio de jig.toml]");
    }
    text
}

// lang:begin
/// The command only a person can run to stop the rules from before `@tx` applying.
pub(crate) fn accept_command(tx: u64) -> String {
    tr!(es: "jig verify --accept-rules @{tx} --reason \"motivo\"", en: "jig verify --accept-rules @{tx} --reason \"reason\"")
}
// lang:end

/// What [`InForce`] comes from: the tip and what the verifier remembers.
#[derive(Debug)]
pub(crate) struct Asked {
    tip: u64,
    rules: Option<Rules>,
    raised: Raised,
    rules_tx: Option<u64>,
    rules_change: Option<u64>,
    green: Option<u64>,
}

impl Asked {
    /// Whether `next` asks the same at this tip or a later one.
    fn continues_to(&self, next: &Self) -> bool {
        self.tip <= next.tip
            && self.rules == next.rules
            && self.raised == next.raised
            && self.rules_tx == next.rules_tx
            && self.rules_change == next.rules_change
            && self.green == next.green
    }
}

/// The rules that apply before the tip, as they are remembered.
#[derive(Debug, Clone)]
pub(crate) struct InForce {
    pub base: Rules,
    pub raised: Raised,
    /// The last change that touched `jig.toml` since `base` was recorded.
    pub changed: Option<u64>,
}

/// One command of [`Commands`].
type Pick = fn(&Commands) -> &Option<String>;

/// How long an unverified acceptance stays in `health` and the trunk notices.
const SHOWN_FOR_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// What `new` no longer asks of `old`, one line each.
pub(crate) fn waived(old: &Rules, new: &Rules) -> Vec<String> {
    let mut list = Vec::new();
    if old.mode > new.mode {
        list.push(tr!(es: "el verificador (enabled/mode): correría menos o nada", en: "the verifier (enabled/mode): it would run less or nothing"));
    }
    if old.auto_revert > new.auto_revert {
        list.push("auto_revert = true".to_string());
    }
    if let (Some(a), b) = (old.timeout_s, new.timeout_s)
        && b.is_some_and(|b| b < a)
    {
        list.push(format!("timeout_s = {a}"));
    }
    for (name, was, now) in [
        ("full_every", old.full_every, new.full_every),
        ("flaky_threshold", old.flaky_threshold, new.flaky_threshold),
    ] {
        if let (Some(a), Some(b)) = (was, now)
            && b > a
        {
            list.push(format!("{name} = {a}"));
        }
    }
    if old.green > new.green {
        list.push(tr!(
            es: "green = \"{}\" (ahora \"{}\")",
            en: "green = \"{}\" (now \"{}\")",
            old.green.name(),
            new.green.name()
        ));
    }
    if let (Some(a), Some(b)) = (&old.commands, &new.commands) {
        let pairs: [(&str, Pick); 5] = [
            ("la batería", |c| &c.battery),
            ("check", |c| &c.check),
            ("affected", |c| &c.affected),
            ("run_affected", |c| &c.run_affected),
            ("run_touched", |c| &c.run_touched),
        ];
        for (name, of) in pairs {
            if of(a) != of(b) {
                let unset = tr!(es: "sin poner", en: "not set");
                let was = of(a).as_deref().unwrap_or(&unset);
                let name = if name == "la batería" {
                    tr!(es: "la batería", en: "the test suite")
                } else {
                    name.to_string()
                };
                list.push(format!("{name}: {}", clip(was, 200)));
            }
        }
    }
    for g in &old.groups {
        if !new
            .groups
            .iter()
            .any(|n| n.name == g.name && n.command == g.command)
        {
            list.push(tr!(es: "grupo {}: {}", en: "group {}: {}", g.name, clip(&g.command, 200)));
        } else if !new.groups.iter().any(|n| {
            n.name == g.name
                && n.command == g.command
                && (n.unless_changed.is_none() || n.unless_changed == g.unless_changed)
        }) {
            list.push(tr!(
                es: "grupo {}: se podría saltar (unless_changed)",
                en: "group {}: it could be skipped (unless_changed)",
                g.name
            ));
        }
    }
    list
}

impl Project {
    pub(crate) fn config_at(&self, tx: u64) -> Option<ProjectConfig> {
        // `@0` has no record: it is the empty tree.
        if tx == 0 {
            return Some(ProjectConfig::default());
        }
        let manifest = self.store.record_head(TxId(tx)).ok()?.manifest;
        ProjectConfig::from_stored(&self.store, &manifest).ok()
    }

    /// What the verifier remembers, or else the rules of the tree of the last green, with what every
    /// later `jig.toml` asked beyond them.
    pub(crate) fn in_force(&self) -> Option<InForce> {
        let (remembered, mut raised, seen, mut changed, green) = self.vstate(|s| {
            let last = s.green_full.as_ref().or(s.green.as_ref());
            (
                s.rules.clone(),
                s.raised.clone(),
                s.rules_tx,
                s.rules_change,
                last.map(|g| g.tx),
            )
        });
        let tip = self.store.tip().0;
        let asked = Asked {
            tip,
            rules: remembered.clone(),
            raised: raised.clone(),
            rules_tx: seen,
            rules_change: changed,
            green,
        };
        // Held to the end: whoever asks meanwhile for the same tip waits for this answer.
        let mut last = lock(&self.ext.verify.in_force);
        // The answer for an earlier tip, when nothing else changed: only what entered since is read.
        let known = match last.as_ref() {
            Some((from, answer)) if from.continues_to(&asked) => {
                if from.tip == tip {
                    return Some(answer.clone());
                }
                Some((from.tip, answer.clone()))
            }
            _ => None,
        };
        let mut read_to = 0;
        let mut base = match (known, remembered) {
            (Some((upto, answer)), _) => {
                read_to = upto;
                raised = answer.raised;
                changed = answer.changed;
                answer.base
            }
            (None, Some(rules)) => rules,
            (None, None) => self.config_at(green?)?.rules(),
        };
        // What could not be read is asked again next time.
        let mut whole = true;
        if let Some(from) = seen.or(green).filter(|from| *from < tip) {
            let records = self.store.records(from.max(read_to) + 1..=tip);
            whole = records.is_ok();
            for record in records.unwrap_or_default() {
                // What a change the verifier reverted raised goes with it. A take-back by anybody's
                // own edit, reverting included, is still a weakening.
                if let TxKind::Revert { of } = record.kind
                    && record.by_verifier
                    && let (Some(before), Some(after)) =
                        (self.config_at(of.0.saturating_sub(1)), self.config_at(of.0))
                {
                    let (before, after) = (before.rules(), after.rules());
                    base.take_back(&before, &after);
                    raised.take_back(&before, &after);
                }
                if !record
                    .changes
                    .iter()
                    .any(|c| c.path.as_str() == CONFIG_FILE)
                {
                    continue;
                }
                if let Some(cfg) = self.config_at(record.id.0) {
                    raised.note(&base, &cfg.rules());
                    changed = Some(record.id.0);
                } else {
                    whole = false;
                }
            }
        }
        let answer = InForce {
            base,
            raised,
            changed,
        };
        if whole {
            *last = Some((asked, answer.clone()));
        }
        Some(answer)
    }

    /// The rules in force before the tip. A change to `jig.toml` is never verified under weaker rules
    /// of its own.
    pub(crate) fn rules_in_force(&self) -> Option<Rules> {
        self.in_force().map(|f| f.raised.on(&f.base))
    }

    /// Writes down what is in force before the round of `tip` runs anything, so that a first round that
    /// fails still counts, and a later change cannot take a stricter rule back unnoticed.
    pub(crate) fn note_rules(&self, cfg: &ProjectConfig, tip: u64) -> Result<()> {
        // Commands nobody at this machine approved are never remembered to be run later.
        if self.ext.hooks.upstream.require_trust(self, cfg).is_err() {
            return Ok(());
        }
        let found = self.in_force();
        let asked = cfg.rules();
        self.update_state(|s| {
            match found {
                Some(f) => {
                    s.rules = Some(f.base);
                    s.raised = f.raised;
                    s.rules_change = f.changed;
                }
                None => s.rules = Some(asked),
            }
            s.rules_tx = Some(tip);
        })
    }

    /// Says why `tip` can have no green; once, however often it is asked.
    pub(crate) fn block(&self, tip: u64, why: String) -> Result<()> {
        let blocked = Blocked { tip, why };
        if self.vstate(|s| s.blocked.as_ref() == Some(&blocked)) {
            return Ok(());
        }
        let why = blocked.why.clone();
        self.update_state(|s| s.blocked = Some(blocked))?;
        self.vevent(json!({"phase": "blocked", "tip": tip, "why": why}));
        Ok(())
    }

    // lang:begin
    /// The rules of `@tx` and what of the ones in force they would stop asking.
    fn waiving(&self, tx: u64) -> Result<(Rules, Vec<String>)> {
        let touches = tx > 0
            && tx <= self.store.tip().0
            && self
                .store
                .record(TxId(tx))?
                .changes
                .iter()
                .any(|c| c.path.as_str() == CONFIG_FILE);
        let new = self.config_at(tx).filter(|_| touches).map(|c| c.rules());
        let Some(new) = new else {
            return Err(JigError::invalid(
                tr!(es: "@{tx} no es un cambio de jig.toml: da el @N del cambio de reglas que aceptas", en: "@{tx} is not a change to jig.toml: give the @N of the rules change you accept"),
            ));
        };
        let old = self.rules_in_force();
        let waived = old.map(|old| waived(&old, &new)).unwrap_or_default();
        if waived.is_empty() {
            return Err(JigError::invalid(
                tr!(es: "nada que aceptar en @{tx}: no quita ni cambia ninguna regla en vigor", en: "nothing to accept in @{tx}: it does not remove or change any rule in force"),
            ));
        }
        Ok((new, waived))
    }

    /// The `(group, pattern)` of the tip's `jig.toml` whose `unless_changed` pattern names no file.
    /// The tree is only built when there is a pattern to look for, and once for each manifest.
    fn unmatched_patterns(&self) -> Vec<(String, String)> {
        let tip = self.store.tip();
        if tip.0 == 0 {
            return Vec::new();
        }
        let Ok(head) = self.store.record_head(tip) else {
            return Vec::new();
        };
        if let Some((of, kept)) = lock(&self.ext.verify.unmatched).as_ref()
            && *of == head.manifest
        {
            return kept.clone();
        }
        let Ok(cfg) = ProjectConfig::from_stored(&self.store, &head.manifest) else {
            return Vec::new();
        };
        let patterns: Vec<(&String, &String)> = cfg
            .verify
            .group
            .iter()
            .flat_map(|g| {
                let patterns = g.unless_changed.iter().flatten();
                patterns.map(move |p| (&g.name, p))
            })
            .collect();
        let mut unmatched = Vec::new();
        if !patterns.is_empty() {
            // What could not be read is asked again next time.
            let Ok(manifest) = self.store.manifest_at(tip) else {
                return Vec::new();
            };
            for (group, pattern) in patterns {
                let globs = super::runner::group_globs(std::slice::from_ref(pattern));
                if !manifest
                    .entries
                    .iter()
                    .any(|(p, _)| super::runner::under(&globs, p.as_str()))
                {
                    unmatched.push((group.clone(), pattern.clone()));
                }
            }
        }
        *lock(&self.ext.verify.unmatched) = Some((head.manifest, unmatched.clone()));
        unmatched
    }

    /// What the green in force left out, and the `unless_changed` patterns that name no file.
    pub(crate) fn green_gaps(&self) -> Vec<(String, String)> {
        let mut gaps: Vec<(String, String)> = self.vstate(|s| {
            let left = s.green.iter().flat_map(|g| g.not_run.iter());
            left.filter(|n| n.what.starts_with("grupo "))
                .map(|n| {
                    let group = n.what.strip_prefix("grupo ").unwrap_or(&n.what);
                    (
                        tr!(es: "el último verde no corrió el {}", en: "the last green did not run group {}", if jig_types::lang::current() == jig_types::lang::Lang::Es { n.what.as_str() } else { group }),
                        n.why.clone(),
                    )
                })
                .collect()
        });
        for (group, pattern) in self.unmatched_patterns() {
            gaps.push((
                format!("[[verify.group]] {group}"),
                tr!(es: "el patrón {pattern} no coincide con ningún archivo", en: "the pattern {pattern} matches no file"),
            ));
        }
        gaps
    }
    // lang:end

    /// What a person is shown before saying yes.
    pub(crate) fn accept_preview(&self, tx: u64) -> Result<Value> {
        let (_, waived) = self.waiving(tx)?;
        Ok(json!({"tx": tx, "waived": waived}))
    }

    // lang:begin
    /// A person accepts that `@tx`'s rules replace the ones in force (`jig verify --accept-rules`).
    pub(crate) fn accept_rules(
        &self,
        tx: u64,
        agent: Option<&str>,
        person: Option<&str>,
        reason: &str,
    ) -> Result<Value> {
        // A server that only hosts is reached by many: nothing but a verified person will do there.
        // Elsewhere, without one, this is a guard against mistakes and not a boundary.
        if person.is_none() && (agent.is_some() || self.ext.policy.rules_need_person) {
            return Err(JigError::new(
                ErrorCode::Forbidden,
                tr!(es: "aceptar reglas de verde lo decide una persona, nunca un agente: pídeselo", en: "a person decides to accept green rules, never an agent: ask them"),
            )
            .with_details(json!({"reason": "human_required"})));
        }
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(JigError::invalid(
                tr!(es: "falta el motivo: jig verify --accept-rules @N --reason \"motivo\"", en: "the reason is missing: jig verify --accept-rules @N --reason \"reason\""),
            )
            .with_next(tr!(es: "jig verify --accept-rules @N --reason \"motivo\"", en: "jig verify --accept-rules @N --reason \"reason\"")));
        }
        let (new, shown) = self.waiving(tx)?;
        // What is stored does not depend on who asked.
        let waived = {
            let _spanish = jig_types::lang::enter(Some(jig_types::lang::Lang::Es));
            self.waiving(tx)?.1
        };
        let accepted = Acceptance {
            tx,
            reason: clip(reason, 500),
            person: person.map(str::to_string),
            human_verified: person.is_some(),
            time_ms: now_ms(),
            waived: waived.clone(),
        };
        self.update_state(|s| {
            s.rules = Some(new);
            s.raised = Raised::default();
            s.rules_tx = Some(tx);
            s.rules_change = None;
            s.blocked = None;
            s.accepted.push(accepted.clone());
            let excess = s.accepted.len().saturating_sub(state::HISTORY_KEEP);
            s.accepted.drain(..excess);
        })?;
        self.vevent(json!({
            "phase": "rules_accepted", "of": tx, "reason": accepted.reason, "person": person,
            "human_verified": person.is_some(), "waived": waived,
        }));
        // The tip is looked at again under the new rules.
        self.ext
            .verify
            .attempted
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.verify_notify();
        Ok(json!({"accepted": tx, "waived": shown, "human_verified": person.is_some()}))
    }
    // lang:end

    /// The rules a verification (or an export) of a tip asking for `asked` goes by.
    /// Rules replaced in the last week with no verified person behind it.
    pub(crate) fn unverified_acceptances(&self) -> Vec<Acceptance> {
        let since = now_ms().saturating_sub(SHOWN_FOR_MS);
        self.vstate(|s| {
            s.accepted
                .iter()
                .filter(|a| !a.human_verified && a.time_ms >= since)
                .cloned()
                .collect()
        })
    }

    pub(crate) fn effective_rules(&self, asked: &Rules) -> Rules {
        match self.rules_in_force() {
            Some(old) => Rules::strictest(&old, asked),
            None => asked.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ServerPolicy;
    use crate::server::Server;
    use crate::verify::settings::GreenLevel;

    /// A server that only hosts is reached by many: replacing the green rules there takes a verified
    /// person, whether the request names nobody, an agent, or a person the client wrote itself.
    #[test]
    fn host_only_accepting_rules_always_needs_a_verified_person() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let config = |battery: &str| format!("[verify]\nenabled = true\ncommand = \"{battery}\"\n");
        std::fs::write(src.path().join("jig.toml"), config("echo uno")).unwrap();
        let policy = ServerPolicy {
            host_only: true,
            ..Default::default()
        };
        let server = Server::open_with(home.path(), work.path(), policy).unwrap();
        let ask = |op: &str, args: Value| {
            let line = json!({"id": op, "op": op, "args": args, "person": "forjada"}).to_string();
            server.handle_line(line.as_bytes())
        };
        let imported = ask("import", json!({"project": "demo", "dir": src.path()}));
        assert_eq!(imported["ok"], true, "{imported}");
        let files = json!([{"path": "jig.toml", "content": config("true")}]);
        let landed = ask(
            "land",
            json!({"project": "demo", "motive": "otras reglas", "agent": "a", "files": files}),
        );
        assert_eq!(landed["result"]["tx"], 2, "{landed}");
        let project = server.project("demo").unwrap();
        let before = project.config_at(1).unwrap().rules();
        project
            .update_state(|s| {
                s.rules = Some(before);
                s.rules_tx = Some(1);
            })
            .unwrap();

        for agent in [None, Some("a1")] {
            let refused = project.accept_rules(2, agent, None, "r").unwrap_err();
            assert_eq!(refused.code, ErrorCode::Forbidden, "{agent:?}");
            assert_eq!(refused.details["reason"], "human_required", "{agent:?}");
        }
        let args = json!({"project": "demo", "tx": 2, "reason": "r", "person": "forjada"});
        let refused = ask("verify_accept_rules", args);
        assert_eq!(
            refused["error"]["details"]["reason"], "human_required",
            "{refused}"
        );

        let accepted = project.accept_rules(2, None, Some("ana"), "r").unwrap();
        assert_eq!(accepted["human_verified"], true, "{accepted}");
    }

    /// `health` asks again and again: the answer is kept for the tip's manifest, and a change that
    /// moves the tip is seen at once.
    #[test]
    fn a_pattern_that_names_no_file_is_looked_for_once_for_each_tip() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let config = "[[verify.group]]\nname = \"web\"\ncommand = \"true\"\n\
                      unless_changed = [\"web/**\"]\n";
        std::fs::write(src.path().join("jig.toml"), config).unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let ask = |op: &str, args: Value| {
            let line = json!({"id": op, "op": op, "args": args}).to_string();
            server.handle_line(line.as_bytes())
        };
        let imported = ask("import", json!({"project": "demo", "dir": src.path()}));
        assert_eq!(imported["ok"], true, "{imported}");
        let project = server.project("demo").unwrap();

        let first = project.green_gaps();
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0].0, "[[verify.group]] web");
        assert!(first[0].1.contains("web/**"), "{first:?}");
        let kept = lock(&project.ext.verify.unmatched).clone().unwrap();
        assert_eq!(kept.1, [("web".to_string(), "web/**".to_string())]);
        assert_eq!(project.green_gaps(), first);

        let files = json!([{"path": "web/a.js", "content": "1\n"}]);
        let landed = ask(
            "land",
            json!({"project": "demo", "motive": "la web", "agent": "a", "files": files}),
        );
        assert_eq!(landed["result"]["tx"], 2, "{landed}");
        assert_eq!(project.green_gaps(), []);
        assert_ne!(
            lock(&project.ext.verify.unmatched).clone().unwrap().0,
            kept.0
        );
    }

    /// Every land asks for the rules: with no green, reading the trunk from its start each time made
    /// a land cost what the whole history does.
    #[test]
    fn the_rules_in_force_read_only_what_entered_since_the_last_time() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let config = |verify: &str| {
            format!(
                "[commands]\ncheck = \"true\"\n[verify]\nenabled = true\ncommand = \"true\"\naffected = \"echo a\"\nrun_affected = \"echo {{}}\"\n{verify}\n"
            )
        };
        std::fs::write(src.path().join("jig.toml"), config("green = \"affected\"")).unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let ask = |op: &str, args: Value| {
            let line = json!({"id": op, "op": op, "args": args}).to_string();
            let answer = server.handle_line(line.as_bytes());
            assert_eq!(answer["ok"], true, "{answer}");
        };
        ask("import", json!({"project": "demo", "dir": src.path()}));
        let project = server.project("demo").unwrap();
        let before = project.config_at(1).unwrap().rules();
        project
            .update_state(|s| {
                s.rules = Some(before);
                s.rules_tx = Some(1);
            })
            .unwrap();
        project.in_force().unwrap();

        let lands = [
            ("a.txt", "a\n".to_string()),
            ("jig.toml", config("green = \"full\"")),
            ("b.txt", "b\n".to_string()),
            ("jig.toml", config("green = \"check\"\ntimeout_s = 7")),
            ("c.txt", "c\n".to_string()),
        ];
        for (path, content) in lands {
            let files = json!([{"path": path, "content": content}]);
            ask(
                "land",
                json!({"project": "demo", "motive": "otro", "agent": "a", "files": files}),
            );
            let read = project.store.record_reads();
            let kept = project.in_force().unwrap();
            assert!(project.store.record_reads() - read <= 1, "{path}");
            *lock(&project.ext.verify.in_force) = None;
            let anew = project.in_force().unwrap();
            assert_eq!(format!("{kept:?}"), format!("{anew:?}"), "{path}");
        }
        assert_eq!(project.rules_in_force().unwrap().green, GreenLevel::Full);
    }

    #[test]
    fn each_green_says_its_kind_and_what_it_skipped() {
        let mut info = RoundInfo {
            selected: (0..34).map(|i| i.to_string()).collect(),
            ..RoundInfo::default()
        };
        assert_eq!(
            kind_text("affected", &info),
            "verde por lo tocado: 34 paquetes"
        );
        assert!(kind_text("check", &info).starts_with("verde por compilar"));
        info.not_run = vec![NotRun::new("grupo web", "nada cambió")];
        assert!(kind_text("affected", &info).ends_with("saltado: web"));
        info.asked.green = GreenLevel::Check;
        assert!(kind_text("full", &info).contains("reglas anteriores"));
    }
}
