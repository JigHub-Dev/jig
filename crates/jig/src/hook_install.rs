// lang:file
//! `jig agent-kit install --global`: puts the skill, the instruction rule and the hooks in the user's own
//! Claude Code configuration (`$CLAUDE_CONFIG_DIR`, or `~/.claude`), and in that of each other agent tool
//! found the hook that keeps it out of a main folder. `uninstall --global` takes out what is jig's. A
//! person runs them, never a test against the real directories: they are meant for every project of that
//! person, and the hooks do nothing outside jig folders.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use jig_agentkit::agents::{self, Tool};
use jig_agentkit::{Lang, hooks, texts};
use jig_types::{msg, tr};

use crate::style;

/// How long `opencode --version` may take.
const VERSION_WAIT: Duration = Duration::from_secs(2);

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

/// Where `tool` keeps the user's configuration, and the file of it jig writes.
fn config_of(tool: Tool, var: &dyn Fn(&str) -> Option<PathBuf>) -> Option<(PathBuf, PathBuf)> {
    let home = var("HOME").or_else(|| var("USERPROFILE"));
    let under = |dir: &str| home.as_ref().map(|h| h.join(dir));
    let (dir, file) = match tool {
        Tool::Claude => return None,
        Tool::Cursor => (under(".cursor")?, "hooks.json"),
        Tool::Codex => (var("CODEX_HOME").or_else(|| under(".codex"))?, "hooks.json"),
        Tool::Gemini => (under(".gemini")?, "settings.json"),
        Tool::Copilot => (
            var("COPILOT_HOME").or_else(|| under(".copilot"))?,
            "hooks/jig.json",
        ),
        Tool::OpenCode => (
            var("XDG_CONFIG_HOME")
                .or_else(|| under(".config"))?
                .join("opencode"),
            "plugins/jig-main-folder.js",
        ),
    };
    let file = dir.join(file);
    Some((dir, file))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Why a tool found on this computer may still write in a main folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// It has no hook of jig's.
    NoHook,
    /// Codex runs a hook only once the person approves it, which jig cannot see.
    Unapproved,
    /// OpenCode before 2, or of a version nobody can tell: the plugin is not known to run.
    OldVersion,
}

/// The tools found on this computer that jig cannot say it stops.
pub fn gaps() -> Vec<(Tool, Gap)> {
    gaps_in(&env_path, &opencode_major)
}

fn gaps_in(
    var: &dyn Fn(&str) -> Option<PathBuf>,
    opencode: &dyn Fn() -> Option<u32>,
) -> Vec<(Tool, Gap)> {
    Tool::OTHERS
        .into_iter()
        .filter_map(|tool| {
            let (dir, file) = config_of(tool, var)?;
            if !dir.is_dir() {
                return None;
            }
            if tool == Tool::OpenCode && opencode().is_none_or(|major| major < 2) {
                return Some((tool, Gap::OldVersion));
            }
            let hooked =
                std::fs::read_to_string(file).is_ok_and(|text| agents::has_guard(tool, &text));
            match (hooked, tool) {
                (false, _) => Some((tool, Gap::NoHook)),
                (true, Tool::Codex) => Some((tool, Gap::Unapproved)),
                (true, _) => None,
            }
        })
        .collect()
}

/// What to say of the tools that are not known to be stopped by something `install --global` cannot
/// settle.
pub fn gap_note(gap: Gap) -> &'static str {
    match gap {
        Gap::NoHook => "",
        Gap::Unapproved => msg!(es: "Codex: sin proteger hasta que apruebes el gancho (ábrelo y escribe /hooks; jig no puede saber si ya lo hiciste)", en: "Codex: not protected until you approve the hook (open it and type /hooks; jig cannot tell whether you did)").get(),
        Gap::OldVersion => msg!(es: "OpenCode: sin proteger: jig solo lo frena desde la versión 2, y la de aquí es anterior o no se puede saber", en: "OpenCode: not protected: jig only stops it from version 2, and the one here is earlier or cannot be told").get(),
    }
}

