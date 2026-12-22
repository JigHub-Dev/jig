//! F7: finding the culprit among many unverified changes. A quick check in the suite and the
//! measurements for the report (`F7_CASES=100,300`, one repetition each, machine load printed).

use jig_sim::culprit_bench::{Case, Method, Plant, run};

#[test]
fn twenty_changes_one_culprit_is_reverted_with_the_new_method() {
    let r = run(Case {
        changes: 20,
        plant: Plant::One,
        method: Method::New,
        full_ms: 150,
    });
    eprintln!("{r}");
    assert!(r.correct, "{r}");
    assert!(r.full_runs <= 3, "{r}");
}

#[test]
#[ignore = "measurement for the F7 report: minutes"]
fn measure() {
    let sizes: Vec<usize> = std::env::var("F7_CASES")
        .unwrap_or_else(|_| "100".into())
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    let methods: Vec<Method> = match std::env::var("F7_METHODS").as_deref() {
        Ok("new") => vec![Method::New],
        Ok("blind") => vec![Method::OldBlind],
        Ok("old") => vec![Method::OldBlind, Method::OldHint],
        _ => vec![Method::OldBlind, Method::OldHint, Method::New],
    };
    let plants = [
        Plant::One,
        Plant::Two,
        Plant::Three,
        Plant::Interaction,
        Plant::FlakyAndOne,
    ];
    let wanted = std::env::var("F7_PLANTS").unwrap_or_default();
    let plants: Vec<Plant> = plants
        .into_iter()
        .filter(|p| wanted.is_empty() || wanted.split(',').any(|w| w == format!("{p:?}")))
        .collect();
    eprintln!(
        "| cambios | caso | método | corridas completas | corridas acotadas | s reales | s simulados | resultado | ok |"
    );
    for changes in sizes {
        for &plant in &plants {
            for &method in &methods {
                let r = run(Case {
                    changes,
                    plant,
                    method,
                    full_ms: 600,
                });
                eprintln!("{r}  (carga {:?})", r.load);
            }
        }
    }
}
