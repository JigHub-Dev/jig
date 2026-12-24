//! No text a person or an agent writes enters with control characters. A long text keeps its line
//! breaks and tabs.

mod common;

use common::{Daemon, synthetic_project};
use serde_json::{Value, json};

const BAD: &str = "antes\u{0}despues";

fn refused(d: &Daemon, op: &str, field: &str, args: Value) {
    let reply = d.call(op, args.clone());
    assert_eq!(reply["ok"], false, "{op} took {field}: {args}: {reply}");
    assert_eq!(
        reply["error"]["details"]["reason"], "control_characters",
        "{op} {field}: {reply}"
    );
}

#[test]
fn texts_with_control_characters_are_refused() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), false);
    let land = json!({"project": "p", "motive": "uno\r\n\tdos", "agent": "ana",
        "notes": "a\n\tb", "files": [{"path": "x.txt", "content": "x\n"}]});
    let tip = d.ok("land", land.clone())["tx"].clone();
    assert!(tip.is_u64(), "{tip}");

    for field in ["motive", "task", "notes"] {
        for bad in [BAD, "a\u{1b}[2J", "a\rb"] {
            let mut args = land.clone();
            args[field] = json!(bad);
            refused(&d, "land", field, args);
        }
    }
    let mut args = land.clone();
    args["model"] = json!("a\nb");
    refused(&d, "land", "model", args);

    for field in ["motive", "task"] {
        let mut args = json!({"project": "p", "source": "p@1", "motive": "m", "agent": "ana"});
        args[field] = json!(BAD);
        refused(&d, "graft", field, args);
    }
    for op in ["mark_create", "mark_move", "mark_delete"] {
        let args = json!({"project": "p", "name": "hito", "tx": 1, "kind": "milestone",
            "agent": "ana", "reason": BAD});
        refused(&d, op, "reason", args);
    }
    refused(
        &d,
        "note",
        "text",
        json!({"project": "p", "tx": 1, "kind": "comment", "agent": "ana", "text": BAD}),
    );
}
