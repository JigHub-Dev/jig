//! Measurements for the F2-C report (`-- --ignored --nocapture`). Knobs by environment:
//! `JIG_PERF_AGENTS` (default 18), `JIG_PERF_CYCLES` (5), `JIG_PERF_MODE` (`default`, `batches`,
//! `nobatch`), `JIG_PERF_CHECK_MS` (0), `JIG_PERF_SEED`.

use jig_sim::batch_bench::{owner_case, with_batches, without_batches};
use jig_sim::swarm::{SwarmConfig, assert_clean, run};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "measurements for the F2-C report: one swarm, minutes"]
fn perf_swarm() {
    let agents: usize = env("JIG_PERF_AGENTS", 18);
    let cycles: usize = env("JIG_PERF_CYCLES", 5);
    let check_ms: u64 = env("JIG_PERF_CHECK_MS", 0);
    let mode: String = env("JIG_PERF_MODE", "default".to_string());
    let tuning = match mode.as_str() {
        "batches" => Some(with_batches(check_ms)),
        "nobatch" => Some(without_batches(check_ms)),
        _ => None,
    };
    let report = run(SwarmConfig {
        agents,
        cycles,
        seed: env("JIG_PERF_SEED", 20261219),
        tuning,
    });
    eprintln!("{report}");
    assert_clean(&report);
    let mut line = format!(
        "RESULT agents={agents} cycles={cycles} mode={mode} wall_s={:.2} lands_per_s={:.2} cpu_s={:.1} rss_mb={:.0}",
        report.wall.as_secs_f64(),
        report.throughput(),
        report.server_cpu_s,
        report.server_rss_mb
    );
    for op in ["start", "land", "sync", "release"] {
        if let Some(s) = report.totals.latencies.summary(op) {
            line += &format!(
                " {op}_p50={:.0} {op}_p90={:.0} {op}_p99={:.0}",
                s.p50, s.p90, s.p99
            );
        }
        if let Some(s) = report.server_side.summary(op) {
            line += &format!(
                " srv_{op}_p50={:.0} srv_{op}_p90={:.0} srv_{op}_p99={:.0}",
                s.p50, s.p90, s.p99
            );
        }
    }
    eprintln!("{line}");
}

#[test]
#[ignore = "measurements for the F2-C report: n changes landing at once, repeated"]
fn perf_owner() {
    let n: usize = env("JIG_PERF_AGENTS", 28);
    let reps: usize = env("JIG_PERF_CYCLES", 5);
    let check_ms: u64 = env("JIG_PERF_CHECK_MS", 0);
    for rep in 0..reps {
        let r = owner_case(n, with_batches(check_ms));
        assert!(r.violations.is_empty(), "{r}");
        let land = r.land.expect("land samples");
        eprintln!(
            "RESULT owner n={n} rep={rep} wall_s={:.3} check_runs={} landed={} land_p50={:.0} land_p90={:.0} land_max={:.0}",
            r.wall.as_secs_f64(),
            r.check_runs,
            r.landed,
            land.p50,
            land.p90,
            land.max
        );
    }
}
