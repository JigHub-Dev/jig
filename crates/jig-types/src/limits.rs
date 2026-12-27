//! The most each short field of a request or a record holds. A request over a limit is refused
//! ([`check`]); what comes from Git history is cut instead ([`cut`]), so that no commit is lost, and
//! the record says so ([`Truncated`]). Limits are in characters; a character is at most 4 bytes of
//! UTF-8, so each also bounds the bytes.

// lang:file

use crate::{msg, tr};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::JigError;

/// The most bytes of the notes of a change.
pub const NOTES_MAX_BYTES: usize = 256 * 1024;

/// Whether `text` carries a control character. A long text (`lines`) keeps its line breaks and
/// tabs.
pub fn has_control(text: &str, lines: bool) -> bool {
    let text = match lines {
        true => text.replace("\r\n", "\n"),
        false => text.to_string(),
    };
    text.chars()
        .any(|c| c.is_control() && !(lines && matches!(c, '\n' | '\t')))
}

/// One name of an agent, between `/`.
pub const AGENT_PART_MAX: usize = 64;
/// A whole agent path, `session/subagent/…`.
pub const AGENT_PATH_MAX: usize = 256;
/// A task or subtask.
pub const TASK_MAX: usize = 200;
/// Why: a motive, a reason, a purpose.
pub const REASON_MAX: usize = 500;
/// A person: `author`, `human`, who merged.
pub const PERSON_MAX: usize = 128;
/// A model or session identifier.
pub const LABEL_MAX: usize = 128;
/// Who decided on the board or an approval (`by`): cut to this, never refused.
pub const BY_MAX: usize = 40;

/// A field of a record that was cut because it came over its limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Truncated {
    /// `agent`, `task`, `motive`, `human`, `model` or `merged_by`.
    pub field: String,
    /// The characters it had.
    pub length: u64,
}

fn too_long(field: &str, what: &str, length: usize, limit: usize) -> JigError {
    JigError::invalid(tr!(es: "{what} tiene {length} caracteres; el máximo es {limit}", en: "`{field}` is {length} characters long; the limit is {limit}"
    ))
    .with_details(
        json!({"reason": "field_too_long", "field": field, "limit": limit, "length": length}),
    )
}

/// Refuses `text` over `max` characters; `what` names it in the message («la tarea»).
pub fn check(field: &str, what: &str, text: &str, max: usize) -> Result<(), JigError> {
    let length = text.trim().chars().count();
    if length > max {
        return Err(too_long(field, what, length, max));
    }
    Ok(())
}

/// Refuses an agent name or path: each `/` part up to [`AGENT_PART_MAX`], all of it up to
/// [`AGENT_PATH_MAX`].
pub fn check_agent(field: &str, name: &str) -> Result<(), JigError> {
    for part in name.trim().split('/') {
        check(
            field,
            msg!(es: "el nombre de agente", en: "agent name").get(),
            part,
            AGENT_PART_MAX,
        )?;
    }
    check(
        field,
        msg!(es: "la ruta de agente", en: "agent path").get(),
        name,
        AGENT_PATH_MAX,
    )
}

/// The first `max` characters of `text`.
pub fn cut(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// An agent name or path cut to the limits of [`check_agent`]. Cutting can leave a reserved name:
/// whoever keeps the result checks it again.
pub fn cut_agent(name: &str) -> String {
    let parts: Vec<&str> = name
        .split('/')
        .map(|part| cut(part, AGENT_PART_MAX))
        .collect();
    cut(&parts.join("/"), AGENT_PATH_MAX).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multibyte_names_are_cut_on_a_character_boundary() {
        let name = "ñ€𝄞".repeat(100);
        let kept = cut_agent(&name);
        assert_eq!(kept.chars().count(), AGENT_PART_MAX);
        assert!(name.starts_with(&kept));
        assert_eq!(cut("añ", 1), "a");
        assert_eq!(cut("añ", 2), "añ");
        assert!(check_agent("agent", &"ñ".repeat(AGENT_PART_MAX)).is_ok());
        let error = check_agent("agent", &"ñ".repeat(300)).unwrap_err();
        assert_eq!(error.details["reason"], "field_too_long");
        assert_eq!(error.details["length"], 300);
        assert_eq!(
            error.message,
            "el nombre de agente tiene 300 caracteres; el máximo es 64"
        );
    }

    #[test]
    fn a_path_is_bounded_by_part_and_as_a_whole() {
        let part = "a".repeat(AGENT_PART_MAX);
        let path = [part.as_str(); 5].join("/");
        assert!(check_agent("agent_path", &format!("{part}/{part}")).is_ok());
        assert!(check_agent("agent_path", &path).is_err());
        assert!(check_agent("agent_path", &cut_agent(&path)).is_ok());
    }
}
