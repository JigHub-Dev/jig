//! A small, careful reader of shell command lines: it finds the simple commands a line runs (also inside
//! `$(...)`, backticks, subshells, `sh -c '...'`, `eval`) and ignores what is only text (quotes after
//! `echo`, heredoc bodies, comments). It never runs anything and never fails: a line it cannot make sense
//! of yields what it could read.

/// One simple command: its words, quotes removed, and the directory changes that came before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simple {
    /// The words of the command, quotes and escapes resolved.
    pub words: Vec<String>,
    /// The `cd` targets seen earlier in the same line (the last one wins), in order.
    pub cds: Vec<String>,
}

const MAX_DEPTH: usize = 6;

/// Every simple command `line` runs.
pub fn simple_commands(line: &str) -> Vec<Simple> {
    let mut out = Vec::new();
    let mut cds = Vec::new();
    scan(line, 0, &mut cds, &mut out);
    out
}

#[derive(Default)]
struct Cur {
    words: Vec<String>,
    word: String,
    has_word: bool,
}

impl Cur {
    fn end_word(&mut self) {
        if self.has_word {
            self.words.push(std::mem::take(&mut self.word));
            self.has_word = false;
        }
    }
}

fn flush(cur: &mut Cur, cds: &mut Vec<String>, out: &mut Vec<Simple>, depth: usize) {
    cur.end_word();
    if cur.words.is_empty() {
        return;
    }
    let words = std::mem::take(&mut cur.words);
    expand_wrappers(&words, depth, cds, out);
    if words.first().map(String::as_str) == Some("cd")
        && let Some(target) = words.iter().skip(1).find(|w| !w.starts_with('-'))
    {
        cds.push(target.clone());
    }
    out.push(Simple {
        words,
        cds: cds.clone(),
    });
}

/// `sh -c 'text'`, `eval text`: the text is a command line of its own.
fn expand_wrappers(words: &[String], depth: usize, cds: &[String], out: &mut Vec<Simple>) {
    if depth >= MAX_DEPTH {
        return;
    }
    let words = strip_prefix(words);
    let Some(first) = words.first() else { return };
    let base = first.rsplit('/').next().unwrap_or(first);
    if matches!(base, "sh" | "bash" | "zsh" | "dash" | "ksh") {
        let mut i = 1;
        while i < words.len() {
            let w = &words[i];
            if w == "-c" || (w.starts_with('-') && !w.starts_with("--") && w.contains('c')) {
                if let Some(text) = words.get(i + 1) {
                    let mut inner = cds.to_vec();
                    scan(text, depth + 1, &mut inner, out);
                }
                return;
            }
            if !w.starts_with('-') {
                return;
            }
            i += 1;
        }
    } else if base == "eval" && words.len() > 1 {
        let text = words[1..].join(" ");
        let mut inner = cds.to_vec();
        scan(&text, depth + 1, &mut inner, out);
    }
}

