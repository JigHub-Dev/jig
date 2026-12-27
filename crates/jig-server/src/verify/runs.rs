//! The runs of the verifier as a history (petition P4.5): `<store>/verify/runs.log`, one JSON object
//! per run that gave a verdict on a tip (a battery run, a stored receipt, a tree already proved).
//! `runs` lists them; `tests` says, for one change, which run covered it, where it stands relative
//! to the green and, for a reverted one, which test broke and where.
//!
//! A run covers the changes after the tip of the previous passing run up to its own tip (`covers`).
//! Searches for a culprit are not runs of this history. The history keeps the last [`KEEP`] runs.
//! The verifier's output is read with `[verify] failure_format` when the project has one; without it
//! a failure is known by test name only, and a per-test list with passes is never available
//! (`detail: "unavailable"`): no format here reports the tests that passed.

// lang:file
use jig_fs::os::OpenOptionsExt;
use jig_types::tr;
use std::io::Write;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::state;
use crate::project::Project;
use crate::util::Result;

/// Runs kept; the file is rewritten without the oldest when it holds twice as many.
pub(crate) const KEEP: usize = 500;
const DEFAULT_PAGE: u64 = 20;
const MAX_PAGE: u64 = 200;
static WRITE: Mutex<()> = Mutex::new(());
/// The most of a run's output that is kept.
const OUTPUT_BYTES: usize = 64 * 1024;

/// The end of `text`, at most `max` bytes and never cutting a character.
fn tail(text: &str, max: usize) -> &str {
    let mut from = text.len().saturating_sub(max);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

/// What a run records about itself.
pub(crate) struct RunNote<'a> {
    /// Who ran it (see `provenance`).
    pub runner: Value,
    pub scope: &'a str,
    pub tip: u64,
    pub started_ms: u64,
    pub finished_ms: u64,
    pub ok: bool,
    pub receipt: Option<&'a str>,
    /// The output of a failing run, when there is one.
    pub output: Option<&'a str>,
    pub failing: &'a [String],
}

fn read(path: &std::path::Path) -> Vec<Value> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let end = bytes.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
    bytes[..end]
        .split(|c| *c == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect()
}

impl Project {
    fn runs_path(&self) -> std::path::PathBuf {
        state::dir(self.store.dir()).join("runs.log")
    }

    fn output_path(&self, run_id: u64) -> std::path::PathBuf {
        state::dir(self.store.dir()).join(format!("run-output/{run_id}.txt"))
    }

