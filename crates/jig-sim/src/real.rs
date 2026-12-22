//! A run on a real project: a clone of a Go + Next.js monorepo with its installed dependencies.
//!
//! Each repetition uses a fresh jig home under the lab directory: import the project with its
//! directory as the template, create three folders (they come with `node_modules`), edit a Go file,
//! a TypeScript file and a messages JSON in each, run a cheap command with `jig test`, land the three
//! changes one after another (the others `jig sync` first), export the tip and compare it with the
//! expected tree. Timings and disk use are measured on the way.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use jig_types::Hash;
use serde_json::{Value, json};

use crate::cmd::Jig;
use crate::daemon::Daemon;
use crate::synth::{diff_trees, tree_hashes};

/// The project name used in the run.
const PROJECT: &str = "example";
/// A kept lab home must be smaller than this many kilobytes.
const KEEP_LIMIT_KB: u64 = 2 * 1024 * 1024;

/// Where the source copy is and how many times to repeat the run.
#[derive(Debug, Clone)]
pub struct RealConfig {
    /// The lab copy of the project (never the original).
    pub source: PathBuf,
    /// How many repetitions, each with a fresh home.
    pub repetitions: usize,
}

/// The lab directory: `JIG_LAB` when set, else `<repo>/lab`.
pub fn lab_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("JIG_LAB") {
        return PathBuf::from(dir);
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab")
}

impl RealConfig {
    /// The default run: the lab copy `lab/example-a`, three repetitions (`JIG_SIM_REAL_REPS` overrides).
    pub fn standard() -> RealConfig {
        RealConfig {
            source: lab_dir().join("example-a"),
            repetitions: std::env::var("JIG_SIM_REAL_REPS")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(3),
        }
    }
}

/// Measurements of one repetition (seconds unless the name says otherwise).
#[derive(Debug, Default, Clone)]
pub struct Repetition {
    /// Cloning the source directory (`cp -c`) so a `jig.toml` can be added without touching the lab copy.
    pub prepare_s: f64,
    /// `jig import --template`.
    pub import_s: f64,
    /// Files in `@1`.
    pub import_files: u64,
    /// `jig start` for each of the three new folders.
    pub create_s: Vec<f64>,
    /// `jig start` that reuses a released folder.
    pub reuse_s: f64,
    /// A photo with an empty stat cache (every file hashed).
    pub photo_cold_s: f64,
    /// A photo of an unchanged folder.
    pub photo_warm_s: f64,
    /// A photo after the three edits.
    pub photo_incremental_s: f64,
    /// `jig test -- go build ./...` in each folder.
    pub test_s: Vec<f64>,
    /// `jig sync` in folders 2 and 3 after a land.
    pub sync_s: Vec<f64>,
    /// `jig land` in each folder (it runs the project's `check`: `go build ./...`).
    pub land_s: Vec<f64>,
    /// `jig export @tip`.
    pub export_s: f64,
    /// `pnpm exec tsc --version` in the folder's `web` directory.
    pub pnpm_s: f64,
    /// Volume free space consumed by each folder creation, in MB (clone-aware).
    pub create_disk_mb: Vec<f64>,
    /// `du` of the jig home in MB.
    pub home_du_mb: f64,
    /// `du` of each folder in MB (clones counted in full).
    pub folder_du_mb: Vec<f64>,
    /// `du` of the template in MB (clones counted in full).
    pub template_du_mb: f64,
    /// Free space consumed by the whole repetition (clone-aware), in MB.
    pub total_disk_mb: f64,
}

/// What a real-project run found.
#[derive(Debug)]
pub struct RealReport {
    /// One entry per repetition.
    pub repetitions: Vec<Repetition>,
    /// Everything that went wrong; empty for a clean run.
    pub violations: Vec<String>,
    /// The lab home that was kept (under 2 GB), if any.
    pub kept_home: Option<PathBuf>,
}

fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    if v.is_empty() { 0.0 } else { v[v.len() / 2] }
}

