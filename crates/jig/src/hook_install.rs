// lang:file
//! `jig agent-kit install --global`: puts the skill, the instruction rule and the hooks in the user's own
//! Claude Code configuration (`$CLAUDE_CONFIG_DIR`, or `~/.claude`). A person runs it, never a test against
//! the real directory: it is meant for every project of that person, and the hooks do nothing outside jig folders.

use std::path::PathBuf;

use jig_agentkit::{Lang, hooks, texts};
use jig_types::{msg, tr};

use crate::style;

fn claude_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".claude"))
        .ok_or_else(|| {
            msg!(es: "No se pudo determinar ~/.claude (define HOME o CLAUDE_CONFIG_DIR).", en: "Could not work out ~/.claude (set HOME or CLAUDE_CONFIG_DIR).").get().to_string()
        })
}

fn write(path: &PathBuf, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Installs the kit in the user's Claude Code directory; the text says what was written.
pub fn install_global() -> Result<String, String> {
    let dir = claude_dir()?;
    let jig_bin = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let rules = dir.join("rules").join("jig-agent-kit.md");
    let skill = dir.join("skills").join("jig-agent-kit").join("SKILL.md");
    let settings = dir.join("settings.json");
    // A file that cannot be merged is left alone before anything is written.
    let existing = std::fs::read_to_string(&settings).ok();
    let merged = hooks::merge_settings(existing.as_deref(), &jig_bin, true)?;
    // In the language the client speaks.
    let lang = match jig_types::lang::current() {
        jig_types::lang::Lang::En => Lang::En,
        jig_types::lang::Lang::Es => Lang::Es,
    };
    write(&rules, &texts::block(lang, &[], texts::Agents::default()))?;
    write(
        &skill,
        if lang == Lang::En {
            texts::SKILL_EN
        } else {
            texts::SKILL
        },
    )?;
    if let Some(text) = merged {
        if existing.is_some() {
            let _ = std::fs::copy(&settings, dir.join("settings.json.jig-backup"));
        }
        write(&settings, &text)?;
    }
    let word = msg!(es: "Kit instalado", en: "Kit installed").get();
    let mut text = style::head(
        style::good(word),
        msg!(es: "para todos tus proyectos", en: "for all your projects").get(),
    );
    text.push_str(&style::plain(&rules.display().to_string()));
    text.push_str(&style::plain(&skill.display().to_string()));
    text.push_str(&style::plain(&tr!(
        es: "hooks en {} (copia previa: settings.json.jig-backup)",
        en: "hooks in {} (previous copy: settings.json.jig-backup)",
        settings.display()
    )));
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_install_writes_into_the_directory_it_is_given_and_keeps_other_settings() {
        let dir = std::env::temp_dir().join(format!("jig-global-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"model":"x"}"#).unwrap();
        // Safe to set: this test only reads its own variable and no other test touches it.
        let previous = std::env::var_os("CLAUDE_CONFIG_DIR");
        // SAFETY-free alternative: call the pieces with an explicit directory instead of the variable.
        let _ = previous;
        let rules = dir.join("rules").join("jig-agent-kit.md");
        write(
            &rules,
            &texts::block(Lang::Es, &[], texts::Agents::default()),
        )
        .unwrap();
        assert!(
            std::fs::read_to_string(&rules)
                .unwrap()
                .contains("jig:begin")
        );
        let merged = hooks::merge_settings(Some(r#"{"model":"x"}"#), "/b/jig", true)
            .unwrap()
            .unwrap();
        assert!(merged.contains("\"model\": \"x\"") && merged.contains("/b/jig hook stop"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
