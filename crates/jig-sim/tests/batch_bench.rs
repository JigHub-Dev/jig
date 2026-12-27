//! Batch entry with real processes (contract F2 §B): a quick check in the regular suite and the
//! measurements of the F2-B report (`-- --ignored --nocapture`).

use jig_sim::batch_bench::{
    land_loop, owner_case, queue_only, swarm, with_batches, without_batches,
};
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

/// The two cases that decide a change to the wait for company: the lone agent and agents that land
/// now and then. Run like [`batch_window_perf`].
#[test]
#[ignore = "measurements of the batch window: under a minute per build"]
fn batch_window_deciding_cases() {
    let tuning = || with_batches(0);
    eprintln!("{}", land_loop(1, 60, 0, 120, tuning()).line("solo"));
    let paced = land_loop(8, 20, 300, 0, tuning());
    eprintln!("{}", paced.line("8 agents, pause 0-300 ms"));
}

/// The wait for company (`[batch] window_ms`), to compare two builds: run it once per build with
/// `JIG_SIM_BIN_DIR` pointing at its `jig` and `jigd`, taking turns.
#[test]
#[ignore = "measurements of the batch window: about a minute per build"]
fn batch_window_perf() {
    let tuning = || with_batches(0);
    // One agent, a moment between lands (as one that edits): the lone `land`.
    let lone = land_loop(1, 60, 0, 120, tuning());
    eprintln!("{}", lone.line("solo"));
    for agents in [8, 20] {
        let tight = land_loop(agents, 25, 0, 0, tuning());
        eprintln!("{}", tight.line(&format!("{agents} agents back to back")));
        let paced = land_loop(agents, 20, 300, 0, tuning());
        eprintln!(
            "{}",
            paced.line(&format!("{agents} agents, pause 0-300 ms"))
        );
        let burst: Vec<_> = (0..5).map(|_| owner_case(agents, tuning())).collect();
        let mut walls: Vec<f64> = burst
            .iter()
            .map(|r| r.wall.as_secs_f64() * 1000.0)
            .collect();
        walls.sort_by(f64::total_cmp);
        let batches: usize = burst.iter().map(|r| r.check_runs).sum();
        let landed: usize = burst.iter().map(|r| r.landed).sum();
        eprintln!(
            "RESULT {agents} agents, one burst from idle (5 times): wall p50 {:.1} ms, {:.2} changes/batch, {:.3} batches/change",
            walls[2],
            landed as f64 / batches.max(1) as f64,
            batches as f64 / landed.max(1) as f64
        );
    }
}
