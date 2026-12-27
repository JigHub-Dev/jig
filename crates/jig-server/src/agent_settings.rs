//! The `[subagents]` and `[start]` sections of `jig.toml`, and the order of agent paths. The engine
//! reads them; what a sub-agent gets is in `subagent.rs`.

// lang:file

use jig_types::tr;
use serde::Deserialize;
use serde_json::{Value, json};

/// Types of sub-agent that only read: they get no folder.
pub const DEFAULT_READ_ONLY: [&str; 5] = [
    "Explore",
    "Plan",
    "web-fetch",
    "claude-code-guide",
    "statusline-setup",
];

/// `[subagents]` of `jig.toml`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubagentSettings {
    /// Off by default: nothing changes until the project asks for it.
    pub enabled: Option<bool>,
    /// `isolated` (default: a folder per agent) or `shared` (one folder, authorship recorded).
    pub mode: Option<String>,
    /// `draft` (default: the child sees the parent's draft) or `tip` (the child starts clean at the tip).
    pub inherit: Option<String>,
    /// Agent types that get no folder.
    pub read_only_types: Option<Vec<String>>,
    /// In shared mode, what happens when an agent edits a file another one claimed: `allow`, `warn` or `block`.
    pub on_foreign_edit: Option<String>,
}

impl SubagentSettings {
    /// Whether the project turned the feature on.
    pub fn on(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Whether children start clean at the tip instead of at the parent's draft.
    pub fn inherit_tip(&self) -> bool {
        self.inherit.as_deref() == Some("tip")
    }

    /// Checks the values; the message names the key.
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (key, value, allowed) in [
            ("mode", &self.mode, &["isolated", "shared"][..]),
            ("inherit", &self.inherit, &["draft", "tip"][..]),
            (
                "on_foreign_edit",
                &self.on_foreign_edit,
                &["allow", "warn", "block"][..],
            ),
        ] {
            if let Some(v) = value
                && !allowed.contains(&v.as_str())
            {
                return Err(tr!(
                        es: "[subagents] {key} debe ser {}, no {v:?}",
                        en: "[subagents] {key} must be {}, not {v:?}",
                    allowed.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// What the hooks read (`.jig/agent-kit.json`).
    pub fn for_hooks(&self) -> Value {
        json!({
            "enabled": self.on(),
            "mode": self.mode.as_deref().unwrap_or("isolated"),
            "inherit": if self.inherit_tip() { "tip" } else { "draft" },
            "read_only_types": self.read_only_types.clone().unwrap_or_else(|| DEFAULT_READ_ONLY.iter().map(|s| s.to_string()).collect()),
            "on_foreign_edit": self.on_foreign_edit.as_deref().unwrap_or("warn"),
        })
    }
}

/// `[start]` of `jig.toml`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StartSettings {
    /// What `start` does when the same identity already holds a busy folder for another task: `off`, `warn`
    /// (default) or `refuse`.
    pub one_busy_per_identity: Option<String>,
    /// What `land --task T` does when T is not the folder's task: `off`, `warn` (default) or `refuse`.
    pub task_mismatch: Option<String>,
}

impl StartSettings {
    /// The policy, `warn` unless set.
    pub fn policy(&self) -> &str {
        self.one_busy_per_identity.as_deref().unwrap_or("warn")
    }

    /// The task-mismatch policy, `warn` unless set.
    pub fn mismatch_policy(&self) -> &str {
        self.task_mismatch.as_deref().unwrap_or("warn")
    }

    /// Checks the values.
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (key, value) in [
            ("one_busy_per_identity", self.policy()),
            ("task_mismatch", self.mismatch_policy()),
        ] {
            if !matches!(value, "off" | "warn" | "refuse") {
                return Err(tr!(
                        es: "[start] {key} debe ser off, warn o refuse, no {value:?}",
                        en: "[start] {key} must be off, warn or refuse, not {value:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Whether `ancestor` is a proper ancestor of the agent path `path` (`a` of `a/b`).
pub fn is_ancestor(ancestor: &str, path: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}