    /// Appends a run to the history. Never fails the verification that caused it.
    pub(crate) fn note_run(&self, n: &RunNote<'_>) {
        let _w = crate::util::lock(&WRITE);
        let path = self.runs_path();
        let mut list = read(&path);
        let run_id = list.last().and_then(|r| r["run_id"].as_u64()).unwrap_or(0) + 1;
        let flaky: Vec<String> = self.vstate(|s| {
            s.flaky
                .iter()
                .filter(|f| f.tip == n.tip)
                .flat_map(|f| f.tests.clone())
                .collect()
        });
        let parsed = n.output.and_then(|out| {
            let cfg = self.cfg_cached().ok()?;
            let fmt = match cfg.verify.failure_format.as_deref() {
                Some(declared) => jig_heal::Format::parse(declared).ok()?,
                None => jig_heal::detect(out)?,
            };
            Some(super::failure_json(
                &jig_heal::parse_failure(&fmt, out),
                n.failing,
            ))
        });
        let mut failures: Vec<Value> = Vec::new();
        if let Some(parsed) = &parsed {
            for t in parsed["tests"].as_array().into_iter().flatten() {
                let loc = t["locations"].get(0);
                let name = t["name"].as_str().unwrap_or("");
                let label = if t["package"].as_str().unwrap_or("").is_empty() {
                    name.to_string()
                } else {
                    format!("{}::{name}", t["package"].as_str().unwrap_or(""))
                };
                failures.push(json!({
                    "test": name,
                    "package": t["package"].as_str().filter(|p| !p.is_empty()),
                    "file": loc.and_then(|l| l["file"].as_str()),
                    "line": loc.and_then(|l| l["line"].as_u64()).filter(|l| *l > 0),
                    "flaky": flaky.contains(&label) || flaky.iter().any(|f| f == name),
                }));
            }
        }
        if failures.is_empty() {
            failures = n
                .failing
                .iter()
                .map(|t| json!({"test": t, "package": null, "file": null, "line": null, "flaky": flaky.contains(t)}))
                .collect();
        }
        let entry = json!({
            "run_id": run_id,
            "scope": n.scope,
            "tip": n.tip,
            "started_ms": n.started_ms,
            "finished_ms": n.finished_ms,
            "ok": n.ok,
            "receipt": n.receipt,
            "failures": failures,
            "runner": n.runner,
        });
        let _ = std::fs::create_dir_all(state::dir(self.store.dir()));
        if let Some(out) = n.output.filter(|_| !n.ok) {
            let _ = std::fs::create_dir_all(self.output_path(run_id).parent().unwrap_or(&path));
            let _ = std::fs::write(self.output_path(run_id), tail(out, OUTPUT_BYTES));
            // The history forgets old runs; so do their outputs.
            if let Some(old) = run_id.checked_sub(KEEP as u64) {
                let _ = std::fs::remove_file(self.output_path(old));
            }
        }
        if list.len() >= KEEP * 2 {
            list.drain(..list.len() - KEEP);
            list.push(entry);
            let body: String = list.iter().map(|l| format!("{l}\n")).collect();
            let _ = jig_fs::write_atomic(
                &path,
                body.as_bytes(),
                jig_fs::WriteOptions {
                    mode: 0o600,
                    durable: false,
                },
            );
            return;
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = f.write_all(format!("{entry}\n").as_bytes());
        }
    }

    /// Every kept run, oldest first, each with `covers: {from, to}`.
    fn run_history(&self) -> Vec<Value> {
        let mut list = read(&self.runs_path());
        list.sort_by_key(|r| r["run_id"].as_u64().unwrap_or(0));
        let mut last_ok_tip = 0u64;
        for r in &mut list {
            let tip = r["tip"].as_u64().unwrap_or(0);
            r["covers"] = json!({"from": last_ok_tip + 1, "to": tip});
            if r["ok"] == true {
                last_ok_tip = last_ok_tip.max(tip);
            }
        }
        list
    }

    /// The passing run that covered change `tx`, and who ran it; `null` when none did.
    pub(crate) fn verification_of(&self, tx: u64) -> Value {
        self.run_history()
            .iter()
            .find(|r| {
                r["ok"] == true
                    && r["covers"]["from"].as_u64().is_some_and(|from| from <= tx)
                    && r["covers"]["to"].as_u64().is_some_and(|to| tx <= to)
            })
            .map_or(Value::Null, |r| {
                json!({"run_id": r["run_id"], "scope": r["scope"], "tip": r["tip"],
                    "receipt": r["receipt"], "runner": r["runner"]})
            })
    }

    fn run_view(r: &Value) -> Value {
        let fail = r["failures"].as_array().map_or(0, Vec::len);
        let flaky = r["failures"]
            .as_array()
            .map_or(0, |f| f.iter().filter(|x| x["flaky"] == true).count());
        json!({
            "run_id": r["run_id"], "scope": r["scope"], "tip": r["tip"],
            "started_ms": r["started_ms"], "finished_ms": r["finished_ms"], "ok": r["ok"],
            "covers": r["covers"], "receipt": r["receipt"],
            "counts": {"pass": null, "fail": fail, "flaky": flaky, "skipped": null},
            "runner": r["runner"],
        })
    }