/// Drops what can stand in front of the command word: assignments, `command`, `exec`, `env`, `sudo`,
/// `time`, `nohup`, `nice`, `xargs`, reserved words.
pub fn strip_prefix(words: &[String]) -> &[String] {
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let base = w.rsplit('/').next().unwrap_or(w);
        let assignment = w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !k.starts_with(|c: char| c.is_ascii_digit())
        });
        if assignment
            || matches!(
                w,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "while"
                    | "until"
                    | "do"
                    | "!"
                    | "{"
                    | "}"
                    | "fi"
                    | "done"
            )
            || matches!(
                base,
                "command" | "builtin" | "exec" | "time" | "nohup" | "xargs" | "stdbuf"
            )
        {
            i += 1;
            // Options of the wrapper (`xargs -n1`, `command -p`, `time -p`).
            if !assignment && matches!(base, "command" | "xargs" | "time" | "nohup" | "stdbuf") {
                while i < words.len() && words[i].starts_with('-') {
                    i += 1;
                }
            }
            continue;
        }
        if matches!(base, "env" | "sudo" | "nice" | "doas") {
            i += 1;
            while i < words.len() {
                let o = words[i].as_str();
                if o.starts_with('-') {
                    // Options that take a value.
                    let takes = matches!(o, "-u" | "-C" | "-n" | "-g" | "-h" | "-p" | "-U" | "-S");
                    i += 1 + usize::from(takes && i + 1 < words.len());
                } else if o.contains('=') && base == "env" {
                    i += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        break;
    }
    &words[i..]
}

/// Walks `text`, filling `out`. `cds` is shared across the commands of the line.
fn scan(text: &str, depth: usize, cds: &mut Vec<String>, out: &mut Vec<Simple>) {
    if depth > MAX_DEPTH {
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut cur = Cur::default();
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                if chars.get(i + 1) == Some(&'\n') {
                    i += 2;
                    continue;
                }
                if let Some(&n) = chars.get(i + 1) {
                    cur.word.push(n);
                    cur.has_word = true;
                }
                i += 2;
            }
            '\'' => {
                cur.has_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    cur.word.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                cur.has_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    match chars[i] {
                        '\\' if i + 1 < chars.len() => {
                            let n = chars[i + 1];
                            if !matches!(n, '$' | '`' | '"' | '\\' | '\n') {
                                cur.word.push('\\');
                            }
                            if n != '\n' {
                                cur.word.push(n);
                            }
                            i += 2;
                        }
                        '$' if chars.get(i + 1) == Some(&'(') => {
                            let (inner, next) = balanced(&chars, i + 2);
                            let mut c2 = cds.clone();
                            scan(&inner, depth + 1, &mut c2, out);
                            i = next;
                        }
                        '`' => {
                            let (inner, next) = until(&chars, i + 1, '`');
                            let mut c2 = cds.clone();
                            scan(&inner, depth + 1, &mut c2, out);
                            i = next;
                        }
                        ch => {
                            cur.word.push(ch);
                            i += 1;
                        }
                    }
                }
                i += 1;
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                let (inner, next) = balanced(&chars, i + 2);
                let mut c2 = cds.clone();
                scan(&inner, depth + 1, &mut c2, out);
                cur.has_word = true;
                cur.word.push_str("$()");
                i = next;
            }
            '$' if chars.get(i + 1) == Some(&'\'') => {
                // ANSI-C quoting: read as plain single quotes (escapes are rare in command names).
                i += 1;
            }
            '`' => {
                let (inner, next) = until(&chars, i + 1, '`');
                let mut c2 = cds.clone();
                scan(&inner, depth + 1, &mut c2, out);
                cur.has_word = true;
                i = next;
            }
            '#' if !cur.has_word => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ' ' | '\t' => {
                cur.end_word();
                i += 1;
            }
            '\n' => {
                flush(&mut cur, cds, out, depth);
                i += 1;
                // Heredoc bodies are text up to their delimiter line.
                for (delim, strip_tabs) in pending_heredocs.drain(..) {
                    while i < chars.len() {
                        let start = i;
                        while i < chars.len() && chars[i] != '\n' {
                            i += 1;
                        }
                        let line: String = chars[start..i].iter().collect();
                        i += 1;
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if line == delim {
                            break;
                        }
                    }
                }
            }
            ';' | '&' | '|' | '(' | ')' => {
                flush(&mut cur, cds, out, depth);
                i += 1;
            }
            '<' if chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') => {
                cur.end_word();
                i += 2;
                let strip_tabs = chars.get(i) == Some(&'-');
                if strip_tabs {
                    i += 1;
                }
                while chars.get(i).is_some_and(|c| *c == ' ' || *c == '\t') {
                    i += 1;
                }
                let mut delim = String::new();
                while i < chars.len() && !chars[i].is_whitespace() && !";&|()<>".contains(chars[i])
                {
                    if !matches!(chars[i], '\'' | '"' | '\\') {
                        delim.push(chars[i]);
                    }
                    i += 1;
                }
                pending_heredocs.push((delim, strip_tabs));
            }
            _ => {
                cur.word.push(c);
                cur.has_word = true;
                i += 1;
            }
        }
    }
    flush(&mut cur, cds, out, depth);
}

/// The text up to the `)` that closes an opened `$(`, and the index after it.
fn balanced(chars: &[char], mut i: usize) -> (String, usize) {
    let start = i;
    let mut depth = 1;
    while i < chars.len() {
        match chars[i] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (chars[start..i].iter().collect(), i + 1);
                }
            }
            '\'' => {
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    (chars[start..].iter().collect(), chars.len())
}

fn until(chars: &[char], i: usize, end: char) -> (String, usize) {
    let mut j = i;
    while j < chars.len() && chars[j] != end {
        j += 1;
    }
    (chars[i..j].iter().collect(), j + 1)
}
