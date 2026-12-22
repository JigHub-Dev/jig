//! What leaves this machine in the output of a command or in an error: never the values of its
//! environment nor where things are on its disk.
//!
//! **A convenience only, not a protection.** It only replaces what it recognises as it is written:
//! anything encoded, split or shorter than a few bytes gets through, and so does whatever is not in
//! this process's environment. Nothing may rely on it to keep a secret.

use std::path::Path;

/// Variables whose value says nothing about the machine.
const HARMLESS: [&str; 9] = [
    "PATH", "LANG", "TERM", "SHELL", "USER", "LOGNAME", "PWD", "OLDPWD", "_",
];
/// Shorter values are too common in ordinary text to be told apart.
const SHORTEST: usize = 8;

/// `text` with `paths` replaced by their placeholders, the values of this process's environment by
/// `[redacted]` and any user's home by `<home>`.
pub fn redact(text: &str, paths: &[(&Path, &str)]) -> String {
    let mut known: Vec<(String, &str)> = Vec::new();
    for (path, name) in paths {
        let real = std::fs::canonicalize(path).ok();
        for p in std::iter::once(*path).chain(real.as_deref()) {
            if let Some(p) = p.to_str().filter(|p| p.len() > 1) {
                known.push((p.trim_end_matches('/').to_string(), name));
            }
        }
    }
    for (name, value) in std::env::vars_os() {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            continue;
        };
        if value.len() >= SHORTEST
            && !HARMLESS.contains(&name)
            && !name.starts_with("LC_")
            && !value.starts_with('/')
        {
            known.push((value.to_string(), "[redacted]"));
        }
    }
    // The longest first: a folder before the directory that holds it.
    known.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
    let mut out = text.to_string();
    for (found, name) in known {
        if out.contains(&found) {
            out = out.replace(&found, name);
        }
    }
    ["/Users/", "/home/"]
        .into_iter()
        .fold(out, |out, root| without_home(&out, root))
}

/// Replaces `<root><user>` by `<home>`.
fn without_home(text: &str, root: &str) -> String {
    let mut parts = text.split(root);
    let mut out = parts.next().unwrap_or_default().to_string();
    for rest in parts {
        let end = rest
            .find(|c: char| c == '/' || c.is_whitespace() || "\"':),;".contains(c))
            .unwrap_or(rest.len());
        if end == 0 {
            out.push_str(root);
        } else {
            out.push_str("<home>");
        }
        out.push_str(&rest[end..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_the_disk_nor_the_environment_leaves() {
        let paths = [
            (Path::new("/srv/jig"), "<home>"),
            (Path::new("/srv/jig/work/p"), "<project>"),
        ];
        let value = std::env::var("CARGO_PKG_DESCRIPTION")
            .ok()
            .filter(|v| v.len() >= SHORTEST)
            .unwrap_or_default();
        let text = format!("/srv/jig/work/p/a.rs /srv/jig/x /Users/ana/.ssh /home/bo: {value}");
        let said = redact(&text, &paths);
        assert!(
            said.starts_with("<project>/a.rs <home>/x <home>/.ssh <home>:"),
            "{said}"
        );
        assert!(value.is_empty() || !said.contains(&value), "{said}");
    }
}
