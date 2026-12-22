//! The agent kit installed in a working folder when `jig start` creates or reassigns it (contract F6 §1).
//!
//! Everything generated is listed in `<folder>/.jig/generated-ignore`, which the scanner honours: the
//! files are never photographed, never "new files" and never enter the trunk. A path the trunk tracks is
//! never written. Anything that goes wrong is reported in the activity log and never fails `start`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use jig_agentkit::{
    hooks::{merge_settings, merge_settings_with},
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
    /// Installs (or renews, or removes) the kit; never fails the caller.
    pub(crate) fn install_kit(&self, cfg: &ProjectConfig, tip: &Manifest) {
        if let Err(e) = self.install_kit_inner(cfg, tip) {
            self.p.ext.event(json!({
                "event": "agent_kit_error",
                "folder": self.card.id,
                "message": e.message,
            }));
        }
    }

    fn install_kit_inner(&self, cfg: &ProjectConfig, tip: &Manifest) -> Result<()> {
        let root: PathBuf = self.path();
        let list_path = root.join(".jig").join(GENERATED_LIST);
        let previous: BTreeSet<String> = std::fs::read_to_string(&list_path)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        let kit = &cfg.agent_kit;
        let agents = texts::Agents {
            may_test: cfg.verify.agents_test(),
            check: cfg.commands.check.as_deref(),
        };
        let lang = kit.lang();
        let bin = jig_bin();
        let mut wanted: BTreeSet<String> = BTreeSet::new();
        let mut files: Vec<(&str, String)> = Vec::new();

        if kit.has("instructions") {
            let block = texts::block(lang, &kit.block_test_commands, agents);
            files.push((RULES_FILE, block.clone()));
            let own_exists = tracked(tip, AGENTS_OWN)
                || (root.join(AGENTS_OWN).exists() && !previous.contains(AGENTS_OWN));
            files.push((if own_exists { AGENTS_SIDE } else { AGENTS_OWN }, block));
        }
        if kit.has("skill") && !tracked(tip, SKILL_DIR) {
            files.push((SKILL_FILE, texts::skill(agents)));
            wanted.insert(SKILL_DIR.to_string());
        }
        // Skip what the trunk tracks: that path belongs to the project.
        files.retain(|(rel, _)| !tracked(tip, rel) && !through_link(&root, rel));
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
        let hooks_text = if kit.has("hooks") && !settings_tracked {
            match merge_settings_with(existing.as_deref(), &bin, true, cfg.subagents.on()) {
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
        let had_settings = previous.contains(SETTINGS_FILE);

        // The list first, so a scan never sees a generated file that is not listed.
        if hooks_text.is_some() {
            wanted.insert(SETTINGS_FILE.to_string());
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
        } else if had_settings && !settings_tracked {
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
        // What an earlier install made and this one no longer wants.
        for old in previous.difference(&wanted) {
            if old == SETTINGS_FILE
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
        let info = json!({
            "language": if lang == jig_agentkit::Lang::En { "en" } else { "es" },
            "block_test_commands": kit.block_test_commands,
            "subagents": cfg.subagents.for_hooks(),
            "inject_identity": kit.injects_identity(),
        });
        let info_text = serde_json::to_string_pretty(&info).map_err(jig_types::JigError::from)?;
        write_if_changed(&root.join(".jig").join("agent-kit.json"), &info_text)?;
        Ok(())
    }
}

impl crate::project::Project {
    /// `kit(folder)`: installs the agent kit again in a folder (what `jig agent-kit install` asks).
    pub fn kit_install(&self, folder: &str, caller: Option<&str>) -> Result<serde_json::Value> {
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            let (_, tip_manifest, cfg) = self.tip_state()?;
            ctx.install_kit(&cfg, &tip_manifest);
            let list = std::fs::read_to_string(ctx.path().join(".jig").join(GENERATED_LIST))
                .unwrap_or_default();
            Ok(json!({"generated": list.lines().filter(|l| !l.is_empty()).collect::<Vec<_>>()}))
        })
    }
}
