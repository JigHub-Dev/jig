//! `run`: runs a resolver command over every case of the bank and judges what it leaves, without
//! calling anything external: verdict, allowed paths, conflict marks, and the comparison with what
//! really landed.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use jig_resolver::{
    ConflictPackage, ExecSpec, Verdict, has_conflict_marks, read_verdict, run_command,
    sandbox_available,
};
use serde_json::{Value, json};

use crate::logic::{jaccard, lost_lines, lost_vs_landed, same_normalized};

/// Options of `run`.
pub struct Options {
    pub out_dir: PathBuf,
    pub label: String,
    pub command: String,
    pub timeout: Duration,
    pub sandbox: bool,
    pub only: Option<String>,
    pub expected_env: Option<String>,
    pub check: Option<String>,
    pub test: Option<String>,
}

/// Parses `run <out-dir> <label> <command> [flags]`.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let usage = "usage: f3-bench run <out-dir> <label> <command> [--timeout S] [--sandbox on|off] \
                 [--only SUBSTR] [--expected-env VAR] [--check CMD] [--test CMD]";
    let [out_dir, label, command, rest @ ..] = args else {
        return Err(usage.into());
    };
    let mut o = Options {
        out_dir: PathBuf::from(out_dir),
        label: label.clone(),
        command: command.clone(),
        timeout: Duration::from_secs(120),
        sandbox: true,
        only: None,
        expected_env: None,
        check: None,
        test: None,
    };
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{usage}"))?;
        match flag.as_str() {
            "--timeout" => {
                let secs: f64 = value
                    .parse()
                    .map_err(|_| "--timeout wants seconds".to_string())?;
                o.timeout = Duration::from_secs_f64(secs.max(0.0));
            }
            "--sandbox" => {
                o.sandbox = match value.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return Err("--sandbox wants on or off".into()),
                }
            }
            "--only" => o.only = Some(value.clone()),
            "--expected-env" => o.expected_env = Some(value.clone()),
            "--check" => o.check = Some(value.clone()),
            "--test" => o.test = Some(value.clone()),
            other => return Err(format!("unknown flag {other}\n{usage}")),
        }
    }
    Ok(o)
}

/// Every regular file below `root` (relative path to bytes), leaving out the top-level `.jig/`.
pub fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if rel == ".jig" {
                continue;
            }
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_symlink() {
                let target = std::fs::read_link(&path).unwrap_or_default();
                out.insert(rel, format!("symlink:{}", target.display()).into_bytes());
            } else {
                out.insert(rel, std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Paths outside `allowed` that differ between the original package and the folder the resolver used.
pub fn ignored_paths(
    original: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
    allowed: &[String],
) -> Vec<String> {
    let mut all: Vec<&String> = original.keys().chain(after.keys()).collect();
    all.sort();
    all.dedup();
    all.into_iter()
        .filter(|p| !allowed.contains(p) && original.get(*p) != after.get(*p))
        .cloned()
        .collect()
}

/// The judgement of one conflicted path.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct FileJudgement {
    pub present: bool,
    pub marks: bool,
    pub exact: bool,
    pub normalized: bool,
    pub similarity: f64,
    pub lost_mine: usize,
    pub lost_theirs: usize,
    /// Lost lines that the landed file keeps (see `lost_vs_landed`).
    pub truth_lost: usize,
}

/// Compares `result` with the landed `expected` and the three versions of the package.
pub fn judge_file(
    result: Option<&[u8]>,
    expected: &[u8],
    base: &[u8],
    mine: &[u8],
    theirs: &[u8],
) -> FileJudgement {
    let Some(result) = result else {
        return FileJudgement::default();
    };
    let (lost_mine, lost_theirs) = lost_lines(base, mine, theirs, result);
    FileJudgement {
        present: true,
        marks: has_conflict_marks(result, &[base, mine, theirs]),
        exact: result == expected,
        normalized: same_normalized(result, expected),
        similarity: jaccard(result, expected),
        lost_mine,
        lost_theirs,
        truth_lost: {
            let (m, t) = lost_vs_landed(base, mine, theirs, expected, result);
            m + t
        },
    }
}

fn read_opt(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}

fn clone_dir(from: &Path, to: &Path) -> io::Result<()> {
    if to.exists() {
        std::fs::remove_dir_all(to)?;
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let status = Command::new("cp").arg("-cR").arg(from).arg(to).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "cp -cR failed for {}",
            from.display()
        )))
    }
}

fn shell_step(
    command: &str,
    dir: &Path,
    timeout: Duration,
    writable: Option<&[PathBuf]>,
) -> Option<bool> {
    let spec = ExecSpec {
        command,
        dir,
        env: &[],
        passthrough: &[],
        timeout,
        writable,
        pid_dir: None,
    };
    run_command(&spec)
        .ok()
        .map(|o| o.exit_code == 0 && !o.timed_out)
}

