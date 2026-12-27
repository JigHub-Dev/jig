//! The fichas of `jig push` (contract v2 §4): one JSONL line per `@N`, made from what `show` says of
//! it. A text field that could carry something private is left out whole, never edited, and only its
//! name is said. Nothing here reads who answers for a change into the line, and what the origin's
//! server saw travels only as `declared_origin`.

// The command that calls this lands after it.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_types::limits::{self, has_control};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::dossier_cmd::NOTES_MAX;
use crate::push_content;
use crate::push_limits::{COMMAND_MAX, ZONES_MAX};
use jig_types::tr;

const KEY: &str = push_content::PRIVATE_KEY_CLASS.es;
const TOKEN: &str = push_content::TOKEN_CLASS.es;
const ENTROPY: &str = push_content::ENTROPY_CLASS.es;
const EMAIL: &str = push_content::EMAIL_CLASS.es;
const IP: &str = push_content::PUBLIC_IP_CLASS.es;
const HOME: &str = push_content::HOME_CLASS.es;
const PERSON: &str = push_content::PERSON_CLASS.es;
const REDACTED: &str = push_content::REDACTED_CLASS.es;
const CONTROL: &str = push_content::CONTROL_CLASS.es;
const TOO_LONG: &str = push_content::TOO_LONG_CLASS.es;

/// The shortest run of letters and digits taken for a key.
const LONG: usize = 24;
const PREFIXES: [&str; 11] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "glpat-",
    "pk_live_",
    "rk_live_",
];
const SECRET_NAMES: [&str; 11] = [
    "token",
    "secret",
    "password",
    "passwd",
    "contraseña",
    "apikey",
    "api_key",
    "api-key",
    "authorization",
    "credential",
    "bearer",
];

/// What a text may not carry.
pub(crate) struct TextFilter<'a> {
    /// The `<project>.private` rules: the class of a text that matches one.
    private: &'a dyn Fn(&str) -> Option<String>,
}

fn fold(text: &str) -> String {
    text.nfkc().collect::<String>().to_lowercase()
}

impl<'a> TextFilter<'a> {
    /// The built-in checks and the private rules; the words of `jig export` play no part.
    pub(crate) fn new(private: &'a dyn Fn(&str) -> Option<String>) -> TextFilter<'a> {
        TextFilter { private }
    }

    /// The class of what keeps `text` here, if anything does.
    pub(crate) fn check(&self, text: &str) -> Option<String> {
        if let Some(class) = (self.private)(text) {
            return Some(class);
        }
        let class = if text.contains("PRIVATE KEY") {
            KEY
        } else if has_token(text) {
            TOKEN
        } else if has_long_word(text) {
            ENTROPY
        } else if has_email(text) {
            EMAIL
        } else if has_address(text) {
            IP
        } else if has_home(text) {
            HOME
        } else {
            return None;
        };
        Some(class.to_string())
    }
}

fn in_token(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '=' | '.')
}

fn mixed(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_digit()) && word.chars().any(|c| c.is_ascii_alphabetic())
}

