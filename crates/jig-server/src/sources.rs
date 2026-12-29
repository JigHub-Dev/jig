//! What `import` and `git_import` may read from. A `restricted` caller (a token without `admin` on the
//! new project) reads only from `[intake] import_roots` and from `https`. A request from the network,
//! whatever its scope, reaches only public addresses (unless `[net] import_allow_private`). A Git source is
//! always copied first into a bare repository of jig's own, with a `git` that runs no hook, reads neither
//! the source's configuration nor the machine's, speaks only `https` and `file`, and has a time and a size
//! limit; the history is then read from that copy.

// lang:file
use jig_fs::os::CommandExt;
use jig_fs::os::{OsStrExt, OsStringExt};
use jig_types::tr;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError};
use serde_json::json;

use crate::usage::Intake;
use crate::util::Result;
use jig_git::{ObjectFormat, git, git_err, init_args};

fn refused(reason: &str, message: impl Into<String>) -> JigError {
    JigError::new(ErrorCode::Forbidden, message).with_details(json!({"reason": reason}))
}

/// Where a `git_import` reads from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GitSource {
    Https {
        url: String,
        /// The address was checked: `git` goes straight to it, through no proxy.
        restricted: bool,
        /// `http.curloptResolve` entry holding the checked addresses of a host given by name.
        pin: Option<String>,
    },
    Dir(PathBuf),
}

/// The first `git` that understands `http.curloptResolve`.
const PIN_SINCE: (u32, u32) = (2, 37);

/// `dir` resolved; a restricted caller needs it inside one of the import roots.
pub(crate) fn source_dir(intake: &Intake, dir: &Path, restricted: bool) -> Result<PathBuf> {
    let outside = || {
        refused(
            "import_root",
            tr!(es: "esa carpeta no está dentro de [intake] import_roots de jigd.toml: sin admin solo se importa de ahí (o de una dirección https con git_import)", en: "that folder is not inside [intake] import_roots in jigd.toml: without admin, imports only come from there (or from an https address with git_import)"),
        )
    };
    // A restricted caller learns nothing about paths outside the roots, not even whether they exist.
    let resolved = match jig_fs::canonicalize(dir) {
        Ok(resolved) => resolved,
        Err(_) if restricted => return Err(outside()),
        Err(e) => return Err(e.into()),
    };
    let inside = || {
        intake
            .import_roots
            .iter()
            .filter_map(|root| jig_fs::canonicalize(root).ok())
            .any(|root| resolved.starts_with(root))
    };
    if restricted && !inside() {
        return Err(outside());
    }
    Ok(resolved)
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        // Reserved (240/4).
        || a >= 240
        // Carrier-grade NAT (100.64/10).
        || (a == 100 && (64..128).contains(&b))
        // Benchmarking (198.18/15).
        || (a == 198 && (18..20).contains(&b))
        // Protocol assignments (192.0.0/24).
        || matches!(ip.octets(), [192, 0, 0, _]))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return public_v4(v4);
    }
    let s = ip.segments();
    // NAT64 (64:ff9b::/96): what counts is the IPv4 address behind it.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [.., a, b, c, d] = ip.octets();
        return public_v4(Ipv4Addr::new(a, b, c, d));
    }
    // Only global unicast (2000::/3), without the ranges that carry another address inside (6to4,
    // Teredo) or are for documentation.
    s[0] & 0xe000 == 0x2000 && s[0] != 0x2002 && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

