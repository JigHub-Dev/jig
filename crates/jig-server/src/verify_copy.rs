//! D91: the copy the checks of a resolver's or repairer's result run on.
//!
//! What is verified is the tree the server takes. After a model worked in a package, `check` and the
//! tests run on a new copy of that tree, built like any package (the template, `relocate`, the contents
//! from the store, `[commands] setup` when there is no template): files of the package that are not part
//! of the stored tree are not used, and build caches are the template's. A copy that cannot be built is
//! an infrastructure error, not a failure of the model.

// lang:file
use jig_types::tr;
use std::path::Path;

use jig_core::diff;
use jig_scan::{StatCache, add_versioned, scan};
use jig_types::{JigError, Manifest, Result};

use crate::config::ProjectConfig;
use crate::project::Project;
use crate::resolve::PackageDir;

/// The reason of a result that could not be judged because its copy could not be built.
pub(crate) const INFRASTRUCTURE: &str = "infrastructure";

/// How much longer each command may run in a copy, where the build starts cold.
pub(crate) const COPY_TIMEOUT_FACTOR: u32 = 2;

/// What is said when the copy itself could not be built.
pub(crate) fn copy_failure(why: &str) -> String {
    tr!(es: "error de infraestructura al construir la copia para verificar: {why}", en: "infrastructure error while building the copy to verify: {why}")
}

/// The detail of a failure of a command that ran in a copy. `kept`: the model's folder stays.
pub(crate) fn in_copy_detail(detail: &str, kept: bool) -> String {
    let folder = if kept {
        tr!(es: "; la carpeta conservada es la del modelo, no la que se probó", en: "; the folder that is kept is the model’s, not the one that was tested")
    } else {
        String::new()
    };
    tr!(es: "(corrió en una copia limpia, sin la caché del modelo{folder}) {detail}", en: "(it ran in a clean copy, without the model’s cache{folder}) {detail}")
}

/// A rebuilt package; its folder is removed when dropped.
pub(crate) struct VerifyCopy {
    pub(crate) dir: PackageDir,
    pub(crate) cache: StatCache,
}

impl Project {
    /// Builds `tree` in a new folder next to the package `beside` and checks the folder holds exactly it.
    pub(crate) fn verify_copy(
        &self,
        beside: &Path,
        tree: &Manifest,
        cfg: &ProjectConfig,
        env: &[(String, String)],
    ) -> Result<VerifyCopy> {
        // The prefix keeps it apart from the packages a repair keeps for `--recheck`.
        let name = beside
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = PackageDir {
            path: self.packages_dir().join(format!("verify-{name}")),
            keep: false,
        };
        let mut cache = self.build_tree(&dir.path, tree, cfg, env)?;
        self.set_secret_brakes(&mut cache, &[tree])?;
        let mut built = scan(&dir.path, &self.store, &mut cache)?.manifest;
        add_versioned(&dir.path, &self.store, &cache, tree, &mut built)?;
        if let Some(change) = diff(tree, &built).first() {
            return Err(JigError::internal(
                tr!(es: "la copia para verificar no quedó como el árbol en {}", en: "the copy to verify did not match the tree at {}", change.path),
            ));
        }
        Ok(VerifyCopy { dir, cache })
    }
}
