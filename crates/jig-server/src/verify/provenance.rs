//! Who produced a verification result: a runner and whose it is, or this server itself.

use std::path::Path;

use jig_runner::queue::own_labels;
use jig_types::Hash;
use serde_json::{Value, json};

/// What the embedded runner of this server is called.
pub(super) fn local() -> Value {
    json!({
        "id": "local", "name": "embedded", "labels": own_labels(),
        "issuer": null, "organization": null, "registered_by": null,
    })
}

/// The `runner` of the receipt `name` of the tree `manifest`; `null` when it says none.
pub(super) fn of_receipt(receipts: &Path, manifest: &Hash, name: &str) -> Value {
    std::fs::read(receipts.join(manifest.to_hex()).join(name))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map_or(Value::Null, |receipt| receipt["runner"].clone())
}
