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
    let answer = send(id, args);
    settle(file, &answer);
    match (earlier, answer) {
        // Nothing was left to enter: the answer is the one that never arrived.
        (Some(earlier), Ok(now)) if now["result"]["nothing_to_land"] == true => Ok(earlier),
        (Some(earlier), answer) => {
            say_entered(&earlier);
            answer
        }
        (None, answer) => answer,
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

/// Says that the earlier `land` had entered.
pub(crate) fn say_entered(earlier: &Value) {
    if let Some(tx) = earlier["result"]["tx"].as_u64() {
        crate::err(&style::head(
            style::good(&tr!(es: "Ya había entrado @{tx}", en: "Already landed @{tx}")),
            msg!(es: "tu jig land anterior (la respuesta no llegó); la carpeta está al día", en: "your previous jig land (the answer did not arrive); the folder is up to date").get(),
        ));
    }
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
