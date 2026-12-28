// lang:file
//! `jig update [--check]`: installs a newer `jig` (and the `jigd` next to it) from an address the
//! person configures. There is none by default. What is downloaded is used only after an ed25519
//! signature over the manifest and the sha256 of every file it names are verified. It only downloads.
//!
//! The address holds `manifest.json`, `manifest.json.sig` (base64 of the 64 bytes of the signature of
//! the manifest's exact bytes) and the files the manifest names.
//! After replacing `jigd`, the one that answers is asked for its release: see [`settle_jigd`].
//! The manifest reads:
//! `{"version": "0.2.0", "built_from": 250, "platforms": {"macos-aarch64": [{"name": "jig",
//! "file": "jig-macos-aarch64", "sha256": "<hex>"}, {"name": "jigd", ...}]}}`

#[cfg(unix)]
use jig_fs::os::PermissionsExt;
use jig_types::{msg, tr};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_runner::login::{Http, Https};
use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Value, json};

use crate::discover::default_home;
use crate::{App, EXIT_OTHER, EXIT_USAGE, err, newcomer, out, service, stale, style, term};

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
            Some(tx) => {
                tr!(es: "{} (tronco @{tx})", en: "{} (trunk @{tx})", term::line(&self.version))
            }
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

fn not_updated() -> String {
    style::bad(msg!(es: "No actualizado", en: "Not updated").get())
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
        return std::fs::read(path)
            .map_err(|e| tr!(es: "no se pudo leer {path}: {e}", en: "could not read {path}: {e}"));
    }
    if !url.starts_with("https://") {
        return Err(msg!(es: "la dirección de actualizaciones debe ser https:// o file://", en: "the update address must be https:// or file://").get().into());
    }
    let https = Https {
        ca_file: std::env::var_os("JIG_CA_FILE").map(PathBuf::from),
    };
    match https.send(url, None) {
        Ok((200, body)) => Ok(body),
        Ok((status, _)) => Err(tr!(es: "{url} respondió {status}", en: "{url} answered {status}")),
        Err(e) => Err(e.message),
    }
}

/// The manifest, only if `key` signed exactly these bytes.
fn signed_manifest(manifest: &[u8], signature: &[u8], key: &str) -> Result<Value, String> {
    let key = STANDARD
        .decode(key.trim())
        .ok()
        .filter(|k| k.len() == 32)
        .ok_or(msg!(es: "la clave de actualizaciones no es una clave ed25519 en base64 (32 bytes)", en: "the update key is not a base64 ed25519 key (32 bytes)").get())?;
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|s| STANDARD.decode(s.trim()).ok())
        .ok_or(msg!(es: "la firma del manifiesto no se puede leer", en: "the manifest signature cannot be read").get())?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(manifest, &signature)
        .map_err(|_| msg!(es: "la firma del manifiesto NO es válida: no se instala nada", en: "the manifest signature is NOT valid: nothing is installed").get())?;
    serde_json::from_slice(manifest)
        .map_err(|e| tr!(es: "manifiesto ilegible: {e}", en: "unreadable manifest: {e}"))
}

