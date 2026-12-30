//! The agent kit installed in a working folder when `jig start` creates or reassigns it (contract F6 §1).
//!
//! Everything generated is listed in `<folder>/.jig/generated-ignore`, which the scanner honours: the
//! files are never photographed, never "new files" and never enter the trunk. A path the trunk tracks is
//! never written. Anything that goes wrong is reported in the activity log and never fails `start`.
//!
//! The main folder is the person's: there only the hooks go in, and nothing jig did not write goes out.

// lang:file

use jig_types::tr;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use jig_agentkit::{
    AgentKitSettings, cursor,
    hooks::{merge_settings, merge_settings_for},
    texts,
};
use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Manifest, RelPath};
use serde_json::json;

use crate::config::ProjectConfig;
use crate::project::FolderCtx;
use crate::util::Result;

/// The list of generated paths, inside `.jig/` (which is always ignored).
pub const GENERATED_LIST: &str = "generated-ignore";
const RULES_FILE: &str = ".claude/rules/jig-agent-kit.md";
const SETTINGS_FILE: &str = ".claude/settings.local.json";
const SKILL_DIR: &str = ".claude/skills/jig-agent-kit/";
const SKILL_FILE: &str = ".claude/skills/jig-agent-kit/SKILL.md";
const AGENTS_OWN: &str = "AGENTS.md";
const AGENTS_SIDE: &str = "AGENTS.jig.md";
/// The generated files that stop being the kit's when somebody changes them. The settings and the
/// hooks of the folder are not here: they never enter by themselves.
const OWNED: [&str; 5] = [
    RULES_FILE,
    AGENTS_OWN,
    AGENTS_SIDE,
    SKILL_FILE,
    cursor::RULE_FILE,
];

/// Whether the kit's file at `rel` is still as jig wrote it; one that is not there is.
fn still_kits(root: &Path, rel: &str) -> bool {
    let Ok(bytes) = std::fs::read(root.join(rel)) else {
        return true;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return false;
    };
    match rel {
        SKILL_FILE => texts::skill_is_kits(&text),
        cursor::RULE_FILE => cursor::is_untouched(&text),
        _ => texts::block_is_kits(&text),
    }
}

/// The paths of the folder's list of generated files.
fn listed(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join(".jig").join(GENERATED_LIST))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// The `jig` binary the hooks run: the one next to this server, or `jig` from the `PATH`.
fn jig_bin() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("jig")))
        .filter(|p| p.is_file())
        .map_or_else(|| "jig".to_string(), |p| p.to_string_lossy().into_owned())
}

fn tracked(tip: &Manifest, rel: &str) -> bool {
    let dir = format!("{}/", rel.trim_end_matches('/'));
    RelPath::new(rel.trim_end_matches('/')).is_ok_and(|p| tip.get(&p).is_some())
        || tip.entries.keys().any(|p| p.as_str().starts_with(&dir))
}

