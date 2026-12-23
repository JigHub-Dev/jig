//! What leaves this machine in an error: never where the server keeps things nor its secrets.
//!
//! Three things are replaced, in errors only: the paths the error itself says it wrote
//! ([`JigError::server_path`]); as a backstop for a path nobody marked, the server's own directories
//! where they stand as a whole path (at the start of a word, followed by `/` or ending the string);
//! and the exact value of a secret of this process's environment. Nothing else of the text changes.
//!
//! **A convenience only, not a protection.** A secret that is encoded or split gets through, and so
//! does whatever is not in this process's environment. Nothing may rely on it to keep a secret.
//!
//! [`JigError::server_path`]: jig_types::JigError::server_path

use std::path::Path;

use serde_json::Value;

/// The key under which a transport hands [`error`] the paths of an error.
pub const SERVER_PATHS: &str = "server_paths";

/// A variable holds a secret when its name has one of these.
const SECRET_NAMES: [&str; 8] = [
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
];
/// Shorter values are too common in ordinary text to be told apart.
const SHORTEST: usize = 8;

/// Makes `error` (the `{code, message, details}` of an answer) fit to leave this machine: takes out
/// its [`SERVER_PATHS`], writes each of them under the name of the one of `roots` that holds it
/// (`<server>` for none) and replaces the secrets by `[redacted]`.
pub fn error(error: &mut Value, roots: &[(&Path, &str)]) {
    let Some(map) = error.as_object_mut() else {
        return;
    };
    let mut paths: Vec<(String, String)> = Vec::new();
    for path in map
        .remove(SERVER_PATHS)
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .filter(|p| p.len() > 1)
    {
        paths.push((path.to_string(), shown_as(Path::new(path), roots)));
    }
    // The longest first: a folder before the directory that holds it.
    paths.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    let known = Known {
        paths,
        roots: prefixes(roots),
        secrets: secrets(),
    };
    for key in ["message", "details"] {
        if let Some(value) = map.get_mut(key) {
            rewrite(value, &known);
        }
    }
}

/// `text`, a line of a job's log, with `paths` replaced by their placeholders, the values of this
/// process's environment by `[redacted]` and any user's home by `<home>`.
pub(crate) fn redact(text: &str, paths: &[(&Path, &str)]) -> String {
    const HARMLESS: [&str; 9] = [
        "PATH", "LANG", "TERM", "SHELL", "USER", "LOGNAME", "PWD", "OLDPWD", "_",
    ];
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

/// Takes every [`SERVER_PATHS`] out of `value`: what a local caller is told, its text untouched.
pub fn unmark(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(unmark),
        Value::Object(map) => {
            map.remove(SERVER_PATHS);
            map.values_mut().for_each(unmark);
        }
        _ => {}
    }
}

struct Known {
    paths: Vec<(String, String)>,
    roots: Vec<(String, String)>,
    secrets: Vec<String>,
}

/// Each root as written and as the disk names it, without a final `/`, the longest first.
fn prefixes(roots: &[(&Path, &str)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (root, name) in roots {
        let real = std::fs::canonicalize(root).ok();
        for root in std::iter::once(*root).chain(real.as_deref()) {
            if let Some(root) = root.to_str() {
                let root = root.trim_end_matches('/');
                if !root.is_empty() {
                    out.push((root.to_string(), (*name).to_string()));
                }
            }
        }
    }
    out.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    out
}

/// `path` as it may be said: relative to the root that holds it.
fn shown_as(path: &Path, roots: &[(&Path, &str)]) -> String {
    let mut best: Option<(usize, String)> = None;
    for (root, name) in roots {
        let real = std::fs::canonicalize(root).ok();
        for root in std::iter::once(*root).chain(real.as_deref()) {
            let Ok(rest) = path.strip_prefix(root) else {
                continue;
            };
            let depth = root.components().count();
            if best.as_ref().is_none_or(|(d, _)| depth > *d) {
                let shown = if rest.as_os_str().is_empty() {
                    (*name).to_string()
                } else {
                    format!("{name}/{}", rest.display())
                };
                best = Some((depth, shown));
            }
        }
    }
    best.map_or_else(|| "<server>".to_string(), |(_, shown)| shown)
}

fn secrets() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.to_str()?.to_ascii_uppercase();
            let value = value.into_string().ok()?;
            let secret = SECRET_NAMES.iter().any(|s| name.contains(s));
            // A value that is a path says where a secret is, not what it is.
            (secret && value.len() >= SHORTEST && !value.starts_with('/')).then_some(value)
        })
        .collect()
}

