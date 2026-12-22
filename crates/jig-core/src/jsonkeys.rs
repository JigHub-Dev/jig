//! `keys` rule: three-way merge of JSON objects by key, keeping key order and the text of values
//! (contract F2 §A.3.1).

use std::collections::{HashMap, HashSet};

use crate::order::merge_order;

/// A JSON value that keeps the written form of scalars and arrays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Json {
    /// `null`, `true`, `false` or a number, as written.
    Scalar(String),
    /// A string with its quotes and escapes, as written.
    Str(String),
    /// An array, as written (arrays are atomic values).
    Raw(String),
    /// An object; keys keep their written form without quotes.
    Obj(Vec<(String, Json)>),
}

const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while let Some(c) = self.src.as_bytes().get(self.pos) {
            if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn string(&mut self) -> Option<&'a str> {
        let start = self.pos;
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        loop {
            match self.peek()? {
                b'"' => {
                    self.pos += 1;
                    return Some(&self.src[start..self.pos]);
                }
                b'\\' => match *self.src.as_bytes().get(self.pos + 1)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.pos += 2,
                    b'u' => {
                        let hex = self.src.as_bytes().get(self.pos + 2..self.pos + 6)?;
                        if !hex.iter().all(u8::is_ascii_hexdigit) {
                            return None;
                        }
                        self.pos += 6;
                    }
                    _ => return None,
                },
                c if c < 0x20 => return None,
                _ => self.pos += 1,
            }
        }
    }

    /// Checks one value of any kind against the JSON grammar and moves past it.
    fn strict(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.ws();
        match self.peek()? {
            b'"' => {
                self.string()?;
            }
            b'{' => {
                self.pos += 1;
                self.ws();
                if self.peek()? == b'}' {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.ws();
                    self.string()?;
                    self.ws();
                    if self.peek()? != b':' {
                        return None;
                    }
                    self.pos += 1;
                    self.strict(depth + 1)?;
                    self.ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.ws();
                if self.peek()? == b']' {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.strict(depth + 1)?;
                    self.ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b't' => self.literal("true")?,
            b'f' => self.literal("false")?,
            b'n' => self.literal("null")?,
            _ => self.number()?,
        }
        Some(())
    }

    fn literal(&mut self, word: &str) -> Option<()> {
        self.src[self.pos..]
            .starts_with(word)
            .then(|| self.pos += word.len())
    }

    /// `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`
    fn number(&mut self) -> Option<()> {
        let digits = |p: &mut Self| {
            let from = p.pos;
            while p.peek().is_some_and(|c| c.is_ascii_digit()) {
                p.pos += 1;
            }
            p.pos > from
        };
        if self.peek()? == b'-' {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                digits(self);
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !digits(self) {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !digits(self) {
                return None;
            }
        }
        Some(())
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.ws();
        match self.peek()? {
            b'{' => {
                self.pos += 1;
                let mut entries: Vec<(String, Json)> = Vec::new();
                let mut seen: HashSet<&'a str> = HashSet::new();
                self.ws();
                if self.peek()? == b'}' {
                    self.pos += 1;
                    return Some(Json::Obj(entries));
                }
                loop {
                    self.ws();
                    let quoted = self.string()?;
                    let key = &quoted[1..quoted.len() - 1];
                    if !seen.insert(key) {
                        return None;
                    }
                    let key = key.to_string();
                    self.ws();
                    if self.peek()? != b':' {
                        return None;
                    }
                    self.pos += 1;
                    let v = self.value(depth + 1)?;
                    entries.push((key, v));
                    self.ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Some(Json::Obj(entries));
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                let start = self.pos;
                self.strict(depth)?;
                Some(Json::Raw(self.src[start..self.pos].to_string()))
            }
            b'"' => Some(Json::Str(self.string()?.to_string())),
            _ => {
                let start = self.pos;
                self.strict(depth)?;
                Some(Json::Scalar(self.src[start..self.pos].to_string()))
            }
        }
    }
}

/// Parses a document whose root is an object; `None` for anything else or invalid JSON.
pub fn parse(bytes: &[u8]) -> Option<Json> {
    let src = std::str::from_utf8(bytes).ok()?;
    let mut p = Parser { src, pos: 0 };
    let v = p.value(0)?;
    p.ws();
    (p.pos == src.len() && matches!(v, Json::Obj(_))).then_some(v)
}

/// How a document is laid out when written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Style {
    indent: String,
    final_newline: bool,
}

/// Detects the layout of `bytes`: the indentation of the first indented line and the final newline.
pub fn style_of(bytes: &[u8]) -> Option<Style> {
    let src = std::str::from_utf8(bytes).ok()?;
    let first_break = src.find('\n')?;
    let rest = &src[first_break + 1..];
    let indent: String = rest
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    if indent.is_empty() || indent.contains(' ') && indent.contains('\t') {
        return None;
    }
    Some(Style {
        indent,
        final_newline: src.ends_with('\n'),
    })
}

fn write_value(v: &Json, depth: usize, style: &Style, out: &mut String) {
    match v {
        Json::Scalar(s) | Json::Str(s) | Json::Raw(s) => out.push_str(s),
        Json::Obj(entries) if entries.is_empty() => out.push_str("{}"),
        Json::Obj(entries) => {
            out.push_str("{\n");
            for (i, (key, value)) in entries.iter().enumerate() {
                for _ in 0..=depth {
                    out.push_str(&style.indent);
                }
                out.push('"');
                out.push_str(key);
                out.push_str("\": ");
                write_value(value, depth + 1, style, out);
                if i + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..depth {
                out.push_str(&style.indent);
            }
            out.push('}');
        }
    }
}

/// Writes `v` in `style`.
pub fn write(v: &Json, style: &Style) -> Vec<u8> {
    let mut out = String::new();
    write_value(v, 0, style, &mut out);
    if style.final_newline {
        out.push('\n');
    }
    out.into_bytes()
}

/// Outcome of [`merge_keys`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeysMerge {
    /// The merged document.
    Clean(Vec<u8>),
    /// Keys (dotted paths) both sides changed differently.
    Conflict(Vec<String>),
    /// The rule cannot apply (not an object document, or a layout that would not round-trip).
    Unfit,
}

fn merge_value(
    base: Option<&Json>,
    mine: Option<&Json>,
    theirs: Option<&Json>,
    path: &mut Vec<String>,
    conflicts: &mut Vec<String>,
) -> Option<Json> {
    if mine == theirs {
        return mine.cloned();
    }
    if mine == base {
        return theirs.cloned();
    }
    if theirs == base {
        return mine.cloned();
    }
    if let (Some(Json::Obj(m)), Some(Json::Obj(t))) = (mine, theirs) {
        let empty = Vec::new();
        let b = match base {
            Some(Json::Obj(b)) => b,
            _ => &empty,
        };
        return Some(Json::Obj(merge_objects(b, m, t, path, conflicts)));
    }
    conflicts.push(path.join("."));
    mine.cloned()
}

fn merge_objects(
    base: &[(String, Json)],
    mine: &[(String, Json)],
    theirs: &[(String, Json)],
    path: &mut Vec<String>,
    conflicts: &mut Vec<String>,
) -> Vec<(String, Json)> {
    let keys = |o: &[(String, Json)]| -> Vec<String> { o.iter().map(|(k, _)| k.clone()).collect() };
    let index = |o: &'_ [(String, Json)]| -> HashMap<String, usize> {
        o.iter()
            .enumerate()
            .map(|(i, (k, _))| (k.clone(), i))
            .collect()
    };
    let (bi, mi, ti) = (index(base), index(mine), index(theirs));
    let get = |o: &'_ [(String, Json)], ix: &HashMap<String, usize>, k: &str| -> Option<Json> {
        ix.get(k).map(|i| o[*i].1.clone())
    };
    let order = merge_order(&keys(base), &keys(mine), &keys(theirs));
    let mut out = Vec::new();
    for key in order {
        let (b, m, t) = (
            get(base, &bi, &key),
            get(mine, &mi, &key),
            get(theirs, &ti, &key),
        );
        path.push(key.clone());
        let merged = merge_value(b.as_ref(), m.as_ref(), t.as_ref(), path, conflicts);
        path.pop();
        if let Some(v) = merged {
            out.push((key, v));
        }
    }
    out
}

/// Three-way merge of JSON documents by key (contract F2 §A.3.1).
pub fn merge_keys(base: &[u8], mine: &[u8], theirs: &[u8]) -> KeysMerge {
    let (Some(b), Some(m), Some(t)) = (parse(base), parse(mine), parse(theirs)) else {
        return KeysMerge::Unfit;
    };
    let Some(style) = style_of(theirs) else {
        return KeysMerge::Unfit;
    };
    // Both sides must be reproducible in the layout the output will use.
    if write(&t, &style) != theirs || write(&m, &style) != mine {
        return KeysMerge::Unfit;
    }
    let (Json::Obj(bo), Json::Obj(mo), Json::Obj(to)) = (&b, &m, &t) else {
        return KeysMerge::Unfit;
    };
    let mut conflicts = Vec::new();
    let merged = merge_objects(bo, mo, to, &mut Vec::new(), &mut conflicts);
    if !conflicts.is_empty() {
        conflicts.sort();
        conflicts.dedup();
        return KeysMerge::Conflict(conflicts);
    }
    KeysMerge::Clean(write(&Json::Obj(merged), &style))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(base: &str, mine: &str, theirs: &str) -> String {
        match merge_keys(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
            KeysMerge::Clean(v) => String::from_utf8(v).unwrap(),
            other => panic!("expected clean, got {other:?}"),
        }
    }

    const BASE: &str =
        "{\n  \"a\": \"1\",\n  \"nav\": {\n    \"home\": \"H\",\n    \"about\": \"A\"\n  }\n}\n";

    #[test]
    fn different_keys_join_and_keep_order() {
        let mine = "{\n  \"a\": \"1\",\n  \"nav\": {\n    \"home\": \"H\",\n    \"about\": \"A\",\n    \"mine\": \"M\"\n  }\n}\n";
        let theirs = "{\n  \"a\": \"1\",\n  \"nav\": {\n    \"home\": \"H\",\n    \"about\": \"A\"\n  },\n  \"t\": 2\n}\n";
        let merged = clean(BASE, mine, theirs);
        assert_eq!(
            merged,
            "{\n  \"a\": \"1\",\n  \"nav\": {\n    \"home\": \"H\",\n    \"about\": \"A\",\n    \"mine\": \"M\"\n  },\n  \"t\": 2\n}\n"
        );
        assert_eq!(clean(BASE, theirs, mine), merged);
    }

    #[test]
    fn same_key_different_value_conflicts_naming_the_key() {
        let mine = BASE.replace("\"H\"", "\"Home\"");
        let theirs = BASE.replace("\"H\"", "\"Inicio\"");
        assert_eq!(
            merge_keys(BASE.as_bytes(), mine.as_bytes(), theirs.as_bytes()),
            KeysMerge::Conflict(vec!["nav.home".into()])
        );
    }

    #[test]
    fn same_change_and_one_sided_delete_join() {
        let mine = BASE.replace("\"A\"", "\"X\"");
        assert_eq!(clean(BASE, &mine, &mine), mine);
        let theirs_deleted = "{\n  \"a\": \"1\",\n  \"nav\": {\n    \"home\": \"H\"\n  }\n}\n";
        let mine2 = BASE.replace("\"1\"", "\"uno\"");
        let merged = clean(BASE, &mine2, theirs_deleted);
        assert!(merged.contains("\"uno\"") && !merged.contains("about"));
    }

    #[test]
    fn delete_against_edit_conflicts() {
        let theirs_deleted = "{\n  \"a\": \"1\",\n  \"nav\": {\n    \"home\": \"H\"\n  }\n}\n";
        let mine = BASE.replace("\"A\"", "\"X\"");
        assert!(matches!(
            merge_keys(BASE.as_bytes(), mine.as_bytes(), theirs_deleted.as_bytes()),
            KeysMerge::Conflict(k) if k == vec!["nav.about".to_string()]
        ));
    }

    #[test]
    fn arrays_are_atomic_and_kept_verbatim() {
        let base = "{\n  \"l\": [\n    1,\n    2\n  ],\n  \"x\": 1\n}\n";
        let mine = base.replace("\"x\": 1", "\"x\": 2");
        assert_eq!(clean(base, &mine, base), mine);
    }

    #[test]
    fn odd_layout_or_invalid_json_is_unfit() {
        let compact = "{\"a\":1}";
        assert_eq!(
            merge_keys(compact.as_bytes(), compact.as_bytes(), b"{\"a\":2}"),
            KeysMerge::Unfit
        );
        assert_eq!(merge_keys(b"nope", b"{}", b"{}"), KeysMerge::Unfit);
        let weird = "{\n  \"a\":   1\n}\n";
        assert_eq!(
            merge_keys(weird.as_bytes(), weird.as_bytes(), weird.as_bytes()),
            KeysMerge::Unfit
        );
    }

    #[test]
    fn tabs_and_missing_final_newline_are_kept() {
        let base = "{\n\t\"a\": 1\n}";
        let mine = "{\n\t\"a\": 1,\n\t\"m\": 2\n}";
        let theirs = "{\n\t\"a\": 1,\n\t\"t\": 3\n}";
        assert_eq!(
            clean(base, mine, theirs),
            "{\n\t\"a\": 1,\n\t\"m\": 2,\n\t\"t\": 3\n}"
        );
    }
}