impl fmt::Display for RealReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reps = &self.repetitions;
        let line = |f: &mut fmt::Formatter<'_>,
                    name: &str,
                    get: &dyn Fn(&Repetition) -> Vec<f64>,
                    unit: &str| {
            let all: Vec<Vec<f64>> = reps.iter().map(get).collect();
            let flat: Vec<f64> = all.iter().flatten().copied().collect();
            let each: Vec<String> = all
                .iter()
                .map(|v| {
                    v.iter()
                        .map(|x| format!("{x:.2}"))
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .collect();
            writeln!(
                f,
                "  {name:<34} median {:>8.2} {unit}   by repetition: {}",
                median(&flat),
                each.join("  ")
            )
        };
        writeln!(f, "real project: {} repetitions", reps.len())?;
        line(f, "prepare source clone", &|r| vec![r.prepare_s], "s")?;
        line(f, "import (@1, template)", &|r| vec![r.import_s], "s")?;
        line(f, "create folder (new, x3)", &|r| r.create_s.clone(), "s")?;
        line(f, "start (reused folder)", &|r| vec![r.reuse_s], "s")?;
        line(f, "photo, empty stat cache", &|r| vec![r.photo_cold_s], "s")?;
        line(f, "photo, nothing changed", &|r| vec![r.photo_warm_s], "s")?;
        line(
            f,
            "photo, 3 files edited",
            &|r| vec![r.photo_incremental_s],
            "s",
        )?;
        line(f, "jig test -- go build (x3)", &|r| r.test_s.clone(), "s")?;
        line(f, "jig sync (folders 2, 3)", &|r| r.sync_s.clone(), "s")?;
        line(f, "jig land + check (x3)", &|r| r.land_s.clone(), "s")?;
        line(f, "jig export @tip", &|r| vec![r.export_s], "s")?;
        line(f, "pnpm exec tsc --version", &|r| vec![r.pnpm_s], "s")?;
        line(
            f,
            "disk per new folder (df delta)",
            &|r| r.create_disk_mb.clone(),
            "MB",
        )?;
        line(f, "disk per folder (du)", &|r| r.folder_du_mb.clone(), "MB")?;
        line(
            f,
            "disk of the template (du)",
            &|r| vec![r.template_du_mb],
            "MB",
        )?;
        line(f, "disk of JIG_HOME (du)", &|r| vec![r.home_du_mb], "MB")?;
        line(
            f,
            "disk of the whole run (df delta)",
            &|r| vec![r.total_disk_mb],
            "MB",
        )?;
        writeln!(
            f,
            "  import files: {}",
            reps.first().map_or(0, |r| r.import_files)
        )?;
        match &self.kept_home {
            Some(p) => writeln!(f, "  kept lab home: {}", p.display())?,
            None => writeln!(f, "  no lab home kept")?,
        }
        if !self.violations.is_empty() {
            writeln!(f, "  VIOLATIONS: {}", self.violations.len())?;
        }
        Ok(())
    }
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// `du -sk path` in kilobytes (allocated blocks; APFS clones are counted in full).
fn du_kb(path: &Path) -> u64 {
    Command::new("du")
        .arg("-sk")
        .arg(path)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().next().and_then(|n| n.parse().ok()))
        .unwrap_or(0)
}

/// Free kilobytes on the volume holding `path` (what clones really cost shows up here).
fn free_kb(path: &Path) -> u64 {
    Command::new("df")
        .arg("-k")
        .arg(path)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            s.lines()
                .nth(1)
                .and_then(|l| l.split_whitespace().nth(3).and_then(|n| n.parse().ok()))
        })
        .unwrap_or(0)
}

fn mb(kb: u64) -> f64 {
    kb as f64 / 1024.0
}

/// Deletes `dir` only if it is a direct child of the lab directory named `home-*`.
pub fn remove_lab_home(dir: &Path) {
    let Ok(lab) = std::fs::canonicalize(lab_dir()) else {
        return;
    };
    let Ok(target) = std::fs::canonicalize(dir) else {
        return;
    };
    let named = target
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("home-"));
    assert!(
        target.parent() == Some(lab.as_path()) && named,
        "refusing to delete {}: not a home-* directory directly under {}",
        target.display(),
        lab.display()
    );
    let _ = std::fs::remove_dir_all(&target);
}

fn walk(root: &Path, rel: &str, skip: &dyn Fn(&str) -> bool, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = format!("{rel}/{name}");
        if skip(&child) {
            continue;
        }
        match entry.file_type() {
            Ok(t) if t.is_dir() => walk(root, &child, skip, out),
            Ok(t) if t.is_file() => out.push(child),
            _ => {}
        }
    }
}

fn candidates(root: &Path, rel: &str, keep: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let skip =
        |p: &str| p.ends_with("/node_modules") || p.ends_with("/.next") || p.ends_with("/vendor");
    walk(root, rel, &skip, &mut out);
    out.retain(|p| keep(p));
    out.sort();
    out
}

