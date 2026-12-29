//! Project names ignore ASCII case (and only that). What is stored keeps its casing, and everything
//! that compares names gets that one: the request's `project` and the names in a token's scopes are
//! rewritten to it at the door. A home from before this rule may hold two names that differ only in
//! case: the exact one wins and any other spelling is refused.

// lang:file

use jig_types::tr;
use jig_types::{ErrorCode, JigError};
use serde_json::{Value, json};

use crate::server::Server;
use crate::util::Result;

/// Whether `key` (a project, or `<project>~<trunk>`) is what `name` asks for.
fn same(key: &str, name: &str) -> bool {
    let split = |s: &'_ str| match s.split_once('~') {
        Some((base, trunk)) => (base.to_ascii_lowercase(), trunk.to_string()),
        None => (s.to_ascii_lowercase(), String::new()),
    };
    split(key) == split(name)
}

/// The stored name among `keys` that `name` means; `None` when there is none.
fn pick<'a>(keys: impl Iterator<Item = &'a String>, name: &str) -> Result<Option<String>> {
    let mut found: Vec<&String> = keys.filter(|k| same(k, name)).collect();
    if let Some(exact) = found.iter().find(|k| k.as_str() == name) {
        return Ok(Some((*exact).clone()));
    }
    found.sort();
    found.dedup();
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => {
            let list: Vec<&str> = many.iter().map(|k| k.as_str()).collect();
            Err(JigError::new(
                ErrorCode::Conflict,
                tr!(
                        es: "{name} es ambiguo: hay proyectos que solo se distinguen por las mayúsculas ({}); escribe el nombre exacto",
                        en: "{name} is ambiguous: some projects differ only in letter case ({}); type the exact name",
                    list.join(", ")
                ),
            )
            .with_details(json!({"reason": "ambiguous_project", "projects": list})))
        }
    }
}

impl Server {
    pub(crate) fn stored_name(&self, name: &str) -> Result<Option<String>> {
        // Those still to open first: one that opens in between is then found among the others.
        let unopened: Vec<String> = crate::util::lock(&self.unopened).keys().cloned().collect();
        let projects = self.projects.read().unwrap_or_else(|e| e.into_inner());
        let broken = self.broken.lock().unwrap_or_else(|e| e.into_inner());
        pick(
            unopened.iter().chain(projects.keys()).chain(broken.keys()),
            name,
        )
    }

    /// Writes `args.project` as it is stored, when it names exactly one project. The stored casing
    /// says the project exists: a request from the network takes [`Server::canonical_project_for`].
    pub fn canonical_project(&self, args: &mut Value) {
        if let Some(named) = args.get("project").and_then(Value::as_str)
            && let Ok(Some(stored)) = self.stored_name(named)
            && stored != named
        {
            args["project"] = json!(stored);
        }
    }

    /// [`Server::canonical_project`] for a request from the network, before anything is checked:
    /// the stored casing says the project exists, so only one who `may_know` it gets it. For anybody
    /// else the name stays as typed, and reads as a name nothing has.
    ///
    /// Use it only after authorization: `may_know` must answer true only for a caller already
    /// verified and allowed to know that the stored project exists (it reads it, a scope of its token
    /// names it, or it is public). Answering true for anybody else tells them it is there.
    pub fn canonical_project_for(&self, args: &mut Value, may_know: impl Fn(&str) -> bool) {
        if let Some(named) = args.get("project").and_then(Value::as_str)
            && let Ok(Some(stored)) = self.stored_name(named)
            && stored != named
            && may_know(&stored)
        {
            args["project"] = json!(stored);
        }
    }

    /// [`Server::canonical_project`] for the query of a `GET`. Like it, not for a caller not yet
    /// authorized: see [`Server::canonical_params_for`].
    pub fn canonical_params(&self, params: &mut [(String, String)]) {
        self.canonical_params_for(params, |_| true);
    }

    /// [`Server::canonical_project_for`] for the query of a `GET`.
    ///
    /// Use it only after authorization: `may_know` must answer true only for a caller already
    /// verified and allowed to know that the stored project exists.
    pub fn canonical_params_for(
        &self,
        params: &mut [(String, String)],
        may_know: impl Fn(&str) -> bool,
    ) {
        for (key, value) in params {
            if key == "project"
                && let Ok(Some(stored)) = self.stored_name(value)
                && may_know(&stored)
            {
                *value = stored;
            }
        }
    }

    /// Writes the project of each scope as it is stored, so that everything after compares exactly.
    /// One that names no project yet takes the casing of `asked`, the name a request is about to make.
    pub fn canonical_scopes(&self, scopes: &mut [String], asked: Option<&str>) {
        for scope in scopes {
            let Some(rest) = scope.strip_prefix("project:") else {
                continue;
            };
            let Some((name, what)) = rest.split_once(':') else {
                continue;
            };
            let stored = match self.stored_name(name) {
                Ok(Some(stored)) => stored,
                Ok(None) => match asked.filter(|a| a.eq_ignore_ascii_case(name)) {
                    Some(asked) => asked.to_string(),
                    None => continue,
                },
                Err(_) => continue,
            };
            if stored != name {
                *scope = format!("project:{stored}:{what}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use jig_store::Store;

    use crate::policy::ServerPolicy;
    use crate::server::Server;

    /// What a home could hold before names ignored case.
    #[cfg(target_os = "linux")]
    fn legacy_pair(home: &std::path::Path) {
        Store::create(home, "legacy").unwrap();
        Store::create(home, "other").unwrap();
        let dir = home.join("projects");
        std::fs::rename(dir.join("other"), dir.join("Legacy")).unwrap();
        let info = dir.join("Legacy").join("project.json");
        let text = std::fs::read_to_string(&info).unwrap();
        std::fs::write(&info, text.replace("\"other\"", "\"Legacy\"")).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pair_that_differs_only_in_case_is_never_picked_silently() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        legacy_pair(home.path());
        let server = Server::open_with(home.path(), work.path(), ServerPolicy::default()).unwrap();
        for exact in ["legacy", "Legacy"] {
            assert_eq!(server.project(exact).unwrap().name, exact);
        }
        let error = server.project("LEGACY").err().unwrap();
        for part in ["ambiguo", "Legacy", "legacy"] {
            assert!(error.message.contains(part), "{}", error.message);
        }
        let mut scopes = vec![
            "project:LEGACY:read".to_string(),
            "project:legacy:read".to_string(),
        ];
        server.canonical_scopes(&mut scopes, Some("Legacy"));
        assert_eq!(scopes, ["project:LEGACY:read", "project:legacy:read"]);
        assert!(!jig_net::scope::permits_exact(
            &scopes,
            &["read"],
            jig_net::scope::At::Project("Legacy")
        ));
    }

    #[test]
    fn a_name_is_found_in_any_casing_and_cannot_be_made_twice() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        Store::create(home.path(), "prueba.JigHub").unwrap();
        let taken = Store::create(home.path(), "Prueba.jighub").unwrap_err();
        assert!(taken.message.contains("prueba.JigHub"), "{}", taken.message);
        let server = Server::open_with(home.path(), work.path(), ServerPolicy::default()).unwrap();
        for any in ["prueba.jighub", "PRUEBA.JIGHUB", "prueba.JigHub"] {
            assert_eq!(server.project(any).unwrap().name, "prueba.JigHub", "{any}");
        }
        assert!(server.project("prueba.jighu").is_err());
        let mut scopes = vec!["project:PRUEBA.jighub:land:V2".to_string()];
        server.canonical_scopes(&mut scopes, None);
        assert_eq!(scopes, ["project:prueba.JigHub:land:V2"]);
    }
}
