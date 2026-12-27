//! How the organization that owns what an identity makes is written (for its caps), and what to say of a
//! project of no group. A project's group is not composed here: it is the opaque string given to it.

// lang:file

use jig_types::tr;
use serde_json::Value;

/// `<iss> <kind>:<id>` of a verified `responsible`; `None` when the token names nobody. The issuer is its
/// URL (`iss`), never the label of the configuration.
pub(crate) fn organization(issuer: &str, responsible: &Value) -> Option<String> {
    let kind = responsible["kind"].as_str()?;
    let id = responsible["id"].as_str()?;
    Some(format!("{issuer} {kind}:{id}"))
}

/// What to say of a project of no group, wherever that keeps runners from it.
pub(crate) fn no_group_hint(project: &str) -> String {
    tr!(
            es: "{project} no tiene grupo: solo le llegan trabajos a un runner admitido a mano. Quien \
         administra el servidor: `jig project group {project} <grupo>`, o \
         `jig --project {project} runner allow <iss-url> <id del runner>`",
            en: "{project} has no group: only a runner admitted by hand gets its jobs. The server administrator: `jig project group {project} <group>`, or `jig --project {project} runner allow <iss-url> <runner id>`"
    )
}

/// The organization of whoever creates a project: only what a transport verified.
pub(crate) fn creator_organization(caller: &Value) -> Option<String> {
    if caller["responsible"]["verified"] != true {
        return None;
    }
    organization(
        caller["issuer"].as_str().unwrap_or_default(),
        &caller["responsible"],
    )
}
