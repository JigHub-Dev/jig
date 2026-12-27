//! `translate` as it read a text before the tables were prepared once: every pair in order, taken
//! apart for each text. Kept here to hold the new one to the same answers.

use jig_types::lang::Lang;
use jig_types::stored::{FIXED, MOTIVES, NAMES, Pair, translate};
use serde_json::{Value, json};

use super::{ANY, MESSAGES};

enum Part {
    Text(String),
    Var { mark: Option<char>, name: String },
}

fn parse(pattern: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                text.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                text.push('}');
            }
            '{' => {
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                let mark = chars.next_if(|c| matches!(c, '*' | '&'));
                let name = chars.by_ref().take_while(|c| *c != '}').collect();
                parts.push(Part::Var { mark, name });
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    parts
}

fn captures<'a, 't>(parts: &'a [Part], text: &'t str) -> Option<Vec<(&'a str, &'t str)>> {
    let mut found = Vec::new();
    let mut rest = text;
    let mut open: Option<&'a str> = None;
    for (i, part) in parts.iter().enumerate() {
        match part {
            Part::Var { name, .. } => {
                if let Some(before) = open.replace(name) {
                    found.push((before, ""));
                }
            }
            Part::Text(literal) => {
                let last = i + 1 == parts.len();
                match open.take() {
                    None => rest = rest.strip_prefix(literal.as_str())?,
                    Some(name) if last => {
                        found.push((name, rest.strip_suffix(literal.as_str())?));
                        rest = "";
                    }
                    Some(name) => {
                        let at = rest.find(literal.as_str())?;
                        found.push((name, &rest[..at]));
                        rest = &rest[at + literal.len()..];
                    }
                }
            }
        }
    }
    match open {
        Some(name) => found.push((name, rest)),
        None if !rest.is_empty() => return None,
        None => {}
    }
    Some(found)
}

fn old_translate(tables: &[&[Pair]], to: Lang, text: &str) -> Option<String> {
    for (es, en) in tables.iter().flat_map(|t| t.iter()) {
        let (from, into) = match to {
            Lang::En => (es, en),
            Lang::Es => (en, es),
        };
        let head = from.split(['{', '}']).next().unwrap_or("");
        if !text.starts_with(head) {
            continue;
        }
        let parts = parse(from);
        let Some(found) = captures(&parts, text) else {
            continue;
        };
        let mut out = String::new();
        for part in parse(into) {
            match part {
                Part::Text(literal) => out.push_str(&literal),
                Part::Var { mark, name } => {
                    let value = found.iter().find(|(n, _)| *n == name).map_or("", |f| f.1);
                    match mark {
                        Some('*') => match old_translate(tables, to, value) {
                            Some(inner) => out.push_str(&inner),
                            None => out.push_str(value),
                        },
                        Some('&') => {
                            let (was, is) = match to {
                                Lang::En => ("» (agente ", "» (agent "),
                                Lang::Es => ("» (agent ", "» (agente "),
                            };
                            out.push_str(&value.replace(was, is));
                        }
                        _ => out.push_str(value),
                    }
                }
            }
        }
        return Some(out);
    }
    None
}

/// `pattern` with `value` of each of its variable parts in it.
fn filled(pattern: &str, value: impl Fn(&str) -> String) -> String {
    parse(pattern)
        .iter()
        .map(|p| match p {
            Part::Text(t) => t.clone(),
            Part::Var { name, .. } => value(name),
        })
        .collect()
}

