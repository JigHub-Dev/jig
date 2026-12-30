// lang:file
//! The request of a folder's `land`, kept on disk until its answer is known.
//!
//! A `jig land` run again after `jigd` (or the command) died asks first what that very request
//! answered (`resume_only`: nothing enters), which also brings the folder up to date. Without it a
//! new request would merge a draft that is already in the trunk, and a renumbered migration or a
//! `union` file could enter twice.

use std::path::Path;

use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::client::new_request_id;
use crate::{Fail, style};

/// Sends one `land` request.
pub(crate) type SendLand<'a> = dyn FnMut(&str, Value) -> Result<Value, Fail> + 'a;

/// Sends the `land` `id` with `args`, after closing the earlier one that has no answer.
pub(crate) fn land(
    file: &Path,
    id: &str,
    args: Value,
    mut send: impl FnMut(&str, Value) -> Result<Value, Fail>,
) -> Result<Value, Fail> {
    let reason_of = |args: &Value| args["motive"].as_str().unwrap_or_default().to_string();
    let waiting = read(file).map(|(_, args)| reason_of(&args));
    let earlier = resume(file, &mut send)?;
    if let Some(earlier) = &earlier
        && earlier["result"]["pending"] == true
    {
        return Ok(earlier.clone());
    }
    // Not `id` when it was just asked about: the server remembers what that one answered.
    let fresh;
    let id = if earlier.is_some() {
        fresh = new_request_id();
        fresh.as_str()
    } else {
        id
    };
    if let Err(e) = write(file, id, &args) {
        let word = msg!(es: "Aviso", en: "Warning").get();
        crate::err(&style::head(
            style::bold(word),
            &tr!(
                es: "no se pudo guardar {} ({e}): si este land se queda sin respuesta, mira jig log antes de repetirlo", en: "could not save {} ({e}): if this land gets no answer, check jig log before repeating it",
                file.display()
            ),
        ));
    }
    let given = reason_of(&args);
    let mut answer = send(id, args);
    settle(file, &answer);
    let Some(earlier) = earlier else {
        return answer;
    };
    // Nothing was left to enter: the answer is the one that never arrived.
    if matches!(&answer, Ok(now) if now["result"]["nothing_to_land"] == true) {
        return Ok(earlier);
    }
    // The earlier one is in: whatever became of this one, the answer names it, also with `--json`.
    if let Some(tx) = earlier["result"]["tx"].as_u64() {
        let ours = answer.as_ref().ok().map(|now| &now["result"]);
        let ours = ours.filter(|r| r["landed"] == true);
        let ours = ours
            .and_then(|r| r["tx"].as_u64())
            .map(|tx| (tx, given.as_str()));
        let first = (tx, waiting.as_deref().unwrap_or_default());
        let said = jig_types::lang::waiting_landed(first, ours);
        also_say(&mut answer, &said);
    }
    answer
}

/// A dry run sends nothing that is waiting: its answer, or its refusal, only says there is one.
pub(crate) fn say_waiting(file: &Path, answer: &mut Result<Value, Fail>) {
    if let Some((_, args)) = read(file) {
        let reason = args["motive"].as_str().unwrap_or_default();
        also_say(answer, &jig_types::lang::waiting_unsent(reason));
    }
}

/// Adds `said` to an answer, whatever it is: among the notices of what it did, or of why it did not.
pub(crate) fn also_say(answer: &mut Result<Value, Fail>, said: &str) {
    match answer {
        Ok(response) => jig_types::lang::add_notice(&mut response["result"], said),
        Err(Fail::Server { error, response }) => {
            jig_types::lang::add_notice(&mut error["details"], said);
            response["error"] = error.clone();
        }
        Err(Fail::Down(message)) => *message = format!("{message} · {said}"),
    }
}

/// What the unanswered `land` of `file` answered, if its change entered or waits for approval.
/// `None` when there is none or it never entered.
pub(crate) fn resume(file: &Path, send: &mut SendLand<'_>) -> Result<Option<Value>, Fail> {
    let Some((id, mut args)) = read(file) else {
        return Ok(None);
    };
    args["resume_only"] = json!(true);
    let answer = send(&id, args);
    match answer {
        Ok(found) if found["result"]["resumed"] == false => {
            forget(file);
            Ok(None)
        }
        Ok(found) => {
            if !folder_left_behind(&found) {
                forget(file);
            }
            Ok(Some(found))
        }
        Err(fail) if unanswered(&fail) => Err(fail),
        // A definitive refusal (the folder is no longer this agent's): nothing to close.
        Err(_) => {
            forget(file);
            Ok(None)
        }
    }
}

