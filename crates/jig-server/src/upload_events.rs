//! The start and the end of an upload, in the diary of the project it is for, so that who watches
//! the space of a project learns of one without asking on a clock. An upload to a project that does
//! not exist yet has no diary to be said in.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use jig_types::Hash;
use serde_json::{Value, json};

use crate::project::Project;
use crate::util::{Args, lock};

struct Open {
    project: Weak<Project>,
    op: &'static str,
    sub: Option<String>,
    human: Option<String>,
    /// The most it has held here.
    bytes: u64,
}

/// The uploads under way, by where each one is kept.
static OPEN: LazyLock<Mutex<HashMap<PathBuf, Open>>> = LazyLock::new(Default::default);

fn said(key: &Path, upload: &Open) -> Value {
    let id = Hash::of(key.as_os_str().as_encoded_bytes()).to_hex();
    let mut data = json!({"upload": id[..16], "op": upload.op});
    if let Some(sub) = &upload.sub {
        data["sub"] = json!(sub);
    }
    if let Some(human) = &upload.human {
        data["human"] = json!(human);
    }
    data
}

/// The upload kept at `key` holds `bytes`; the first time, it is said to have started.
pub(crate) fn holds(
    key: &Path,
    project: &Arc<Project>,
    op: &'static str,
    args: &Args<'_>,
    bytes: u64,
) {
    let mut open = lock(&OPEN);
    if let Some(known) = open.get_mut(key) {
        known.bytes = known.bytes.max(bytes);
        return;
    }
    let caller = &args.0["caller"];
    let upload = Open {
        project: Arc::downgrade(project),
        op,
        sub: caller["id"].as_str().map(str::to_string),
        human: caller["person"]["name"].as_str().map(str::to_string),
        bytes,
    };
    project.emit("upload_started", said(key, &upload));
    open.insert(key.to_path_buf(), upload);
}

/// The upload kept at `key`, if one was under way, is over: `outcome` says how. `bytes` is what it
/// held at the end, when that is more than it had been seen to hold.
pub(crate) fn ended(key: &Path, outcome: &str, bytes: u64) {
    let Some(upload) = lock(&OPEN).remove(key) else {
        return;
    };
    let Some(project) = upload.project.upgrade() else {
        return;
    };
    let mut data = said(key, &upload);
    data["outcome"] = json!(outcome);
    data["bytes"] = json!(upload.bytes.max(bytes));
    project.emit("upload_ended", data);
}
