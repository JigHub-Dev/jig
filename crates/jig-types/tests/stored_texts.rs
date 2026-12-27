//! Every text jig writes down as it stands can be read in English.
//!
//! The places of the server, of what `jig push` sends and of the resolver that write a fixed Spanish
//! text are recognized by how their line starts; the literal there must be in a table of
//! `jig_types::stored`.

use std::path::Path;

use jig_types::lang::Lang;
use jig_types::stored::shown_in;

/// A file under `crates`, and what comes right before a stored literal in it.
const PLACES: [(&str, &str); 11] = [
    (
        "jig-server/src/approval.rs",
        "a.push(\"landed\", \"jigd\", Some(",
    ),
    (
        "jig-server/src/verify/runner.rs",
        "const CONFIG_ONLY: &str =",
    ),
    (
        "jig-server/src/verify/runner.rs",
        "const SAME_RESPONSIBLE: &str =",
    ),
    ("jig-server/src/verify/runner.rs", "self.why ="),
    ("jig-server/src/verify/runner.rs", "NotRun::new("),
    ("jig-server/src/verify/green.rs", "NotRun::new("),
    ("jig-server/src/repair.rs", ".detail ="),
    (
        "jig-server/src/history_push.rs",
        "const NOT_PUBLISHED: &str =",
    ),
    ("jig-server/src/lifecycle.rs", "\"proyecto "),
    ("jig-resolver/src/auth.rs", "const REDACTED: &str ="),
    ("jig-core/src/secrets.rs", "const PRIVATE_KEY: &str ="),
];

/// The string literal `code` starts with, if it starts one.
fn literal(code: &str) -> Option<&str> {
    let body = code.trim_start().strip_prefix('"')?;
    Some(&body[..body.find('"')?])
}

#[test]
fn a_fixed_stored_text_has_its_english() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut missing = Vec::new();
    for (file, before) in PLACES {
        let text = std::fs::read_to_string(crates.join(file)).unwrap();
        let code = text.split("#[cfg(test)]\nmod ").next().unwrap_or("");
        // A place that opens with a quote is itself the start of the literal.
        let keep = if before.starts_with('"') {
            0
        } else {
            before.len()
        };
        for (at, _) in code.match_indices(before) {
            let Some(stored) = literal(&code[at + keep..]) else {
                continue;
            };
            // What has variable parts is a pattern, covered by the tests of the table.
            if !stored.contains('{') && shown_in(Lang::En, stored) == stored {
                missing.push(format!("{file}: {stored:?}"));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}
