//! F4 swarm with tests that break: a quick check in the suite and the measurement of the report.

use jig_sim::verify_swarm::{VerifySwarmConfig, run};

#[test]
fn a_small_swarm_with_broken_changes_ends_green_without_a_broken_change() {
    let report = run(VerifySwarmConfig {
        agents: 10,
        cycles: 2,
        break_percent: 15,
        test_ms: 150,
        seed: 7,
    });
    eprintln!("{report}");
    assert!(report.violations.is_empty(), "{report}");
    assert!(report.clean);
    assert!(report.runs < report.baseline_runs * 2, "{report}");
}

#[test]
#[ignore = "measurement for the F4 report: minutes"]
fn fifty_agents_ten_percent_broken() {
    let report = run(VerifySwarmConfig {
        agents: 50,
        cycles: 3,
        break_percent: 10,
        test_ms: 400,
        seed: 20261219,
    });
    eprintln!("{report}");
    assert!(report.violations.is_empty(), "{report}");
}

#[test]
#[ignore = "measurement for the F4 report: minutes"]
fn fifty_agents_two_percent_broken() {
    let report = run(VerifySwarmConfig {
        agents: 50,
        cycles: 3,
        break_percent: 2,
        test_ms: 400,
        seed: 20261220,
    });
    eprintln!("{report}");
    assert!(report.violations.is_empty(), "{report}");
}
