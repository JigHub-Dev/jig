//! `jig update [--check]`: installs a newer `jig` (and the `jigd` next to it) from an address the
//! person configures. There is none by default. What is downloaded is used only after an ed25519
//! signature over the manifest and the sha256 of every file it names are verified. It only downloads.
//!
//! The address holds `manifest.json`, `manifest.json.sig` (base64 of the 64 bytes of the signature of
//! the manifest's exact bytes) and the files the manifest names:
//! `{"version": "0.2.0", "built_from": 250, "platforms": {"macos-aarch64": [{"name": "jig",
//! "file": "jig-macos-aarch64", "sha256": "<hex>"}, {"name": "jigd", ...}]}}`

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_runner::login::{Http, Https};
use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Value, json};

use crate::discover::default_home;
use crate::{App, EXIT_OTHER, EXIT_USAGE, err, newcomer, out, term};

/// The public key of the releases, when whoever built this binary compiled one in (base64).
const BUILT_IN_KEY: Option<&str> = option_env!("JIG_UPDATE_PUBKEY");

/// Where updates come from and who must have signed them.
#[derive(Debug, Default)]
struct Source {
    url: Option<String>,
    key: Option<String>,
}

/// The `key = value` line of `<home>/config`.
fn setting(config: &str, key: &str) -> Option<String> {
    config
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// `JIG_UPDATE_URL` / `JIG_UPDATE_KEY`, else `update_url` / `update_key` of `<home>/config`, else (the
/// key only) the one compiled in.
fn source(home: &Path) -> Source {
    let config = std::fs::read_to_string(home.join("config")).unwrap_or_default();
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    Source {
        url: env("JIG_UPDATE_URL").or_else(|| setting(&config, "update_url")),
        key: env("JIG_UPDATE_KEY")
            .or_else(|| setting(&config, "update_key"))
            .or_else(|| BUILT_IN_KEY.map(str::to_string)),
    }
}

/// A release, by what `jig --version` prints: the version, then the `@N` it was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    version: String,
    built_from: Option<u64>,
}

impl Release {
    fn own() -> Release {
        Release {
            version: env!("CARGO_PKG_VERSION").to_string(),
            built_from: newcomer::built_from(),
        }
    }

    fn order(&self) -> Option<(Vec<u64>, u64)> {
        let numbers = self
            .version
            .split(['-', '+'])
            .next()?
            .split('.')
            .map(|n| n.parse().ok())
            .collect::<Option<Vec<u64>>>()?;
        Some((numbers, self.built_from.unwrap_or(0)))
    }

