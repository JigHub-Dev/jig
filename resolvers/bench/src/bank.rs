//! `gen`: the bank of conflict packages. `build_case` is pure over in-memory data (testable without a
//! repository); `generate` feeds it from the history of the real project, read with `git` only.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use jig_resolver::{
    ChangeInfo, CommandsInfo, DiffItem, FileInput, PackageInput, SideInfo, SideInput,
    default_test_globs, test_paths, write_package,
};
use serde_json::{Value, json};

use crate::logic::rebuild_mine;

/// Trunk changes listed on the `theirs` side.
const MAX_TRUNK: usize = 8;
/// Largest file the package marks (as `jig-resolver` does).
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// A test file a pull request added or modified.
#[derive(Debug, Clone)]
pub struct TestFile {
    pub path: String,
    pub old: Option<Vec<u8>>,
    pub new: Vec<u8>,
}

/// A pull request that landed on the trunk between A and B and touched a clashing path.
#[derive(Debug, Clone)]
pub struct TrunkPr {
    pub number: u64,
    pub title: String,
    /// Position in the first-parent chain (what `jig` would call its `@N`).
    pub pos: u64,
    pub tests: Vec<TestFile>,
}

/// One shared file: S = at A's parent, P = at B's parent, R = what B landed.
#[derive(Debug, Clone)]
pub struct FileCase {
    pub path: String,
    pub s: Option<Vec<u8>>,
    pub p: Option<Vec<u8>>,
    pub r: Option<Vec<u8>>,
}

/// Everything one case is made of.
#[derive(Debug, Clone)]
pub struct CaseSpec {
    pub a: u64,
    pub b: u64,
    pub title_a: String,
    pub title_b: String,
    pub base_tx: u64,
    pub tip_tx: u64,
    pub files: Vec<FileCase>,
    pub mine_tests: Vec<TestFile>,
    /// Newest first.
    pub trunk: Vec<TrunkPr>,
}

/// What `build_case` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaseOutcome {
    pub generated: bool,
    pub reproduced: Vec<String>,
    /// `(path, reason)`.
    pub not_reproduced: Vec<(String, String)>,
}

/// The case folder name.
pub fn case_name(a: u64, b: u64) -> String {
    format!("pr{a}-pr{b}")
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
}

