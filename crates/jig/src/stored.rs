//! What jig wrote down, read in the language of the person (`jig_types::stored`). `--json` carries it
//! as it is stored.

use std::borrow::Cow;

use jig_types::lang::{self, Lang};
use jig_types::stored::{FIXED, MOTIVES, NAMES, shown, translate};
use serde_json::Value;

include!(concat!(env!("OUT_DIR"), "/messages.rs"));

const ANY: &[&[jig_types::stored::Pair]] = &[MOTIVES, NAMES, FIXED, MESSAGES];

/// Reads a server's answer in the language of the person, before it is printed for people.
pub(crate) fn read_answer(answer: &mut Value) {
    jig_types::stored::read_answer(answer, lang::current(), ANY);
    read_notes(answer);
}

fn read_notes(answer: &mut Value) {
    match answer {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if key == "notes"
                    && let Some(Value::String(text)) = value.get_mut("text")
                    && let Cow::Owned(read) = shown_notes(text)
                {
                    *text = read;
                }
                read_notes(value);
            }
        }
        Value::Array(list) => list.iter_mut().for_each(read_notes),
        _ => {}
    }
}

/// A stored text that may be anything jig says.
pub(crate) fn shown_message(stored: &str) -> Cow<'_, str> {
    match lang::current() {
        Lang::Es => Cow::Borrowed(stored),
        Lang::En => translate(ANY, Lang::En, stored).map_or(Cow::Borrowed(stored), Cow::Owned),
    }
}

/// What this client writes down is written in Spanish too.
pub(crate) fn to_spanish(text: &str) -> String {
    if lang::current() == Lang::Es {
        return text.to_string();
    }
    translate(ANY, Lang::Es, text).unwrap_or_else(|| text.to_string())
}

/// The heading of a paragraph of notes, when it is one of jig's, and what follows it.
fn heading(paragraph: &str) -> Option<(&'static str, &str)> {
    ["Tarea completa", "Motivo completo"]
        .into_iter()
        .find_map(|h| Some((h, paragraph.strip_prefix(h)?.strip_prefix(": ")?)))
}

/// The notes of a change: only the headings `jig push` puts before what the agent wrote are jig's.
pub(crate) fn shown_notes(stored: &str) -> Cow<'_, str> {
    // The notes a repair writes are all jig's.
    if stored.starts_with("Reparación automática de @") {
        return shown(stored);
    }
    if lang::current() == Lang::Es || heading(stored).is_none() {
        return Cow::Borrowed(stored);
    }
    let paragraphs: Vec<String> = stored
        .split("\n\n")
        .map(|p| match heading(p) {
            Some((h, rest)) => format!("{}: {rest}", shown(h)),
            None => p.to_string(),
        })
        .collect();
    Cow::Owned(paragraphs.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod before;

    #[test]
    fn what_tr_said_and_was_written_down_is_read_in_english() {
        let _english = lang::enter(Some(Lang::En));
        assert_eq!(
            translate(ANY, Lang::En, "el motivo del land no puede estar vacío").as_deref(),
            Some("the land reason cannot be empty")
        );
        assert!(MESSAGES.len() > 500);
    }
}
