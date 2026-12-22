//! The run on the real project (a lab copy of a Go + Next.js monorepo with installed dependencies).
//! One command: `cargo test --release -p jig-sim --test real_project -- --ignored --nocapture`.
//! `JIG_SIM_REAL_REPS` sets the number of repetitions (default 3).

use jig_sim::real::{RealConfig, run};

#[test]
#[ignore = "needs lab/example-a, go and pnpm; takes minutes and uses lab disk space"]
fn real_project_import_folders_edit_test_land_export() {
    let report = run(&RealConfig::standard());
    eprintln!("{report}");
    assert!(
        report.violations.is_empty(),
        "{} violations:\n{}",
        report.violations.len(),
        report.violations.join("\n")
    );
}
