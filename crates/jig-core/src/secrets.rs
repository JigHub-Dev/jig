//! Keys and tokens written inside a file: private key blocks, tokens of known shape and
//! `name = value` credentials. One engine for `land` and `push`.

use std::sync::LazyLock;

use regex::bytes::Regex;

/// Class of a private key block.
pub const PRIVATE_KEY: &str = "clave privada";
/// Class of a token of known shape.
pub const TOKEN: &str = "token";
/// Class of a credential given to a name.
pub const ASSIGNED: &str = "clave=valor";

fn fixed(expr: &str) -> Regex {
    Regex::new(expr).expect("a fixed expression compiles")
}

/// The UTF-8 of a UTF-16 text with its byte order mark; `None` for anything else.
pub fn utf16(bytes: &[u8]) -> Option<Vec<u8>> {
    let big = match bytes {
        [0xff, 0xfe, ..] => false,
        [0xfe, 0xff, ..] => true,
        _ => return None,
    };
    let rest = &bytes[2..];
    let unit = if big {
        u16::from_be_bytes
    } else {
        u16::from_le_bytes
    };
    let units = rest.as_chunks::<2>().0.iter().map(|pair| unit(*pair));
    let text: String = char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    Some(text.into_bytes())
}

static KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| fixed(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"));
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?-u:\b)(?:ghp_[A-Za-z0-9]{36}|gh[ousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{60,}",
        r"|glpat-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|sk_live_[A-Za-z0-9]{20,}",
        r"|sk-ant-[A-Za-z0-9_-]{30,}|sk-proj-[A-Za-z0-9_-]{30,}|npm_[A-Za-z0-9]{36}",
        r"|xox[abprs]-[A-Za-z0-9-]{20,}|AIza[0-9A-Za-z_-]{35}|re_[A-Za-z0-9]{8}_[A-Za-z0-9]{20,}",
        r"|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})(?-u:\b)",
    ))
});
const SECRET_NAME: &str =
    r"(?:password|passwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credential)";
/// A quoted value given to a name that says it is a credential.
static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    fixed(&format!(
        r#"(?i){SECRET_NAME}[\w.-]*["']?[ \t]*(?::=|=>|=|:)[ \t]*["']([^"'\s]{{8,}})["']"#
    ))
});
/// The same without quotes, only as a whole line of a settings file.
static BARE: LazyLock<Regex> = LazyLock::new(|| {
    fixed(&format!(
        r#"(?im)^[ \t]*(?:export[ \t]+|-[ \t]+)?[\w.-]*{SECRET_NAME}[\w.-]*[ \t]*[=:][ \t]*([^\s"'#(){{}}\[\];,<>$&|]{{8,}})[ \t\r]*(?:#.*)?$"#
    ))
});

/// A value that could be a credential and is not a placeholder, a name or a type.
fn looks_secret(value: &[u8]) -> bool {
    value.iter().any(u8::is_ascii_digit)
        && value.iter().any(u8::is_ascii_alphabetic)
        // Routes, URNs and addresses of a service name a place, not a credential.
        && !matches!(value.first(), Some(b'$' | b'{' | b'<' | b'%' | b'/'))
        && !value.starts_with(b"urn:")
        && !(value.starts_with(b"http") && !value.contains(&b'@'))
        && entropy(value) >= 3.0
}

/// Every key found in `text`, with its class; the value is a slice of `text`.
pub fn secrets(text: &[u8]) -> impl Iterator<Item = (&'static str, &[u8])> {
    let keys = KEY_BLOCK
        .find_iter(text)
        .map(|m| (PRIVATE_KEY, m.as_bytes()));
    let tokens = TOKENS.find_iter(text).map(|m| (TOKEN, m.as_bytes()));
    let assigned = [&QUOTED, &BARE]
        .into_iter()
        .flat_map(move |r| r.captures_iter(text))
        .filter_map(|c| c.get(1))
        .map(|m| m.as_bytes())
        .filter(|v| looks_secret(v))
        .map(|v| (ASSIGNED, v));
    keys.chain(tokens).chain(assigned)
}

/// Shannon entropy of `value`, in bits per byte.
pub fn entropy(value: &[u8]) -> f64 {
    let mut seen = [0u32; 256];
    for b in value {
        seen[usize::from(*b)] += 1;
    }
    let len = value.len() as f64;
    seen.iter()
        .filter(|n| **n > 0)
        .map(|n| {
            let p = f64::from(*n) / len;
            -p * p.log2()
        })
        .sum()
}