/// An `https` address without credentials; with `public_only` it may not lead to the server's own network.
fn https_source(url: &str, public_only: bool) -> Result<GitSource> {
    let rest = url.strip_prefix("https://").unwrap_or_default();
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || url.chars().any(char::is_whitespace) {
        return Err(JigError::invalid(
            tr!(es: "la dirección es https://servidor/ruta, sin usuario ni contraseña", en: "the address is https://server/path, with no user or password"),
        ));
    }
    let mut pin = None;
    if public_only {
        let (host, port, literal) = host_and_port(authority)?;
        let addresses: Vec<IpAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|_| {
                JigError::invalid(
                    tr!(es: "no se pudo resolver {host}", en: "could not resolve {host}"),
                )
            })?
            .map(|a| a.ip())
            .collect();
        if addresses.is_empty() {
            return Err(JigError::invalid(
                tr!(es: "no se pudo resolver {host}", en: "could not resolve {host}"),
            ));
        }
        if addresses.iter().any(|&ip| !public_ip(ip)) {
            return Err(refused(
                "import_address",
                tr!(es: "esa dirección no es pública: por la red solo se importa de direcciones públicas ([net] import_allow_private de jigd.toml)", en: "that address is not public: over the network imports only come from public addresses ([net] import_allow_private in jigd.toml)"),
            ));
        }
        // A literal address is not resolved again; a name would be.
        if !literal {
            pin = Some(pin_entry(host, port, &addresses));
        }
    }
    Ok(GitSource::Https {
        url: url.to_string(),
        restricted: public_only,
        pin,
    })
}

/// Host, port and whether the host is a literal address. Only the plain spellings: one that `curl`
/// could read differently from this check (escapes, backslashes, odd numbers) is refused.
fn host_and_port(authority: &str) -> Result<(&str, u16, bool)> {
    let bad = || {
        JigError::invalid(
            tr!(es: "el servidor es un nombre o una IP, con :puerto opcional", en: "the server is a name or an IP, with an optional :port"),
        )
    };
    let (host, port, literal) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once(']').ok_or_else(bad)?;
        host.parse::<Ipv6Addr>().map_err(|_| bad())?;
        let port = match port {
            "" => None,
            p => Some(p.strip_prefix(':').ok_or_else(bad)?),
        };
        (host, port, true)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
        if host.is_empty() || host.ends_with('.') || !host.chars().all(plain) {
            return Err(bad());
        }
        let literal = host.parse::<Ipv4Addr>().is_ok();
        let last = host.rsplit('.').next().unwrap_or_default();
        let numeric = last.bytes().all(|b| b.is_ascii_digit())
            || last.starts_with("0x")
            || last.starts_with("0X");
        if numeric && !literal {
            return Err(bad());
        }
        (host, port, literal)
    };
    let port = match port {
        None => 443,
        Some(p) => p.parse().map_err(|_| bad())?,
    };
    Ok((host, port, literal))
}