/// A known prefix, a JWT, or `name=value` / `name: value` of a name that says it is a secret.
fn has_token(text: &str) -> bool {
    let known = text.split(|c| !in_token(c)).any(|word| {
        (word.starts_with("eyJ") && word.matches('.').count() == 2 && word.len() >= 30)
            || PREFIXES.iter().any(|p| {
                word.match_indices(p).any(|(at, _)| {
                    let glued = word[..at].ends_with(|c: char| c.is_ascii_alphanumeric());
                    !glued && word.len() - at >= p.len() + 8
                })
            })
    });
    if known {
        return true;
    }
    let lower = text.to_lowercase();
    lower.match_indices([':', '=']).any(|(at, sep)| {
        let name = lower[..at]
            .trim_end_matches(['"', '\'', ' '])
            .rsplit(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
            .next()
            .unwrap_or("");
        let secret = SECRET_NAMES.iter().any(|n| name.contains(n))
            || name == "key"
            || name.ends_with("_key")
            || name.ends_with("-key");
        let value = lower[at + sep.len()..]
            .trim_start_matches(['"', '\'', ' ', '=', ':'])
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
            .next()
            .unwrap_or("");
        let value = value.trim_end_matches(['.', ')']);
        secret && value.len() >= 6 && (mixed(value) || sep == "=")
    }) || lower.match_indices("bearer ").any(|(at, m)| {
        let value = lower[at + m.len()..].split_whitespace().next();
        value.is_some_and(|v| v.len() >= 8 && mixed(v))
    })
}

/// A long run of letters and digits; the hashes of Git and BLAKE3 (40 and 64 hex) pass.
fn has_long_word(text: &str) -> bool {
    text.split(|c| !in_token(c)).any(|word| {
        let word = word.trim_matches(['.', '-', '=']);
        let hash = matches!(word.len(), 40 | 64) && word.chars().all(|c| c.is_ascii_hexdigit());
        word.len() >= LONG && mixed(word) && !hash
    })
}

fn has_email(text: &str) -> bool {
    text.match_indices('@').any(|(at, _)| {
        let local = text[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || "._+-".contains(c));
        let rest = &text[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
            .unwrap_or(rest.len());
        let domain = rest[..end]
            .trim_end_matches(['.', '-'])
            .to_ascii_lowercase();
        let named = domain
            .rsplit_once('.')
            .is_some_and(|(_, top)| top.len() >= 2 && top.chars().all(|c| c.is_ascii_alphabetic()));
        let example =
            ["example.com", "example.org", "example.net", "ejemplo.com"].contains(&domain.as_str());
        local && named && !example
    })
}

fn public_v4(a: Ipv4Addr) -> bool {
    !(a.is_loopback() || a.is_unspecified() || a.is_documentation())
}

fn has_address(text: &str) -> bool {
    let v4 = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .filter_map(|w| w.trim_matches('.').parse::<Ipv4Addr>().ok())
        .any(public_v4);
    v4 || text
        .split(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.'))
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()))
        .filter_map(|w| w.trim_end_matches('.').parse::<Ipv6Addr>().ok())
        .any(|a| !(a.is_loopback() || a.is_unspecified() || a.segments()[..2] == [0x2001, 0x0db8]))
}

fn has_home(text: &str) -> bool {
    // Split so that this file passes the export check.
    [
        concat!("/Us", "ers/"),
        concat!("/ho", "me/"),
        concat!("\\Us", "ers\\"),
    ]
    .iter()
    .any(|home| text.contains(home))
}

/// The ficha of one `@N`, without what the tree gives it.
pub(crate) struct Ficha {
    fields: Value,
    /// The fields left out and the class of what kept each one here.
    pub(crate) omitted: Vec<(&'static str, String)>,
}

/// What stayed behind, counted; never a value.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Report {
    pub(crate) fields: BTreeMap<String, u64>,
    pub(crate) classes: BTreeMap<String, u64>,
    #[serde(default)]
    pub(crate) left_out: Vec<LeftOut>,
}

/// A text field of `@tx` that stayed behind, and why.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct LeftOut {
    pub(crate) tx: u64,
    pub(crate) field: String,
    pub(crate) why: String,
}

impl Report {
    pub(crate) fn add(&mut self, ficha: &Ficha, files_omitted: bool) {
        for (field, class) in &ficha.omitted {
            self.left_out.push(LeftOut {
                tx: ficha.fields["n"].as_u64().unwrap_or(0),
                field: (*field).to_string(),
                why: class.clone(),
            });
            *self.fields.entry((*field).to_string()).or_default() += 1;
            *self.classes.entry(class.clone()).or_default() += 1;
        }
        if files_omitted {
            *self.fields.entry("files".to_string()).or_default() += 1;
        }
    }
}

impl Ficha {
    /// The JSONL line: `manifest` of the published tree of this `@N` and its record, `None` when it
    /// is the previous one; `files_omitted` when a version of a file stayed behind.
    pub(crate) fn line(
        &self,
        manifest: &str,
        record: Option<&[u8]>,
        files_omitted: bool,
    ) -> String {
        let mut out = self.fields.clone();
        let mut omitted: Vec<&str> = self.omitted.iter().map(|(field, _)| *field).collect();
        if files_omitted {
            omitted.push("files");
        }
        out["omitted"] = json!(omitted);
        out["manifest"] = json!(manifest);
        out["manifest_record"] = json!(record.map(|r| STANDARD.encode(r)));
        out.to_string()
    }
}

/// `text` in at most `max` characters; when it has more, it also goes whole to `whole`.
fn shortened(text: Value, max: usize, label: &str, whole: &mut Vec<String>) -> Value {
    match text.as_str() {
        Some(all) if all.chars().count() > max => {
            whole.push(format!("{label}: {all}"));
            let head: String = all.chars().take(max - 1).collect();
            json!(format!("{head}…"))
        }
        _ => text,
    }
}

