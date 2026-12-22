//! Batch entry with real processes (contract F2 §B): a quick check in the regular suite and the
//! measurements of the F2-B report (`-- --ignored --nocapture`).

use jig_sim::batch_bench::{owner_case, queue_only, swarm, with_batches, without_batches};
use jig_sim::swarm::assert_clean;

#[test]
fn eight_changes_at_once_share_their_checks() {
    let report = owner_case(8, with_batches(300));
    eprintln!("{report}");
    assert!(report.violations.is_empty(), "{report}");
    assert_eq!(report.landed, 8);
    // One check when they all arrive inside the window, a couple when the window splits them.
    assert!(report.check_runs <= 3, "{report}");
}

#[test]
fn a_small_swarm_with_a_slow_check_loses_nothing() {
    let report = swarm(10, 2, 7, with_batches(150));
    eprintln!("{report}");
    assert_clean(&report);
    assert!(report.check_runs <= report.totals.landed, "{report}");
}

#[test]
#[ignore = "measurements for the F2-B report: minutes"]
fn batches_against_no_batches() {
    let mut rows = Vec::new();
    for (agents, cycles) in [(18, 5), (50, 5)] {
        for (name, tuning) in [
            ("sin lotes", without_batches(300)),
            ("cola sola", queue_only(300)),
            ("lotes", with_batches(300)),
        ] {
            let report = swarm(agents, cycles, 20261219, tuning);
            eprintln!("--- swarm {agents}x{cycles}, {name}\n{report}");
            assert_clean(&report);
            rows.push((agents, name, report));
        }
    }
    for (agents, name, r) in &rows {
        let land = r.totals.latencies.summary("land");
        eprintln!(
            "RESULT swarm {agents} {name}: wall {:.1} s, {:.2} lands/s, check runs {}, landed {}, conflicts {}, land p50 {:.0} ms p95 {:.0} ms",
            r.wall.as_secs_f64(),
            r.throughput(),
            r.check_runs,
            r.totals.landed,
            r.totals.conflicts,
            land.map_or(0.0, |s| s.p50),
            land.map_or(0.0, |s| s.p95),
        );
    }
    for agents in [18, 50] {
        let find = |name: &str| {
            &rows
                .iter()
                .find(|(a, n, _)| *a == agents && *n == name)
                .expect("row")
                .2
        };
        assert!(find("lotes").throughput() > find("sin lotes").throughput());
        assert!(find("lotes").check_runs < find("sin lotes").check_runs);
    }
}

#[test]
#[ignore = "measurements for the F2-B report: the owner's case, 28 changes at once with a 2 s check"]
fn the_owners_case_28_changes_at_once() {
    let mut walls = Vec::new();
    for (name, tuning) in [
        ("sin lotes", without_batches(2000)),
        ("cola sola", queue_only(2000)),
        ("lotes", with_batches(2000)),
    ] {
        let report = owner_case(28, tuning);
        eprintln!("--- {name}\n{report}");
        assert!(report.violations.is_empty(), "{report}");
        assert_eq!(report.landed, 28);
        walls.push((name, report.wall, report.check_runs));
    }
    for (name, wall, runs) in &walls {
        eprintln!(
            "RESULT owner 28 {name}: {:.2} s, {runs} check runs",
            wall.as_secs_f64()
        );
    }
    assert!(walls[2].1 < walls[0].1);
}
