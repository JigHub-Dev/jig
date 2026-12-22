//! The structured failure a report keeps: written by the verifier, read back by whoever repairs.

use jig_heal::{FailedTest, Failure, Location, TestId};
use serde_json::{Value, json};

/// The structured failure the report keeps (`failure`), from what the analysis found.
pub(crate) fn failure_json(failure: &Failure, labels: &[String]) -> Value {
    let wanted = |t: &FailedTest| labels.is_empty() || labels.contains(&t.id.label());
    let mut tests: Vec<&FailedTest> = failure.tests.iter().filter(|t| wanted(t)).collect();
    if tests.is_empty() {
        tests = failure.tests.iter().collect();
    }
    let loc = |l: &Location| json!({"file": l.file, "line": l.line, "package": l.package});
    json!({
        "tests": tests.iter().map(|t| json!({
            "package": t.id.package, "name": t.id.name, "target": t.id.target,
            "locations": t.locations.iter().take(6).map(loc).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "failed_packages": failure.failed_packages,
        "extra": failure.extra.iter().take(6).map(loc).collect::<Vec<_>>(),
        "overflow": failure.overflow,
    })
}

/// The inverse of [`failure_json`].
pub(crate) fn failure_from_json(v: &Value) -> Failure {
    let loc = |l: &Value| Location {
        file: l["file"].as_str().unwrap_or("").to_string(),
        line: l["line"].as_u64().unwrap_or(0) as u32,
        package: l["package"].as_str().unwrap_or("").to_string(),
    };
    Failure {
        tests: v["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| FailedTest {
                id: TestId {
                    package: t["package"].as_str().unwrap_or("").to_string(),
                    name: t["name"].as_str().unwrap_or("").to_string(),
                    target: t["target"].as_str().unwrap_or("").to_string(),
                },
                locations: t["locations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(loc)
                    .collect(),
                text: String::new(),
            })
            .collect(),
        extra: v["extra"]
            .as_array()
            .into_iter()
            .flatten()
            .map(loc)
            .collect(),
        failed_packages: v["failed_packages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        overflow: v["overflow"].as_bool().unwrap_or(false),
    }
}
