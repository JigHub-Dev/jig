//! E-mail addresses out of what somebody without a scope on a project reads of its history: the names
//! stay. Only for metadata (authors, motives, notes); never for the contents of files.

use serde_json::Value;

fn local_char(c: char) -> bool {
    c.is_alphanumeric() || "._%+-".contains(c)
}

fn domain_char(c: char) -> bool {
    c.is_alphanumeric() || c == '.' || c == '-'
}

/// The session an agent belongs to: `session/subagent/…` says who works under whom, which is the
/// swarm's business.
pub fn root_agent(agent: &str) -> &str {
    agent.split('/').next().unwrap_or(agent)
}

/// `<…@…>` becomes `<>`, so that a Git identity keeps its shape.
fn bracketed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..=open]);
        rest = &rest[open + 1..];
        if let Some(end) = rest.find(['<', '>', '\n'])
            && rest[end..].starts_with('>')
            && rest[..end].contains('@')
            && !rest[..end].contains(char::is_whitespace)
        {
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// `text` without the e-mail addresses it holds. An address is `local@domain` with a domain that ends
/// in a word (`@12` and `tool@1.2.3` are not), one after `<`, or one cut short by `…`.
pub(crate) fn emails(text: &str) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let text = bracketed(text);
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (at, _) in text.match_indices('@') {
        if at < done {
            continue;
        }
        let start = text[done..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| local_char(*c))
            .last()
            .map_or(at, |(i, _)| done + i);
        let after = &text[at + 1..];
        let length = after.find(|c| !domain_char(c)).unwrap_or(after.len());
        let domain = after[..length].trim_end_matches(['.', '-']);
        let last = domain.rsplit('.').next().unwrap_or("");
        let is_word = domain.contains('.')
            && last.chars().count() >= 2
            && last.chars().all(char::is_alphabetic);
        let cut = after[length..].starts_with('…');
        if start == at || !(cut || (is_word && !domain.is_empty())) {
            continue;
        }
        out.push_str(&text[done..start]);
        done = at + 1 + domain.len();
    }
    out.push_str(&text[done..]);
    out
}

/// Applies [`emails`] to every string of `value`, except under the keys of `keep` (paths of files).
pub fn value(value: &mut Value, keep: &[&str]) {
    match value {
        Value::String(s) if s.contains('@') => *s = emails(s),
        Value::Array(list) => list.iter_mut().for_each(|v| self::value(v, keep)),
        Value::Object(map) => {
            for (key, v) in map {
                if !keep.contains(&key.as_str()) {
                    self::value(v, keep);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_go_and_names_and_versions_stay() {
        for (from, to) in [
            ("Ana <ana@ejemplo.com> 1 +0000", "Ana <> 1 +0000"),
            ("<ana@localhost> 1 +0000", "<> 1 +0000"),
            ("bot <1+b[bot]@users.noreply.github.com>", "bot <>"),
            ("ana@ejemplo.com", ""),
            ("escribe a josé.p+x@correo.es.", "escribe a ."),
            ("Co-Authored-By: Bo <bo@x.io>", "Co-Authored-By: Bo <>"),
            ("cortado ana@ejem…", "cortado …"),
            ("ana@x.com,ana@x.org", ","),
        ] {
            assert_eq!(emails(from), to, "{from}");
        }
        for same in [
            "tronco@12",
            "@105 y @types/node",
            "actions/checkout@v4",
            "react@18.2.0",
            "Vec<a @ b>",
        ] {
            assert_eq!(emails(same), same);
        }
    }
}