/// The lab copy carries a `// x` line an earlier experiment appended to some files; in a
/// `package.json` it makes pnpm refuse the workspace, so it is removed from the clone.
fn strip_experiment_residue(src: &Path) {
    let mut manifests = vec![src.join("package.json"), src.join("web/package.json")];
    if let Ok(entries) = std::fs::read_dir(src.join("packages")) {
        manifests.extend(entries.flatten().map(|e| e.path().join("package.json")));
    }
    for path in manifests {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if serde_json::from_str::<Value>(&text).is_err()
            && let Some(clean) = text.strip_suffix("// x\n")
            && serde_json::from_str::<Value>(clean).is_ok()
        {
            std::fs::write(&path, clean).expect("repair package.json");
        }
    }
}

/// Appends a comment line to a source file (valid Go and TypeScript).
fn edit_source(bytes: &[u8], tag: &str) -> Vec<u8> {
    let mut out = bytes.to_vec();
    if out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
    out.extend_from_slice(format!("// {tag}\n").as_bytes());
    out
}

/// Adds a key to a JSON object, keeping the rest of the text as it was.
fn edit_json(bytes: &[u8], tag: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let close = text.rfind('}')?;
    let before = text[..close].trim_end();
    let comma = if before.ends_with('{') { "" } else { "," };
    let edited = format!(
        "{before}{comma}\n  \"_jigSim\": \"{tag}\"\n{}",
        &text[close..]
    );
    serde_json::from_str::<Value>(&edited).ok()?;
    Some(edited.into_bytes())
}

/// Runs every repetition and returns the report; problems are listed, not raised.
pub fn run(config: &RealConfig) -> RealReport {
    let mut report = RealReport {
        repetitions: Vec::new(),
        violations: Vec::new(),
        kept_home: None,
    };
    assert!(
        config.source.is_dir(),
        "the lab copy {} does not exist",
        config.source.display()
    );
    let mut kept: Option<PathBuf> = None;
    for rep in 0..config.repetitions {
        let nonce = crate::rpc::unique();
        let dir = lab_dir().join(format!("home-{nonce:x}"));
        std::fs::create_dir_all(&dir).expect("create the lab home");
        let dir = std::fs::canonicalize(&dir).expect("canonical lab home");
        let (measured, problems) = repeat(config, rep, &dir);
        report.repetitions.push(measured);
        report.violations.extend(
            problems
                .into_iter()
                .map(|p| format!("repetition {}: {p}", rep + 1)),
        );
        if let Some(old) = kept.take() {
            remove_lab_home(&old);
        }
        kept = Some(dir);
    }
    if let Some(dir) = kept {
        let home = dir.join("home");
        for leftover in ["work", "src"] {
            let _ = std::fs::remove_dir_all(dir.join(leftover));
        }
        if du_kb(&home) < KEEP_LIMIT_KB {
            report.kept_home = Some(dir);
        } else {
            remove_lab_home(&dir);
        }
    }
    report
}