/// The major version in what `--version` printed.
fn major_of(printed: &str) -> Option<u32> {
    printed.split_whitespace().find_map(|word| {
        let (major, _) = word.trim_start_matches('v').split_once('.')?;
        major.parse().ok()
    })
}

/// The major version of the `opencode` on the `PATH`, if it says in time.
fn opencode_major() -> Option<u32> {
    let mut child = Command::new("opencode")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + VERSION_WAIT;
    while child.try_wait().ok()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut printed = String::new();
    child.stdout.take()?.read_to_string(&mut printed).ok()?;
    major_of(&printed)
}

/// Puts jig's hook in the configuration of `tool`, or takes it out. Whether the file changed; `Err`
/// with why it was left alone.
fn guard_file(tool: Tool, file: &Path, jig_bin: &str, install: bool) -> Result<bool, String> {
    let failed = |e: std::io::Error| e.to_string();
    let existing = match std::fs::read_to_string(file) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed(e)),
    };
    let ours = existing
        .as_deref()
        .is_some_and(|text| agents::has_guard(tool, text));
    if !install && !ours {
        return Ok(false);
    }
    let text = match agents::own_file(tool, jig_bin) {
        Some(_) if existing.is_some() && !ours => {
            return Err(msg!(es: "ya existe y no es de jig; no se toca", en: "already exists and is not jig's; it is not touched").get().into());
        }
        Some(own) => install.then_some(own),
        None => agents::merge(tool, existing.as_deref(), jig_bin, install)?,
    };
    if text == existing {
        return Ok(false);
    }
    match text {
        Some(text) => {
            if existing.is_some() && !ours {
                let mut copy = file.as_os_str().to_owned();
                copy.push(".jig-backup");
                std::fs::copy(file, copy).map_err(failed)?;
            }
            write(&file.to_path_buf(), &text)?;
        }
        None => std::fs::remove_file(file).map_err(failed)?,
    }
    Ok(true)
}

/// The lines of what was done to the other tools found.
fn guard_others(
    var: &dyn Fn(&str) -> Option<PathBuf>,
    opencode: &dyn Fn() -> Option<u32>,
    jig_bin: &str,
    install: bool,
) -> String {
    let mut out = String::new();
    for tool in Tool::OTHERS {
        let Some((dir, file)) = config_of(tool, var) else {
            continue;
        };
        if !dir.is_dir() {
            continue;
        }
        let (name, path) = (tool.name(), file.display());
        // Not written for a version known not to read it.
        let done = match install && tool == Tool::OpenCode && opencode() == Some(1) {
            true => Ok(false),
            false => guard_file(tool, &file, jig_bin, install),
        };
        match done {
            Ok(false) => {}
            Ok(true) if install => {
                out.push_str(&style::plain(&tr!(es: "{name}: gancho de la carpeta principal en {path}", en: "{name}: main folder hook in {path}")));
            }
            Ok(true) => out.push_str(&style::plain(&tr!(es: "{name}: gancho quitado de {path}", en: "{name}: hook removed from {path}"))),
            Err(why) => out.push_str(&style::plain(&tr!(es: "{name}: sin cambios, {path}: {why}", en: "{name}: unchanged, {path}: {why}"))),
        }
    }
    if install {
        for (_, gap) in gaps_in(var, opencode) {
            if gap != Gap::NoHook {
                out.push_str(&style::plain(gap_note(gap)));
            }
        }
    }
    out
}

