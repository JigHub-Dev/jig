// Makes the table of every text written with `tr!` or `msg!`, in both languages, from the sources.
// What jig says can end up written down (an error in an approval or in the record of cuts); with this
// table it is written in Spanish and read in the language of whoever looks (`jig_types::stored`).
// Included by the `build.rs` of `jig` and of `jig-server`, so no table is kept by hand.

mod messages_table {
    use std::path::{Path, PathBuf};

    /// Fewer letters than this around the variable parts, and a text could be read as any other.
    const LETTERS: usize = 6;

    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // What a system or an editor leaves beside a source (`._x.rs`) is not one.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }

    /// The string literal `text` starts with, and what follows it.
    fn literal(text: &str) -> Option<(String, &str)> {
        if let Some(raw) = text.strip_prefix('r') {
            let hashes = raw.len() - raw.trim_start_matches('#').len();
            let body = raw[hashes..].strip_prefix('"')?;
            let end = format!("\"{}", "#".repeat(hashes));
            let at = body.find(&end)?;
            return Some((body[..at].to_string(), &body[at + end.len()..]));
        }
        let mut chars = text.strip_prefix('"')?.char_indices().peekable();
        let mut out = String::new();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => return Some((out, &text[at + 2..])),
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    'u' => {
                        chars.next()?;
                        let mut code = String::new();
                        for (_, d) in chars.by_ref() {
                            if d == '}' {
                                break;
                            }
                            code.push(d);
                        }
                        out.push(char::from_u32(u32::from_str_radix(&code, 16).ok()?)?);
                    }
                    'x' => {
                        let code = [chars.next()?.1, chars.next()?.1];
                        let code = code.iter().collect::<String>();
                        out.push(char::from_u32(u32::from_str_radix(&code, 16).ok()?)?);
                    }
                    '\n' => while chars.next_if(|(_, w)| w.is_whitespace()).is_some() {},
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        None
    }

    /// A format string as a pattern of `jig_types::stored`, and the names of its variable parts.
    fn pattern(format: &str) -> (String, Vec<String>) {
        let (mut out, mut names, mut unnamed) = (String::new(), Vec::new(), 0);
        let mut chars = format.chars().peekable();
        while let Some(c) = chars.next() {
            if (c == '{' || c == '}') && chars.peek() == Some(&c) {
                chars.next();
                out.push(c);
                out.push(c);
            } else if c == '{' {
                let inside: String = chars.by_ref().take_while(|c| *c != '}').collect();
                let mut name = inside.split(':').next().unwrap_or("").to_string();
                if name.is_empty() {
                    name = unnamed.to_string();
                    unnamed += 1;
                }
                out.push_str("{*");
                out.push_str(&name);
                out.push('}');
                names.push(name);
            } else if c == '}' {
                out.push_str("}}");
            } else {
                out.push(c);
            }
        }
        names.sort();
        names.dedup();
        (out, names)
    }

    fn letters(format: &str) -> usize {
        let mut inside = false;
        format
            .chars()
            .filter(|c| {
                match c {
                    '{' => inside = true,
                    '}' => inside = false,
                    _ => {}
                }
                !inside && c.is_alphabetic()
            })
            .count()
    }

    /// `es: "…", en: "…"` at the start of `call`.
    fn pair(call: &str) -> Option<(String, String)> {
        let rest = call.trim_start().strip_prefix("es:")?;
        let (es, rest) = literal(rest.trim_start())?;
        let rest = rest.trim_start().strip_prefix(',')?;
        let rest = rest.trim_start().strip_prefix("en:")?;
        let (en, _) = literal(rest.trim_start())?;
        Some((es, en))
    }

    /// The Rust source of `MESSAGES`, the more telling texts first. `crates` is the folder of the crates.
    pub fn generate(crates: &Path) -> String {
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(crates) {
            for entry in entries.flatten() {
                sources(&entry.path().join("src"), &mut files);
            }
        }
        files.sort();
        let mut pairs = Vec::new();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let code = text.split("#[cfg(test)]\nmod ").next().unwrap_or("");
            for opening in ["tr!(", "msg!("] {
                for call in code.split(opening).skip(1) {
                    let Some((es, en)) = pair(call) else {
                        continue;
                    };
                    let weight = letters(&es).min(letters(&en));
                    let ((es_pattern, es_names), (en_pattern, en_names)) =
                        (pattern(&es), pattern(&en));
                    if es != en && weight >= LETTERS && es_names == en_names {
                        pairs.push((weight, es_pattern, en_pattern));
                    }
                }
            }
        }
        pairs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        pairs.dedup();
        let mut out = String::from("pub(crate) const MESSAGES: &[(&str, &str)] = &[\n");
        for (_, es, en) in pairs {
            out.push_str(&format!("    ({es:?}, {en:?}),\n"));
        }
        out.push_str("];\n");
        out
    }

    /// What a build script does: writes `messages.rs` in `OUT_DIR`, again when any source changes.
    pub fn write() {
        let crates = Path::new("..");
        println!("cargo:rerun-if-changed=../jig-types/messages_table.rs");
        if let Ok(entries) = std::fs::read_dir(crates) {
            for entry in entries.flatten() {
                let src = entry.path().join("src");
                if src.is_dir() {
                    println!("cargo:rerun-if-changed={}", src.display());
                }
            }
        }
        let out = std::env::var("OUT_DIR").unwrap_or_else(|e| panic!("OUT_DIR: {e}"));
        let path = Path::new(&out).join("messages.rs");
        std::fs::write(&path, generate(crates))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
}
