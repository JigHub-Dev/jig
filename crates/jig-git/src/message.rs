//! What a Git commit message says to jig.

/// What a commit message says once the `Jig-*` trailers of a mirror commit are taken out.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub motive: String,
    pub task: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub human: Option<String>,
    pub merged_by: Option<String>,
    pub responsible: Option<String>,
    pub responsible_kind: Option<String>,
    pub responsible_verified: bool,
    pub manifest: Option<String>,
    pub reverts: Option<u64>,
}

fn is_trailer_line(line: &str) -> bool {
    match line.split_once(": ") {
        Some((key, _)) => {
            !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        }
        None => false,
    }
}

/// Splits a commit message into the motive and the values of its trailing `Jig-*` trailers.
pub fn parse_message(message: &str) -> Parsed {
    let lines: Vec<&str> = message.trim_end().lines().collect();
    let mut start = lines.len();
    while start > 0 && is_trailer_line(lines[start - 1]) {
        start -= 1;
    }
    let block = &lines[start..];
    let ours = block.iter().any(|l| l.starts_with("Jig-"));
    if !ours || start == 0 || !lines[start - 1].trim().is_empty() {
        return Parsed {
            motive: message.trim().to_string(),
            ..Parsed::default()
        };
    }
    let value = |key: &str| {
        block
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(": ")))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    Parsed {
        motive: lines[..start - 1].join("\n").trim().to_string(),
        task: value("Jig-Task").unwrap_or_default(),
        agent: value("Jig-Agent"),
        model: value("Jig-Model"),
        human: value("Jig-Human"),
        merged_by: value("Jig-Merged-By"),
        responsible: value("Jig-Responsible").filter(|r| jig_types::Responsible::valid_id(r)),
        responsible_kind: value("Jig-Responsible-Kind"),
        responsible_verified: value("Jig-Responsible-Verified").as_deref() == Some("yes"),
        manifest: value("Jig-Manifest"),
        reverts: value("Jig-Reverts")
            .and_then(|v| v.strip_prefix('@').and_then(|n| n.parse().ok())),
    }
}
