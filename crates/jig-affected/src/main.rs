#![forbid(unsafe_code)]
//! `jig-affected`: the `[verify] affected` command of the jig project (contract F4 §7).
//!
//! Reads the changed paths from the file in `$JIG_CHANGED` (or standard input) and prints `ALL`, `NONE` or
//! `-p <crate>` for every crate that needs its tests. The workspace is the current directory's.

use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use jig_affected::{parse_changed, read_workspace, select};

fn main() -> ExitCode {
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
        eprintln!("jig-affected: no se pudo leer los cambios: {e}");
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
