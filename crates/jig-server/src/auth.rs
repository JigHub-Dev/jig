//! The model token a project keeps in a file (contract F12 §4): read by the server, outside the
//! sandbox, and handed to the resolver or repairer command as an environment variable.

// lang:file

use jig_fs::os::MetadataExt;
use jig_types::tr;
use std::path::Path;

use jig_resolver::auth::{TOKEN_ENV, read_token_file};

/// The variable to add to the command's environment, when the project set `auth_token_file`.
/// The owner the file must have is the owner of the jig home (the user running `jigd`). The error says
/// what is wrong with the file, never what is in it.
pub(crate) fn token_env(
    path: Option<&Path>,
    home: &Path,
) -> Result<Option<(String, String)>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    let uid = std::fs::metadata(home)
        .map_err(|e| {
            tr!(
                    es: "no se puede comprobar el dueño del hogar de jig ({})",
                    en: "cannot check the owner of the jig home ({})",
                e.kind()
            )
        })?
        .uid();
    read_token_file(path, uid).map(|t| Some((TOKEN_ENV.to_string(), t)))
}