    /// `runs(project, before?, limit?, output?)`: the history, newest first; `next_before` continues
    /// it. With `output`, each failing run carries the end of what it printed.
    pub(crate) fn runs_op(
        &self,
        before: Option<u64>,
        limit: Option<u64>,
        output: bool,
    ) -> Result<Value> {
        let limit = limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE) as usize;
        let all = self.run_history();
        let mut page: Vec<&Value> = all
            .iter()
            .rev()
            .filter(|r| before.is_none_or(|b| r["run_id"].as_u64().unwrap_or(0) < b))
            .collect();
        let more = page.len() > limit;
        page.truncate(limit);
        Ok(json!({
            "project": self.name,
            "tip": self.store.tip().0,
            "runs": page.iter().map(|r| {
                let mut view = Self::run_view(r);
                if output {
                    view["output"] = r["run_id"]
                        .as_u64()
                        .filter(|_| r["ok"] == false)
                        .and_then(|id| std::fs::read_to_string(self.output_path(id)).ok())
                        .map_or(Value::Null, Value::String);
                }
                view
            }).collect::<Vec<_>>(),
            "next_before": if more { page.last().map(|r| r["run_id"].clone()).unwrap_or(Value::Null) } else { Value::Null },
            "kept": all.len(),
        }))
    }

    /// `tests(project, tx?, detail?)`: how the verifier covered one change.
    pub(crate) fn tests_op(&self, tx: Option<u64>, detail: bool) -> Result<Value> {
        let tx = self.tx_id(tx)?.0;
        let history = self.run_history();
        let reverted_by = self
            .revert_list()?
            .iter()
            .find(|(_, of)| *of == tx)
            .map(|(rev, _)| *rev);
        let covering_ok = history
            .iter()
            .find(|r| r["ok"] == true && r["tip"].as_u64().unwrap_or(0) >= tx);
        // The failing run that judged this change: its range holds it and it came before the pass.
        let failing = history.iter().find(|r| {
            r["ok"] == false
                && r["covers"]["from"].as_u64().unwrap_or(1) <= tx
                && r["covers"]["to"].as_u64().unwrap_or(0) >= tx
        });
        let position = if reverted_by.is_some() {
            "reverted"
        } else if covering_ok.is_some() {
            "before_green"
        } else {
            "after_green"
        };
        let (counts, failures) = match (position, failing, covering_ok) {
            ("reverted", _, _) => {
                let report = reverted_by.and_then(|r| self.verifier_report(r, tx).ok().flatten());
                let failures: Vec<Value> = report
                    .as_ref()
                    .and_then(|r| r["failure"]["tests"].as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .map(|t| {
                        let loc = t["locations"].get(0);
                        json!({
                            "test": t["name"], "package": t["package"].as_str().filter(|p| !p.is_empty()),
                            "file": loc.and_then(|l| l["file"].as_str()), "line": loc.and_then(|l| l["line"].as_u64()),
                            "flaky": false,
                        })
                    })
                    .collect();
                let failures = if failures.is_empty() {
                    report
                        .as_ref()
                        .and_then(|r| r["tests"].as_array().cloned())
                        .unwrap_or_default()
                        .iter()
                        .map(|t| json!({"test": t, "package": null, "file": null, "line": null, "flaky": false}))
                        .collect()
                } else {
                    failures
                };
                (
                    json!({"pass": null, "fail": failures.len(), "flaky": 0, "skipped": null}),
                    failures,
                )
            }
            (_, Some(f), _) if position == "after_green" => {
                let v = Self::run_view(f);
                (
                    v["counts"].clone(),
                    f["failures"].as_array().cloned().unwrap_or_default(),
                )
            }
            (_, _, Some(ok)) => (Self::run_view(ok)["counts"].clone(), Vec::new()),
            _ => (
                json!({"pass": null, "fail": 0, "flaky": 0, "skipped": null}),
                Vec::new(),
            ),
        };
        let mut out = json!({
            "project": self.name,
            "tx": tx,
            "tip": self.store.tip().0,
            "position": position,
            "covered_by": covering_ok.map(Self::run_view),
            "failed_in": failing.map(Self::run_view),
            "counts": counts,
            "failures": failures,
            "reverted_by": reverted_by,
        });
        if detail {
            out["detail"] = json!("unavailable");
            out["detail_reason"] = json!(
                tr!(es: "ningún formato de [verify] failure_format informa las pruebas que pasaron, solo las que fallaron; el nivel 1 (corridas y fallos) sí está", en: "no [verify] failure_format reports the tests that passed, only those that failed; level 1 (runs and failures) is available")
            );
        }
        Ok(out)
    }
}