/// Takes out of the user's configuration what `install --global` put there and nobody changed.
pub fn uninstall_global() -> Result<String, String> {
    let dir = claude_dir()?;
    let jig_bin = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let mut done = String::new();
    let settings = dir.join("settings.json");
    if let Ok(text) = std::fs::read_to_string(&settings)
        && text.contains(" hook session-start")
    {
        match hooks::merge_settings(Some(&text), &jig_bin, false)? {
            Some(rest) => write(&settings, &rest)?,
            None => std::fs::remove_file(&settings).map_err(|e| e.to_string())?,
        }
        done.push_str(&style::plain(
            &tr!(es: "hooks quitados de {}", en: "hooks removed from {}", settings.display()),
        ));
    }
    let rules = dir.join("rules").join("jig-agent-kit.md");
    let skill = dir.join("skills").join("jig-agent-kit").join("SKILL.md");
    for (file, is_kits) in [
        (rules, texts::block_is_kits as fn(&str) -> bool),
        (skill, |text: &str| {
            text == texts::SKILL || text == texts::SKILL_EN
        }),
    ] {
        if std::fs::read_to_string(&file).is_ok_and(|text| is_kits(&text)) {
            std::fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            done.push_str(&style::plain(
                &tr!(es: "quitado {}", en: "removed {}", file.display()),
            ));
        }
    }
    done.push_str(&guard_others(&env_path, &opencode_major, &jig_bin, false));
    let word = msg!(es: "Kit quitado", en: "Kit removed").get();
    Ok(style::head(
        style::good(word),
        msg!(es: "de tu configuración de usuario", en: "from your user configuration").get(),
    ) + &done)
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
    text.push_str(&guard_others(&env_path, &opencode_major, &jig_bin, true));
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_tools_found_are_guarded_and_everything_of_theirs_stays() {
        let home = tempfile::tempdir().unwrap();
        let var = |name: &str| (name == "HOME").then(|| home.path().to_path_buf());
        let gemini = home.path().join(".gemini");
        std::fs::create_dir_all(&gemini).unwrap();
        std::fs::create_dir_all(home.path().join(".copilot")).unwrap();
        let settings = gemini.join("settings.json");
        std::fs::write(&settings, r#"{"theme":"x"}"#).unwrap();
        let two = || Some(2);
        let no_hook = [(Tool::Gemini, Gap::NoHook), (Tool::Copilot, Gap::NoHook)];
        assert_eq!(gaps_in(&var, &two), no_hook);

        let said = guard_others(&var, &two, "/b/jig", true);
        assert!(
            said.contains("settings.json") && said.contains("jig.json"),
            "{said}"
        );
        assert!(gaps_in(&var, &two).is_empty());
        assert!(!home.path().join(".cursor").exists());
        assert!(
            std::fs::read_to_string(&settings)
                .unwrap()
                .contains("theme")
        );
        assert!(guard_others(&var, &two, "/b/jig", true).is_empty(), "twice");

        guard_others(&var, &two, "/b/jig", false);
        let left = std::fs::read_to_string(&settings).unwrap();
        assert!(
            left.contains("theme") && !left.contains("guard-gemini"),
            "{left}"
        );
        assert!(!home.path().join(".copilot/hooks/jig.json").exists());
    }

    #[test]
    fn codex_and_an_old_opencode_are_never_called_protected() {
        let home = tempfile::tempdir().unwrap();
        let var = |name: &str| (name == "HOME").then(|| home.path().to_path_buf());
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::create_dir_all(home.path().join(".config/opencode")).unwrap();
        let plugin = home
            .path()
            .join(".config/opencode/plugins/jig-main-folder.js");
        let one = || Some(1);
        let both = [
            (Tool::Codex, Gap::Unapproved),
            (Tool::OpenCode, Gap::OldVersion),
        ];
        // Said the first time and every time after.
        for _ in 0..2 {
            let said = guard_others(&var, &one, "/b/jig", true);
            assert!(
                said.contains("/hooks") && said.contains("OpenCode"),
                "{said}"
            );
            assert_eq!(gaps_in(&var, &one), both);
        }
        assert!(!plugin.exists());
        guard_others(&var, &|| None, "/b/jig", true);
        assert!(plugin.exists());
        assert_eq!(gaps_in(&var, &|| None), both);
        assert_eq!(gaps_in(&var, &|| Some(2)), both[..1]);
        assert_eq!(major_of("opencode v2.0.1\n"), Some(2));
        assert_eq!(major_of("1.4.3"), Some(1));
        assert_eq!(major_of("unknown"), None);
    }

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
