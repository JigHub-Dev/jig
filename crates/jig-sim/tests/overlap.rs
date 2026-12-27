//! Agents editing the same files. The measurement is `-- --ignored --nocapture`; its size comes from
//! `JIG_SIM_AGENTS`, `JIG_SIM_CYCLES`, `JIG_SIM_CHECK_MS`, `JIG_SIM_THINK_MS` and `JIG_SIM_SEED`;
//! `JIG_SIM_UNION=1` declares the `union` rule for the appended file.

use jig_sim::overlap::{Entry, Kind, OverlapConfig, run};

fn env(name: &str, or: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(or)
}

#[test]
fn overlapping_agents_lose_nothing_and_distinct_lines_never_clash() {
    let report = run(OverlapConfig {
        agents: 8,
        cycles: 4,
        seed: 1,
        check_ms: 50,
        think_ms: 200,
        union: false,
    });
    eprintln!("{report}");
    assert!(report.violations.is_empty(), "{report}");
    assert_eq!(report.changes.len(), 32, "{report}");
    for change in &report.changes {
        if matches!(change.kind, Kind::Distinct | Kind::Near | Kind::Config) {
            assert!(
                matches!(change.entry, Entry::First | Entry::Merged),
                "{change:?}\n{report}"
            );
        }
    }
}

#[test]
#[ignore = "measurement: 20 agents x 10 changes"]
fn twenty_agents_on_the_same_files() {
    let report = run(OverlapConfig {
        agents: env("JIG_SIM_AGENTS", 20) as usize,
        cycles: env("JIG_SIM_CYCLES", 10) as usize,
        seed: env("JIG_SIM_SEED", 20261227),
        check_ms: env("JIG_SIM_CHECK_MS", 500),
        think_ms: env("JIG_SIM_THINK_MS", 2000),
        union: env("JIG_SIM_UNION", 0) != 0,
    });
    eprintln!("{report}");
    assert!(report.violations.is_empty(), "{report}");
}
