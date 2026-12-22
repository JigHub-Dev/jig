//! The bank of conflict packages (contract F3 §A.12).
//!
//! f3-bench gen <git-dir> <prs.json> <files.json> <out-dir>
//! f3-bench run <out-dir> <label> <command> [--timeout S] [--sandbox on|off] [--only SUBSTR]
//!              [--expected-env VAR] [--check CMD] [--test CMD]

mod bank;
mod logic;
mod run;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((cmd, rest)) if cmd == "gen" => bank::generate(rest),
        Some((cmd, rest)) if cmd == "run" => run::run(rest),
        _ => {
            eprintln!("usage: f3-bench gen <git-dir> <prs.json> <files.json> <out-dir>");
            eprintln!("       f3-bench run <out-dir> <label> <command> [flags]");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("f3-bench: {e}");
        std::process::exit(1);
    }
}
