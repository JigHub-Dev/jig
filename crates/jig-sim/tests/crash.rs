//! Crash tests: `kill -9` of `jigd` during a storm of lands. `cargo test -p jig-sim` runs the quick
//! versions; `cargo test -p jig-sim -- --ignored` runs the full ones (30 kills; 200 kills in a tight loop).

use jig_sim::crash::{self, CrashConfig};
use jig_sim::tight::{self, TightConfig};

#[test]
fn quick_crash_storm_keeps_every_acknowledged_land() {
    let report = crash::run(CrashConfig::quick());
    eprintln!("{report}");
    crash::assert_clean(&report);
    assert_eq!(report.kills.len(), 5, "{report}");
}

#[test]
fn quick_tight_loop_kills_never_leave_a_partial_land() {
    let report = tight::run(TightConfig::quick());
    eprintln!("{report}");
    tight::assert_clean(&report);
    assert_eq!(report.kills.len(), 12, "{report}");
}

#[test]
#[ignore = "full crash storm: 20 agents, 30 kills, minutes"]
fn full_crash_storm_20_agents_30_kills() {
    let report = crash::run(CrashConfig::full(20261219));
    eprintln!("{report}");
    crash::assert_clean(&report);
    assert_eq!(report.kills.len(), 30, "{report}");
}

#[test]
#[ignore = "tight-loop crashes: 4 clients, 200 kills, minutes"]
fn full_tight_loop_200_kills() {
    let report = tight::run(TightConfig::full(20261219));
    eprintln!("{report}");
    tight::assert_clean(&report);
    assert_eq!(report.kills.len(), 200, "{report}");
}
