//! `jig history get|drop`: the history of a copy of a server's trunk, kept on this computer.

// lang:file

use jig_types::tr;
use serde_json::{Value, json};

use crate::App;
use crate::ops_cmd::human_bytes;
use crate::term::err;

fn bytes(v: &Value) -> String {
    human_bytes(v.as_u64().unwrap_or(0))
}

/// Asks for one part after another, saying how it goes, until the history is whole.
pub(crate) fn get(app: &App, project: &str) -> u8 {
    let say = !app.cli.json;
    let mut upto = None;
    // What the store took before the first content came.
    let mut before = None;
    let mut again = false;
    loop {
        let mut args = json!({"project": project});
        if let Some(upto) = upto {
            args["upto"] = json!(upto);
        }
        let response = match app.request("history_get", args) {
            Ok(response) => response,
            Err(fail) => return app.report(fail),
        };
        let result = &response["result"];
        if result["done"] == true {
            return app.finish(Ok(response.clone()), |r| done(r, before));
        }
        if result["refetch"] == true {
            // Once: what is private on the server changed, or another command moved the records.
            if !again {
                again = true;
                upto = None;
                continue;
            }
            err(&format!(
                "{}\n",
                jig_types::msg!(es: "Los registros cambiaron mientras bajaban: repite jig history get.", en: "The records changed while they were coming down: run jig history get again.").get()
            ));
            return 1;
        }
        let (count, size) = (
            result["missing"].as_u64().unwrap_or(0),
            bytes(&result["missing_bytes"]),
        );
        if say {
            err(&match upto {
                None => {
                    tr!(es: "Historia hasta @{n}: faltan {count} contenidos, {size} sin comprimir (en disco ocuparán menos).\n", en: "History up to @{n}: {count} contents to get, {size} uncompressed (they take less on disk).\n", n = result["upto"], count = count, size = size)
                }
                Some(_) => {
                    tr!(es: "  quedan {count} ({size})\n", en: "  {count} left ({size})\n", count = count, size = size)
                }
            });
        }
        before = before.or(result["used_bytes"].as_u64());
        upto = result["upto"].as_u64();
    }
}

fn done(r: &Value, before: Option<u64>) -> String {
    let (upto, size, used) = (&r["upto"], bytes(&r["bytes"]), bytes(&r["used_bytes"]));
    if r["already"] == true && before.is_none() {
        return tr!(es: "La historia ya estaba completa hasta @{upto}: {size} de versiones anteriores sin comprimir; el almacén ocupa {used}.\n", en: "The history was already whole up to @{upto}: {size} of earlier versions uncompressed; the store takes {used}.\n", upto = upto, size = size, used = used);
    }
    let grew = before.map_or(0, |b| {
        r["used_bytes"].as_u64().unwrap_or(0).saturating_sub(b)
    });
    let grew = human_bytes(grew);
    tr!(es: "Historia completa hasta @{upto}: {size} de versiones anteriores sin comprimir; en disco sumó {grew} y el almacén ocupa {used}. why, blame y log funcionan también sin red.\n", en: "Whole history up to @{upto}: {size} of earlier versions uncompressed; it added {grew} on disk and the store takes {used}. why, blame and log work without a network too.\n", upto = upto, size = size, grew = grew, used = used)
}

pub(crate) fn dropped(r: &Value) -> String {
    if r["removed"] != true {
        return jig_types::msg!(es: "No había historia bajada que quitar.\n", en: "There was no downloaded history to take out.\n").get().into();
    }
    let freed = bytes(&r["freed_bytes"]);
    let mut out = tr!(es: "Historia quitada: {freed} liberados. Carpetas, cola y cambios sin enviar no se tocan.\n", en: "History taken out: {freed} freed. Folders, the queue and unsent changes are not touched.\n", freed = freed);
    if r["cleaned"] != true {
        out.push_str(jig_types::msg!(es: "Lo que queda suelto lo borrará la próxima limpieza.\n", en: "What is left loose goes with the next cleanup.\n").get());
    }
    out
}