fn rewrite(value: &mut Value, known: &Known) {
    match value {
        Value::String(text) => {
            for (path, shown) in &known.paths {
                if text.contains(path.as_str()) {
                    *text = replace_path(text, path, shown);
                }
            }
            for (root, shown) in &known.roots {
                if text.contains(root.as_str()) {
                    *text = replace_root(text, root, shown);
                }
            }
            for secret in &known.secrets {
                if text.contains(secret.as_str()) {
                    *text = text.replace(secret.as_str(), "[redacted]");
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| rewrite(v, known)),
        Value::Object(map) => map.values_mut().for_each(|v| rewrite(v, known)),
        _ => {}
    }
}

/// Replaces `root` where a path starts with it: not inside a longer path, and followed by `/` or
/// by the end of the text.
fn replace_root(text: &str, root: &str, shown: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before = None;
    while let Some(at) = rest.find(root) {
        out.push_str(&rest[..at]);
        before = rest[..at].chars().next_back().or(before);
        let after = &rest[at + root.len()..];
        let starts = before.is_none_or(|c: char| c.is_whitespace() || "\"'`(=:[".contains(c));
        let whole = after.is_empty() || after.starts_with('/');
        out.push_str(if starts && whole { shown } else { root });
        before = root.chars().next_back();
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Replaces `path` where it is a whole path or the start of one, not the start of a longer name.
fn replace_path(text: &str, path: &str, shown: &str) -> String {
    let part_of_a_name = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(path) {
        let after = &rest[at + path.len()..];
        let mut next = after.chars();
        let longer = match next.next() {
            Some('.') => next.next().is_some_and(part_of_a_name),
            Some(c) => part_of_a_name(c),
            None => false,
        };
        out.push_str(&rest[..at]);
        out.push_str(if longer { path } else { shown });
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_directory_of_the_server_nobody_marked_is_replaced_as_a_whole_path() {
        let roots = [(Path::new("/srv/jig/"), "<home>")];
        let kept = "/srv/jig-2/a x/srv/jig/a /srv/jig.bak";
        let mut said = json!({
            "message": format!("open '/srv/jig/a/b': {kept} /srv/jig"),
        });
        error(&mut said, &roots);
        assert_eq!(said["message"], format!("open '<home>/a/b': {kept} <home>"));
    }

    #[test]
    fn only_the_marked_paths_of_the_server_are_replaced() {
        let roots = [
            (Path::new("/srv/jig"), "<home>"),
            (Path::new("/srv/jig/work"), "<project>"),
        ];
        // A line of a project that looks like a path of the disk, and was not marked.
        let quoted = "docs/Users/ana/a.md: see /home/ana/x, /tmp/y and docs/srv/jig/work/q";
        let mut said = json!({
            "code": "Conflict",
            "message": format!("/srv/jig/work/p/a.rs and /srv/jig/work/p-2: {quoted}"),
            "details": {"at": ["/opt/repo"], "line": quoted},
            "server_paths": ["/srv/jig/work/p", "/opt/repo"],
        });
        error(&mut said, &roots);
        assert_eq!(
            said,
            json!({
                "code": "Conflict",
                "message": format!("<project>/p/a.rs and <project>/p-2: {quoted}"),
                "details": {"at": ["<server>"], "line": quoted},
            })
        );
    }
}