/// The reasons of the `land`s of a folder still without an answer: the request kept in `file`, and
/// beside it the one a copy keeps for its server. Only read.
pub(crate) fn waiting_reasons(file: &Path) -> Vec<String> {
    let in_queue = file.parent().map(queued).unwrap_or_default();
    [file.to_path_buf(), file.with_file_name("pending.json")]
        .iter()
        .filter_map(|kept| read(kept))
        .filter_map(|(_, args)| args["motive"].as_str().map(str::to_string))
        // The head of a queue is the one in `pending.json` too.
        .chain(in_queue.into_iter().skip(1).map(|(_, motive)| motive))
        .collect()
}

/// Whether `recorded` is the reason of one of the `waiting` requests and not the one `given` now. A
/// record may carry more lines after the reason it was sent with.
pub(crate) fn is_waiting_reason(recorded: &str, waiting: &[String], given: &str) -> bool {
    let is = |reason: &str| {
        let rest = recorded.strip_prefix(reason.trim());
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('\n'))
    };
    !is(given) && waiting.iter().any(|reason| is(reason))
}

/// Says that the earlier `land` had entered.
pub(crate) fn say_entered(earlier: &Value) {
    if let Some(tx) = earlier["result"]["tx"].as_u64() {
        let folder = match earlier["result"]["base_tx"].as_u64() {
            Some(base) => {
                tr!(es: "tu carpeta sigue en @{base}; `jig sync` trae lo de los demás", en: "your folder is still at @{base}; `jig sync` brings the others' changes")
            }
            None => msg!(es: "la carpeta está al día", en: "the folder is up to date")
                .get()
                .to_string(),
        };
        crate::err(&style::head(
            style::good(&tr!(es: "Ya había entrado @{tx}", en: "Already landed @{tx}")),
            &tr!(es: "tu jig land anterior (la respuesta no llegó); {folder}", en: "your previous jig land (the answer did not arrive); {folder}"),
        ));
    }
}

/// The `land`s a folder of a copy has queued (`.jig/queue/L<n>.json` under `dot_jig`), in order,
/// with their reasons. Only read.
pub(crate) fn queued(dot_jig: &Path) -> Vec<(u64, String)> {
    let mut all: Vec<(u64, String)> = queue_files(dot_jig)
        .into_iter()
        .filter_map(|(number, file)| {
            let entry: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
            let motive = entry["pending"]["args"]["motive"]
                .as_str()
                .unwrap_or_default();
            Some((
                number,
                motive.lines().next().unwrap_or_default().to_string(),
            ))
        })
        .collect();
    all.sort_by_key(|(number, _)| *number);
    all
}

/// The files of the queue under `dot_jig`, with their numbers.
pub(crate) fn queue_files(dot_jig: &Path) -> Vec<(u64, std::path::PathBuf)> {
    let listed = std::fs::read_dir(dot_jig.join("queue"));
    listed
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|found| {
            let name = found.file_name();
            let number = name.to_str()?.strip_prefix('L')?.strip_suffix(".json")?;
            Some((number.parse().ok()?, found.path()))
        })
        .collect()
}

pub(crate) fn forget(file: &Path) {
    let _ = std::fs::remove_file(file);
}

/// Whether the request may or may not have entered.
fn unanswered(fail: &Fail) -> bool {
    match fail {
        Fail::Down(_) => true,
        Fail::Server { error, .. } => {
            matches!(
                error["code"].as_str(),
                Some("Busy" | "TooBusy" | "Io" | "Internal" | "Unavailable")
            ) || error["details"]["reason"] == "op_not_offered"
        }
    }
}

fn folder_left_behind(response: &Value) -> bool {
    response["result"]["warnings"]
        .as_array()
        .is_some_and(|w| w.iter().any(|w| w["code"] == "folder_not_updated"))
}

/// Drops the saved request once the answer is definitive and the folder is up to date.
fn settle(file: &Path, answer: &Result<Value, Fail>) {
    let done = match answer {
        Ok(response) => !folder_left_behind(response),
        Err(fail) => !unanswered(fail),
    };
    if done {
        forget(file);
    }
}

fn read(file: &Path) -> Option<(String, Value)> {
    let saved: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let id = saved["id"].as_str()?.to_string();
    saved["args"]
        .is_object()
        .then(|| (id, saved["args"].clone()))
}