/// `host:port:address[,address]`, as `CURLOPT_RESOLVE` takes it.
fn pin_entry(host: &str, port: u16, addresses: &[IpAddr]) -> String {
    let mut list: Vec<String> = Vec::new();
    for ip in addresses {
        let text = match ip {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        if !list.contains(&text) {
            list.push(text);
        }
    }
    format!("{host}:{port}:{}", list.join(","))
}

/// Refuses to copy by name with a `git` that would ignore the pinned address and resolve again.
fn require_pinning_git() -> Result<()> {
    let out = git(None).arg("version").output().map_err(|e| {
        git_err(
            "version",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut numbers = text
        .split_whitespace()
        .nth(2)
        .unwrap_or_default()
        .split('.')
        .map(|n| n.parse::<u32>().unwrap_or(0));
    let version = (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0));
    if version < PIN_SINCE {
        return Err(refused(
            "import_address",
            tr!(es: "el git de este servidor es anterior a 2.37 y no puede fijar la dirección comprobada: así no se importa por nombre", en: "the git on this server is older than 2.37 and cannot pin the checked address: it does not import by name this way"),
        ));
    }
    Ok(())
}

/// Reads the `repo` argument of `git_import`. `restricted` bounds the folders, `public_only` the addresses.
pub(crate) fn git_source(
    intake: &Intake,
    repo: &str,
    restricted: bool,
    public_only: bool,
) -> Result<GitSource> {
    if repo.starts_with("https://") {
        return https_source(repo, public_only);
    }
    if !repo.starts_with('/') {
        return Err(JigError::invalid(
            tr!(es: "el repositorio es una ruta absoluta o una dirección https", en: "the repository is an absolute path or an https address"),
        ));
    }
    let dir = source_dir(intake, Path::new(repo), restricted)?;
    let dot_git = dir.join(".git");
    if !dot_git.exists() && !dir.join("HEAD").is_file() {
        return Err(
            JigError::not_found(tr!(es: "{} no es un repositorio de git", en: "{} is not a git repository", dir.display()))
                .server_path(&dir),
        );
    }
    if restricted {
        // Neither a `.git` that points elsewhere nor borrowed objects: they would leave the roots.
        let real = std::fs::symlink_metadata(&dot_git).map_or(true, |m| m.is_dir());
        let objects = if dot_git.exists() {
            dot_git.join("objects")
        } else {
            dir.join("objects")
        };
        if !real || objects.join("info").join("alternates").exists() {
            return Err(refused(
                "import_root",
                tr!(es: "ese repositorio toma datos de fuera de su carpeta: clónalo entero antes de importarlo", en: "that repository takes data from outside its folder: clone it whole before importing it"),
            ));
        }
    }
    Ok(GitSource::Dir(dir))
}

fn borrowed(what: &str) -> JigError {
    refused(
        "import_repository",
        tr!(es: "ese repositorio no se lee por red: {what}", en: "that repository is not read over the network: {what}"),
    )
}

/// The folder a request from the network may read, whatever its scope: inside `[intake] import_roots`
/// (with none, nothing; a server that only hosts has none but for its administrator) and not named through a link.
pub(crate) fn outside_dir(intake: &Intake, dir: &Path) -> Result<PathBuf> {
    let resolved = source_dir(intake, dir, true)?;
    // Without a trailing slash, which would follow the link.
    let named: PathBuf = dir.components().collect();
    if std::fs::symlink_metadata(named).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(refused(
            "import_root",
            tr!(es: "esa carpeta es un enlace simbólico", en: "that folder is a symbolic link"),
        ));
    }
    Ok(resolved)
}

/// Checks a folder to be imported for a request from the network: no link leads out of it and no file
/// is bigger than `max_file` (the total is the ceiling of the store).
pub(crate) fn check_outside_tree(dir: &Path, max_file: u64) -> Result<()> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(at) = pending.pop() {
        for entry in std::fs::read_dir(&at)? {
            let entry = entry?;
            // Never scanned.
            if entry.file_name() == ".git" || entry.file_name() == ".jig" {
                continue;
            }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                if !jig_fs::canonicalize(&path).is_ok_and(|to| to.starts_with(dir)) {
                    return Err(refused(
                        "import_root",
                        tr!(es: "{} es un enlace que sale de la carpeta (o que no lleva a nada)", en: "{} is a link that leaves the folder (or leads nowhere)", path.display()),
                    )
                    .server_path(&path));
                }
            } else if meta.is_dir() {
                pending.push(path);
            } else if meta.len() > max_file {
                return Err(JigError::new(
                    ErrorCode::QuotaExceeded,
                    tr!(es: "{} ocupa {} bytes y la importación admite {max_file}", en: "{} is {} bytes and the import takes {max_file}", path.display(),
                        meta.len()),
                )
                .server_path(&path));
            }
        }
    }
    Ok(())
}