/// Whether `rel`, or a directory on the way to it, is a symbolic link: the trunk may hold one that
/// points anywhere, and what jig writes or removes through it would land there.
fn through_link(root: &Path, rel: &str) -> bool {
    let mut at = root.to_path_buf();
    rel.trim_end_matches('/').split('/').any(|part| {
        at.push(part);
        std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

fn write_if_changed(path: &Path, content: &str) -> Result<bool> {
    if std::fs::read(path).is_ok_and(|b| b == content.as_bytes()) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_atomic(path, content.as_bytes(), WriteOptions::default())?;
    Ok(true)
}

impl FolderCtx<'_> {
    /// Takes off the list, before the folder is read, the generated files somebody changed: they are
    /// theirs from here on, without the kit's marks.
    pub(crate) fn release_changed_kit_files(&self) -> Result<()> {
        // No file with marks is the kit's there: one that has them is left as the person has it.
        if self.card.main {
            return Ok(());
        }
        let root: PathBuf = self.path();
        let list = listed(&root);
        if list.is_empty() {
            return Ok(());
        }
        let mut kept = String::new();
        let mut released = false;
        for line in &list {
            let rel = if line == SKILL_DIR {
                SKILL_FILE
            } else {
                line.as_str()
            };
            if OWNED.contains(&rel) && !through_link(&root, rel) && !still_kits(&root, rel) {
                if let Ok(text) = std::fs::read_to_string(root.join(rel))
                    && let Some(clean) = texts::unmarked(&text)
                {
                    write_if_changed(&root.join(rel), &clean)?;
                }
                released = true;
            } else {
                kept.push_str(line);
                kept.push('\n');
            }
        }
        if released {
            write_if_changed(&root.join(".jig").join(GENERATED_LIST), &kept)?;
        }
        Ok(())
    }

    /// Before the trunk is written into the folder: a generated file the trunk now has is taken away,
    /// so that the trunk's gets there.
    pub(crate) fn make_way_for_trunk(&self, to: &Manifest) -> Result<()> {
        let root: PathBuf = self.path();
        let bin = jig_bin();
        let mut kept = String::new();
        let mut gone = false;
        for line in listed(&root) {
            if !tracked(to, &line) || through_link(&root, &line) {
                kept.push_str(&line);
                kept.push('\n');
                continue;
            }
            gone = true;
            let rel = if line == SKILL_DIR {
                SKILL_FILE
            } else {
                line.as_str()
            };
            let path = root.join(rel);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            // Those that hold somebody's too stay where they are; in the main folder also those
            // without a hook of jig's.
            let main = self.card.main;
            let only_jigs = match rel {
                SETTINGS_FILE => {
                    (!main || text.contains(" hook session-start"))
                        && matches!(merge_settings(Some(&text), &bin, false), Ok(None))
                }
                cursor::HOOKS_FILE => {
                    (!main || cursor::has_hook(&text))
                        && matches!(cursor::merge_hooks(Some(&text), &bin, false), Ok(None))
                }
                // A changed one was taken off the list when the folder was read.
                _ => !main,
            };
            if only_jigs {
                std::fs::remove_file(&path)?;
            }
        }
        if gone {
            write_if_changed(&root.join(".jig").join(GENERATED_LIST), &kept)?;
        }
        Ok(())
    }

    /// Installs (or renews, or removes) the kit; never fails the caller.
    pub(crate) fn install_kit(&self, cfg: &ProjectConfig, tip: &Manifest) {
        self.install_kit_asked(cfg, tip, false);
    }

    /// Like [`Self::install_kit`]; `cursor` asks for Cursor's files where there is no `.cursor/` yet.
    /// Returns the files left alone because they are not as jig wrote them, each with the reason.
    fn install_kit_asked(&self, cfg: &ProjectConfig, tip: &Manifest, cursor: bool) -> Vec<String> {
        self.install_kit_inner(cfg, tip, cursor)
            .unwrap_or_else(|e| {
                self.p.ext.event(json!({
                    "event": "agent_kit_error",
                    "folder": self.card.id,
                    "message": e.message,
                }));
                vec![e.message]
            })
    }

    fn install_kit_inner(
        &self,
        cfg: &ProjectConfig,
        tip: &Manifest,
        cursor_asked: bool,
    ) -> Result<Vec<String>> {
        self.release_changed_kit_files()?;
        let root: PathBuf = self.path();
        let list_path = root.join(".jig").join(GENERATED_LIST);
        let previous: BTreeSet<String> = listed(&root).into_iter().collect();
        let mut kit = cfg.agent_kit.clone();
        if kit.language.is_none() && self.p.born_english() {
            kit.language = Some("en".to_string());
        }
        let kit = &kit;
        let agents = texts::Agents {
            may_test: cfg.verify.agents_test(),
            check: cfg.commands.check.as_deref(),
        };
        let lang = kit.lang();
        let bin = jig_bin();
        let main = self.card.main;
        let mut wanted: BTreeSet<String> = BTreeSet::new();
        let mut files: Vec<(&str, String)> = Vec::new();

        if !main && kit.has("instructions") {
            let block = texts::block(lang, &kit.block_test_commands, agents);
            files.push((RULES_FILE, block.clone()));
            let own_exists = tracked(tip, AGENTS_OWN)
                || (root.join(AGENTS_OWN).exists() && !previous.contains(AGENTS_OWN));
            files.push((if own_exists { AGENTS_SIDE } else { AGENTS_OWN }, block));
        }
        if !main && kit.has("skill") && !tracked(tip, SKILL_DIR) {
            files.push((SKILL_FILE, texts::skill_file_in(lang, agents)));
        }
        // Skip what the trunk tracks (that path belongs to the project) and what is somebody's.
        files.retain(|(rel, _)| {
            !tracked(tip, rel) && !through_link(&root, rel) && still_kits(&root, rel)
        });
        if files.iter().any(|(rel, _)| *rel == SKILL_FILE) {
            wanted.insert(SKILL_DIR.to_string());
        }
        wanted.extend(
            files
                .iter()
                .filter(|(r, _)| *r != SKILL_FILE)
                .map(|(r, _)| (*r).to_string()),
        );

        // Hooks: merged into the local settings file without touching what is not jig's.
        let settings_path = root.join(SETTINGS_FILE);
        let existing = std::fs::read_to_string(&settings_path).ok();
        let settings_tracked = tracked(tip, SETTINGS_FILE) || through_link(&root, SETTINGS_FILE);
        // One that is there and cannot be read is not written over.
        let unread = existing.is_none() && std::fs::symlink_metadata(&settings_path).is_ok();
        let hooks_text = if kit.has("hooks") && !settings_tracked && !unread {
            // The main folder has no folders of sub-agents or notices; its guard watches the edits.
            let extended = !main && cfg.subagents.on();
            let clash = !main && cfg.clash.notices == Some(true);
            let edits = main || cfg.memory.file_card == Some(true);
            match merge_settings_for(existing.as_deref(), &bin, true, extended, clash, edits) {
                // Nothing to add: the person's file keeps its own layout.
                Ok(Some(text)) if main && same_json(existing.as_deref(), &text) => None,
                Ok(text) => text,
                Err(message) => {
                    self.p.ext.event(json!({
                        "event": "agent_kit_error",
                        "folder": self.card.id,
                        "message": message,
                    }));
                    None
                }
            }
        } else {
            None
        };
        let had_settings = previous.contains(SETTINGS_FILE)
            && existing
                .as_deref()
                .is_some_and(|t| t.contains(" hook session-start"));

        let cursor = cursor_plan(
            &root,
            tip,
            kit,
            agents,
            &bin,
            &previous,
            cursor_asked && !main,
            main,
        );
        wanted.extend(cursor.listed.iter().map(|r| (*r).to_string()));

        // The list first, so a scan never sees a generated file that is not listed.
        // The settings and the hooks of this folder never enter by themselves, whoever wrote them:
        // they hold paths of this machine. Only a trunk that already has them takes their changes.
        for rel in [SETTINGS_FILE, cursor::HOOKS_FILE] {
            if !tracked(tip, rel) {
                wanted.insert(rel.to_string());
            }
        }
        let list: String = wanted.iter().map(|l| format!("{l}\n")).collect();
        if !list.is_empty() || list_path.exists() {
            write_if_changed(&list_path, &list)?;
        }

        for (rel, content) in &files {
            write_if_changed(&root.join(rel), content)?;
        }
        if let Some(text) = &hooks_text {
            write_if_changed(&settings_path, text)?;
        } else if had_settings && !settings_tracked && !(main && kit.has("hooks")) {
            // Switched off (or the file became unreadable): take jig's hooks out, keep the rest.
            if let Some(old) = &existing
                && let Ok(rest) = merge_settings(Some(old), &bin, false)
            {
                match rest {
                    Some(text) => {
                        write_if_changed(&settings_path, &text)?;
                    }
                    None => {
                        let _ = std::fs::remove_file(&settings_path);
                    }
                }
            }
        }
        if let Some(text) = &cursor.rule {
            write_if_changed(&root.join(cursor::RULE_FILE), text)?;
        }
        match &cursor.hooks {
            Some(Some(text)) => {
                write_if_changed(&root.join(cursor::HOOKS_FILE), text)?;
            }
            Some(None) => {
                let _ = std::fs::remove_file(root.join(cursor::HOOKS_FILE));
            }
            None => {}
        }
        for message in &cursor.refused {
            self.p.ext.event(json!({
                "event": "agent_kit_error",
                "folder": self.card.id,
                "message": message,
            }));
        }
        // What an earlier install made and this one no longer wants. Nothing is taken out of the
        // main folder this way: jig wrote no file of those there.
        for old in previous.difference(&wanted).filter(|_| !main) {
            if old == SETTINGS_FILE
                || old == cursor::HOOKS_FILE
                || (old == cursor::RULE_FILE && tracked(tip, old))
                || old.contains("..")
                || old.starts_with('/')
                || through_link(&root, old)
            {
                continue;
            }
            let target = root.join(old.trim_end_matches('/'));
            if old.ends_with('/') {
                let _ = std::fs::remove_dir_all(&target);
            } else {
                let _ = std::fs::remove_file(&target);
            }
        }
        // What the hooks read.
        let language = if lang == jig_agentkit::Lang::En {
            "en"
        } else {
            "es"
        };
        let info = if main {
            json!({"language": language, "main": true})
        } else {
            json!({
                "language": language,
                "block_test_commands": kit.block_test_commands,
                "subagents": cfg.subagents.for_hooks(),
                "inject_identity": kit.injects_identity(),
                "file_card": cfg.memory.file_card == Some(true),
                "clash_notices": cfg.clash.notices == Some(true),
            })
        };
        let info_text = serde_json::to_string_pretty(&info).map_err(jig_types::JigError::from)?;
        write_if_changed(&root.join(".jig").join("agent-kit.json"), &info_text)?;
        Ok(cursor.refused)
    }

    /// Takes out of the folder what carries jig's mark and nobody changed; returns what was removed
    /// and what was left. In the main folder only the hooks can be jig's, and no directory goes.
    pub(crate) fn uninstall_kit(
        &self,
        cfg: &ProjectConfig,
        tip: &Manifest,
    ) -> Result<(Vec<&'static str>, Vec<&'static str>)> {
        let root: PathBuf = self.path();
        let agents = texts::Agents {
            may_test: cfg.verify.agents_test(),
            check: cfg.commands.check.as_deref(),
        };
        let bin = jig_bin();
        let (mut removed, mut kept) = (Vec::new(), Vec::new());
        for rel in [
            RULES_FILE,
            AGENTS_OWN,
            AGENTS_SIDE,
            SKILL_FILE,
            SETTINGS_FILE,
            cursor::RULE_FILE,
            cursor::HOOKS_FILE,
        ] {
            if self.card.main && OWNED.contains(&rel) {
                continue;
            }
            if tracked(tip, rel) || through_link(&root, rel) {
                continue;
            }
            let path = root.join(rel);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            // `Some(None)`: the whole file goes; `Some(Some(rest))`: only jig's part.
            let change: Option<Option<String>> = match rel {
                // Either language: the kit may have been installed in the other one.
                SKILL_FILE => [jig_agentkit::Lang::Es, jig_agentkit::Lang::En]
                    .into_iter()
                    .any(|l| {
                        text == texts::skill_in(l, agents)
                            || text == texts::skill_file_in(l, agents)
                    })
                    .then_some(None),
                cursor::RULE_FILE => cursor::is_untouched(&text).then_some(None),
                SETTINGS_FILE => merge_settings(Some(&text), &bin, false)
                    .ok()
                    .filter(|_| text.contains(" hook session-start")),
                cursor::HOOKS_FILE => cursor::merge_hooks(Some(&text), &bin, false)
                    .ok()
                    .filter(|_| cursor::has_hook(&text)),
                _ => texts::block_is_kits(&text).then_some(None),
            };
            match change {
                Some(None) => {
                    std::fs::remove_file(&path)?;
                    removed.push(rel);
                    // Only the directories left empty; `remove_dir` refuses the others.
                    let parents = path.ancestors().skip(1).take_while(|d| *d != root);
                    for dir in parents.filter(|_| !self.card.main) {
                        if std::fs::remove_dir(dir).is_err() {
                            break;
                        }
                    }
                }
                Some(Some(rest)) => {
                    write_if_changed(&path, &rest)?;
                    removed.push(rel);
                }
                None => kept.push(rel),
            }
        }
        // What is still there and jig listed stays out of the trunk.
        let list_path = root.join(".jig").join(GENERATED_LIST);
        if let Ok(list) = std::fs::read_to_string(&list_path) {
            let left: String = list
                .lines()
                .filter(|l| root.join(l.trim_end_matches('/')).exists())
                .map(|l| format!("{l}\n"))
                .collect();
            write_if_changed(&list_path, &left)?;
        }
        Ok((removed, kept))
    }
}

/// What to do with Cursor's two files.
#[derive(Default)]
struct CursorPlan {
    /// The rule to write.
    rule: Option<String>,
    /// The hooks file to write (`Some(None)`: to remove).
    hooks: Option<Option<String>>,
    /// Paths to keep out of the trunk.
    listed: Vec<&'static str>,
    refused: Vec<String>,
}

/// Whether `text` says the same as the JSON there is.
fn same_json(existing: Option<&str>, text: &str) -> bool {
    let read = |t: &str| serde_json::from_str::<serde_json::Value>(t).ok();
    existing.and_then(read) == read(text)
}

#[allow(clippy::too_many_arguments)]
fn cursor_plan(
    root: &Path,
    tip: &Manifest,
    kit: &AgentKitSettings,
    agents: texts::Agents<'_>,
    bin: &str,
    previous: &BTreeSet<String>,
    asked: bool,
    main: bool,
) -> CursorPlan {
    let mut plan = CursorPlan::default();
    let wanted = asked || root.join(".cursor").is_dir();
    let ours = |rel: &str| !tracked(tip, rel) && !through_link(root, rel);

    // The main folder gets no rule: only the hooks.
    if !main && ours(cursor::RULE_FILE) {
        let path = root.join(cursor::RULE_FILE);
        let found = path
            .exists()
            .then(|| std::fs::read_to_string(&path).unwrap_or_default());
        let edited = found.as_deref().is_some_and(|t| !cursor::is_untouched(t));
        let listed = previous.contains(cursor::RULE_FILE);
        if edited {
            // Only what jig once generated stays out of the trunk: a rule of the person's is theirs.
            if listed {
                plan.listed.push(cursor::RULE_FILE);
            }
            if wanted && kit.has("instructions") {
                plan.refused.push(tr!(
                        es: "{}: editado o sin la marca de jig; no se sobrescribe (bórralo para que jig lo genere de nuevo)",
                        en: "{}: edited or without jig's mark; not overwritten (delete it so jig generates it again)",
                    cursor::RULE_FILE
                ));
            }
        } else if wanted && kit.has("instructions") {
            plan.rule = Some(cursor::rule_file(
                kit.lang(),
                &kit.block_test_commands,
                agents,
            ));
            plan.listed.push(cursor::RULE_FILE);
        }
    }

    if ours(cursor::HOOKS_FILE) {
        let existing = std::fs::read_to_string(root.join(cursor::HOOKS_FILE)).ok();
        let listed = previous.contains(cursor::HOOKS_FILE)
            && existing.as_deref().is_some_and(cursor::has_hook);
        let install = wanted && kit.has("hooks");
        if install && !listed && root.join(cursor::HOOKS_FILE).exists() {
            if !existing.as_deref().is_some_and(cursor::has_hook) {
                plan.refused.push(tr!(
                        es: "{}: ya existe y no es de jig; no se toca (puedes añadir a mano un hook sessionStart con «{bin} hook session-start»)",
                        en: "{}: already exists and is not jig's; left alone (you can add a sessionStart hook by hand with “{bin} hook session-start”)",
                    cursor::HOOKS_FILE
                ));
            }
        } else if install || listed {
            match cursor::merge_hooks(existing.as_deref(), bin, install) {
                Ok(text) => {
                    if text.is_some() {
                        plan.listed.push(cursor::HOOKS_FILE);
                    }
                    plan.hooks = Some(text);
                }
                Err(message) => {
                    if listed {
                        plan.listed.push(cursor::HOOKS_FILE);
                    }
                    plan.refused.push(message);
                }
            }
        }
    }
    plan
}

impl crate::project::Project {
    /// `kit(folder)`: installs the agent kit again in a folder (what `jig agent-kit install` asks),
    /// or takes it out (`uninstall`).
    pub fn kit_op(
        &self,
        folder: &str,
        caller: Option<&str>,
        cursor: bool,
        uninstall: bool,
    ) -> Result<serde_json::Value> {
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            let (_, tip_manifest, cfg) = self.tip_state()?;
            if uninstall {
                let (removed, kept) = ctx.uninstall_kit(&cfg, &tip_manifest)?;
                return Ok(json!({"removed": removed, "kept": kept}));
            }
            let refused = ctx.install_kit_asked(&cfg, &tip_manifest, cursor);
            let list = std::fs::read_to_string(ctx.path().join(".jig").join(GENERATED_LIST))
                .unwrap_or_default();
            Ok(json!({
                "generated": list.lines().filter(|l| !l.is_empty()).collect::<Vec<_>>(),
                "refused": refused,
            }))
        })
    }
}