#[test]
fn a_text_is_read_as_it_was_before_the_tables_were_prepared() {
    let pairs: Vec<&Pair> = ANY.iter().flat_map(|t| t.iter()).collect();
    let mut texts: Vec<String> = [
        "",
        "modify",
        "add",
        "draft",
        "{",
        "}",
        "ñ",
        "nothing of jig's",
        "una persona escribió esto (y lo dejó",
    ]
    .map(String::from)
    .to_vec();
    for (at, (es, en)) in pairs.iter().enumerate() {
        // Another pattern of either language inside each part, for the `{*x}` read in turn.
        let (inner_es, inner_en) = pairs[(at * 7 + 1) % pairs.len()];
        for (pattern, inner) in [(es, inner_es), (en, inner_en)] {
            let plain = filled(pattern, |name| format!("7{name}7"));
            match at % 3 {
                0 => texts.push(filled(pattern, |_| String::new())),
                1 => texts.push(filled(pattern, |_| {
                    filled(inner, |n| format!("» (agente {n}) » (agent {n})"))
                })),
                _ => {
                    texts.push(format!("{plain} y más"));
                    texts.push(format!("x{plain}"));
                    let mut cut = plain.clone();
                    cut.pop();
                    texts.push(cut);
                }
            }
            texts.push(plain);
        }
    }
    // Without optimizations the old reading takes minutes over all of them: one in thirteen there.
    let step = if cfg!(debug_assertions) { 13 } else { 1 };
    let (mut read, mut left) = (0, 0);
    for text in texts.iter().step_by(step) {
        for to in [Lang::En, Lang::Es] {
            let new = translate(ANY, to, text);
            assert_eq!(new, old_translate(ANY, to, text), "{to:?} {text:?}");
            match new {
                Some(_) => read += 1,
                None => left += 1,
            }
        }
    }
    println!(
        "{} pairs, {} texts, {read} read, {left} left",
        pairs.len(),
        texts.len().div_ceil(step)
    );
    // The tables of a server and of the board, which share the cache.
    for tables in [&[MESSAGES, FIXED][..], &[MOTIVES, NAMES, FIXED], &[NAMES]] {
        for text in texts.iter().step_by(step * 11) {
            for to in [Lang::En, Lang::Es] {
                assert_eq!(translate(tables, to, text), old_translate(tables, to, text));
            }
        }
    }
}

/// The texts `read_answer` hands to `translate` with all the tables, of an answer of these two.
fn said(answer: &Value, out: &mut Vec<String>) {
    match answer {
        Value::Object(map) => {
            for (key, value) in map {
                match value {
                    Value::String(text) if matches!(key.as_str(), "kind" | "op") => {
                        out.push(text.clone())
                    }
                    _ => said(value, out),
                }
            }
        }
        Value::Array(list) => list.iter().for_each(|v| said(v, out)),
        _ => {}
    }
}

#[test]
#[ignore = "a measure: run with --release --ignored --nocapture"]
fn measure_reading_an_answer_in_english() {
    let op = |i: usize| ["modify", "modify", "modify", "add", "delete"][i % 5];
    let files: Vec<Value> = (0..50)
        .map(|i| json!({"path": format!("src/m{i}.rs"), "op": op(i), "added": 3, "removed": 1, "diff": "@@ -1 +1 @@\n-a\n+b\n"}))
        .collect();
    let diff = json!({"label": {"kind": "draft", "base_tx": 700}, "matching": 50, "path": null, "files": files, "added": 150, "removed": 50});
    let changes: Vec<Value> = (0..50)
        .map(|i| json!({"op": op(i), "path": format!("src/m{i}.rs")}))
        .collect();
    let sync = json!({"folder": "jig-01", "tip": 701, "entered": {"total": 50, "changes": changes}, "conflicts": [], "joined": [], "renumbered": [], "draft": 3, "overlaps": [], "skipped": []});
    let median = |mut run: Box<dyn FnMut() + '_>| {
        let mut took: Vec<_> = (0..101)
            .map(|_| {
                let start = std::time::Instant::now();
                run();
                start.elapsed()
            })
            .collect();
        took.sort();
        took[took.len() / 2]
    };
    for (name, answer) in [("diff", &diff), ("sync", &sync)] {
        let mut texts = Vec::new();
        said(answer, &mut texts);
        let before = median(Box::new(|| {
            for text in &texts {
                std::hint::black_box(old_translate(ANY, Lang::En, std::hint::black_box(text)));
            }
        }));
        let after = median(Box::new(|| {
            for text in &texts {
                std::hint::black_box(translate(ANY, Lang::En, std::hint::black_box(text)));
            }
        }));
        println!(
            "MEASURE {name}: {} texts, before {before:?}, after {after:?}",
            texts.len()
        );
    }
    for to in [Lang::En, Lang::Es] {
        // Another slice of the same table is prepared anew: what a command with one text pays.
        let copy: &'static [Pair] = Box::leak(MESSAGES.to_vec().into_boxed_slice());
        let start = std::time::Instant::now();
        translate(&[copy], to, "modify");
        let new = start.elapsed();
        let start = std::time::Instant::now();
        std::hint::black_box(old_translate(&[copy], to, "modify"));
        println!("MEASURE one text before {to:?}: {:?}", start.elapsed());
        println!("MEASURE first text {to:?}: {new:?}");
    }
}
