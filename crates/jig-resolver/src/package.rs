//! Writing a conflict package (contract F3 §A.3): the conflicted files with their marks, the three
//! versions of each, the two sides' diffs, `conflict.json` and `RESOLVER.md`.

use std::io;
use std::path::Path;

use jig_core::{ConflictHunk, Merge3, merge3_lines, merge3_lines_marked};
use jig_types::Hash;

use crate::doc::render_resolver_md;
use crate::types::{
    AttemptReport, CONFLICT_DIR, CommandsInfo, ConflictPackage, FileInfo, HunkInfo, HunkSide,
    SCHEMA, SideInfo, VersionInfo,
};
use crate::unidiff::{is_text, unified_diff};

/// Lines of each side listed per clashing stretch in `conflict.json` (the files hold the rest).
const MAX_LINES: usize = 12;
/// Clashing stretches listed per file.
const MAX_HUNKS: usize = 8;
/// Bytes of one listed line.
const MAX_LINE_BYTES: usize = 240;
/// Files larger than this are not marked (they are not merged by content either).
const MAX_MARKED_BYTES: usize = 4 * 1024 * 1024;

/// A conflicted path with the exact content of each side (`None`: the file is absent there).
#[derive(Debug, Clone)]
pub struct FileInput {
    /// The project path.
    pub path: String,
    /// `modify_modify`, `add_add`, `modify_delete` or `delete_modify`.
    pub kind: String,
    /// The merge rule that ran.
    pub rule: String,
    /// The common ancestor.
    pub base: Option<Vec<u8>>,
    /// The folder's version.
    pub mine: Option<Vec<u8>>,
    /// The trunk's version.
    pub theirs: Option<Vec<u8>>,
    /// Clashing JSON keys, when the rule found some.
    pub keys: Vec<String>,
    /// A remark from the merge.
    pub note: Option<String>,
}

/// A file a side touched besides the conflicted ones (its tests), for the side's diff.
#[derive(Debug, Clone)]
pub struct DiffItem {
    /// The project path.
    pub path: String,
    /// Before the side's change.
    pub old: Option<Vec<u8>>,
    /// After it.
    pub new: Option<Vec<u8>>,
}

/// A side of the package.
#[derive(Debug, Clone)]
pub struct SideInput {
    /// Who, what for and which changes (`diff` is filled in by [`write_package`]).
    pub info: SideInfo,
    /// The side's test files, with their content before and after.
    pub extra_diffs: Vec<DiffItem>,
}

/// Everything a package is made of.
#[derive(Debug, Clone)]
pub struct PackageInput {
    /// Project name.
    pub project: String,
    /// Unique id of the package.
    pub package_id: String,
    /// 1-based attempt.
    pub attempt: u32,
    /// Attempts allowed.
    pub max_attempts: u32,
    /// Trunk version the change started from.
    pub base_tx: u64,
    /// Trunk version it must be joined with.
    pub tip_tx: u64,
    /// The folder that wants to land.
    pub mine: SideInput,
    /// The trunk.
    pub theirs: SideInput,
    /// The conflicted paths.
    pub files: Vec<FileInput>,
    /// The commands the result must pass.
    pub commands: CommandsInfo,
    /// Earlier attempts.
    pub previous: Vec<AttemptReport>,
}

fn clip(line: &str) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line.to_string();
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

fn side(start: usize, count: usize, lines: &[String]) -> HunkSide {
    HunkSide {
        start,
        count,
        lines: lines.iter().take(MAX_LINES).map(|l| clip(l)).collect(),
    }
}

fn hunk_info(h: &ConflictHunk, base_lines: &[String]) -> HunkInfo {
    HunkInfo {
        base: side(h.base.start, h.base.count, base_lines),
        mine: side(h.mine.start, h.mine.count, &h.mine_lines),
        theirs: side(h.theirs.start, h.theirs.count, &h.theirs_lines),
    }
}

