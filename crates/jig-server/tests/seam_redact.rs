//! `jig_server::redact`, for a transport outside this crate.

use serde_json::json;

#[test]
fn what_a_public_reader_does_not_get() {
    assert_eq!(jig_server::redact::root_agent("sesion/a1/sub"), "sesion");
    let mut said = json!({"author": "Ana <ana@ejemplo.com>", "path": "a@ejemplo.com"});
    jig_server::redact::value(&mut said, &["path"]);
    assert_eq!(said, json!({"author": "Ana <>", "path": "a@ejemplo.com"}));
}