/// The configuration keys a repository somebody else wrote may hold: what `clone` and `init` write,
/// and nothing that names a program, another file or another directory.
fn harmless_key(key: &str) -> bool {
    let (Some((section, _)), Some((_, var))) = (key.split_once('.'), key.rsplit_once('.')) else {
        return false;
    };
    match section {
        "core" => matches!(
            var,
            "repositoryformatversion"
                | "filemode"
                | "bare"
                | "logallrefupdates"
                | "ignorecase"
                | "precomposeunicode"
                | "sharedrepository"
                | "symlinks"
        ),
        "remote" => matches!(
            var,
            "url" | "fetch" | "mirror" | "tagopt" | "push" | "pushurl"
        ),
        "branch" => matches!(var, "remote" | "merge" | "rebase"),
        "user" => matches!(var, "name" | "email"),
        _ => false,
    }
}

/// The two keys `init` writes for a repository with SHA-256 names or `reftable` references, and only
/// with the values that say that: neither names a program, a file or a directory.
fn harmless_format(key: &str, value: &[u8]) -> bool {
    match key {
        "extensions.objectformat" => matches!(value, b"sha1" | b"sha256"),
        "extensions.refstorage" => matches!(value, b"files" | b"reftable"),
        _ => false,
    }
}

/// Reads the configuration of the repository as a plain file (no includes) and refuses any key that is
/// not [`harmless_key`] nor [`harmless_format`]. Answers the object format it names.
fn check_config(git_dir: &Path) -> Result<ObjectFormat> {
    let mut format = ObjectFormat::Sha1;
    let file = git_dir.join("config");
    if !file.exists() {
        return Ok(format);
    }
    let out = git(None)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["config", "--no-includes", "-z", "--list", "--file"])
        .arg(&file)
        .output()
        .map_err(|e| {
            git_err(
                "config",
                &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
            )
        })?;
    if !out.status.success() {
        return Err(borrowed(
            &tr!(es: "su configuración no se puede leer", en: "its configuration cannot be read"),
        ));
    }
    for item in out.stdout.split(|b| *b == 0).filter(|i| !i.is_empty()) {
        let mut parts = item.splitn(2, |b| *b == b'\n');
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        let key = String::from_utf8_lossy(key);
        if !harmless_key(&key) && !harmless_format(&key, value) {
            return Err(borrowed(
                &tr!(es: "su configuración tiene {key}", en: "its configuration has {key}"),
            ));
        }
        if key == "extensions.objectformat" && value == b"sha256" {
            format = ObjectFormat::Sha256;
        }
    }
    Ok(format)
}

/// The git directory of a repository somebody else wrote, checked before anything reads it for a
/// request from the network: inside the import roots, self-contained (no link, no `commondir`, no
/// borrowed objects), with no hook and no configuration beyond the harmless.
pub(crate) fn foreign_git_dir(intake: &Intake, repo: &str) -> Result<PathBuf> {
    Ok(checked_git_dir(intake, repo)?.0)
}

