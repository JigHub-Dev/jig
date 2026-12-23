//! `leftovers`: what refused or abandoned uploads leave behind, counted per project. It reads only:
//! nothing here names a file, shows a content or removes anything.

use std::collections::BTreeMap;
use std::time::Duration;

use jig_types::Manifest;
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::{Args, Result};

/// How long something has to have been there, unless `grace_s` says otherwise: what an upload under
/// way may still name.
const GRACE_S: u64 = 3600;

#[derive(Default, Clone, Copy)]
struct Count {
    blobs: u64,
    blob_bytes: u64,
    bundles: u64,
    bundle_bytes: u64,
}

impl Server {
    /// `leftovers(grace_s?)`, over every project of the server.
    pub(crate) fn leftovers(&self, args: &Args<'_>) -> Result<Value> {
        let grace = Duration::from_secs(args.opt_u64("grace_s")?.unwrap_or(GRACE_S));
        let mut found: BTreeMap<String, Count> = BTreeMap::new();
        for project in self.all_projects() {
            let mut loose = project.unreferenced(grace)?;
            // The empty tree is written with every project and nobody's upload left it.
            loose.remove(&Manifest::new().hash());
            if !loose.is_empty() {
                let count = found.entry(project.base_name().to_string()).or_default();
                count.blobs += loose.len() as u64;
                count.blob_bytes += loose.values().sum::<u64>();
            }
        }
        for (project, bytes) in crate::uploads::stale(self.home(), grace) {
            let count = found.entry(project).or_default();
            count.bundles += 1;
            count.bundle_bytes += bytes;
        }
        let total = found.values().fold(Count::default(), |a, c| Count {
            blobs: a.blobs + c.blobs,
            blob_bytes: a.blob_bytes + c.blob_bytes,
            bundles: a.bundles + c.bundles,
            bundle_bytes: a.bundle_bytes + c.bundle_bytes,
        });
        let projects: Vec<Value> = found
            .iter()
            .map(|(name, c)| {
                json!({"project": name, "blobs": c.blobs, "blob_bytes": c.blob_bytes,
                       "bundles": c.bundles, "bundle_bytes": c.bundle_bytes})
            })
            .collect();
        Ok(json!({
            "projects": projects,
            "blobs": total.blobs,
            "blob_bytes": total.blob_bytes,
            "bundles": total.bundles,
            "bundle_bytes": total.bundle_bytes,
        }))
    }
}