/// One repetition inside `dir` (a fresh lab home directory).
fn repeat(config: &RealConfig, rep: usize, dir: &Path) -> (Repetition, Vec<String>) {
    let mut m = Repetition::default();
    let mut problems: Vec<String> = Vec::new();
    let (home, work, src, scratch) = (
        dir.join("home"),
        dir.join("work"),
        dir.join("src"),
        dir.join("scratch"),
    );
    for d in [&home, &work, &scratch] {
        std::fs::create_dir_all(d).expect("create directory");
    }
    let free_start = free_kb(dir);

    // A copy-on-write clone of the lab copy plus a jig.toml: the lab copy itself is never modified.
    let started = Instant::now();
    jig_fs::clone_dir(&config.source, &src)
        .unwrap_or_else(|e| panic!("could not clone {}: {e}", config.source.display()));
    strip_experiment_residue(&src);
    m.prepare_s = secs(started.elapsed());
    // The folders live under `jigd --work` (`work`); the project cannot choose where.
    let toml = "[commands]\nrelocate = \"pnpm install --offline --frozen-lockfile\"\ncheck = \"cd backend && go build ./...\"\n\n[resources]\nport_base = 41000\n";
    std::fs::write(src.join("jig.toml"), toml).expect("write jig.toml");
    m.template_du_mb = mb(du_kb(&src));

    let mut daemon = Daemon::start(&home, &work, None, &scratch.join("jigd.err"));
    let jig = Jig::new(&home, None);
    let rpc = daemon.rpc();

    let out = jig.run(
        &scratch,
        &[
            "import",
            "--json",
            "--project",
            PROJECT,
            "--template",
            &src.to_string_lossy(),
        ],
    );
    m.import_s = secs(out.elapsed);
    if out.code != 0 {
        problems.push(format!(
            "import failed: {} {}",
            out.stdout.trim(),
            out.stderr.trim()
        ));
        return (m, problems);
    }
    m.import_files = out.result()["files"].as_u64().unwrap_or(0);

    // Three new folders from the template.
    let mut folders: Vec<(String, PathBuf)> = Vec::new();
    for i in 0..3 {
        let before = free_kb(dir);
        let task = format!("tarea {i}");
        let agent = format!("agent-{i}");
        let out = jig
            .as_agent(&agent)
            .run(&scratch, &["start", "--json", "--project", PROJECT, &task]);
        m.create_s.push(secs(out.elapsed));
        m.create_disk_mb
            .push(mb(before.saturating_sub(free_kb(dir))));
        let result = out.result();
        match (out.code, result["folder"].as_str(), result["path"].as_str()) {
            (0, Some(f), Some(p)) => folders.push((f.to_string(), PathBuf::from(p))),
            _ => {
                problems.push(format!(
                    "start {i} failed: {} {}",
                    out.stdout.trim(),
                    out.stderr.trim()
                ));
                return (m, problems);
            }
        }
        if result["status"] != "created" {
            problems.push(format!(
                "start {i} did not create a folder: {}",
                result["status"]
            ));
        }
    }
    for (id, path) in &folders {
        for needed in ["node_modules", "web/node_modules", "backend/go.mod"] {
            if !path.join(needed).exists() {
                problems.push(format!(
                    "{id} lacks {needed}: the template's dependencies did not arrive"
                ));
            }
        }
    }
    m.folder_du_mb = folders.iter().map(|(_, p)| mb(du_kb(p))).collect();

    // Photos: empty stat cache (restart the server and delete the persisted caches), unchanged, edited.
    daemon.kill9();
    let _ = std::fs::remove_dir_all(home.join("projects").join(PROJECT).join("cache"));
    daemon.restart();
    let first = &folders[0].0;
    let t = Instant::now();
    rpc.ok("photo", json!({"folder": first, "reason": "cold"}));
    m.photo_cold_s = secs(t.elapsed());
    let t = Instant::now();
    rpc.ok("photo", json!({"folder": first, "reason": "warm"}));
    m.photo_warm_s = secs(t.elapsed());

    // Edit a Go file, a TypeScript file and a messages JSON in each folder; remember what was written.
    let go = candidates(&src, "backend", &|p| {
        p.ends_with(".go") && !p.ends_with("_test.go")
    });
    let ts = candidates(&src, "web", &|p| {
        (p.ends_with(".ts") || p.ends_with(".tsx"))
            && !p.ends_with(".d.ts")
            && !p.contains("/messages/")
    });
    let json_files = candidates(&src, "web/messages/en", &|p| p.ends_with(".json"));
    if go.len() < 3 || ts.len() < 3 || json_files.len() < 3 {
        problems.push(format!(
            "not enough files to edit: {} go, {} ts, {} json",
            go.len(),
            ts.len(),
            json_files.len()
        ));
        return (m, problems);
    }
    let mut written: BTreeMap<String, Hash> = BTreeMap::new();
    for (i, (_, path)) in folders.iter().enumerate() {
        let tag = format!("jig-sim repetition {rep} folder {i}");
        let picks = [
            (&go, (go.len() * (i + 1)) / 4),
            (&ts, (ts.len() * (i + 1)) / 4),
            (&json_files, i),
        ];
        for (list, index) in picks {
            let rel = &list[index];
            let target = path.join(rel);
            let Ok(bytes) = std::fs::read(&target) else {
                problems.push(format!("cannot read {rel} in folder {i}"));
                continue;
            };
            let edited = if rel.ends_with(".json") {
                match edit_json(&bytes, &tag) {
                    Some(b) => b,
                    None => {
                        problems.push(format!("{rel} is not an editable JSON object"));
                        continue;
                    }
                }
            } else {
                edit_source(&bytes, &tag)
            };
            std::fs::write(&target, &edited).expect("write edit");
            written.insert(rel.clone(), Hash::of(&edited));
        }
    }
    let t = Instant::now();
    rpc.ok("photo", json!({"folder": first, "reason": "edited"}));
    m.photo_incremental_s = secs(t.elapsed());

    // A cheap command per folder, then land the three changes one after another.
    for (i, (_, path)) in folders.iter().enumerate() {
        let out = jig.as_agent(&format!("agent-{i}")).run(
            &path.join("backend"),
            &["test", "--json", "--", "go", "build", "./..."],
        );
        m.test_s.push(secs(out.elapsed));
        if out.code != 0 || out.result()["exit_code"] != 0 {
            problems.push(format!(
                "jig test in folder {i} failed: {} {}",
                out.stdout.trim(),
                out.stderr.trim()
            ));
        }
    }
    for (i, (_, path)) in folders.iter().enumerate() {
        let agent = jig.as_agent(&format!("agent-{i}"));
        if i > 0 {
            let out = agent.run(path, &["sync", "--json"]);
            m.sync_s.push(secs(out.elapsed));
            if out.code != 0 {
                problems.push(format!(
                    "sync in folder {i} failed: {} {}",
                    out.stdout.trim(),
                    out.stderr.trim()
                ));
            }
        }
        let out = agent.run(path, &["land", "--json", &format!("edits of folder {i}")]);
        m.land_s.push(secs(out.elapsed));
        if out.code != 0 || out.result()["tx"] != i as u64 + 2 || out.result()["checked"] != true {
            problems.push(format!(
                "land in folder {i} failed: {} {}",
                out.stdout.trim(),
                out.stderr.trim()
            ));
        }
    }

    // Reuse: release a folder and start again.
    let (_, last) = &folders[2];
    let out = jig.as_agent("agent-2").run(last, &["release", "--json"]);
    if out.code != 0 {
        problems.push(format!("release failed: {}", out.stdout.trim()));
    }
    let out = jig.as_agent("agent-3").run(
        &scratch,
        &["start", "--json", "--project", PROJECT, "otra tarea"],
    );
    m.reuse_s = secs(out.elapsed);
    if out.code != 0 || out.result()["status"] != "reused" {
        problems.push(format!(
            "start did not reuse the released folder: {}",
            out.stdout.trim()
        ));
    }

    // Export the tip and compare it with the expected tree.
    let first_export = scratch.join("export-1");
    let tip_export = scratch.join("export-tip");
    let out = jig.run(
        &scratch,
        &[
            "export",
            "--json",
            "--project",
            PROJECT,
            "@1",
            &first_export.to_string_lossy(),
        ],
    );
    if out.code != 0 {
        problems.push(format!("export @1 failed: {}", out.stdout.trim()));
    }
    let out = jig.run(
        &scratch,
        &[
            "export",
            "--json",
            "--project",
            PROJECT,
            "@4",
            &tip_export.to_string_lossy(),
        ],
    );
    m.export_s = secs(out.elapsed);
    if out.code != 0 {
        problems.push(format!("export @4 failed: {}", out.stdout.trim()));
    }
    let original = tree_hashes(&first_export, &|_| false);
    let actual = tree_hashes(&tip_export, &|_| false);
    if original.len() as u64 != m.import_files {
        problems.push(format!(
            "@1 exports {} files, import said {}",
            original.len(),
            m.import_files
        ));
    }
    for (path, hash) in &original {
        match std::fs::read(src.join(path)) {
            Ok(bytes) if Hash::of(&bytes) == *hash => {}
            _ => problems.push(format!("@1 does not match the source at {path}")),
        }
    }
    if actual.keys().any(|p| p.contains("node_modules/")) {
        problems.push("the trunk contains node_modules".into());
    }
    let mut expected = original.clone();
    expected.extend(written);
    problems.extend(
        diff_trees(&actual, &expected)
            .into_iter()
            .map(|d| format!("tip differs from the expected tree: {d}")),
    );

    // The folder at its new path works: pnpm does not reinstall and Go builds with the folder's env.
    let web = folders[0].1.join("web");
    let t = Instant::now();
    let pnpm = Command::new("pnpm")
        .args(["exec", "tsc", "--version"])
        .current_dir(&web)
        .output();
    m.pnpm_s = secs(t.elapsed());
    match pnpm {
        Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).contains("Version") => {
            let noise = String::from_utf8_lossy(&o.stderr).to_lowercase();
            if noise.contains("packages: +") || noise.contains("progress: resolved") {
                problems.push(format!("pnpm reinstalled dependencies: {noise}"));
            }
        }
        Ok(o) => problems.push(format!(
            "pnpm exec tsc --version failed: {} {}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )),
        Err(e) => problems.push(format!("pnpm could not run: {e}")),
    }
    let env = std::fs::read_to_string(folders[0].1.join(".jig/env")).unwrap_or_default();
    if !env.contains("GOFLAGS=-trimpath") {
        problems.push("the folder's .jig/env does not set GOFLAGS=-trimpath".into());
    }

    m.total_disk_mb = mb(free_start.saturating_sub(free_kb(dir)));
    daemon.kill9();
    if daemon.stderr_text().contains("panicked") {
        problems.push(format!("jigd panicked: {}", daemon.stderr_text()));
    }
    m.home_du_mb = mb(du_kb(&home));
    let _ = std::fs::remove_dir_all(&first_export);
    let _ = std::fs::remove_dir_all(&tip_export);
    (m, problems)
}
