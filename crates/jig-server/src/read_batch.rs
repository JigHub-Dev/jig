//! `read_batch`: many contents and many `show`s of one project in one answer, for whoever walks a
//! whole history (`jig push`). Only on the local socket.

// lang:file

use jig_types::{EntryKind, ErrorCode, Hash, JigError, RelPath, TxId};
use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::read::base64;
use crate::server::Server;
use crate::util::{Args, Result};

/// The most of each list that one answer takes.
const ITEMS: usize = 256;
/// What the answer may carry, counted before base64; the first item always goes.
const ROOM: u64 = 6 * 1024 * 1024;
/// A larger content is not sent here: `cat` reads it.
const CONTENT_MAX: u64 = 4 * 1024 * 1024;

fn list<'a>(args: &'a Args<'_>, key: &str) -> impl Iterator<Item = &'a Value> {
    (args.0.get(key).and_then(Value::as_array).into_iter())
        .flatten()
        .take(ITEMS)
}

impl Server {
    /// `read_batch(project, contents?: [[tx, path]], shows?: [tx])`: a prefix of each list, in its
    /// order, as far as one answer holds.
    pub(crate) fn read_batch(&self, args: &Args<'_>) -> Result<Value> {
        if args.flag("over_network") {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                msg!(es: "read_batch solo se pide por el socket local", en: "read_batch is only asked for over the local socket").get(),
            ));
        }
        let project = self.project(args.str("project")?)?;
        let invalid = || {
            JigError::invalid(msg!(es: "read_batch: contents es [[tx, path]] y shows es [tx]", en: "read_batch: contents is [[tx, path]] and shows is [tx]").get())
        };
        let mut used = 0;
        let mut contents = Vec::new();
        for item in list(args, "contents") {
            let tx = item[0].as_u64().ok_or_else(invalid)?;
            let path = RelPath::new(item[1].as_str().ok_or_else(invalid)?)?;
            let manifest = project.store.manifest_at(TxId(tx))?;
            let entry = (manifest.get(&path))
                .filter(|e| e.kind != EntryKind::Dir)
                .ok_or_else(|| {
                    JigError::not_found(tr!(es: "{path} no es un archivo de {}", en: "{path} is not a file of {}", TxId(tx)))
                })?;
            if entry.size > CONTENT_MAX {
                contents.push(json!({"big": true}));
                continue;
            }
            if used > 0 && used + entry.size > ROOM {
                break;
            }
            let hash: Hash = entry.hash;
            let bytes = (project.store.read(&hash)).map_err(|e| e.in_file(path.as_str()))?;
            used += entry.size;
            contents.push(json!({"data": base64(&bytes)}));
        }
        let mut shows = Vec::new();
        for item in list(args, "shows") {
            if used >= ROOM {
                break;
            }
            let tx = item.as_u64().ok_or_else(invalid)?;
            let shown = self.shown(args, &project, Some(tx))?;
            used += serde_json::to_vec(&shown)?.len() as u64;
            shows.push(shown);
        }
        Ok(json!({"contents": contents, "shows": shows}))
    }
}