/// The ficha of the change `show` answered about. `project_id` is the origin project's.
pub(crate) fn ficha(show: &Value, project_id: &str, filter: &TextFilter) -> Result<Ficha, String> {
    // lang:begin
    let number = |key: &str| {
        show[key]
            .as_u64()
            .ok_or_else(|| tr!(es: "la respuesta de show no trae {key}", en: "the show answer does not bring {key}"))
    };
    let n = number("tx")?;
    // lang:end
    let said = &show["agent_says"];
    let saw = &show["server_saw"];
    // Read only to keep their names out of the texts.
    let people: Vec<String> = [
        &show["human"],
        &show["responsible"]["id"],
        &show["responsible"]["display"],
    ]
    .iter()
    .filter_map(|v| v.as_str())
    .filter(|v| v.chars().count() >= 3)
    .map(fold)
    .collect();
    let mut omitted: Vec<(&'static str, String)> = Vec::new();
    let mut keep = |field: &'static str, value: &Value| -> Value {
        let Some(text) = value.as_str() else {
            return Value::Null;
        };
        // What the receiver refuses stays behind here, so that an old change does not stop a push.
        let unfit = if has_control(text, !matches!(field, "agent" | "model")) {
            Some(CONTROL.to_string())
        } else {
            let max = match field {
                "notes" => NOTES_MAX,
                "check" | "zones" => COMMAND_MAX,
                _ => usize::MAX,
            };
            let name = field == "agent" && limits::check_agent(field, text).is_err();
            (name || text.len() > max).then(|| TOO_LONG.to_string())
        };
        let class = unfit.or_else(|| filter.check(text)).or_else(|| {
            let folded = fold(text);
            people
                .iter()
                .any(|p| folded.contains(p.as_str()))
                .then(|| PERSON.to_string())
        });
        match class {
            None => json!(text),
            Some(class) => {
                if !omitted.iter().any(|(f, _)| *f == field) {
                    omitted.push((field, class));
                }
                Value::Null
            }
        }
    };
    let agent = keep("agent", &show["agent"]);
    let model = keep("model", &show["model"]);
    let task = keep("task", &show["task"]);
    let reason = keep("reason", &show["motive"]);
    let notes = keep("notes", &said["notes"]["text"]);
    // Changes from before the limits have longer texts: cut here, whole at the head of the notes.
    let mut whole = Vec::new();
    let task = shortened(task, limits::TASK_MAX, "Tarea completa", &mut whole);
    let reason = shortened(reason, limits::REASON_MAX, "Motivo completo", &mut whole);
    let notes = match (whole.is_empty(), notes.as_str()) {
        (true, _) => notes,
        (false, None) => json!(whole.join("\n\n")),
        (false, Some(said)) => json!(format!("{}\n\n{said}", whole.join("\n\n"))),
    };
    let mut ran = |field: &'static str, run: &Value| {
        let command = keep(field, &run["command"]);
        (!command.is_null()).then(
            || json!({"command": command, "duration_ms": run["duration_ms"].as_u64().unwrap_or(0)}),
        )
    };
    let check = ran("check", &saw["check"]);
    let all = saw["zones"].as_array().map_or(&[][..], Vec::as_slice);
    let zones: Vec<Value> = all.iter().filter_map(|z| ran("zones", z)).collect();
    let bytes: usize = (zones.iter().chain(&check))
        .map(|c| c["command"].as_str().map_or(0, str::len))
        .sum();
    let fits = all.len() <= ZONES_MAX && bytes <= COMMAND_MAX;
    if !fits && zones.len() == all.len() {
        omitted.push(("zones", TOO_LONG.to_string()));
    }
    let zones = if zones.len() == all.len() && fits {
        zones
    } else {
        Vec::new()
    };
    // The head put before the notes may take them over the cap.
    let notes = match notes.as_str() {
        Some(all) if all.len() > NOTES_MAX => {
            omitted.push(("notes", TOO_LONG.to_string()));
            Value::Null
        }
        _ => notes,
    };
    if !said["notes_redacted"].is_null() {
        omitted.push(("notes", REDACTED.to_string()));
    }
    let links: Vec<Value> = (show["links"]["out"].as_array().into_iter().flatten())
        .filter(|l| l["kind"] != "reverts")
        .filter(|l| l["tx"].as_u64().is_some_and(|to| to >= 1 && to < n))
        .map(|l| json!({"kind": l["kind"], "to": l["tx"]}))
        .collect();
    let green = saw["verified"]["kind"]
        .as_str()
        .filter(|k| matches!(*k, "fast" | "full"));
    let kind = match show["kind"]["type"].as_str() {
        Some("revert") => json!({"type": "revert", "of": show["kind"]["of"]}),
        Some("import") => json!({"type": "import"}),
        _ => json!({"type": "land"}),
    };
    let fields = json!({
        "n": n,
        "parent": number("parent")?,
        "kind": kind,
        "date": number("time_unix_ms")?,
        "agent": agent,
        "model": model,
        "task": task,
        "reason": reason,
        "links": links,
        "notes": notes,
        "declared_origin": {
            "project_id": project_id,
            "check": check,
            "zones": zones,
            "agent_test": saw["agent_test"]["exit_code"].as_i64().map(|code| code == 0),
            "green": green,
        },
    });
    Ok(Ficha { fields, omitted })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nothing(_: &str) -> Option<String> {
        None
    }

    fn shown(note: &str, task: &str) -> Value {
        json!({
            "tx": 7, "parent": 6, "kind": {"type": "land"}, "time_unix_ms": 5,
            "agent": "claude", "model": null, "task": task, "motive": "arregla la cola",
            "human": "Persona Inventada", "responsible": {"id": "cuenta-7"},
            "agent_says": {"notes": {"text": note}, "author": "Persona Inventada"},
            "server_saw": {
                "check": {"command": "cargo test", "duration_ms": 9}, "zones": [],
                "approved_by": "Persona Inventada", "merged_by": "local:persona",
                "agent_test": {"exit_code": 0}, "verified": {"kind": "full"},
            },
            "links": {"out": [{"kind": "fixes", "tx": 3}, {"kind": "batch_with", "tx": 8}]},
        })
    }

    #[test]
    fn every_sentinel_is_omitted_whole_counted_and_absent_from_the_line() {
        // Built from pieces so that this file passes the checks itself.
        let sentinels = [
            (concat!("-----BEGIN PRIVATE ", "KEY-----"), KEY),
            (concat!("gh", "p_abcdefgh12345678"), TOKEN),
            (concat!("s", "k-abcdefgh12345678"), TOKEN),
            (concat!("eyJabcdefghij.klmnopqrstu", ".vwxyz012345"), TOKEN),
            (concat!("password", "=hunter22"), TOKEN),
            (concat!("Zq8rT2mN4vB6xK1c", "L9pW3sD5fG7h"), ENTROPY),
            (concat!("ana", "@", "correo.net"), EMAIL),
            (concat!("10.1", ".2.3"), IP),
            (concat!("fd12:3456:", ":9"), IP),
            (concat!("/Us", "ers/ana/x"), HOME),
            ("Persona Inventada", PERSON),
            ("maquina-azul", "privado: maquina"),
        ];
        let private = |t: &str| {
            t.contains("maquina-azul")
                .then(|| "privado: maquina".to_string())
        };
        let filter = TextFilter::new(&private);
        let mut report = Report::default();
        for (secret, class) in sentinels {
            let text = format!("antes {secret} después");
            let mut show = shown(&text, &text);
            for field in ["agent", "model", "motive"] {
                show[field] = json!(text);
            }
            show["server_saw"]["check"]["command"] = json!(text);
            show["server_saw"]["zones"] = json!([{"command": text, "duration_ms": 1}]);
            let ficha = ficha(&show, "id-1", &filter).unwrap();
            let line = ficha.line("ab", None, false);
            assert!(!line.contains(secret), "{class}: {line}");
            assert!(!line.contains("antes"), "{class}: {line}");
            let fields: Vec<&str> = ficha.omitted.iter().map(|(f, _)| *f).collect();
            assert_eq!(
                fields,
                [
                    "agent", "model", "task", "reason", "notes", "check", "zones"
                ],
                "{class}"
            );
            assert!(
                ficha.omitted.iter().all(|(_, c)| c == class),
                "{class}: {:?}",
                ficha.omitted
            );
            report.add(&ficha, false);
        }
        let first = &report.left_out[0];
        assert_eq!(
            (first.tx, first.field.as_str(), first.why.as_str()),
            (7, "agent", KEY)
        );
        assert_eq!(report.left_out.len(), sentinels.len() * 7);
        assert_eq!(report.fields["notes"], sentinels.len() as u64);
        assert_eq!(report.classes[TOKEN], 4 * 7);
    }

    #[test]
    fn a_field_with_control_characters_or_a_note_over_its_cap_is_omitted_whole() {
        let filter = TextFilter::new(&nothing);
        let bad = "antes\u{1b}[2J después";
        let mut show = shown(bad, bad);
        for field in ["agent", "model", "motive"] {
            show[field] = json!(bad);
        }
        show["server_saw"]["check"]["command"] = json!(bad);
        show["server_saw"]["zones"] = json!([{"command": bad, "duration_ms": 1}]);
        let kept = ficha(&show, "id-1", &filter).unwrap();
        let fields: Vec<&str> = kept.omitted.iter().map(|(f, _)| *f).collect();
        assert_eq!(
            fields,
            [
                "agent", "model", "task", "reason", "notes", "check", "zones"
            ]
        );
        let line = kept.line("ab", None, false);
        assert!(!line.contains("antes"), "{line}");
        let got: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(crate::push_limits::problem(&got, u64::MAX / 2), None);

        // Line breaks and tabs of a long text stay; a name has none.
        let mut show = shown("uno\r\n\tdos", "t");
        show["agent"] = json!("a\nb");
        let kept = ficha(&show, "id-1", &filter).unwrap();
        let fields: Vec<&str> = kept.omitted.iter().map(|(f, _)| *f).collect();
        assert_eq!(fields, ["agent"]);

        let huge = "nota ".repeat(crate::dossier_cmd::NOTES_MAX / 5 + 1);
        let kept = ficha(&shown(&huge, "t"), "id-1", &filter).unwrap();
        let fields: Vec<&str> = kept.omitted.iter().map(|(f, _)| *f).collect();
        assert_eq!(fields, ["notes"]);
    }

    #[test]
    fn texts_over_their_limit_are_cut_and_kept_whole_at_the_head_of_the_notes() {
        let filter = TextFilter::new(&nothing);
        let reason = "por qué ".repeat(80);
        let task = "hacer ".repeat(40);
        let mut show = shown("lo que ya decían", &task);
        show["motive"] = json!(reason);
        let line = ficha(&show, "id-1", &filter)
            .unwrap()
            .line("ab", None, false);
        let got: Value = serde_json::from_str(&line).unwrap();
        for (field, all, max) in [("reason", &reason, 500), ("task", &task, 200)] {
            let cut = got[field].as_str().unwrap();
            assert_eq!(cut.chars().count(), max);
            assert!(all.starts_with(cut.strip_suffix('…').unwrap()));
        }
        assert_eq!(
            got["notes"],
            json!(format!(
                "Tarea completa: {task}\n\nMotivo completo: {reason}\n\nlo que ya decían"
            ))
        );
        assert_eq!(crate::push_limits::problem(&got, u64::MAX / 2), None);
    }

    #[test]
    fn a_clean_change_carries_only_the_fields_of_the_contract() {
        let hash = "a1".repeat(32);
        let note = format!("ver {hash} y @example.com, 127.0.0.1, std::fs, v2.0.1");
        let filter = TextFilter::new(&nothing);
        let ficha = ficha(&shown(&note, "cola"), "id-1", &filter).unwrap();
        assert!(ficha.omitted.is_empty(), "{:?}", ficha.omitted);
        let line = ficha.line("ab", Some(b"JML1"), true);
        assert!(
            !line.contains("Persona") && !line.contains("persona"),
            "{line}"
        );
        let got: Value = serde_json::from_str(&line).unwrap();
        let keys: Vec<&str> = got
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut want = [
            "n",
            "parent",
            "kind",
            "date",
            "agent",
            "model",
            "task",
            "reason",
            "links",
            "notes",
            "omitted",
            "declared_origin",
            "manifest",
            "manifest_record",
        ];
        want.sort_unstable();
        let mut keys = keys;
        keys.sort_unstable();
        assert_eq!(keys, want);
        assert_eq!(got["notes"], json!(note));
        assert_eq!(got["links"], json!([{"kind": "fixes", "to": 3}]));
        assert_eq!(got["omitted"], json!(["files"]));
        assert_eq!(got["declared_origin"]["green"], "full");
        assert_eq!(got["declared_origin"]["agent_test"], true);
    }
}
