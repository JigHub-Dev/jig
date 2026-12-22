//! Paths jig itself generates in a working folder (the agent kit, contract F6 §1.1). They are listed in
//! `<folder>/.jig/generated-ignore`, one relative path per line (a trailing `/` means a directory), and are
//! never photographed or landed, whatever the project's own ignore files say.

use std::collections::HashSet;
use std::path::Path;

/// The generated paths of one folder.
#[derive(Debug, Default)]
pub(crate) struct Generated {
    files: HashSet<String>,
    dirs: Vec<String>,
}

impl Generated {
    /// Reads the list; a missing or unreadable file is an empty list.
    pub(crate) fn load(folder: &Path) -> Generated {
        let mut g = Generated::default();
        let Ok(text) = std::fs::read_to_string(folder.join(".jig").join("generated-ignore")) else {
            return g;
        };
        for line in text.lines().map(str::trim) {
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with('/')
                || line.contains("..")
            {
                continue;
            }
            match line.strip_suffix('/') {
                Some(dir) => g.dirs.push(dir.to_string()),
                None => {
                    g.files.insert(line.to_string());
                }
            }
        }
        g
    }

    /// Whether `rel` (a `/`-separated path relative to the folder) is generated or below a generated directory.
    pub(crate) fn covers(&self, rel: &str) -> bool {
        self.files.contains(rel)
            || self.dirs.iter().any(|d| {
                rel == d
                    || rel
                        .strip_prefix(d.as_str())
                        .is_some_and(|r| r.starts_with('/'))
            })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_directories_are_covered_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".jig")).unwrap();
        std::fs::write(
            dir.path().join(".jig").join("generated-ignore"),
            "# c\n.claude/settings.local.json\n.claude/skills/jig-agent-kit/\n/abs\n../x\n",
        )
        .unwrap();
        let g = Generated::load(dir.path());
        assert!(g.covers(".claude/settings.local.json"));
        assert!(g.covers(".claude/skills/jig-agent-kit"));
        assert!(g.covers(".claude/skills/jig-agent-kit/SKILL.md"));
        assert!(!g.covers(".claude/skills/jig-agent-kit-2/SKILL.md"));
        assert!(!g.covers(".claude/settings.json"));
        assert!(!g.covers("abs") && !g.covers("x"));
        assert!(Generated::load(Path::new("/nonexistent")).is_empty());
    }
}