fn version(
    dir: &Path,
    index: usize,
    name: &str,
    bytes: Option<&[u8]>,
) -> io::Result<Option<VersionInfo>> {
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let rel = format!("{CONFLICT_DIR}/files/{index}/{name}");
    std::fs::write(dir.join(&rel), bytes)?;
    Ok(Some(VersionInfo {
        file: rel,
        size: bytes.len() as u64,
        hash: Hash::of(bytes).to_hex(),
    }))
}

/// The lines of the base stretch a hunk covers, as text.
fn base_stretch(base: &[u8], h: &ConflictHunk) -> Vec<String> {
    jig_core::split_lines(base)
        .iter()
        .skip(h.base.start.saturating_sub(1))
        .take(h.base.count)
        .map(|l| {
            let t = l.strip_suffix(b"\n").unwrap_or(l);
            String::from_utf8_lossy(t.strip_suffix(b"\r").unwrap_or(t)).into_owned()
        })
        .collect()
}

/// Whether `rel`, or a directory on the way to it, is a symbolic link.
fn through_link(root: &Path, rel: &str) -> bool {
    let mut at = root.to_path_buf();
    rel.split('/').any(|part| {
        at.push(part);
        std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// Writes the package into `root`, which must already hold the project tree the resolver is to
/// leave resolved. Conflicted text files are overwritten with their conflict marks; everything
/// else goes under `root/.jig/conflict/`. Returns what `conflict.json` holds.
pub fn write_package(root: &Path, input: &PackageInput) -> io::Result<ConflictPackage> {
    let cdir = root.join(CONFLICT_DIR);
    for sub in ["files", "sides", "attempts"] {
        std::fs::create_dir_all(cdir.join(sub))?;
    }
    std::fs::create_dir_all(root.join(".jig").join("tmp"))?;
    let mut files = Vec::new();
    for (index, f) in input.files.iter().enumerate() {
        std::fs::create_dir_all(cdir.join("files").join(index.to_string()))?;
        let base = f.base.as_deref();
        let (mine, theirs) = (f.mine.as_deref(), f.theirs.as_deref());
        let all_text = [base, mine, theirs]
            .iter()
            .flatten()
            .all(|b| is_text(b) && b.len() <= MAX_MARKED_BYTES);
        let mut hunks = Vec::new();
        let mut text = false;
        // The tree may hold a link there or above: writing through it would leave the package.
        let own = matches!(jig_fs::Names::default().aliased(root, &f.path), Ok(None));
        let marks = all_text && own && !through_link(root, &f.path);
        if let (Some(m), Some(t), true) = (mine, theirs, marks) {
            let b = base.unwrap_or(&[]);
            if let Some(marked) = merge3_lines_marked(b, m, t) {
                let target = root.join(&f.path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, marked)?;
                text = true;
                if let Merge3::Conflict(found) = merge3_lines(b, m, t) {
                    hunks = found
                        .iter()
                        .take(MAX_HUNKS)
                        .map(|h| hunk_info(h, &base_stretch(b, h)))
                        .collect();
                }
            }
        }
        files.push(FileInfo {
            index,
            path: f.path.clone(),
            kind: f.kind.clone(),
            rule: f.rule.clone(),
            text,
            base: version(root, index, "base", base)?,
            mine: version(root, index, "mine", mine)?,
            theirs: version(root, index, "theirs", theirs)?,
            hunks,
            keys: f.keys.clone(),
            note: f.note.clone(),
        });
    }
    let diff_of = |side: &SideInput, mine: bool| -> String {
        let mut out = String::new();
        for f in &input.files {
            let now = if mine {
                f.mine.as_deref()
            } else {
                f.theirs.as_deref()
            };
            out.push_str(&unified_diff(&f.path, f.base.as_deref(), now));
            out.push('\n');
        }
        for item in &side.extra_diffs {
            out.push_str(&unified_diff(
                &item.path,
                item.old.as_deref(),
                item.new.as_deref(),
            ));
            out.push('\n');
        }
        out
    };
    let mut package = ConflictPackage {
        schema: SCHEMA,
        project: input.project.clone(),
        package_id: input.package_id.clone(),
        attempt: input.attempt,
        max_attempts: input.max_attempts,
        base_tx: input.base_tx,
        tip_tx: input.tip_tx,
        mine: input.mine.info.clone(),
        theirs: input.theirs.info.clone(),
        files,
        commands: input.commands.clone(),
        previous_attempts: input.previous.clone(),
        verdict_file: format!("{CONFLICT_DIR}/verdict.json"),
    };
    package.mine.diff = format!("{CONFLICT_DIR}/sides/mine.diff");
    package.theirs.diff = format!("{CONFLICT_DIR}/sides/theirs.diff");
    std::fs::write(root.join(&package.mine.diff), diff_of(&input.mine, true))?;
    std::fs::write(
        root.join(&package.theirs.diff),
        diff_of(&input.theirs, false),
    )?;
    for report in &input.previous {
        std::fs::write(
            cdir.join("attempts")
                .join(format!("{}.json", report.attempt)),
            serde_json::to_vec_pretty(report)?,
        )?;
    }
    std::fs::write(
        cdir.join("conflict.json"),
        serde_json::to_vec_pretty(&package)?,
    )?;
    std::fs::write(cdir.join("RESOLVER.md"), render_resolver_md(&package))?;
    Ok(package)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_on_the_way_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
        assert!(through_link(dir.path(), "link") && through_link(dir.path(), "link/hosts"));
        assert!(!through_link(dir.path(), "real/new"));
    }

    fn side_info(agent: &str, task: &str, motive: &str, tx: Option<u64>) -> SideInfo {
        SideInfo {
            folder: None,
            agent: agent.into(),
            task: task.into(),
            motive: motive.into(),
            changes: vec![crate::types::ChangeInfo {
                tx,
                agent: agent.into(),
                task: task.into(),
                motive: motive.into(),
                notes: Some("porque sí\nsegunda línea".into()),
                links: vec!["follows @3".into()],
            }],
            tests: vec![format!("{agent}_test.rs")],
            diff: String::new(),
        }
    }

    pub(crate) fn sample() -> PackageInput {
        PackageInput {
            project: "demo".into(),
            package_id: "pkg-1".into(),
            attempt: 1,
            max_attempts: 2,
            base_tx: 4,
            tip_tx: 7,
            mine: SideInput {
                info: side_info("a2", "añadir B", "pone B", None),
                extra_diffs: vec![DiffItem {
                    path: "a2_test.rs".into(),
                    old: None,
                    new: Some(b"fn t() {}\n".to_vec()),
                }],
            },
            theirs: SideInput {
                info: side_info("a1", "añadir A", "pone A", Some(6)),
                extra_diffs: Vec::new(),
            },
            files: vec![FileInput {
                path: "src/a.rs".into(),
                kind: "modify_modify".into(),
                rule: "lines".into(),
                base: Some(b"1\n2\n3\n".to_vec()),
                mine: Some(b"1\nB\n3\n".to_vec()),
                theirs: Some(b"1\nA\n3\n".to_vec()),
                keys: Vec::new(),
                note: None,
            }],
            commands: CommandsInfo {
                check: Some("true".into()),
                test: Some("true".into()),
                side_test: None,
            },
            previous: Vec::new(),
        }
    }

    #[test]
    fn the_package_holds_marks_versions_diffs_json_and_instructions() {
        let root = tempfile::tempdir().unwrap();
        let input = sample();
        let package = write_package(root.path(), &input).unwrap();
        let read = |p: &str| std::fs::read_to_string(root.path().join(p)).unwrap();
        assert_eq!(
            read("src/a.rs"),
            "1\n<<<<<<< mine\nB\n||||||| base\n2\n=======\nA\n>>>>>>> theirs\n3\n"
        );
        assert_eq!(read(".jig/conflict/files/0/base"), "1\n2\n3\n");
        assert_eq!(read(".jig/conflict/files/0/mine"), "1\nB\n3\n");
        assert_eq!(read(".jig/conflict/files/0/theirs"), "1\nA\n3\n");
        let f = &package.files[0];
        assert!(f.text);
        assert_eq!(f.hunks[0].mine.lines, vec!["B"]);
        assert_eq!(f.hunks[0].theirs.lines, vec!["A"]);
        assert_eq!(f.hunks[0].base.lines, vec!["2"]);
        let mine_diff = read(".jig/conflict/sides/mine.diff");
        assert!(
            mine_diff.contains("+B") && mine_diff.contains("a2_test.rs"),
            "{mine_diff}"
        );
        assert!(read(".jig/conflict/sides/theirs.diff").contains("+A"));
        let json: serde_json::Value =
            serde_json::from_str(&read(".jig/conflict/conflict.json")).unwrap();
        assert_eq!(json["schema"], 1);
        assert_eq!(json["mine"]["task"], "añadir B");
        assert_eq!(json["theirs"]["changes"][0]["tx"], 6);
        assert_eq!(json["mine"]["tests"][0], "a2_test.rs");
        assert_eq!(json["verdict_file"], ".jig/conflict/verdict.json");
        let md = read(".jig/conflict/RESOLVER.md");
        for needle in [
            "añadir B",
            "pone A",
            "src/a.rs",
            "verdict.json",
            "a1_test.rs",
            "no puedo",
        ] {
            assert!(md.contains(needle), "RESOLVER.md lacks {needle:?}:\n{md}");
        }
    }

    #[test]
    fn binary_files_and_deletions_are_not_marked() {
        let root = tempfile::tempdir().unwrap();
        let mut input = sample();
        input.files = vec![
            FileInput {
                path: "img.bin".into(),
                kind: "modify_modify".into(),
                rule: "file".into(),
                base: Some(vec![0, 1]),
                mine: Some(vec![0, 2]),
                theirs: Some(vec![0, 3]),
                keys: Vec::new(),
                note: None,
            },
            FileInput {
                path: "gone.rs".into(),
                kind: "modify_delete".into(),
                rule: "file".into(),
                base: Some(b"x\n".to_vec()),
                mine: Some(b"y\n".to_vec()),
                theirs: None,
                keys: Vec::new(),
                note: None,
            },
        ];
        std::fs::write(root.path().join("img.bin"), [0, 2]).unwrap();
        std::fs::write(root.path().join("gone.rs"), "y\n").unwrap();
        let package = write_package(root.path(), &input).unwrap();
        assert!(!package.files[0].text && !package.files[1].text);
        assert_eq!(
            std::fs::read(root.path().join("img.bin")).unwrap(),
            vec![0, 2]
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("gone.rs")).unwrap(),
            "y\n"
        );
        assert!(package.files[1].theirs.is_none());
    }

    #[test]
    fn previous_attempts_are_written_for_the_next_resolver() {
        let root = tempfile::tempdir().unwrap();
        let mut input = sample();
        input.attempt = 2;
        input.previous = vec![AttemptReport {
            attempt: 1,
            outcome: "rejected".into(),
            reason: "tests_failed".into(),
            detail: "boom".into(),
            verdict: Some("resuelto".into()),
            explanation: "lo intenté".into(),
            duration_ms: 5,
            ignored_paths: Vec::new(),
            sandbox: "on".into(),
            side: Some("mine".into()),
            diag: None,
        }];
        let package = write_package(root.path(), &input).unwrap();
        assert_eq!(package.previous_attempts.len(), 1);
        let md = std::fs::read_to_string(root.path().join(".jig/conflict/RESOLVER.md")).unwrap();
        assert!(
            md.contains("tests_failed") && md.contains("lo intenté"),
            "{md}"
        );
        assert!(root.path().join(".jig/conflict/attempts/1.json").is_file());
    }
}
