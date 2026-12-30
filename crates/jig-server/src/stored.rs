//! What the server writes down it writes in Spanish, whoever asked (`jig_types::stored`).

use jig_types::lang::{self, Lang};
use jig_types::stored::{FIXED, translate};
use serde_json::Value;

include!(concat!(env!("OUT_DIR"), "/messages.rs"));

/// The keys of a report that hold what jig says.
const SAID: [&str; 5] = ["message", "detail", "why", "fix", "next"];

/// `text`, written down in whatever language, said in that of the request.
pub(crate) fn said_again(text: &str) -> String {
    translate(&[MESSAGES, FIXED], lang::current(), text).unwrap_or_else(|| text.to_string())
}

/// `text`, said in the language of the request, as it is written down.
pub(crate) fn to_spanish(text: &str) -> String {
    if lang::current() == Lang::Es {
        return text.to_string();
    }
    translate(&[MESSAGES, FIXED], Lang::Es, text).unwrap_or_else(|| text.to_string())
}

/// [`to_spanish`] for what a report says, at any depth.
pub(crate) fn report_to_spanish(report: &mut Value) {
    match report {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(text) if SAID.contains(&key.as_str()) => *text = to_spanish(text),
                    _ => report_to_spanish(value),
                }
            }
        }
        Value::Array(list) => list.iter_mut().for_each(report_to_spanish),
        _ => {}
    }
}