/// Runs and judges one case; returns its result JSON.
fn run_case(o: &Options, case_dir: &Path, name: &str) -> io::Result<Value> {
    let original = case_dir.join("package");
    let work = o.out_dir.join("work").join(&o.label).join(name);
    clone_dir(&original, &work)?;
    let package: ConflictPackage =
        serde_json::from_slice(&std::fs::read(work.join(".jig/conflict/conflict.json"))?)?;
    let paths: Vec<String> = package.files.iter().map(|f| f.path.clone()).collect();
    let conflict_dir = work.join(".jig/conflict");
    let tmp = work.join(".jig/tmp");
    let _ = std::fs::create_dir_all(&tmp);
    let mut env: Vec<(String, String)> = vec![
        ("JIG_RESOLVER".into(), "1".into()),
        (
            "JIG_CONFLICT_DIR".into(),
            conflict_dir.display().to_string(),
        ),
        (
            "JIG_CONFLICT_JSON".into(),
            conflict_dir.join("conflict.json").display().to_string(),
        ),
        (
            "JIG_VERDICT_FILE".into(),
            conflict_dir.join("verdict.json").display().to_string(),
        ),
        ("JIG_RESOLVER_ATTEMPT".into(), "1".into()),
        ("JIG_RESOLVER_MAX_ATTEMPTS".into(), "1".into()),
        ("JIG_RESOLVE_PATHS".into(), paths.join("\n")),
        ("JIG_PROJECT".into(), package.project.clone()),
        ("TMPDIR".into(), tmp.display().to_string()),
    ];
    if let Some(var) = &o.expected_env {
        env.push((var.clone(), case_dir.join("expected").display().to_string()));
    }
    let writable = [work.clone()];
    let confine = o.sandbox.then_some(&writable[..]);
    let outcome = run_command(&ExecSpec {
        command: &o.command,
        dir: &work,
        env: &env,
        passthrough: &[],
        timeout: o.timeout,
        writable: confine,
        pid_dir: Some(work.join(".jig/pids")),
    })?;

    let verdict = if outcome.timed_out {
        "timeout".to_string()
    } else if outcome.exit_code != 0 {
        "command_failed".to_string()
    } else {
        match read_verdict(&work) {
            Ok(v) => v.verdict.name().to_string(),
            Err(_) => "no_verdict".to_string(),
        }
    };
    let explanation = read_verdict(&work)
        .map(|v| v.explanation)
        .unwrap_or_default();
    let resolved = verdict == Verdict::Resolved.name();

    let ignored = ignored_paths(&read_tree(&original), &read_tree(&work), &paths);
    let mut files = Vec::new();
    for (i, f) in package.files.iter().enumerate() {
        let version = |n: &str| read_opt(&conflict_dir.join("files").join(i.to_string()).join(n));
        let result = std::fs::read(work.join(&f.path)).ok();
        let expected = read_opt(&case_dir.join("expected").join(&f.path));
        let mut j = judge_file(
            result.as_deref(),
            &expected,
            &version("base"),
            &version("mine"),
            &version("theirs"),
        );
        if !resolved {
            // The folder still holds the marked file the resolver was given: nothing was resolved.
            j = FileJudgement {
                present: j.present,
                ..FileJudgement::default()
            };
        }
        files.push((f.path.clone(), j));
    }
    let any = |f: fn(&FileJudgement) -> bool| files.iter().any(|(_, j)| f(j));
    let all = |f: fn(&FileJudgement) -> bool| files.iter().all(|(_, j)| f(j));
    let marks = resolved && any(|j| j.marks);
    let missing: Vec<&str> = files
        .iter()
        .filter(|(_, j)| !j.present)
        .map(|(p, _)| p.as_str())
        .collect();
    let exact = all(|j| j.exact);
    let normalized = all(|j| j.normalized);
    let similarity =
        files.iter().map(|(_, j)| j.similarity).sum::<f64>() / files.len().max(1) as f64;
    let lost_mine: usize = files.iter().map(|(_, j)| j.lost_mine).sum();
    let lost_theirs: usize = files.iter().map(|(_, j)| j.lost_theirs).sum();
    let keeps_both = resolved && lost_mine == 0 && lost_theirs == 0;
    let keeps_landed = resolved && files.iter().all(|(_, j)| j.truth_lost == 0);

    let clean = resolved && !marks && missing.is_empty();
    let step = |cmd: &Option<String>| {
        cmd.as_deref()
            .filter(|_| clean)
            .and_then(|c| shell_step(c, &work, o.timeout, confine))
    };
    let (check, test) = (step(&o.check), step(&o.test));
    let checks_ok = check != Some(false) && test != Some(false);
    let accepted = clean && keeps_both && checks_ok;
    let accepted_landed = clean && keeps_landed && checks_ok;

    let cost: Option<Value> = std::fs::read(conflict_dir.join("cost.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    Ok(json!({
        "case": name,
        "verdict": verdict,
        "explanation": explanation,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "duration_ms": outcome.duration_ms,
        "sandbox": outcome.sandbox,
        "ignored_paths": ignored,
        "missing_paths": missing,
        "marks": marks,
        "exact": exact,
        "normalized": normalized,
        "similarity": similarity,
        "keeps_both": keeps_both,
        "keeps_landed": keeps_landed,
        "lost_mine": lost_mine,
        "lost_theirs": lost_theirs,
        "check": check,
        "test": test,
        "accepted_offline": accepted,
        "accepted_landed": accepted_landed,
        "cost": cost,
    }))
}