    fn shown(&self) -> String {
        match self.built_from {
            Some(tx) => format!("{} (tronco @{tx})", term::line(&self.version)),
            None => term::line(&self.version),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Nothing newer is published.
    Current,
    /// There is a newer one and `--check` only says so.
    Available,
    /// These files were replaced.
    Installed(Vec<PathBuf>),
}

/// One file of a release and where it goes.
struct File {
    target: PathBuf,
    file: String,
    sha256: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> String {
    hex(digest(&SHA256, bytes).as_ref())
}

/// The bytes of `url`: over HTTPS, or a file of this machine or a mounted disk.
fn fetch(url: &str) -> Result<Vec<u8>, String> {
    if let Some(path) = url.strip_prefix("file://") {
        return std::fs::read(path).map_err(|e| format!("no se pudo leer {path}: {e}"));
    }
    if !url.starts_with("https://") {
        return Err("la dirección de actualizaciones debe ser https:// o file://".into());
    }
    let https = Https {
        ca_file: std::env::var_os("JIG_CA_FILE").map(PathBuf::from),
    };
    match https.send(url, None) {
        Ok((200, body)) => Ok(body),
        Ok((status, _)) => Err(format!("{url} respondió {status}")),
        Err(e) => Err(e.message),
    }
}

/// The manifest, only if `key` signed exactly these bytes.
fn signed_manifest(manifest: &[u8], signature: &[u8], key: &str) -> Result<Value, String> {
    let key = STANDARD
        .decode(key.trim())
        .ok()
        .filter(|k| k.len() == 32)
        .ok_or("la clave de actualizaciones no es una clave ed25519 en base64 (32 bytes)")?;
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|s| STANDARD.decode(s.trim()).ok())
        .ok_or("la firma del manifiesto no se puede leer")?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(manifest, &signature)
        .map_err(|_| "la firma del manifiesto NO es válida: no se instala nada")?;
    serde_json::from_slice(manifest).map_err(|e| format!("manifiesto ilegible: {e}"))
}

/// The files of this platform that go somewhere here: `jig`, and `jigd` only where there is one.
fn files_for(manifest: &Value, platform: &str, jig: &Path) -> Result<Vec<File>, String> {
    let listed = manifest["platforms"][platform]
        .as_array()
        .ok_or_else(|| format!("lo publicado no trae binarios para {platform}"))?;
    let mut files = Vec::new();
    for entry in listed {
        let text = |k: &str| entry[k].as_str().unwrap_or("");
        let (name, file) = (text("name"), text("file"));
        let target = match name {
            "jig" => jig.to_path_buf(),
            "jigd" => jig.with_file_name("jigd"),
            _ => return Err("el manifiesto nombra un programa que no es jig ni jigd".into()),
        };
        if file.is_empty() || file.starts_with('.') || file.contains(['/', '\\', '?', '#']) {
            return Err("el manifiesto trae un nombre de archivo no válido".into());
        }
        if name == "jig" || target.is_file() {
            files.push(File {
                target,
                file: file.to_string(),
                sha256: text("sha256").to_ascii_lowercase(),
            });
        }
    }
    if !files.iter().any(|f| f.target == jig) {
        return Err(format!("lo publicado no trae jig para {platform}"));
    }
    Ok(files)
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn stage(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    file.sync_all()
}

/// Keeps `target` as `<target>.old` and puts `staged` in its place with one rename.
fn swap(target: &Path, staged: &Path) -> std::io::Result<()> {
    let old = beside(target, ".old");
    let _ = std::fs::remove_file(&old);
    if std::fs::hard_link(target, &old).is_err() {
        std::fs::copy(target, &old)?;
    }
    std::fs::rename(staged, target)
}

/// Stages every file first, then replaces them; a failure puts back what had been replaced.
fn install(files: &[(PathBuf, Vec<u8>)]) -> Result<(), String> {
    let staged: Vec<PathBuf> = files
        .iter()
        .map(|(t, _)| beside(t, &format!(".new-{}", std::process::id())))
        .collect();
    let failed = |target: &Path, e: std::io::Error| {
        format!("no se pudo reemplazar {}: {e}", target.display())
    };
    let done = (|| -> Result<(), String> {
        for ((target, bytes), new) in files.iter().zip(&staged) {
            stage(new, bytes).map_err(|e| failed(target, e))?;
        }
        for (i, ((target, _), new)) in files.iter().zip(&staged).enumerate() {
            if let Err(e) = swap(target, new) {
                for (replaced, _) in &files[..i] {
                    let _ = std::fs::rename(beside(replaced, ".old"), replaced);
                }
                return Err(failed(target, e));
            }
        }
        Ok(())
    })();
    for new in &staged {
        let _ = std::fs::remove_file(new);
    }
    done
}

/// The whole update of the `jig` at `jig`; with `check`, nothing is downloaded but the manifest and
/// nothing is written.
fn update(
    from: &Source,
    jig: &Path,
    own: &Release,
    platform: &str,
    check: bool,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
) -> Result<(Outcome, Release), String> {
    let url = from.url.as_deref().ok_or("sin dirección")?;
    let base = url.trim_end_matches('/');
    let key = from.key.as_deref().ok_or(
        "no hay clave pública para comprobar la firma: pon update_key en <hogar>/config o JIG_UPDATE_KEY",
    )?;
    let manifest = fetch(&format!("{base}/manifest.json"))?;
    let signature = fetch(&format!("{base}/manifest.json.sig"))?;
    let manifest = signed_manifest(&manifest, &signature, key)?;
    let published = Release {
        version: manifest["version"].as_str().unwrap_or("").to_string(),
        built_from: manifest["built_from"].as_u64(),
    };
    let order = published
        .order()
        .ok_or("el manifiesto no dice una versión que se pueda comparar")?;
    let files = files_for(&manifest, platform, jig)?;
    let same = files
        .iter()
        .all(|f| std::fs::read(&f.target).is_ok_and(|b| sha256(&b) == f.sha256));
    // Never backwards: an old signed manifest served again installs nothing.
    if same || own.order().is_some_and(|mine| order <= mine) {
        return Ok((Outcome::Current, published));
    }
    if check {
        return Ok((Outcome::Available, published));
    }
    let mut verified = Vec::new();
    for f in &files {
        let bytes = fetch(&format!("{base}/{}", f.file))?;
        if sha256(&bytes) != f.sha256 {
            return Err(format!(
                "el sha256 de {} NO coincide con el del manifiesto: no se instala nada",
                term::line(&f.file)
            ));
        }
        verified.push((f.target.clone(), bytes));
    }
    install(&verified)?;
    Ok((
        Outcome::Installed(verified.into_iter().map(|(t, _)| t).collect()),
        published,
    ))
}

impl App {
    /// `jig update [--check]`.
    pub(crate) fn update(&self, check: bool) -> u8 {
        // Of the user, not of the folder the command happens to run in.
        let Some(home) = default_home(self.cli.home.as_deref()) else {
            err("No se pudo determinar JIG_HOME (define JIG_HOME).\n");
            return EXIT_USAGE;
        };
        let from = source(&home);
        let own = Release::own();
        let current = json!({"version": own.version, "built_from": own.built_from});
        if from.url.is_none() {
            if self.cli.json {
                out(&format!(
                    "{}\n",
                    json!({"status": "unconfigured", "current": current})
                ));
            } else {
                err(&format!(
                    "La actualización no está configurada: pon update_url = https://... en {} o JIG_UPDATE_URL. jig no trae ninguna dirección.\n",
                    term::line(&home.join("config").to_string_lossy())
                ));
            }
            return EXIT_USAGE;
        }
        let done = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .map_err(|e| format!("no se sabe dónde está jig: {e}"))
            .and_then(|jig| {
                let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
                update(&from, &jig, &own, &platform, check, &fetch)
            });
        let (outcome, published) = match done {
            Ok(done) => done,
            Err(message) => {
                if self.cli.json {
                    out(&format!(
                        "{}\n",
                        json!({"status": "error", "current": current, "message": message})
                    ));
                } else {
                    err(&format!("jig update: {}\n", term::line(&message)));
                }
                return EXIT_OTHER;
            }
        };
        let (status, replaced) = match &outcome {
            Outcome::Current => ("current", Vec::new()),
            Outcome::Available => ("available", Vec::new()),
            Outcome::Installed(files) => ("installed", files.clone()),
        };
        // Only a new `jigd` asks for a restart, and only of the one `jig service` runs.
        // The path, not `current_exe` again: the running binary has just been moved aside.
        let restarted = replaced
            .iter()
            .find(|f| f.file_name().is_some_and(|n| n == "jigd"))
            .map(|jigd| self.restart_managed(jigd));
        if self.cli.json {
            let restart = restarted.as_ref().map(|r| match r {
                Ok(label) => json!({"restarted": label}),
                Err(message) => json!({"error": message}),
            });
            out(&format!(
                "{}\n",
                json!({"status": status, "current": current, "published": {"version": published.version, "built_from": published.built_from}, "replaced": replaced, "service": restart})
            ));
        } else {
            let mut text = match outcome {
                Outcome::Current => format!(
                    "Ya está al día: tienes {}; lo publicado es {}.\n",
                    own.shown(),
                    published.shown()
                ),
                Outcome::Available => format!(
                    "Hay una versión nueva: {} (tienes {}). Para instalarla: jig update\n",
                    published.shown(),
                    own.shown()
                ),
                Outcome::Installed(_) => format!(
                    "Instalado {} (tenías {}). Lo anterior quedó al lado, con .old.\n",
                    published.shown(),
                    own.shown()
                ),
            };
            match &restarted {
                Some(Ok(Some(label))) => text.push_str(&format!("Servicio {label} reiniciado.\n")),
                Some(Ok(None)) => text.push_str(
                    "jigd no es un servicio de jig: si está en marcha, reinícialo tú para usar el nuevo.\n",
                ),
                Some(Err(message)) => text.push_str(&format!(
                    "No se pudo reiniciar el servicio: {}\n",
                    term::line(message)
                )),
                None => {}
            }
            out(&text);
        }
        u8::from(matches!(restarted, Some(Err(_)))) * EXIT_OTHER
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    struct Published {
        files: HashMap<String, Vec<u8>>,
        key: String,
        asked: RefCell<Vec<String>>,
    }

    fn publish(version: &str, listed_jig: &[u8], served_jig: &[u8]) -> Published {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let manifest = json!({"version": version, "built_from": 9, "platforms": {"p": [
            {"name": "jig", "file": "jig-p", "sha256": sha256(listed_jig)},
            {"name": "jigd", "file": "jigd-p", "sha256": sha256(b"jigd nuevo")},
        ]}})
        .to_string()
        .into_bytes();
        let signature = STANDARD.encode(pair.sign(&manifest).as_ref()).into_bytes();
        Published {
            files: HashMap::from([
                ("u/manifest.json".into(), manifest),
                ("u/manifest.json.sig".into(), signature),
                ("u/jig-p".into(), served_jig.to_vec()),
                ("u/jigd-p".into(), b"jigd nuevo".to_vec()),
            ]),
            key: STANDARD.encode(pair.public_key().as_ref()),
            asked: RefCell::default(),
        }
    }

    fn installed() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("jig"), "jig viejo").unwrap();
        std::fs::write(dir.path().join("jigd"), "jigd viejo").unwrap();
        dir
    }

    /// Every file of `dir` with what it holds.
    fn contents(dir: &Path) -> Vec<(String, String)> {
        let mut all: Vec<(String, String)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read_to_string(e.path()).unwrap(),
                )
            })
            .collect();
        all.sort();
        all
    }

    fn run(
        published: &Published,
        key: &str,
        dir: &Path,
        check: bool,
    ) -> Result<(Outcome, Release), String> {
        let from = Source {
            url: Some("u/".into()),
            key: Some(key.into()),
        };
        let own = Release {
            version: "0.1.0".into(),
            built_from: Some(5),
        };
        update(&from, &dir.join("jig"), &own, "p", check, &|url| {
            published.asked.borrow_mut().push(url.to_string());
            published
                .files
                .get(url)
                .cloned()
                .ok_or_else(|| format!("no está {url}"))
        })
    }

    #[test]
    fn a_wrong_signature_is_refused_and_nothing_changes() {
        let dir = installed();
        let before = contents(dir.path());
        let published = publish("0.2.0", b"jig nuevo", b"jig nuevo");
        let other = publish("0.2.0", b"jig nuevo", b"jig nuevo").key;
        let e = run(&published, &other, dir.path(), false).unwrap_err();
        assert!(e.contains("firma"), "{e}");
        assert_eq!(contents(dir.path()), before);
        assert!(!published.asked.borrow().iter().any(|u| u == "u/jig-p"));
    }

    #[test]
    fn a_wrong_hash_is_refused_and_nothing_changes() {
        let dir = installed();
        let before = contents(dir.path());
        let published = publish("0.2.0", b"jig nuevo", b"otra cosa");
        let e = run(&published, &published.key, dir.path(), false).unwrap_err();
        assert!(e.contains("sha256"), "{e}");
        assert_eq!(contents(dir.path()), before);
    }

    #[test]
    fn without_an_address_nothing_is_asked() {
        let dir = installed();
        let from = Source::default();
        let got = update(
            &from,
            &dir.path().join("jig"),
            &Release::own(),
            "p",
            false,
            &|u| panic!("asked for {u}"),
        );
        assert!(got.is_err());
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config"), "update_url =\n").unwrap();
        assert_eq!(
            setting(
                &std::fs::read_to_string(home.path().join("config")).unwrap(),
                "update_url"
            ),
            None
        );
    }

    #[test]
    fn check_writes_nothing_and_downloads_no_binary() {
        let dir = installed();
        let before = contents(dir.path());
        let published = publish("0.2.0", b"jig nuevo", b"jig nuevo");
        let (outcome, release) = run(&published, &published.key, dir.path(), true).unwrap();
        assert_eq!(outcome, Outcome::Available);
        assert_eq!(release.version, "0.2.0");
        assert_eq!(contents(dir.path()), before);
        assert_eq!(published.asked.borrow().len(), 2);
    }

    #[test]
    fn a_newer_release_replaces_both_and_keeps_the_old_ones() {
        let dir = installed();
        // The same version from a later @N is newer too.
        let published = publish("0.1.0", b"jig nuevo", b"jig nuevo");
        let (outcome, _) = run(&published, &published.key, dir.path(), false).unwrap();
        assert!(matches!(outcome, Outcome::Installed(files) if files.len() == 2));
        let want = [
            ("jig", "jig nuevo"),
            ("jig.old", "jig viejo"),
            ("jigd", "jigd nuevo"),
            ("jigd.old", "jigd viejo"),
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()));
        assert_eq!(contents(dir.path()), want);
    }

    #[test]
    fn an_older_release_is_never_installed() {
        let dir = installed();
        let before = contents(dir.path());
        let published = publish("0.0.9", b"jig nuevo", b"jig nuevo");
        let (outcome, _) = run(&published, &published.key, dir.path(), false).unwrap();
        assert_eq!(outcome, Outcome::Current);
        assert_eq!(contents(dir.path()), before);
    }
}
