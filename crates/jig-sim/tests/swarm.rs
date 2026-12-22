//! The simulated swarm. `cargo test -p jig-sim` runs the quick version;
//! `cargo test -p jig-sim -- --ignored` runs the full 50 agents x 5 cycles.

use jig_sim::swarm::{SwarmConfig, assert_clean, run};

#[test]
fn quick_swarm_loses_nothing() {
    let report = run(SwarmConfig::quick());
    eprintln!("{report}");
    assert_clean(&report);
    assert!(report.totals.landed >= 10, "{report}");
}

#[test]
#[ignore = "full swarm: 50 agents x 5 cycles, minutes"]
fn full_swarm_50_agents_5_cycles() {
    let report = run(SwarmConfig::full(20261219));
    eprintln!("{report}");
    assert_clean(&report);
    assert!(report.totals.cycles == 250, "{report}");
}