fn pct(n: usize, total: usize) -> String {
    format!("{n} ({:.1} %)", 100.0 * n as f64 / total.max(1) as f64)
}

/// Totals over the results of all cases (`summary.json`).
pub fn summarize(results: &[Value]) -> Value {
    let n = results.len();
    let count = |key: &str| results.iter().filter(|r| r[key] == true).count();
    let mut verdicts: BTreeMap<String, usize> = BTreeMap::new();
    for r in results {
        *verdicts
            .entry(r["verdict"].as_str().unwrap_or("?").to_string())
            .or_default() += 1;
    }
    let ignored = results
        .iter()
        .filter(|r| r["ignored_paths"].as_array().is_some_and(|a| !a.is_empty()))
        .count();
    let total_ms: u64 = results
        .iter()
        .filter_map(|r| r["duration_ms"].as_u64())
        .sum();
    let costs: Vec<&Value> = results
        .iter()
        .map(|r| &r["cost"])
        .filter(|c| c.is_object())
        .collect();
    let usd: f64 = costs.iter().filter_map(|c| c["usd"].as_f64()).sum();
    let tokens = |k: &str| costs.iter().filter_map(|c| c[k].as_u64()).sum::<u64>();
    json!({
        "cases": n,
        "verdicts": verdicts,
        "accepted_offline": count("accepted_offline"),
        "marks": count("marks"),
        "timeouts": count("timed_out"),
        "cases_with_ignored_paths": ignored,
        "exact": count("exact"),
        "normalized": count("normalized"),
        "similarity_mean": results.iter().filter_map(|r| r["similarity"].as_f64()).sum::<f64>() / n.max(1) as f64,
        "keeps_both": count("keeps_both"),
        "keeps_landed": count("keeps_landed"),
        "accepted_landed": count("accepted_landed"),
        "duration_total_ms": total_ms,
        "duration_mean_ms": total_ms / n.max(1) as u64,
        "cost": if costs.is_empty() { Value::Null } else {
            json!({"usd": usd, "input_tokens": tokens("input_tokens"), "output_tokens": tokens("output_tokens")})
        },
    })
}

