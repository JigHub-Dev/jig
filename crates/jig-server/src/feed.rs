//! What a client's replica asks of the server to copy a trunk (P16 §4): the tree of one `@N`, the
//! contents it lacks and the records that entered since. Everything comes in pages that fit a
//! response, and these bulk reads take turns so that they never slow a `land` down.

use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_types::{ErrorCode, Hash, JigError, TxId};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result};

/// The most bytes of content one answer carries.
const PAGE: usize = 2 * 1024 * 1024;

/// How many bulk reads are served at once: one core is always left for everything else.
struct Turn;

static TURNS: AtomicUsize = AtomicUsize::new(0);

fn turns() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get().saturating_sub(1))
        .max(1)
}

impl Turn {
    /// `Busy` when the turns are taken: the client waits and asks again.
    fn take() -> Result<Turn> {
        if TURNS.fetch_add(1, Ordering::SeqCst) >= turns() {
            TURNS.fetch_sub(1, Ordering::SeqCst);
            return Err(JigError::new(
                ErrorCode::Busy,
                "el servidor está sirviendo otras copias; vuelve a intentarlo en un momento",
            ));
        }
        Ok(Turn)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        TURNS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn number(args: &Args<'_>, key: &str) -> Option<u64> {
    args.0.get(key).and_then(Value::as_u64)
}

/// The page of `bytes` from `offset`, and where the next one starts.
fn page(bytes: &[u8], offset: u64) -> (String, Option<usize>) {
    let from = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let to = bytes.len().min(from + PAGE);
    (
        STANDARD.encode(&bytes[from..to]),
        (to < bytes.len()).then_some(to),
    )
}

impl Server {
    /// `trunk_tree(project, tx?, offset?)`: the manifest of `@tx` (the tip by default), as bytes.
    pub(crate) fn trunk_tree(&self, args: &Args<'_>) -> Result<Value> {
        let _turn = Turn::take()?;
        let project = self.project(args.str("project")?)?;
        let tip = project.store.tip().0;
        let tx = number(args, "tx").unwrap_or(tip);
        let record = project.store.record(TxId(tx))?;
        let manifest = project.store.read_manifest(&record.manifest)?;
        let (data, next) = page(
            &manifest.canonical_bytes(),
            number(args, "offset").unwrap_or(0),
        );
        Ok(json!({"tx": tx, "tip": tip, "manifest": record.manifest, "data": data, "next": next}))
    }

    /// `trunk_records(project, from, offset?)`: the records from `@from` on, one JSON per line.
    pub(crate) fn trunk_records(&self, args: &Args<'_>) -> Result<Value> {
        let _turn = Turn::take()?;
        let project = self.project(args.str("project")?)?;
        let tip = project.store.tip().0;
        let mut tx = number(args, "from").unwrap_or(1).max(1);
        let mut offset = usize::try_from(number(args, "offset").unwrap_or(0)).unwrap_or(0);
        let mut bytes = Vec::new();
        let mut next = None;
        while tx <= tip {
            let mut record = project.store.record(TxId(tx))?;
            // A folder of the server means nothing to whoever copies the trunk.
            record.folder = None;
            let mut line = serde_json::to_vec(&record)?;
            line.push(b'\n');
            let from = offset.min(line.len());
            let to = line.len().min(from + PAGE.saturating_sub(bytes.len()));
            bytes.extend_from_slice(&line[from..to]);
            if to < line.len() {
                next = Some(json!({"from": tx, "offset": to}));
                break;
            }
            offset = 0;
            tx += 1;
        }
        Ok(json!({"tip": tip, "data": STANDARD.encode(&bytes), "next": next}))
    }

    /// `trunk_blobs(project, tx, hashes, offset?)`: contents of the tree of `@tx`; `offset` is the one
    /// of the first hash.
    pub(crate) fn trunk_blobs(&self, args: &Args<'_>) -> Result<Value> {
        let _turn = Turn::take()?;
        let project = self.project(args.str("project")?)?;
        let tx = number(args, "tx").ok_or_else(|| JigError::invalid("falta 'tx'"))?;
        let tree = project.store.manifest(TxId(tx))?;
        let mine: std::collections::HashSet<Hash> = tree.entries.values().map(|e| e.hash).collect();
        let mut offset = usize::try_from(number(args, "offset").unwrap_or(0)).unwrap_or(0);
        let mut room = PAGE;
        let mut blobs = Vec::new();
        for text in args
            .0
            .get("hashes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if room == 0 {
                break;
            }
            let hash = Hash::from_hex(text)?;
            if !mine.contains(&hash) {
                return Err(JigError::not_found(format!(
                    "ese contenido no es del árbol de @{tx}"
                )));
            }
            let bytes = project.store.blobs().read_verified(&hash)?;
            let from = offset.min(bytes.len());
            let to = bytes.len().min(from + room);
            room -= to - from;
            let next = (to < bytes.len()).then_some(to);
            blobs.push(
                json!({"hash": text, "data": STANDARD.encode(&bytes[from..to]), "next": next}),
            );
            offset = 0;
            if next.is_some() {
                break;
            }
        }
        Ok(json!({"blobs": blobs}))
    }
}