/// [`foreign_git_dir`], with the object format of the repository.
fn checked_git_dir(intake: &Intake, repo: &str) -> Result<(PathBuf, ObjectFormat)> {
    if !repo.starts_with('/') {
        return Err(JigError::invalid(
            tr!(es: "el repositorio es una ruta absoluta", en: "the repository is an absolute path"),
        ));
    }
    let dir = outside_dir(intake, Path::new(repo))?;
    let dot_git = dir.join(".git");
    let git_dir = match std::fs::symlink_metadata(&dot_git) {
        Ok(m) if m.is_dir() => dot_git,
        Ok(_) => {
            return Err(borrowed(
                &tr!(es: ".git no es una carpeta", en: ".git is not a folder"),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => dir,
        Err(e) => return Err(e.into()),
    };
    // A last component `*` would make `safe.directory` a prefix.
    if git_dir.ends_with("*") {
        return Err(borrowed(
            &tr!(es: "su ruta acaba en *", en: "its path ends in *"),
        ));
    }
    let mut pending = vec![git_dir.clone()];
    while let Some(at) = pending.pop() {
        for entry in std::fs::read_dir(&at)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if !kind.is_file() {
                return Err(borrowed(
                    &tr!(es: "tiene enlaces simbólicos o archivos especiales", en: "it has symbolic links or special files"),
                ));
            }
        }
    }
    if !git_dir.join("HEAD").is_file() {
        return Err(JigError::not_found(tr!(es: "{} no es un repositorio de git", en: "{} is not a git repository", git_dir.display()))
        .server_path(&git_dir));
    }
    for name in [
        "commondir",
        "config.worktree",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        if std::fs::symlink_metadata(git_dir.join(name)).is_ok() {
            return Err(borrowed(&tr!(es: "tiene {name}", en: "it has {name}")));
        }
    }
    if let Ok(hooks) = std::fs::read_dir(git_dir.join("hooks")) {
        for hook in hooks {
            if !hook?.file_name().as_bytes().ends_with(b".sample") {
                return Err(borrowed(&tr!(es: "tiene hooks", en: "it has hooks")));
            }
        }
    }
    let format = check_config(&git_dir)?;
    Ok((git_dir, format))
}

/// A bare repository of jig's own that borrows the objects of a foreign one: `git` runs here, so the
/// foreign configuration, hooks and references are never read.
pub(crate) struct OutsideRepo {
    shim: tempfile::TempDir,
    /// The only global configuration: `safe.directory` for the foreign repository, never `*`.
    trust: tempfile::NamedTempFile,
}

impl OutsideRepo {
    pub(crate) fn path(&self) -> &Path {
        self.shim.path()
    }

    /// `git` in `dir` with no configuration of the machine and no hooks.
    pub(crate) fn git(&self, dir: Option<&Path>) -> std::process::Command {
        let mut cmd = git(dir);
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.trust.path())
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ]);
        cmd
    }
}

/// [`foreign_git_dir`], then an [`OutsideRepo`] over its objects. The foreign one is only read.
pub(crate) fn borrow_objects(intake: &Intake, repo: &str) -> Result<OutsideRepo> {
    let (git_dir, format) = checked_git_dir(intake, repo)?;
    let outside = OutsideRepo {
        trust: trust_file(&git_dir)?,
        shim: tempfile::tempdir()
            .map_err(|e| JigError::from(e).server_path(std::env::temp_dir()))?,
    };
    let mut init = outside.git(None);
    // Of the same format: objects are only borrowed between repositories that name them alike.
    init_args(&mut init, format, true);
    let out = init
        .arg("--template=")
        .arg(outside.path())
        .output()
        .map_err(|e| {
            git_err(
                "init",
                &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
            )
        })?;
    if !out.status.success() {
        return Err(git_err("init", &String::from_utf8_lossy(&out.stderr))
            .server_path(outside.path())
            .server_path(&git_dir));
    }
    let info = outside.path().join("objects").join("info");
    std::fs::create_dir_all(&info)?;
    let mut line = git_dir.join("objects").into_os_string().into_vec();
    line.push(b'\n');
    std::fs::write(info.join("alternates"), line)?;
    Ok(outside)
}

