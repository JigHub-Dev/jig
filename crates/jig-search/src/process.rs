//! The embedder that runs a real model in a helper process (`jig-embed`, built apart from the workspace).
//!
//! The helper speaks JSON lines on its standard input and output:
//! it first prints `{"ready":true,"id":"<model id>","dim":N}` (or `{"error":"..."}` and exits), then answers
//! each `{"role":"query"|"passage","texts":["..."]}` with `{"vectors":[[...],...]}` or `{"error":"..."}`.
//! Vectors must be L2-normalized. Keeping the model out of `jig` and `jigd` is what keeps their build small.

// lang:file

use jig_types::{msg, tr};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::{Value, json};

use crate::embed::{Embedder, Role};
use crate::{Result, SearchError};

/// How long the helper may take to load the model and say it is ready.
const READY_TIMEOUT: Duration = Duration::from_secs(180);
/// How long one batch may take.
const BATCH_TIMEOUT: Duration = Duration::from_secs(300);

/// A model running in a helper process.
pub struct ProcessEmbedder {
    id: String,
    dim: usize,
    io: Mutex<Io>,
}

struct Io {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    dead: bool,
}

impl ProcessEmbedder {
    /// Starts `helper` on the model in `model_dir` and waits until it is ready.
    ///
    /// The errors say what is missing (the helper binary, the model files) and how to get it; nothing is
    /// downloaded here.
    pub fn spawn(helper: &Path, model_dir: &Path) -> Result<ProcessEmbedder> {
        if !helper.is_file() {
            return Err(SearchError(
                tr!(es: "no está el programa auxiliar de vectores ({}); ver jig help buscar para compilarlo", en: "the vector helper program is missing ({}); see jig help buscar to build it",
                    helper.display()
                ),
            ));
        }
        if !model_dir.is_dir() {
            return Err(SearchError(
                tr!(es: "no hay un modelo de vectores en {}; ver jig help buscar para bajarlo", en: "there is no vector model in {}; see jig help buscar to download it",
                    model_dir.display()
                ),
            ));
        }
        let mut child = Command::new(helper)
            .arg("--model")
            .arg(model_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| SearchError(tr!(es: "no pude lanzar {}: {e}", en: "could not start {}: {e}", helper.display())))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SearchError(
                tr!(es: "el programa auxiliar no abrió sus tuberías", en: "the helper program did not open its pipes"),
            ));
        };
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut io = Io {
            child,
            stdin,
            lines,
            dead: false,
        };
        let hello = match io.lines.recv_timeout(READY_TIMEOUT) {
            Ok(line) => line,
            Err(e) => {
                let why = match e {
                    RecvTimeoutError::Timeout => msg!(es: "tardó demasiado en cargar el modelo", en: "took too long to load the model").get(),
                    RecvTimeoutError::Disconnected => msg!(es: "terminó sin decir nada", en: "ended without saying anything").get(),
                };
                io.kill();
                return Err(SearchError(
                    tr!(es: "el programa auxiliar de vectores {why}", en: "the vector helper program {why}"
                    ),
                ));
            }
        };
        let v: Value = serde_json::from_str(&hello).unwrap_or(Value::Null);
        if let Some(err) = v["error"].as_str() {
            io.kill();
            return Err(SearchError(
                tr!(es: "el modelo de vectores no cargó: {err}", en: "the vector model did not load: {err}"
                ),
            ));
        }
        let (Some(id), Some(dim)) = (v["id"].as_str(), v["dim"].as_u64()) else {
            io.kill();
            return Err(SearchError(
                tr!(es: "el programa auxiliar respondió algo que no se entiende", en: "the helper program answered something that cannot be understood"),
            ));
        };
        Ok(ProcessEmbedder {
            id: id.to_string(),
            dim: dim as usize,
            io: Mutex::new(io),
        })
    }
}

impl ProcessEmbedder {
    /// Whether the helper is still usable (it is not after a timeout, a crash or a closed pipe).
    pub fn is_alive(&self) -> bool {
        self.io.lock().map(|io| !io.dead).unwrap_or(false)
    }
}

impl Io {
    fn kill(&mut self) {
        self.dead = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProcessEmbedder {
    fn drop(&mut self) {
        if let Ok(io) = self.io.get_mut() {
            io.kill();
        }
    }
}

impl Embedder for ProcessEmbedder {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn is_semantic(&self) -> bool {
        true
    }

    fn embed(&self, texts: &[String], role: Role) -> Result<Vec<Vec<f32>>> {
        let mut io = self.io.lock().unwrap_or_else(|e| e.into_inner());
        if io.dead {
            return Err(SearchError(
                tr!(es: "el programa auxiliar de vectores ya no está vivo", en: "the vector helper program is no longer running"),
            ));
        }
        let request = json!({
            "role": if role == Role::Query { "query" } else { "passage" },
            "texts": texts,
        });
        if writeln!(io.stdin, "{request}")
            .and_then(|()| io.stdin.flush())
            .is_err()
        {
            io.kill();
            return Err(SearchError(
                tr!(es: "el programa auxiliar de vectores se cerró", en: "the vector helper program closed"),
            ));
        }
        let line = match io.lines.recv_timeout(BATCH_TIMEOUT) {
            Ok(l) => l,
            Err(_) => {
                io.kill();
                return Err(SearchError(
                    tr!(es: "el programa auxiliar de vectores no respondió a tiempo", en: "the vector helper program did not answer in time"),
                ));
            }
        };
        let v: Value = serde_json::from_str(&line)
            .map_err(|e| SearchError(tr!(es: "respuesta ilegible del programa auxiliar: {e}", en: "unreadable answer from the helper program: {e}")))?;
        if let Some(err) = v["error"].as_str() {
            return Err(SearchError(
                tr!(es: "el modelo de vectores falló: {err}", en: "the vector model failed: {err}"),
            ));
        }
        let vectors = v["vectors"]
            .as_array()
            .ok_or_else(|| SearchError(tr!(es: "el programa auxiliar no devolvió vectores", en: "the helper program returned no vectors")))?;
        vectors
            .iter()
            .map(|row| {
                row.as_array()
                    .map(|r| r.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect())
                    .ok_or_else(|| {
                        SearchError(tr!(es: "vector mal formado", en: "malformed vector"))
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_pieces_say_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let err = ProcessEmbedder::spawn(&dir.path().join("jig-embed"), dir.path())
            .err()
            .unwrap();
        assert!(err.0.contains("programa auxiliar"), "{err}");
        let helper = dir.path().join("jig-embed");
        std::fs::write(&helper, "#!/bin/sh\n").unwrap();
        let err = ProcessEmbedder::spawn(&helper, &dir.path().join("no-model"))
            .err()
            .unwrap();
        assert!(err.0.contains("no hay un modelo"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn talks_to_a_helper_that_follows_the_protocol() {
        use jig_fs::os::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("jig-embed");
        // A shell helper: ready, then a fixed unit vector for every text.
        std::fs::write(
            &helper,
            "#!/bin/sh\necho '{\"ready\":true,\"id\":\"fake-2\",\"dim\":2}'\nwhile read line; do echo '{\"vectors\":[[1.0,0.0],[0.0,1.0]]}'; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = ProcessEmbedder::spawn(&helper, dir.path()).unwrap();
        assert_eq!((e.id().as_str(), e.dim()), ("fake-2", 2));
        let v = e.embed(&["a".into(), "b".into()], Role::Query).unwrap();
        assert_eq!(v, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
    }
}
