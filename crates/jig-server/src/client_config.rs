//! Files of a tree that a person's editor, agent or shell may run by themselves. A copy of a server's
//! project says so when one arrives or changes; it never holds anything back.

use std::collections::BTreeMap;
use std::sync::Mutex;

use jig_fs::{WriteOptions, write_atomic};
use jig_types::{Change, ChangeOp};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::project::Project;
use crate::util::Result;

/// What this copy already said, inside its project directory: path to content hash.
const SEEN_FILE: &str = "client-config.json";

/// The most paths one answer names.
const NAMED: usize = 50;

/// How soon `path` is run or read as instructions by tools outside jig (0 first: what runs by
/// itself), and `None` for every other file.
fn risk(path: &str) -> Option<u8> {
    // Some file systems do not tell `.Claude` from `.claude`, nor `.hu\u{17f}ky` from `.husky`: the
    // folding of `check_case_collisions`, over NFC. To become `jig_types::name_key` when it exists.
    let folded = path.nfc().collect::<String>().to_uppercase().to_lowercase();
    let parts: Vec<&str> = folded.split('/').collect();
    let (name, dirs) = parts.split_last()?;
    // A tool directory that is a link counts as much as what is inside one.
    let under = |d: &str| *name == d || dirs.contains(&d);
    let inside = |dir: &str, file: &str| *name == file && dirs.last() == Some(&dir);
    Some(match *name {
        ".envrc" | ".mcp.json" => 0,
        "settings.json" | "settings.local.json" if dirs.last() == Some(&".claude") => 0,
        _ if dirs.windows(2).any(|w| w == [".claude", "hooks"]) => 0,
        ".pre-commit-config.yaml" | ".gitconfig" => 2,
        _ if under(".githooks") || under(".husky") => 2,
        _ if inside(".vscode", "tasks.json") || *name == ".vscode" => 3,
        _ if under(".devcontainer") || *name == ".devcontainer.json" => 4,
        _ if inside(".cargo", "config.toml") || inside(".cargo", "config") || *name == ".cargo" => {
            5
        }
        _ if inside(".vscode", "settings.json") || inside(".vscode", "launch.json") => 6,
        _ if under(".claude") => 7,
        _ if under(".codex") => 8,
        _ if under(".cursor") => 9,
        _ if under(".idea") => 10,
        _ => return None,
    })
}

/// The paths one answer names, most dangerous first, and how many are left for a later one. Every
/// kind gets at least one name before any kind gets two.
fn pick(mut news: Vec<&String>) -> (Vec<&String>, usize) {
    news.sort_by_key(|path| (risk(path), (*path).clone()));
    let mut kinds = Vec::new();
    let (mut first, rest): (Vec<&String>, Vec<&String>) = news.iter().copied().partition(|path| {
        let new = !kinds.contains(&risk(path));
        kinds.push(risk(path));
        new
    });
    first.extend(rest);
    first.truncate(NAMED);
    first.sort_by_key(|path| (risk(path), (*path).clone()));
    let left = news.len() - first.len();
    (first, left)
}

/// One reader and writer of the record at a time.
static SEEN: Mutex<()> = Mutex::new(());

impl Project {
    fn seen_client_config(&self) -> BTreeMap<String, String> {
        std::fs::read(self.store.root_dir().join(SEEN_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn keep_client_config(&self, seen: &BTreeMap<String, String>) -> Result<()> {
        write_atomic(
            &self.store.root_dir().join(SEEN_FILE),
            &serde_json::to_vec(seen)?,
            WriteOptions::default(),
        )?;
        Ok(())
    }

    /// Adds `client_config` to `result` when the server's tree brings such a file, new or changed,
    /// that was not said before. Nothing for a project of this machine.
    pub(crate) fn note_client_config(&self, result: &mut Value) -> Result<()> {
        let Some(replica) = self.replica() else {
            return Ok(());
        };
        let _one = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let manifest = self.store.manifest_at(self.store.tip())?;
        let now: BTreeMap<String, String> = manifest
            .entries
            .iter()
            .filter(|(path, _)| risk(path.as_str()).is_some())
            .map(|(path, entry)| (path.as_str().to_string(), entry.hash.to_hex()))
            .collect();
        let before = self.seen_client_config();
        let mut seen = before.clone();
        seen.retain(|path, _| now.contains_key(path));
        let news: Vec<&String> = now
            .iter()
            .filter(|(path, hash)| seen.get(*path) != Some(*hash))
            .map(|(path, _)| path)
            .collect();
        let (named, left) = pick(news);
        // Only what is named counts as said: the rest comes with the next answer.
        for path in &named {
            seen.insert((*path).clone(), now[*path].clone());
        }
        if !named.is_empty()
            && let Some(map) = result.as_object_mut()
        {
            map.insert(
                "client_config".into(),
                json!({"server": replica.url, "paths": named, "more": left}),
            );
        }
        if seen == before {
            return Ok(());
        }
        self.keep_client_config(&seen)
    }

    /// What this machine sent itself is no news to it.
    pub(crate) fn own_client_config(&self, sent: &[Change]) -> Result<()> {
        let _one = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = self.seen_client_config();
        let mut changed = false;
        for change in sent {
            let entry = match &change.op {
                ChangeOp::Add(e) => e,
                ChangeOp::Modify { to, .. } => to,
                ChangeOp::Delete(_) => continue,
            };
            if risk(change.path.as_str()).is_some() {
                seen.insert(change.path.as_str().to_string(), entry.hash.to_hex());
                changed = true;
            }
        }
        if changed {
            self.keep_client_config(&seen)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{NAMED, pick, risk};

    #[test]
    fn the_files_tools_run_by_themselves_are_recognized() {
        for path in [
            ".claude/settings.json",
            ".claude/commands/x.md",
            "web/.Claude/agents/a.md",
            ".claude",
            ".mcp.json",
            ".mcp.j\u{17f}on",
            ".cursor/rules",
            ".vscode/tasks.json",
            ".v\u{17f}code/tasks.json",
            ".vscode/settings.json",
            ".vscode/launch.json",
            ".vscode",
            "a/.envrc",
            ".githooks/pre-commit",
            ".husky/pre-push",
            ".hu\u{17f}ky/pre-push",
            ".gitconfig",
            ".pre-commit-config.yaml",
            ".cargo/config.toml",
            ".devcontainer/devcontainer.json",
            ".codex/config.toml",
            ".idea/workspace.xml",
        ] {
            assert!(risk(path).is_some(), "{path}");
        }
        for path in [
            "src/main.rs",
            ".vscode/extensions.json",
            "tasks.json",
            "config.toml",
            "claude/settings.json",
            "docs/envrc",
            ".gitignore",
        ] {
            assert!(risk(path).is_none(), "{path}");
        }
    }

    #[test]
    fn many_harmless_files_cannot_push_a_dangerous_one_out_of_the_warning() {
        let mut all: Vec<String> = (0..80)
            .map(|i| format!(".claude/commands/{i:02}.md"))
            .collect();
        all.extend([".husky/pre-push", ".envrc", ".idea/x.xml", ".mcp.json"].map(String::from));
        let (named, left) = pick(all.iter().collect());
        assert_eq!((named.len(), left), (NAMED, all.len() - NAMED));
        assert_eq!(named[..3], [".envrc", ".mcp.json", ".husky/pre-push"]);
        for first in [
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks/x.sh",
        ] {
            assert!(risk(first) < risk(".claude/commands/a.md"), "{first}");
            assert_eq!(risk(first), risk(".mcp.json"), "{first}");
        }
        assert_eq!(named[NAMED - 1], ".idea/x.xml");
    }
}