/// The bytes under `dir`, without following links.
fn size_of(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => size_of(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// The whole global configuration of the `git` that copies the local source `dir`.
///
/// The source may belong to another user (the web app's clone, read by jigd through a shared group), and git
/// refuses such a repository as "dubious ownership" unless it is trusted. A `-c safe.directory=` is not
/// enough: git 2.43 drops it from the environment of the source's `upload-pack`. So this one directory is
/// trusted, never `*`, by both names `upload-pack` may check: the repository's and that of its `.git`.
fn trust_config(dir: &Path) -> Result<Vec<u8>> {
    let mut text = b"[safe]\n".to_vec();
    for path in [dir.to_path_buf(), dir.join(".git")] {
        text.extend_from_slice(b"\tdirectory = \"");
        for &byte in path.as_os_str().as_bytes() {
            match byte {
                b'\n' | 0 => {
                    return Err(JigError::invalid(
                        tr!(es: "la ruta del repositorio no puede tener saltos de línea ni caracteres nulos", en: "the repository path cannot contain line breaks or null characters"),
                    ));
                }
                b'\\' | b'"' => text.extend_from_slice(&[b'\\', byte]),
                _ => text.push(byte),
            }
        }
        text.extend_from_slice(b"\"\n");
    }
    // The limits of git's memory and threads, which only reach that `upload-pack` from here.
    text.extend_from_slice(jig_git::limits_config().as_bytes());
    Ok(text)
}

/// [`trust_config`] in a file only this user reads, removed on drop.
fn trust_file(dir: &Path) -> Result<tempfile::NamedTempFile> {
    let text = trust_config(dir)?;
    let mut file = tempfile::NamedTempFile::new()
        .map_err(|e| JigError::from(e).server_path(std::env::temp_dir()))?;
    file.write_all(&text)?;
    Ok(file)
}

/// Copies `source` into the new bare repository `dest`.
pub(crate) fn clone_bare(
    source: &GitSource,
    dest: &Path,
    limit: Duration,
    max_bytes: u64,
) -> Result<()> {
    if matches!(source, GitSource::Https { pin: Some(_), .. }) {
        require_pinning_git()?;
    }
    let mut cmd = git(None);
    for setting in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "protocol.allow=never",
        "protocol.https.allow=always",
        "http.followRedirects=false",
        "http.lowSpeedLimit=1000",
        "http.lowSpeedTime=60",
    ] {
        cmd.arg("-c").arg(setting);
    }
    // Only a folder is read through `file`.
    let protocol = match source {
        GitSource::Dir(_) => {
            cmd.args(["-c", "protocol.file.allow=always"]);
            "file"
        }
        GitSource::Https { .. } => "https",
    };
    if let GitSource::Https {
        restricted: true,
        pin,
        ..
    } = source
    {
        // A proxy would resolve the name itself.
        cmd.arg("-c").arg("http.proxy=");
        if let Some(pin) = pin {
            cmd.arg("-c").arg(format!("http.curloptResolve={pin}"));
        }
    }
    // Removed when the clone ends.
    let trust = match source {
        GitSource::Dir(dir) => Some(trust_file(dir)?),
        GitSource::Https { .. } => None,
    };
    let global = trust
        .as_ref()
        .map_or(Path::new("/dev/null"), |file| file.path());
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global)
        .env("GIT_ALLOW_PROTOCOL", protocol)
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .args([
            "clone",
            "--mirror",
            "--no-local",
            "--template=",
            "--quiet",
            "--",
        ]);
    match source {
        GitSource::Https { url, .. } => cmd.arg(url),
        GitSource::Dir(dir) => cmd.arg(dir),
    };
    cmd.arg(dest)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // Its own group, so that the limit also stops the helpers git starts.
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| {
        git_err(
            "clone",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
    let stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut text);
        }
        String::from_utf8_lossy(&text).into_owned()
    });
    let started = Instant::now();
    let mut measured = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let late = started.elapsed() >= limit;
        let big = measured.elapsed() >= Duration::from_millis(500) && {
            measured = Instant::now();
            size_of(dest) > max_bytes
        };
        if late || big {
            jig_fs::kill_process_group(child.id());
            let _ = child.wait();
            let _ = reader.join();
            return Err(if late {
                git_err(
                    "clone",
                    &tr!(es: "superó el límite de {} s ([intake] import_timeout_s)", en: "it went over the limit of {} s ([intake] import_timeout_s)", limit.as_secs()),
                )
            } else {
                JigError::new(
                    ErrorCode::QuotaExceeded,
                    tr!(es: "el repositorio pasa de {max_bytes} bytes, el tope de importación", en: "the repository is over {max_bytes} bytes, the import limit"),
                )
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(jig_git::on_command(git_err("clone", &text), &cmd));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(dir: &Path) -> Intake {
        Intake {
            import_roots: vec![dir.to_path_buf()],
            ..Intake::default()
        }
    }

    #[test]
    fn a_restricted_caller_reads_only_inside_the_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(root.join("in")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        jig_fs::os::symlink(&other, root.join("link")).unwrap();
        let intake = roots(&root);
        assert!(source_dir(&intake, &root.join("in"), true).is_ok());
        for out in [
            other.clone(),
            root.join("link"),
            root.join("../other"),
            root.join("no"),
        ] {
            let e = source_dir(&intake, &out, true).unwrap_err();
            assert_eq!(e.code, ErrorCode::Forbidden, "{}", out.display());
        }
        assert!(source_dir(&Intake::default(), &root.join("in"), true).is_err());
        assert!(source_dir(&Intake::default(), &other, false).is_ok());
    }

    #[test]
    fn a_git_source_is_a_path_or_a_public_https_address() {
        let none = Intake::default();
        for bad in [
            "ssh://h/r",
            "git@h:r",
            "file:///r",
            "http://h/r",
            "r",
            "https://u:p@h/r",
        ] {
            assert!(git_source(&none, bad, false, false).is_err(), "{bad}");
        }
        for own in [
            "https://127.0.0.1/r",
            "https://10.1.2.3/r",
            "https://[::1]:8443/r",
        ] {
            let e = git_source(&none, own, false, true).unwrap_err();
            assert_eq!(e.code, ErrorCode::Forbidden, "{own}");
            assert!(git_source(&none, own, false, false).is_ok(), "{own}");
        }
        assert!(git_source(&none, "https://8.8.8.8/r", true, true).is_ok());
        for odd in [
            "https://2130706433/r",
            "https://0x7f.1/r",
            "https://%31%32%37.0.0.1/r",
            "https://h.example./r",
            "https://8.8.8.8:x/r",
        ] {
            assert!(git_source(&none, odd, true, true).is_err(), "{odd}");
        }
    }

    #[test]
    fn only_public_addresses_are_public() {
        for own in [
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:10.0.0.1",
            "fc00::1",
            "fe80::1",
            "fec0::1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "2002:7f00:1::",
            "2001::1",
        ] {
            assert!(!public_ip(own.parse().unwrap()), "{own}");
        }
        for public in ["8.8.8.8", "2001:4860:4860::8888", "64:ff9b::808:808"] {
            assert!(public_ip(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn the_trust_file_names_one_directory_and_nothing_else() {
        let text = trust_config(Path::new("/r/a \"b\" \\c;#")).unwrap();
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "[safe]\n\tdirectory = \"/r/a \\\"b\\\" \\\\c;#\"\n\
             \tdirectory = \"/r/a \\\"b\\\" \\\\c;#/.git\"\n"
        );
        for bad in ["/r/a\nb", "/r/a\0b"] {
            assert!(trust_config(Path::new(bad)).is_err());
        }
    }

    #[test]
    fn the_pin_holds_every_checked_address() {
        let v4: IpAddr = "8.8.8.8".parse().unwrap();
        let v6: IpAddr = "2001:4860:4860::8888".parse().unwrap();
        assert_eq!(
            pin_entry("h.example", 443, &[v4, v6, v4]),
            "h.example:443:8.8.8.8,[2001:4860:4860::8888]"
        );
    }

    #[test]
    fn git_connects_to_the_pinned_address_without_asking_again() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent, connected) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if listener.accept().is_ok() {
                let _ = sent.send(());
            }
        });
        // `.invalid` never resolves: only the pin can take git to the listener.
        let source = GitSource::Https {
            url: format!("https://pinned.invalid:{port}/r"),
            restricted: true,
            pin: Some(pin_entry(
                "pinned.invalid",
                port,
                &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            )),
        };
        let tmp = tempfile::tempdir().unwrap();
        let copy = tmp.path().join("c.git");
        assert!(clone_bare(&source, &copy, Duration::from_secs(30), u64::MAX).is_err());
        connected.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
