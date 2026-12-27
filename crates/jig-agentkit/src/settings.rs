//! The `[agent_kit]` table of `jig.toml` (contract F6 §1.2).

use jig_types::tr;
use serde::Deserialize;

/// The pieces the kit can install.
pub const PIECES: [&str; 3] = ["instructions", "hooks", "skill"];
/// The most patterns `block_test_commands` takes.
pub const MAX_PATTERNS: usize = 64;

/// The table as written; everything is optional.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentKitSettings {
    /// On by default.
    pub enabled: Option<bool>,
    /// `es` (default) or `en`.
    pub language: Option<String>,
    /// Which pieces; all by default.
    pub pieces: Option<Vec<String>>,
    /// Command prefixes of full test batteries the agent must not run (off by default: empty).
    pub block_test_commands: Vec<String>,
    /// Refuse calls that name no agent on a folder that has one (P14); off by default.
    pub require_identity: Option<bool>,
    /// Let the `PreToolUse` hook put the sub-agent's identity in front of its `jig` commands (P14); off by default.
    pub inject_identity: Option<bool>,
}

impl AgentKitSettings {
    /// Whether calls without an agent id are refused on a folder that has one.
    pub fn requires_identity(&self) -> bool {
        self.require_identity.unwrap_or(false)
    }

    /// Whether the hook rewrites a sub-agent's `jig` commands.
    pub fn injects_identity(&self) -> bool {
        self.inject_identity.unwrap_or(false)
    }

    /// Whether the kit is installed.
    pub fn on(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// The language, `es` unless the project says `en`.
    pub fn lang(&self) -> Lang {
        match self.language.as_deref() {
            Some("en") => Lang::En,
            _ => Lang::Es,
        }
    }

    /// Whether the piece `name` is installed.
    pub fn has(&self, name: &str) -> bool {
        self.on()
            && self
                .pieces
                .as_ref()
                .is_none_or(|p| p.iter().any(|x| x == name))
    }

    // lang:begin
    /// Checks the values; the message names the key.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(l) = &self.language
            && l != "es"
            && l != "en"
        {
            return Err(
                tr!(es: "[agent_kit] language debe ser \"es\" o \"en\", no {l:?}", en: "[agent_kit] language must be \"es\" or \"en\", not {l:?}"
                ),
            );
        }
        for p in self.pieces.iter().flatten() {
            if !PIECES.contains(&p.as_str()) {
                return Err(
                    tr!(es: "[agent_kit] pieces: {p:?} no existe (hay {})", en: "[agent_kit] pieces: {p:?} does not exist (there are {})",
                        PIECES.join(", ")
                    ),
                );
            }
        }
        if self.block_test_commands.len() > MAX_PATTERNS {
            return Err(
                tr!(es: "[agent_kit] block_test_commands admite hasta {MAX_PATTERNS} patrones", en: "[agent_kit] block_test_commands takes up to {MAX_PATTERNS} patterns"
                ),
            );
        }
        for p in &self.block_test_commands {
            if p.trim().is_empty() || p.contains('\0') || p.trim() == "$" {
                return Err(
                    tr!(es: "[agent_kit] block_test_commands: patrón inválido {p:?}", en: "[agent_kit] block_test_commands: invalid pattern {p:?}"
                    ),
                );
            }
        }
        Ok(())
    }
}

// lang:end

/// The language of the generated text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// Spanish.
    Es,
    /// English.
    En,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> AgentKitSettings {
        toml_like(text)
    }

    // The crate has no TOML parser; the server tests parse the real table. Here JSON stands in.
    fn toml_like(text: &str) -> AgentKitSettings {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn defaults_are_all_on_in_spanish() {
        let s = parse("{}");
        assert!(s.on() && s.has("hooks") && s.has("skill") && s.has("instructions"));
        assert_eq!(s.lang(), Lang::Es);
        s.validate().unwrap();
    }

    #[test]
    fn pieces_and_enabled_narrow_the_kit() {
        let s = parse(r#"{"pieces": ["skill"]}"#);
        assert!(s.has("skill") && !s.has("hooks"));
        assert!(!parse(r#"{"enabled": false}"#).has("skill"));
    }

    #[test]
    fn bad_values_are_named() {
        for (text, needle) in [
            (r#"{"language": "fr"}"#, "language"),
            (r#"{"pieces": ["magic"]}"#, "pieces"),
            (r#"{"block_test_commands": [" "]}"#, "block_test_commands"),
            (r#"{"block_test_commands": ["$"]}"#, "block_test_commands"),
        ] {
            let e = parse(text).validate().unwrap_err();
            assert!(e.contains(needle), "{text}: {e}");
        }
        assert!(serde_json::from_str::<AgentKitSettings>(r#"{"nope": 1}"#).is_err());
    }
}