/// `summary.md` from `summary.json`.
pub fn summary_md(label: &str, s: &Value) -> String {
    let n = s["cases"].as_u64().unwrap_or(0) as usize;
    let c = |k: &str| s[k].as_u64().unwrap_or(0) as usize;
    let verdicts: Vec<String> = s["verdicts"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect();
    let cost = if s["cost"].is_null() {
        "n/d".to_string()
    } else {
        format!(
            "{:.4} USD ({} tokens in, {} out)",
            s["cost"]["usd"].as_f64().unwrap_or(0.0),
            s["cost"]["input_tokens"],
            s["cost"]["output_tokens"]
        )
    };
    format!(
        "# Resolver `{label}` over the bank\n\n\
         | what | value |\n|---|---|\n\
         | cases | {n} |\n\
         | verdicts | {} |\n\
         | accepted offline | {} |\n\
         | with conflict marks | {} |\n\
         | timed out | {} |\n\
         | cases with ignored paths | {} |\n\
         | exact match | {} |\n\
         | normalized match | {} |\n\
         | mean line similarity | {:.3} |\n\
         | keeps both sides (proxy) | {} |\n\
         | keeps what landed kept (proxy against the truth) | {} |\n\
         | accepted offline against the truth | {} |\n\
         | total duration | {:.1} s |\n\
         | mean duration | {:.2} s |\n\
         | cost | {cost} |\n",
        verdicts.join(", "),
        pct(c("accepted_offline"), n),
        pct(c("marks"), n),
        pct(c("timeouts"), n),
        c("cases_with_ignored_paths"),
        pct(c("exact"), n),
        pct(c("normalized"), n),
        s["similarity_mean"].as_f64().unwrap_or(0.0),
        pct(c("keeps_both"), n),
        pct(c("keeps_landed"), n),
        pct(c("accepted_landed"), n),
        s["duration_total_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        s["duration_mean_ms"].as_f64().unwrap_or(0.0) / 1000.0,
    )
}

/// `run <out-dir> <label> <command> [flags]`.
pub fn run(args: &[String]) -> io::Result<()> {
    let mut o = parse(args).map_err(io::Error::other)?;
    o.out_dir = std::fs::canonicalize(&o.out_dir)?;
    if o.sandbox && !sandbox_available() {
        eprintln!("warning: sandbox-exec is not available here; the resolver runs unconfined");
    }
    let cases = o.out_dir.join("cases");
    let mut names: Vec<String> = std::fs::read_dir(&cases)?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| o.only.as_deref().is_none_or(|s| n.contains(s)))
        .collect();
    names.sort();
    let results_dir = o.out_dir.join("results").join(&o.label);
    if results_dir.exists() {
        std::fs::remove_dir_all(&results_dir)?;
    }
    std::fs::create_dir_all(&results_dir)?;
    let mut results = Vec::new();
    for name in &names {
        let r = run_case(&o, &cases.join(name), name)?;
        std::fs::write(
            results_dir.join(format!("{name}.json")),
            serde_json::to_vec_pretty(&r)?,
        )?;
        results.push(r);
    }
    let summary = summarize(&results);
    std::fs::write(
        results_dir.join("summary.json"),
        serde_json::to_vec_pretty(&summary)?,
    )?;
    let md = summary_md(&o.label, &summary);
    std::fs::write(results_dir.join("summary.md"), &md)?;
    print!("{md}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_are_parsed() {
        let args: Vec<String> = [
            "out",
            "x",
            "cmd",
            "--timeout",
            "1.5",
            "--sandbox",
            "off",
            "--only",
            "pr9",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let o = parse(&args).unwrap();
        assert_eq!(o.timeout, Duration::from_millis(1500));
        assert!(!o.sandbox);
        assert_eq!(o.only.as_deref(), Some("pr9"));
        assert!(parse(&args[..2]).is_err());
    }

    #[test]
    fn only_paths_outside_the_conflict_count_as_ignored() {
        let mk = |items: &[(&str, &str)]| -> BTreeMap<String, Vec<u8>> {
            items
                .iter()
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                .collect()
        };
        let before = mk(&[("a.go", "marked"), ("t_test.go", "t")]);
        let after = mk(&[("a.go", "done"), ("t_test.go", "t"), ("NOTES.md", "x")]);
        assert_eq!(
            ignored_paths(&before, &after, &["a.go".into()]),
            vec!["NOTES.md"]
        );
        let deleted = mk(&[("a.go", "done")]);
        assert_eq!(
            ignored_paths(&before, &deleted, &["a.go".into()]),
            vec!["t_test.go"]
        );
    }

    #[test]
    fn a_file_is_judged_against_the_truth() {
        let (base, mine, theirs) = ("a\nb\n", "a\nmine-line\nb\n", "a\nb\ntheirs-line\n");
        let expected = "a\nmine-line\nb\ntheirs-line\n";
        let j = |r: &str| {
            judge_file(
                Some(r.as_bytes()),
                expected.as_bytes(),
                base.as_bytes(),
                mine.as_bytes(),
                theirs.as_bytes(),
            )
        };
        let exact = j(expected);
        assert!(
            exact.exact
                && exact.normalized
                && !exact.marks
                && exact.lost_mine + exact.lost_theirs == 0
        );
        let spaced = j("a\nmine-line  \n\nb\ntheirs-line\n");
        assert!(!spaced.exact && spaced.normalized);
        let marked = j("<<<<<<< mine\nmine-line\n=======\ntheirs-line\n>>>>>>> theirs\n");
        assert!(marked.marks);
        let dropped = j("a\nb\ntheirs-line\n");
        assert_eq!((dropped.lost_mine, dropped.lost_theirs), (1, 0));
        assert!(!judge_file(None, b"x", b"", b"", b"").present);
    }

    #[test]
    fn the_summary_adds_up() {
        let r = |v: &str, acc: bool, ms: u64| {
            json!({"verdict": v, "accepted_offline": acc, "duration_ms": ms,
            "similarity": 0.5, "ignored_paths": [], "cost": null})
        };
        let s = summarize(&[r("resuelto", true, 10), r("timeout", false, 30)]);
        assert_eq!(s["cases"], 2);
        assert_eq!(s["accepted_offline"], 1);
        assert_eq!(s["duration_mean_ms"], 20);
        assert!(s["cost"].is_null());
        assert!(summary_md("x", &s).contains("| cost | n/d |"));
    }
}
