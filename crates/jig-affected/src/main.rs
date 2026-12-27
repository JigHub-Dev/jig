#![forbid(unsafe_code)]
//! `jig-affected`: the `[verify] affected` command of the jig project (contract F4 §7).
//!
//! Reads the changed paths from the file in `$JIG_CHANGED` (or standard input) and prints `ALL`, `NONE` or
//! `-p <crate>` for every crate that needs its tests. The workspace is the current directory's.

// lang:file

use jig_types::tr;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use jig_affected::{parse_changed, read_workspace, select};

fn main() -> ExitCode {
    let var = |name: &str| std::env::var(name).ok();
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].map(var);
    jig_types::lang::set_process(jig_types::lang::choose(
        var("JIG_LANG").as_deref(),
        None,
        [0, 1, 2].map(|i| locale[i].as_deref()),
    ));
    let mut text = String::new();
    let read = match std::env::var_os("JIG_CHANGED").filter(|p| !p.is_empty()) {
        Some(path) => std::fs::read_to_string(path)
            .map(|t| text = t)
            .map_err(|e| e.to_string()),
        None => std::io::stdin()
            .read_to_string(&mut text)
            .map(|_| ())
            .map_err(|e| e.to_string()),
    };
    if let Err(e) = read {
        eprintln!(
            "{}",
            tr!(es: "jig-affected: no se pudo leer los cambios: {e}", en: "jig-affected: could not read the changes: {e}")
        );
        return ExitCode::from(2);
    }
    match read_workspace(Path::new(".")) {
        Ok(ws) => {
            println!("{}", select(&ws, &parse_changed(&text)).words());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("jig-affected: {e}");
            ExitCode::from(2)
        }
    }
}