fn write(file: &Path, id: &str, args: &Value) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("new");
    std::fs::write(&tmp, json!({"id": id, "args": args}).to_string())?;
    std::fs::rename(&tmp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Value {
        json!({"folder": "p-01", "motive": "uno"})
    }

    fn down() -> Fail {
        Fail::Down("sin respuesta".into())
    }

    fn ok(result: Value) -> Result<Value, Fail> {
        Ok(json!({"ok": true, "result": result}))
    }

    #[test]
    fn the_reason_of_a_waiting_request_is_told_apart_from_the_given_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("land-request.json");
        assert!(waiting_reasons(&file).is_empty());
        write(&file, "a", &json!({"motive": "kept here"})).unwrap();
        let copy = r#"{"id":"b","args":{"motive":"kept by the copy"},"sent":[]}"#;
        std::fs::write(dir.path().join("pending.json"), copy).unwrap();
        let waiting = waiting_reasons(&file);
        assert_eq!(waiting, ["kept here", "kept by the copy"]);

        assert!(is_waiting_reason("kept here", &waiting, "now"));
        assert!(is_waiting_reason(
            "kept by the copy\na note",
            &waiting,
            "now"
        ));
        assert!(!is_waiting_reason("now", &waiting, "now"));
        assert!(!is_waiting_reason("now\na note", &waiting, "now"));
        assert!(!is_waiting_reason("kept here and more", &waiting, "now"));
        assert!(!is_waiting_reason("kept here", &waiting, "kept here"));
    }

    #[test]
    fn an_unanswered_land_is_asked_about_with_its_own_id_and_args() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x").join("r.json");
        assert!(land(&file, "a", args(), |_, _| Err(down())).is_err());
        assert!(file.is_file());

        let mut sent = Vec::new();
        let answer = land(
            &file,
            "b",
            json!({"folder": "p-01", "motive": "dos"}),
            |id, args| {
                sent.push((id.to_string(), args.clone()));
                if args["resume_only"] == true {
                    ok(json!({"tx": 7, "landed": true}))
                } else {
                    ok(json!({"nothing_to_land": true}))
                }
            },
        );
        let Ok(answer) = answer else {
            panic!("no answer")
        };
        assert_eq!(answer["result"]["tx"], 7);
        assert_eq!(sent[0].0, "a");
        assert_eq!(sent[0].1["motive"], "uno");
        assert_ne!(sent[1].0, "a");
        assert_eq!(sent[1].1["motive"], "dos");
        assert!(!file.exists());
    }

    #[test]
    fn a_land_that_follows_an_unanswered_one_names_both_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.json");
        assert!(land(&file, "a", args(), |_, _| Err(down())).is_err());
        let answer = land(
            &file,
            "b",
            json!({"folder": "p-01", "motive": "dos"}),
            |_, args| {
                let tx = if args["resume_only"] == true { 7 } else { 8 };
                ok(json!({"tx": tx, "landed": true}))
            },
        );
        let Ok(answer) = answer else {
            panic!("no answer")
        };
        assert_eq!(answer["result"]["tx"], 8);
        let said = answer["result"]["notices"].to_string();
        assert!(said.contains("@7 «uno»"), "{said}");
        assert!(said.contains("@8 «dos»"), "{said}");
    }

    #[test]
    fn the_earlier_land_is_named_when_the_new_one_does_not_enter() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.json");
        for refused in [true, false] {
            assert!(land(&file, "a", args(), |_, _| Err(down())).is_err());
            let next = json!({"folder": "p-01", "motive": "dos"});
            let answer = land(&file, "b", next, |_, args| {
                match args["resume_only"] == true {
                    true => ok(json!({"tx": 7, "landed": true})),
                    false if refused => Err(Fail::Server {
                        error: json!({"code": "CheckFailed", "details": null}),
                        response: json!({"ok": false}),
                    }),
                    false => ok(json!({"pending": true, "approval": "A1"})),
                }
            });
            let said = match &answer {
                Ok(held) => held["result"]["notices"].to_string(),
                Err(Fail::Server { response, .. }) => {
                    assert_eq!(response["error"]["code"], "CheckFailed");
                    response["error"]["details"]["notices"].to_string()
                }
                Err(Fail::Down(message)) => panic!("{message}"),
            };
            assert_eq!(answer.is_err(), refused);
            assert!(said.contains("@7 «uno»"), "{said}");
            forget(&file);
        }
    }

    #[test]
    fn a_land_that_never_entered_is_sent_as_the_new_command_says() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.json");
        assert!(land(&file, "a", args(), |_, _| Err(down())).is_err());
        let mut sent = Vec::new();
        let answer = land(&file, "b", args(), |id, args| {
            sent.push(id.to_string());
            if args["resume_only"] == true {
                ok(json!({"resumed": false}))
            } else {
                ok(json!({"tx": 3}))
            }
        });
        assert!(answer.is_ok());
        assert_eq!(sent, ["a", "b"]);
        assert!(!file.exists());
    }

    #[test]
    fn the_request_stays_while_the_folder_is_behind() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.json");
        let answer = land(&file, "a", args(), |_, _| {
            ok(json!({"tx": 3, "warnings": [{"code": "folder_not_updated"}]}))
        });
        assert!(answer.is_ok());
        assert!(file.is_file());
    }
}