/// Writes `<cases>/pr<A>-pr<B>/` (package, expected, case.json) when at least one file is reproducible.
pub fn build_case(cases: &Path, spec: &CaseSpec) -> io::Result<CaseOutcome> {
    let mut outcome = CaseOutcome::default();
    let mut files = Vec::new();
    let mut expected = Vec::new();
    let mut sorted: Vec<&FileCase> = spec.files.iter().collect();
    sorted.sort_by(|x, y| x.path.cmp(&y.path));
    for f in sorted {
        let (Some(s), Some(p), Some(r)) = (&f.s, &f.p, &f.r) else {
            outcome
                .not_reproduced
                .push((f.path.clone(), "missing_version".into()));
            continue;
        };
        if ![s, p, r].iter().all(|b| is_text(b) && b.len() <= MAX_BYTES) {
            outcome
                .not_reproduced
                .push((f.path.clone(), "binary_or_large".into()));
            continue;
        }
        match rebuild_mine(s, p, r) {
            Ok(mine) => {
                outcome.reproduced.push(f.path.clone());
                expected.push((f.path.clone(), r.clone()));
                files.push(FileInput {
                    path: f.path.clone(),
                    kind: "modify_modify".into(),
                    rule: "lines".into(),
                    base: Some(s.clone()),
                    mine: Some(mine),
                    theirs: Some(p.clone()),
                    keys: Vec::new(),
                    note: None,
                });
            }
            Err(why) => outcome
                .not_reproduced
                .push((f.path.clone(), why.to_string())),
        }
    }
    if files.is_empty() {
        return Ok(outcome);
    }
    let name = case_name(spec.a, spec.b);
    let dir = cases.join(&name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    let package = dir.join("package");
    std::fs::create_dir_all(&package)?;
    let clashing: BTreeSet<&str> = outcome.reproduced.iter().map(String::as_str).collect();

    // The tree the resolver works in: only the test files each side touched. The trunk's go in oldest
    // first, B's last, so a path both touched keeps B's version (the tree is trunk plus the author's change).
    let put = |t: &TestFile| -> io::Result<()> {
        let target = package.join(&t.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, &t.new)
    };
    for pr in spec.trunk.iter().rev() {
        pr.tests.iter().try_for_each(put)?;
    }
    spec.mine_tests.iter().try_for_each(put)?;

    let diffs = |tests: Vec<&TestFile>| -> Vec<DiffItem> {
        tests
            .into_iter()
            .filter(|t| !clashing.contains(t.path.as_str()))
            .map(|t| DiffItem {
                path: t.path.clone(),
                old: t.old.clone(),
                new: Some(t.new.clone()),
            })
            .collect()
    };
    let names = |tests: Vec<&TestFile>| -> Vec<String> {
        tests
            .into_iter()
            .map(|t| t.path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    let trunk_tests = || {
        spec.trunk
            .iter()
            .flat_map(|pr| pr.tests.iter())
            .collect::<Vec<_>>()
    };
    let mine_tests = || spec.mine_tests.iter().collect::<Vec<_>>();
    let tests_mine = names(mine_tests());
    let tests_theirs = names(trunk_tests());

    let newest = spec.trunk.first();
    let mine = SideInfo {
        folder: Some(format!("pr-{}", spec.b)),
        agent: format!("pr-{}", spec.b),
        task: spec.title_b.clone(),
        motive: spec.title_b.clone(),
        changes: vec![ChangeInfo {
            tx: None,
            agent: format!("pr-{}", spec.b),
            task: spec.title_b.clone(),
            motive: spec.title_b.clone(),
        }],
        tests: tests_mine.clone(),
        diff: String::new(),
    };
    let theirs = SideInfo {
        folder: None,
        agent: newest.map_or_else(|| format!("pr-{}", spec.a), |p| format!("pr-{}", p.number)),
        task: newest.map_or_else(|| spec.title_a.clone(), |p| p.title.clone()),
        motive: newest.map_or_else(|| spec.title_a.clone(), |p| p.title.clone()),
        changes: spec
            .trunk
            .iter()
            .map(|p| ChangeInfo {
                tx: Some(p.pos),
                agent: format!("pr-{}", p.number),
                task: p.title.clone(),
                motive: p.title.clone(),
            })
            .collect(),
        tests: tests_theirs.clone(),
        diff: String::new(),
    };
    let input = PackageInput {
        project: "example".into(),
        package_id: name.clone(),
        attempt: 1,
        max_attempts: 1,
        base_tx: spec.base_tx,
        tip_tx: spec.tip_tx,
        mine: SideInput {
            info: mine,
            extra_diffs: diffs(mine_tests()),
        },
        theirs: SideInput {
            info: theirs,
            extra_diffs: diffs(trunk_tests()),
        },
        files,
        commands: CommandsInfo::default(),
        previous: Vec::new(),
    };
    write_package(&package, &input)?;
    for (path, bytes) in &expected {
        let target = dir.join("expected").join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, bytes)?;
    }
    outcome.generated = true;
    let case = json!({
        "case": name,
        "a": spec.a,
        "b": spec.b,
        "titles": {"a": spec.title_a, "b": spec.title_b},
        "paths": outcome.reproduced,
        "tests_mine": tests_mine,
        "tests_theirs": tests_theirs,
        "not_reproduced": outcome.not_reproduced.iter()
            .map(|(p, why)| json!({"path": p, "reason": why})).collect::<Vec<_>>(),
    });
    std::fs::write(dir.join("case.json"), serde_json::to_vec_pretty(&case)?)?;
    Ok(outcome)
}

/// Totals and listing of a generated bank.
pub fn index_json(cases: &[Value], pairs: usize, reproduced: usize, discarded: usize) -> Value {
    json!({
        "totals": {
            "pairs_with_overlap": pairs,
            "cases": cases.len(),
            "files_reproduced": reproduced,
            "files_not_reproduced": discarded,
        },
        "cases": cases,
    })
}

/// The short `GENERATED.md`.
pub fn generated_md(index: &Value) -> String {
    let t = &index["totals"];
    format!(
        "# Bank of conflict packages (generated, deterministic)\n\n\
         - pairs of concurrent pull requests with an `overlap` file: {}\n\
         - cases generated (at least one reproducible file): {}\n\
         - files reproduced: {}\n\
         - files not reproduced (merge cleanly once rebuilt, binary, or missing): {}\n\n\
         Each case folder holds `package/` (what the resolver gets), `expected/` (what landed, never given \
         to a resolver) and `case.json`.\n",
        t["pairs_with_overlap"], t["cases"], t["files_reproduced"], t["files_not_reproduced"]
    )
}

struct Git {
    dir: PathBuf,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Git {
    fn open(dir: &Path) -> io::Result<Git> {
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Git {
            dir: dir.to_path_buf(),
            child,
            stdin,
            stdout,
        })
    }

    fn run(&self, args: &[&str]) -> Vec<u8> {
        Command::new("git")
            .arg("--git-dir")
            .arg(&self.dir)
            .args(args)
            .output()
            .map(|o| o.stdout)
            .unwrap_or_default()
    }

    fn blob(&mut self, rev: &str, path: &str) -> Option<Vec<u8>> {
        writeln!(self.stdin, "{rev}:{path}").ok()?;
        self.stdin.flush().ok()?;
        let mut header = String::new();
        self.stdout.read_line(&mut header).ok()?;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() < 3 || parts[1] != "blob" {
            return None;
        }
        let size: usize = parts[2].parse().ok()?;
        let mut buf = vec![0u8; size + 1];
        self.stdout.read_exact(&mut buf).ok()?;
        buf.pop();
        Some(buf)
    }

    /// Paths a commit changed against its first parent, with their status letter.
    fn changed(&self, oid: &str) -> BTreeMap<String, char> {
        let raw = self.run(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            &format!("{oid}^1"),
            oid,
        ]);
        let mut parts = raw.split(|b| *b == 0).filter(|p| !p.is_empty());
        let mut out = BTreeMap::new();
        while let (Some(status), Some(path)) = (parts.next(), parts.next()) {
            out.insert(
                String::from_utf8_lossy(path).into_owned(),
                status[0] as char,
            );
        }
        out
    }
}

impl Drop for Git {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Pr {
    number: u64,
    title: String,
    oid: String,
    pos: u64,
}

fn read_json(path: &str) -> io::Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// Test files `pr` added or modified, with their content before and after.
fn pr_tests(
    git: &mut Git,
    cache: &mut HashMap<String, BTreeMap<String, char>>,
    pr: &Pr,
) -> Vec<TestFile> {
    let globs = default_test_globs();
    let changed = cache
        .entry(pr.oid.clone())
        .or_insert_with(|| git.changed(&pr.oid))
        .clone();
    let live = changed
        .iter()
        .filter(|(_, s)| **s != 'D')
        .map(|(p, _)| p.as_str());
    let mut out = Vec::new();
    for path in test_paths(live, &globs) {
        if let Some(new) = git.blob(&pr.oid, &path) {
            let old = git.blob(&format!("{}^1", pr.oid), &path);
            out.push(TestFile { path, old, new });
        }
    }
    out
}

/// `gen <git-dir> <prs.json> <files.json> <out-dir>`.
pub fn generate(args: &[String]) -> io::Result<()> {
    let [git_dir, prs_path, files_path, out_dir] = args else {
        return Err(io::Error::other(
            "usage: f3-bench gen <git-dir> <prs.json> <files.json> <out-dir>",
        ));
    };
    let out_dir = PathBuf::from(out_dir);
    let cases_dir = out_dir.join("cases");
    if cases_dir.exists() {
        std::fs::remove_dir_all(&cases_dir)?;
    }
    std::fs::create_dir_all(&cases_dir)?;
    let mut git = Git::open(Path::new(git_dir))?;
    let chain: Vec<String> =
        String::from_utf8_lossy(&git.run(&["rev-list", "--first-parent", "main"]))
            .lines()
            .map(str::to_string)
            .collect();
    let position: HashMap<&str, u64> = chain
        .iter()
        .enumerate()
        .map(|(i, c)| (c.as_str(), (chain.len() - i) as u64))
        .collect();
    let prs_json = read_json(prs_path)?;
    let mut prs: BTreeMap<u64, Pr> = BTreeMap::new();
    for p in prs_json
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["state"] == "MERGED")
    {
        let (Some(number), Some(oid)) = (p["number"].as_u64(), p["mergeCommit"]["oid"].as_str())
        else {
            continue;
        };
        if let Some(pos) = position.get(oid) {
            prs.insert(
                number,
                Pr {
                    number,
                    title: p["title"].as_str().unwrap_or_default().to_string(),
                    oid: oid.to_string(),
                    pos: *pos,
                },
            );
        }
    }
    let mut by_pos: Vec<&Pr> = prs.values().collect();
    by_pos.sort_by_key(|p| p.pos);

    // Pairs with an overlap file, and the clashing paths of each.
    let mut pairs: BTreeMap<(u64, u64), BTreeSet<String>> = BTreeMap::new();
    for row in read_json(files_path)?.as_array().into_iter().flatten() {
        if row["class"] != "overlap" {
            continue;
        }
        if let (Some(a), Some(b), Some(path)) =
            (row["a"].as_u64(), row["b"].as_u64(), row["path"].as_str())
        {
            pairs.entry((a, b)).or_default().insert(path.to_string());
        }
    }

    let mut cache: HashMap<String, BTreeMap<String, char>> = HashMap::new();
    let (mut listing, mut reproduced, mut discarded) = (Vec::new(), 0usize, 0usize);
    for ((a, b), paths) in &pairs {
        let (Some(pa), Some(pb)) = (prs.get(a), prs.get(b)) else {
            discarded += paths.len();
            continue;
        };
        let files: Vec<FileCase> = paths
            .iter()
            .map(|path| FileCase {
                path: path.clone(),
                s: git.blob(&format!("{}^1", pa.oid), path),
                p: git.blob(&format!("{}^1", pb.oid), path),
                r: git.blob(&pb.oid, path),
            })
            .collect();
        // The trunk changes between A and B (A included) that touched a clashing path, newest first.
        let mut trunk = Vec::new();
        for pr in by_pos
            .iter()
            .rev()
            .filter(|p| p.pos >= pa.pos && p.pos < pb.pos)
        {
            let changed = cache
                .entry(pr.oid.clone())
                .or_insert_with(|| git.changed(&pr.oid));
            if paths.iter().any(|p| changed.contains_key(p)) {
                trunk.push(TrunkPr {
                    number: pr.number,
                    title: pr.title.clone(),
                    pos: pr.pos,
                    tests: Vec::new(),
                });
            }
            if trunk.len() == MAX_TRUNK {
                break;
            }
        }
        for t in &mut trunk {
            let pr = &prs[&t.number];
            t.tests = pr_tests(&mut git, &mut cache, pr);
        }
        let spec = CaseSpec {
            a: *a,
            b: *b,
            title_a: pa.title.clone(),
            title_b: pb.title.clone(),
            base_tx: pa.pos - 1,
            tip_tx: pb.pos - 1,
            files,
            mine_tests: pr_tests(&mut git, &mut cache, pb),
            trunk,
        };
        let outcome = build_case(&cases_dir, &spec)?;
        reproduced += outcome.reproduced.len();
        discarded += outcome.not_reproduced.len();
        if outcome.generated {
            listing.push(json!({
                "case": case_name(*a, *b),
                "a": a,
                "b": b,
                "files": outcome.reproduced.len(),
                "not_reproduced": outcome.not_reproduced.len(),
            }));
        }
    }
    let index = index_json(&listing, pairs.len(), reproduced, discarded);
    std::fs::write(
        out_dir.join("index.json"),
        serde_json::to_vec_pretty(&index)?,
    )?;
    std::fs::write(out_dir.join("GENERATED.md"), generated_md(&index))?;
    print!("{}", generated_md(&index));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("f3-bench-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec() -> CaseSpec {
        let s = "a\nb\nc\nd\ne\nf\ng\n";
        let p = "a\nb\nC-trunk\nd\ne\nf\ng\n";
        let r = "a\nb\nC-b\nd\ne\nf\nG-b\n";
        let t = |path: &str, text: &str| TestFile {
            path: path.into(),
            old: None,
            new: text.as_bytes().to_vec(),
        };
        CaseSpec {
            a: 9,
            b: 12,
            title_a: "trunk change".into(),
            title_b: "my change".into(),
            base_tx: 4,
            tip_tx: 8,
            files: vec![
                FileCase {
                    path: "z/clean.txt".into(),
                    s: Some(b"a\nb\nc\nd\ne\nf\n".to_vec()),
                    p: Some(b"A\nb\nc\nd\ne\nf\n".to_vec()),
                    r: Some(b"A\nb\nc\nd\ne\nF\n".to_vec()),
                },
                FileCase {
                    path: "src/main.go".into(),
                    s: Some(s.into()),
                    p: Some(p.into()),
                    r: Some(r.into()),
                },
                FileCase {
                    path: "bin.dat".into(),
                    s: Some(vec![0, 1]),
                    p: Some(vec![0, 2]),
                    r: Some(vec![0, 3]),
                },
            ],
            mine_tests: vec![t("src/main_test.go", "func TestMine() {}\n")],
            trunk: vec![TrunkPr {
                number: 9,
                title: "trunk change".into(),
                pos: 5,
                tests: vec![t("src/other_test.go", "func TestTheirs() {}\n")],
            }],
        }
    }

    fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    out.insert(rel, std::fs::read(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    #[test]
    fn a_case_holds_the_package_the_truth_and_the_listing() {
        let dir = tmp("case");
        let outcome = build_case(&dir, &spec()).unwrap();
        assert!(outcome.generated);
        assert_eq!(outcome.reproduced, vec!["src/main.go"]);
        let rejected: Vec<_> = outcome
            .not_reproduced
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(rejected, vec!["bin.dat", "z/clean.txt"]);
        let case = dir.join("pr9-pr12");
        let marked = std::fs::read_to_string(case.join("package/src/main.go")).unwrap();
        assert!(marked.contains("<<<<<<< mine"), "{marked}");
        assert!(case.join("package/src/main_test.go").is_file());
        assert!(case.join("package/src/other_test.go").is_file());
        assert!(case.join("package/.jig/conflict/conflict.json").is_file());
        assert_eq!(
            std::fs::read_to_string(case.join("expected/src/main.go")).unwrap(),
            "a\nb\nC-b\nd\ne\nf\nG-b\n"
        );
        assert!(!case.join("package/expected").exists());
        let json: Value =
            serde_json::from_slice(&std::fs::read(case.join("case.json")).unwrap()).unwrap();
        assert_eq!(json["tests_theirs"][0], "src/other_test.go");
        assert_eq!(json["titles"]["b"], "my change");
        let package: Value = serde_json::from_slice(
            &std::fs::read(case.join("package/.jig/conflict/conflict.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(package["base_tx"], 4);
        assert_eq!(package["theirs"]["changes"][0]["tx"], 5);
        assert_eq!(package["mine"]["agent"], "pr-12");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pair_without_reproducible_files_makes_no_case() {
        let dir = tmp("none");
        let mut s = spec();
        s.files.retain(|f| f.path != "src/main.go");
        let outcome = build_case(&dir, &s).unwrap();
        assert!(!outcome.generated);
        assert!(!dir.join("pr9-pr12").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generation_is_deterministic() {
        let (one, two) = (tmp("det1"), tmp("det2"));
        let mut shuffled = spec();
        shuffled.files.reverse();
        build_case(&one, &spec()).unwrap();
        build_case(&two, &shuffled).unwrap();
        assert_eq!(tree(&one), tree(&two));
        let _ = std::fs::remove_dir_all(&one);
        let _ = std::fs::remove_dir_all(&two);
    }

    #[test]
    fn the_listing_counts_what_was_generated() {
        let index = index_json(&[json!({"case": "pr1-pr2"})], 3, 4, 5);
        assert_eq!(index["totals"]["cases"], 1);
        let md = generated_md(&index);
        assert!(md.contains("pairs of concurrent pull requests with an `overlap` file: 3"));
    }
}