/// The files of this platform that go somewhere here: `jig`, and `jigd` only where there is one.
fn files_for(manifest: &Value, platform: &str, jig: &Path) -> Result<Vec<File>, String> {
    let listed = manifest["platforms"][platform]
        .as_array()
        .ok_or_else(|| tr!(es: "lo publicado no trae binarios para {platform}", en: "the release has no binaries for {platform}"))?;
    let mut files = Vec::new();
    for entry in listed {
        let text = |k: &str| entry[k].as_str().unwrap_or("");
        let (name, file) = (text("name"), text("file"));
        let target = match name {
            "jig" => jig.to_path_buf(),
            "jigd" => jig.with_file_name(format!("jigd{}", std::env::consts::EXE_SUFFIX)),
            _ => return Err(msg!(es: "el manifiesto nombra un programa que no es jig ni jigd", en: "the manifest names a program that is neither jig nor jigd").get().into()),
        };
        if file.is_empty() || file.starts_with('.') || file.contains(['/', '\\', '?', '#']) {
            return Err(msg!(es: "el manifiesto trae un nombre de archivo no válido", en: "the manifest has an invalid file name").get().into());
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
        return Err(
            tr!(es: "lo publicado no trae jig para {platform}", en: "the release has no jig for {platform}"),
        );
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
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    file.sync_all()
}

/// A running program cannot be written over on Windows, but it can be renamed away.
#[cfg(windows)]
fn swap(target: &Path, staged: &Path) -> std::io::Result<()> {
    let old = beside(target, ".old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(target, &old)?;
    std::fs::rename(staged, target).inspect_err(|_| {
        let _ = std::fs::rename(&old, target);
    })
}

/// Keeps `target` as `<target>.old` and puts `staged` in its place with one rename.
#[cfg(unix)]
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
    let failed = |target: &Path, e: std::io::Error| tr!(es: "no se pudo reemplazar {}: {e}", en: "could not replace {}: {e}", target.display());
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
    let url = from
        .url
        .as_deref()
        .ok_or(msg!(es: "sin dirección", en: "no address").get())?;
    let base = url.trim_end_matches('/');
    let key = from.key.as_deref().ok_or(
        msg!(es: "no hay clave pública para comprobar la firma: pon update_key en <hogar>/config o JIG_UPDATE_KEY", en: "there is no public key to check the signature: set update_key in <home>/config or JIG_UPDATE_KEY").get(),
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
        .ok_or(msg!(es: "el manifiesto no dice una versión que se pueda comparar", en: "the manifest does not give a version that can be compared").get())?;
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
            return Err(tr!(
                es: "el sha256 de {} NO coincide con el del manifiesto: no se instala nada", en: "the sha256 of {} does NOT match the manifest: nothing is installed",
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

/// How long the `jigd` just restarted is given to answer with the new release.
const RESTART_WAIT: Duration = Duration::from_secs(30);

/// What became of the running `jigd`.
#[derive(Debug, Default)]
struct Settled {
    /// The service restarted, or why it could not be.
    service: Option<Result<String, String>>,
    /// The release of the `jigd` that still answers when it is older than `want`, and its process id.
    older: Option<(u64, u32)>,
    /// The release of the `jigd` that answers, when it is the one wanted.
    current: Option<u64>,
}

impl Settled {
    fn failed(&self) -> bool {
        self.older.is_some() || matches!(self.service, Some(Err(_)))
    }

    /// What to tell the person, one line each.
    fn text(&self, home: &Path, want: u64) -> String {
        let mut text = String::new();
        match &self.service {
            Some(Ok(label)) => text.push_str(&style::plain(
                &tr!(es: "servicio {label} reiniciado", en: "service {label} restarted"),
            )),
            Some(Err(message)) => text.push_str(&style::plain(&tr!(
                es: "no se pudo reiniciar el servicio: {}", en: "could not restart the service: {}",
                term::line(message)
            ))),
            None => {}
        }
        if let Some((old, pid)) = self.older {
            let named = match old {
                0 => msg!(es: "uno anterior", en: "an older one")
                    .get()
                    .to_string(),
                n => format!("@{n}"),
            };
            text.push_str(&style::plain(&tr!(
                es: "el jigd que responde sigue siendo {named}, no el de @{want}", en: "the jigd that answers is still {named}, not the one of @{want}"
            )));
            text.push_str(&style::next(&service::restart_hint(home, pid)));
        } else if let Some(release) = self.current {
            text.push_str(&style::detail(&tr!(es: "el jigd en marcha es el de @{release}", en: "the running jigd is the one of @{release}")));
        } else if matches!(self.service, Some(Ok(_))) {
            text.push_str(&style::plain(
                msg!(es: "jigd todavía no responde", en: "jigd does not answer yet").get(),
            ));
            text.push_str(&style::next("jig service status"));
        } else {
            text.push_str(&style::detail(msg!(es: "no hay ningún jigd en marcha: el siguiente comando arranca el nuevo", en: "no jigd is running: the next command starts the new one").get()));
        }
        text
    }
}

/// The release of the `jigd` answering on the socket of `home`, and its process id.
fn answering(home: &Path) -> Option<(u64, u32)> {
    let ping = service::running(&jig_fs::socket_path(home))?;
    let pid = ping["pid"].as_u64()? as u32;
    Some((stale::release_of(&ping), pid))
}

/// Makes the `jigd` of `home` be at least of release `want`: restarts its service, has the `jig`
/// just installed stop the ones started on demand (also those of the clones), and asks who answers.
/// `replaced` says a new `jigd` was just written; without it nothing is touched unless the running
/// one is older.
fn settle_jigd(home: &Path, jig: &Path, jigd: &Path, want: u64, replaced: bool) -> Settled {
    let mut settled = Settled::default();
    let before = answering(home);
    if !replaced && before.is_none_or(|(release, _)| release >= want) {
        settled.current = before.map(|(release, _)| release);
        return settled;
    }
    settled.service = service::restart_managed(home, jigd).transpose();
    // Best effort: what it could not stop is seen below.
    let _ = Command::new(jig)
        .arg("--version")
        .env("JIG_HOME", home)
        .env("JIG_STOP_STALE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status();
    let restarted = matches!(settled.service, Some(Ok(_)));
    let started = Instant::now();
    loop {
        match answering(home) {
            Some((release, _)) if release >= want => {
                settled.current = Some(release);
                return settled;
            }
            // Nobody to wait for.
            None if !restarted => return settled,
            found => {
                if !restarted || started.elapsed() >= RESTART_WAIT {
                    settled.older = found;
                    return settled;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

impl App {
    /// `jig update [--check]`.
    pub(crate) fn update(&self, check: bool) -> u8 {
        // Of the user, not of the folder the command happens to run in.
        let Some(home) = default_home(self.cli.home.as_deref()) else {
            let word = msg!(es: "Falta JIG_HOME", en: "No JIG_HOME").get();
            let why = msg!(es: "no se pudo determinar; define JIG_HOME", en: "could not work it out; set JIG_HOME").get();
            err(&style::head(style::bad(word), why));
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
                err(&style::head(
                    not_updated(),
                    &tr!(
                        es: "la actualización no está configurada: pon update_url = https://... en {} o JIG_UPDATE_URL (jig no trae ninguna dirección)", en: "updates are not configured: set update_url = https://... in {} or JIG_UPDATE_URL (jig ships with no address)",
                        term::line(&home.join("config").to_string_lossy())
                    ),
                ));
            }
            return EXIT_USAGE;
        }
        // Once: after the update the running binary has been moved aside.
        let done = std::env::current_exe()
            .and_then(jig_fs::canonicalize)
            .map_err(
                |e| tr!(es: "no se sabe dónde está jig: {e}", en: "cannot tell where jig is: {e}"),
            )
            .and_then(|jig| {
                let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
                let (outcome, published) = update(&from, &jig, &own, &platform, check, &fetch)?;
                Ok((jig, outcome, published))
            });
        let (jig, outcome, published) = match done {
            Ok(done) => done,
            Err(message) => {
                if self.cli.json {
                    out(&format!(
                        "{}\n",
                        json!({"status": "error", "current": current, "message": message})
                    ));
                } else {
                    err(&style::head(not_updated(), &term::line(&message)));
                }
                return EXIT_OTHER;
            }
        };
        let (status, replaced) = match &outcome {
            Outcome::Current => ("current", Vec::new()),
            Outcome::Available => ("available", Vec::new()),
            Outcome::Installed(files) => ("installed", files.clone()),
        };
        // Also when already up to date: a `jigd` that survived an earlier update is restarted now.
        // Of the user's home, not of the clone the command happens to run in: that is the one a
        // service serves.
        let jigd = jig.with_file_name(format!("jigd{}", std::env::consts::EXE_SUFFIX));
        let wanted = match &outcome {
            Outcome::Current => own.built_from,
            Outcome::Available => None,
            Outcome::Installed(_) => published.built_from,
        };
        let new_jigd = replaced.contains(&jigd);
        let settled = wanted
            .filter(|_| jigd.is_file())
            .map(|want| (want, settle_jigd(&home, &jig, &jigd, want, new_jigd)));
        if self.cli.json {
            let restart = settled.as_ref().and_then(|(_, s)| s.service.as_ref());
            let restart = restart.map(|r| match r {
                Ok(label) => json!({"restarted": label}),
                Err(message) => json!({"error": message}),
            });
            let running = settled.as_ref().and_then(|(_, s)| {
                (s.current.map(|n| json!({"built_from": n, "current": true})))
                    .or_else(|| s.older.map(|(n, pid)| json!({"built_from": n, "current": false, "restart": service::restart_hint(&home, pid)})))
            });
            out(&format!(
                "{}\n",
                json!({"status": status, "current": current, "published": {"version": published.version, "built_from": published.built_from}, "replaced": replaced, "service": restart, "jigd": running})
            ));
        } else {
            let available = outcome == Outcome::Available;
            let mut text = match outcome {
                Outcome::Current => style::head(
                    style::good(msg!(es: "Al día", en: "Up to date").get()),
                    &tr!(
                        es: "tienes {}; lo publicado es {}", en: "you have {}; the release is {}",
                        own.shown(),
                        published.shown()
                    ),
                ),
                Outcome::Available => style::head(
                    style::good(msg!(es: "Hay versión nueva", en: "New version").get()),
                    &tr!(es: "{} (tienes {})", en: "{} (you have {})", published.shown(), own.shown()),
                ),
                Outcome::Installed(_) => style::head(
                    style::good(msg!(es: "Instalado", en: "Installed").get()),
                    &tr!(es: "{} (tenías {})", en: "{} (you had {})", published.shown(), own.shown()),
                ) + &style::plain(
                    msg!(es: "lo anterior quedó al lado, con .old", en: "the previous one is next to it, with .old").get(),
                ),
            };
            // Nothing to say of a `jigd` nobody had to touch.
            if let Some((want, s)) = &settled
                && (new_jigd || s.service.is_some() || s.older.is_some())
            {
                text.push_str(&s.text(&home, *want));
            }
            if available {
                text.push_str(&style::next("jig update"));
            }
            out(&text);
        }
        u8::from(settled.is_some_and(|(_, s)| s.failed())) * EXIT_OTHER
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
    fn a_jigd_that_stayed_old_fails_and_says_how_to_restart_it() {
        let home = tempfile::tempdir().unwrap();
        let settled = Settled {
            service: Some(Ok("dev.jig.jigd".into())),
            older: Some((313, 4242)),
            current: None,
        };
        assert!(settled.failed());
        let said = settled.text(home.path(), 314);
        assert!(said.contains("@313") && said.contains("@314"), "{said}");
        let how = if cfg!(windows) {
            "taskkill /PID 4242 /F"
        } else {
            "kill 4242"
        };
        assert!(said.contains(how), "{said}");
    }

    #[test]
    fn without_a_jigd_running_there_is_nothing_to_restart() {
        let home = tempfile::tempdir().unwrap();
        let jig = home.path().join("jig");
        let settled = settle_jigd(home.path(), &jig, &jig.with_file_name("jigd"), 314, false);
        assert!(!settled.failed() && settled.service.is_none() && settled.current.is_none());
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
