//! A small unified diff for the side diffs of a package (text only; context of 3 lines).

use jig_core::{LineHunk, line_hunks, split_lines};

const CONTEXT: usize = 3;

fn line_text(line: &[u8]) -> String {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    String::from_utf8_lossy(trimmed).into_owned()
}

/// Whether the bytes are worth diffing as text: no NUL in the first 8 KiB.
pub fn is_text(bytes: &[u8]) -> bool {
    !bytes[..bytes.len().min(8192)].contains(&0)
}

/// The unified diff of one path; `None` on a side means the file is absent there. Binary content
/// gets a one-line note instead of a diff.
pub fn unified_diff(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> String {
    let (from, to) = (
        old.map_or("/dev/null".to_string(), |_| format!("a/{path}")),
        new.map_or("/dev/null".to_string(), |_| format!("b/{path}")),
    );
    let mut out = format!("--- {from}\n+++ {to}\n");
    let (a, b) = (old.unwrap_or(&[]), new.unwrap_or(&[]));
    if !is_text(a) || !is_text(b) {
        out.push_str("Binary content differs (not shown).\n");
        return out;
    }
    if a == b {
        out.push_str("(no differences)\n");
        return out;
    }
    let (al, bl) = (split_lines(a), split_lines(b));
    let hunks = line_hunks(a, b);
    // Group hunks whose context would overlap into one block.
    let mut blocks: Vec<Vec<LineHunk>> = Vec::new();
    for h in hunks {
        match blocks.last_mut() {
            Some(block)
                if h.a_start
                    .saturating_sub(block.last().map_or(0, |l| l.a_end))
                    <= 2 * CONTEXT =>
            {
                block.push(h);
            }
            _ => blocks.push(vec![h]),
        }
    }
    for block in blocks {
        let first = block[0];
        let last = block[block.len() - 1];
        let a_from = first.a_start.saturating_sub(CONTEXT);
        let a_to = (last.a_end + CONTEXT).min(al.len());
        let b_from = first.b_start.saturating_sub(CONTEXT);
        let b_to = (last.b_end + CONTEXT).min(bl.len());
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            a_from + 1,
            a_to - a_from,
            b_from + 1,
            b_to - b_from
        ));
        let mut at = a_from;
        for h in &block {
            for line in &al[at..h.a_start] {
                out.push_str(&format!(" {}\n", line_text(line)));
            }
            for line in &al[h.a_start..h.a_end] {
                out.push_str(&format!("-{}\n", line_text(line)));
            }
            for line in &bl[h.b_start..h.b_end] {
                out.push_str(&format!("+{}\n", line_text(line)));
            }
            at = h.a_end;
        }
        for line in &al[at..a_to] {
            out.push_str(&format!(" {}\n", line_text(line)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_shows_its_context_and_the_removed_and_added_lines() {
        let old = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = b"1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n10\n";
        let d = unified_diff("f.txt", Some(old), Some(new));
        assert_eq!(
            d,
            "--- a/f.txt\n+++ b/f.txt\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+FIVE\n 6\n 7\n 8\n"
        );
    }

    #[test]
    fn creation_deletion_and_binary_are_named() {
        assert!(
            unified_diff("n", None, Some(b"x\n"))
                .starts_with("--- /dev/null\n+++ b/n\n@@ -1,0 +1,1 @@\n+x\n")
        );
        assert!(unified_diff("n", Some(b"x\n"), None).contains("+++ /dev/null\n"));
        assert!(unified_diff("b", Some(b"\0a"), Some(b"\0b")).contains("Binary"));
    }
}
