//! `jig disco`: puts the jig home and the working folders on a copy-on-write volume of their own, for
//! a Linux whose disk cannot reflink (ext4). A sparse disk file formatted XFS `reflink=1` (or btrfs) is
//! mounted beside the home, and its `home/` and `work/` are bind-mounted over `~/.jig` and
//! `~/jig-work`, so no path changes. The mounts are lines of `/etc/fstab`: systemd and WSL read it.
//!
//! Order of `crear`, so that no step can lose data: format and mount the volume, copy, compare every
//! file, write the record (from here `jigd` does not open an unmounted home), write fstab, rename the
//! old folders aside (they stay until the person deletes them) and mount.

use jig_fs::os::{DirBuilderExt, MetadataExt};
use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jig_fs::{VOLUME_MARKER, Volume, beside, record_path};
use jig_types::Hash;
use serde_json::json;

use crate::ops_cmd::human_bytes;
use crate::{EXIT_OTHER, EXIT_USAGE, discover, err, out, style};
use jig_types::{lang::Text, msg, tr};

// lang:begin

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const USAGE: Text = msg!(
    es: "uso: jig disco [estado] | jig disco crear --gb N [--fs xfs|btrfs] [--reservar] [--work <carpeta>] [--plan] | jig disco ampliar --gb N | jig disco deshacer",
    en: "usage: jig disco [estado] | jig disco crear --gb N [--fs xfs|btrfs] [--reservar] [--work <folder>] [--plan] | jig disco ampliar --gb N | jig disco deshacer",
);
/// Says once that a start copied its files and what can be done about it.
const HINTED: &str = "disco.avisado";

/// What the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum DiscoCmd {
    /// `jig disco [estado]`.
    Status,
    /// `jig disco crear`.
    Create(Create),
    /// `jig disco ampliar --gb N`.
    Grow { gb: u64, plan: bool },
    /// `jig disco deshacer`.
    Undo { plan: bool },
}

/// The options of `jig disco crear`.
#[derive(Debug, PartialEq, Eq)]
pub struct Create {
    gb: u64,
    fs: Option<String>,
    reserve: bool,
    work: Option<String>,
    plan: bool,
}

/// The flags only this command uses.
#[derive(Debug, Default)]
pub struct Flags {
    gb: Option<u64>,
    fs: Option<String>,
    reserve: bool,
    plan: bool,
}

impl Flags {
    /// Consumes `flag` (and its value) when it is one of ours.
    pub fn accept(
        &mut self,
        flag: &str,
        rest: &mut std::slice::Iter<'_, String>,
    ) -> Result<bool, String> {
        match flag {
            "--gb" => {
                self.gb = Some(
                    rest.next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .filter(|n| (1..=1 << 20).contains(n))
                        .ok_or(msg!(es: "--gb necesita un número de GiB (1 o más)", en: "--gb needs a number of GiB (1 or more)").get())?,
                );
            }
            "--fs" => {
                let fs = rest.next().map(String::as_str).unwrap_or_default();
                if !["xfs", "btrfs"].contains(&fs) {
                    return Err(
                        msg!(es: "--fs admite xfs o btrfs", en: "--fs takes xfs or btrfs")
                            .get()
                            .into(),
                    );
                }
                self.fs = Some(fs.to_string());
            }
            "--reservar" => self.reserve = true,
            "--plan" => self.plan = true,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Parses `jig disco ...`; `work` is the `--work` of the line.
pub fn parse(rest: &[String], flags: Flags, work: Option<String>) -> Result<DiscoCmd, String> {
    let verb: Vec<&str> = rest.iter().map(String::as_str).collect();
    match verb.as_slice() {
        [] | ["estado"] => Ok(DiscoCmd::Status),
        ["crear"] => Ok(DiscoCmd::Create(Create {
            gb: flags.gb.ok_or(
                msg!(es: "jig disco crear necesita --gb N", en: "jig disco crear needs --gb N")
                    .get(),
            )?,
            fs: flags.fs,
            reserve: flags.reserve,
            work,
            plan: flags.plan,
        })),
        ["ampliar"] => Ok(DiscoCmd::Grow {
            gb: flags.gb.ok_or(
                msg!(es: "jig disco ampliar necesita --gb N", en: "jig disco ampliar needs --gb N")
                    .get(),
            )?,
            plan: flags.plan,
        }),
        ["deshacer"] => Ok(DiscoCmd::Undo { plan: flags.plan }),
        _ => Err(USAGE.get().into()),
    }
}

/// The one-time note of a `jig start` that had to copy its files, on a Linux that could have a volume.
pub fn hint(home: &Path, clone_mode: Option<&str>, linux: bool) -> Option<&'static str> {
    if !linux || clone_mode != Some("copy") || !matches!(Volume::of(home), Ok(None)) {
        return None;
    }
    // Only whoever creates the file says it, so it is said once.
    File::create_new(home.join(HINTED)).ok()?;
    Some(
        msg!(es: "  sugerencia (solo esta vez): con `jig disco crear --gb N` cada carpeta sale al instante y casi no ocupa (`jig disco` lo explica)\n", en: "  tip (only this once): with `jig disco crear --gb N` each folder appears instantly and takes almost no space (`jig disco` explains it)\n").get(),
    )
}

// ------------------------------------------------------------------------------------------------
// fstab.
// ------------------------------------------------------------------------------------------------

/// A path as a field of `/etc/fstab`.
fn fstab_field(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
}

fn begin(id: &str) -> String {
    format!("# jig-disco {id}")
}

fn end(id: &str) -> String {
    format!("# fin jig-disco {id}")
}

/// The block of a volume: the disk file first, then the two binds (WSL mounts in file order).
/// A reserved disk keeps its blocks: `nodiscard`, said outright because btrfs discards by default.
fn fstab_block(v: &Volume, reserve: bool) -> String {
    let options = if reserve {
        "loop,nodiscard,nofail"
    } else {
        "loop,discard,nofail"
    };
    format!(
        "{}\n{} {} {} {options} 0 0\n{} {} none bind,nofail 0 0\n{} {} none bind,nofail 0 0\n{}\n",
        begin(&v.id),
        fstab_field(&v.image),
        fstab_field(&v.mountpoint),
        v.fs,
        fstab_field(&v.mountpoint.join("home")),
        fstab_field(&v.home),
        fstab_field(&v.mountpoint.join("work")),
        fstab_field(&v.work),
        end(&v.id),
    )
}

fn fstab_with(text: &str, block: &str) -> String {
    let gap = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{text}{gap}{block}")
}

/// `text` without the block of `id`; unchanged when the block is not whole.
fn fstab_without(text: &str, id: &str) -> String {
    let (first, last) = (begin(id), end(id));
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let at = |mark: &str| lines.iter().position(|l| l.trim_end() == mark);
    match (at(&first), at(&last)) {
        (Some(a), Some(b)) if a <= b => lines[..a].concat() + &lines[b + 1..].concat(),
        _ => text.to_string(),
    }
}

// ------------------------------------------------------------------------------------------------
// Trees.
// ------------------------------------------------------------------------------------------------

/// What a tree holds.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tally {
    files: u64,
    /// Bytes on disk, a hard-linked file once.
    bytes: u64,
}

fn entries(dir: &Path) -> Result<Vec<std::ffi::OsString>, String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| at(dir, &e))? {
        names.push(entry.map_err(|e| at(dir, &e))?.file_name());
    }
    names.sort();
    Ok(names)
}

fn at(path: &Path, e: &std::io::Error) -> String {
    format!("{}: {e}", path.display())
}

fn measure(path: &Path, seen: &mut HashSet<(u64, u64)>, tally: &mut Tally) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| at(path, &e))?;
    if meta.is_dir() {
        tally.bytes += meta.blocks() * 512;
        for name in entries(path)? {
            measure(&path.join(name), seen, tally)?;
        }
    } else {
        tally.files += 1;
        if meta.nlink() == 1 || seen.insert((meta.dev(), meta.ino())) {
            tally.bytes += meta.blocks() * 512;
        }
    }
    Ok(())
}

/// Fails at the first difference between two trees: names, kind, permissions, link targets and the
/// hash of every file. Returns how many files were compared.
fn compare(a: &Path, b: &Path) -> Result<u64, String> {
    let ma = fs::symlink_metadata(a).map_err(|e| at(a, &e))?;
    let mb = fs::symlink_metadata(b).map_err(|e| at(b, &e))?;
    let differ = |what: &str| {
        Err(
            tr!(es: "la copia no es igual ({what}): {}", en: "the copy is not the same ({what}): {}", a.display()),
        )
    };
    if ma.file_type() != mb.file_type() {
        return differ(msg!(es: "tipo", en: "type").get());
    }
    if ma.is_symlink() {
        let (la, lb) = (fs::read_link(a), fs::read_link(b));
        return match (la, lb) {
            (Ok(la), Ok(lb)) if la == lb => Ok(1),
            _ => differ(msg!(es: "enlace", en: "link").get()),
        };
    }
    if jig_fs::os::mode_of(&ma) != jig_fs::os::mode_of(&mb) {
        return differ(msg!(es: "permisos", en: "permissions").get());
    }
    if ma.is_dir() {
        let names = entries(a)?;
        if names != entries(b)? {
            return differ(msg!(es: "contenido de la carpeta", en: "folder contents").get());
        }
        let mut files = 0;
        for name in names {
            files += compare(&a.join(&name), &b.join(&name))?;
        }
        Ok(files)
    } else if ma.is_file() {
        let hash = |p: &Path| {
            File::open(p)
                .and_then(Hash::of_reader)
                .map_err(|e| at(p, &e))
        };
        if ma.len() != mb.len() || hash(a)? != hash(b)? {
            return differ(msg!(es: "bytes", en: "bytes").get());
        }
        Ok(1)
    } else {
        Ok(1)
    }
}

/// Copies what is in `from` into the existing folder `to`, keeping modes, times, links and holes.
fn copy_tree(from: &Path, to: &Path) -> Result<u64, String> {
    let mut source = from.as_os_str().to_os_string();
    source.push("/.");
    run(Command::new("cp")
        .args(["-a", "--sparse=always", "--"])
        .arg(source)
        .arg(to))?;
    compare(from, to)
}

// ------------------------------------------------------------------------------------------------
// The machine.
// ------------------------------------------------------------------------------------------------

fn run(command: &mut Command) -> Result<(), String> {
    let shown = format!("{command:?}");
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(tr!(es: "falló ({status}): {shown}", en: "failed ({status}): {shown}")),
        Err(e) => {
            Err(tr!(es: "no se pudo ejecutar {shown}: {e}", en: "could not run {shown}: {e}"))
        }
    }
}

fn output(command: &mut Command) -> Option<String> {
    let done = command.stderr(Stdio::null()).output().ok()?;
    done.status
        .success()
        .then(|| String::from_utf8_lossy(&done.stdout).trim().to_string())
}

/// A field of `/proc/self/status`.
fn proc_field(name: &str) -> Option<String> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .map(|v| v.trim().to_string())
}

fn first_of(field: Option<String>) -> Option<u32> {
    field?.split_whitespace().next()?.parse().ok()
}

fn is_root() -> bool {
    first_of(proc_field("Uid")) == Some(0)
}

/// `sudo <args>`, or the command itself when already root.
fn root(args: &[&std::ffi::OsStr], quiet: bool) -> Result<(), String> {
    let mut command = if is_root() {
        let mut c = Command::new(args[0]);
        c.args(&args[1..]);
        c
    } else {
        let mut c = Command::new("sudo");
        c.args(args);
        c
    };
    if quiet {
        command.stdout(Stdio::null());
    }
    run(&mut command)
}

fn root_on(args: &[&str], paths: &[&Path]) -> Result<(), String> {
    let all: Vec<&std::ffi::OsStr> = args
        .iter()
        .map(|a| std::ffi::OsStr::new(*a))
        .chain(paths.iter().map(|p| p.as_os_str()))
        .collect();
    root(&all, args.first() == Some(&"xfs_growfs"))
}

/// A program on the `PATH` or where the system tools live (a user's `PATH` often lacks `sbin`).
fn tool(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin", "/usr/bin"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// Whether root here may mount a disk file: a container needs `CAP_SYS_ADMIN` and a loop device.
fn may_mount() -> Result<(), String> {
    let admin = proc_field("CapBnd")
        .and_then(|h| u64::from_str_radix(&h, 16).ok())
        .is_some_and(|caps| caps & (1 << 21) != 0);
    if admin && Path::new("/dev/loop-control").exists() {
        return Ok(());
    }
    Err(msg!(es: "este entorno no permite montar discos (es un contenedor sin privilegios o no tiene /dev/loop-control). Crea el volumen en la máquina anfitriona y monta ahí el hogar de jig, o trabaja con copia normal. No se cambió nada.", en: "this environment does not allow mounting disks (it is an unprivileged container or has no /dev/loop-control). Create the volume on the host machine and mount the jig home there, or work with plain copies. Nothing changed.").get().into())
}

/// Bytes free for this user on the filesystem of `path`.
fn free_at(path: &Path) -> Option<u64> {
    let table = output(Command::new("df").arg("-Pk").arg(path))?;
    let line = table.lines().last()?;
    line.split_whitespace()
        .rev()
        .nth(2)?
        .parse::<u64>()
        .ok()
        .map(|k| k * 1024)
}

/// Whether the disk of `dir` shares blocks between a file and its clone.
fn reflinks(dir: &Path) -> bool {
    let (a, b) = (
        dir.join(format!(".jig-prueba-{}", std::process::id())),
        dir.join(format!(".jig-prueba-{}-copia", std::process::id())),
    );
    let ok = fs::write(&a, b"jig").is_ok() && jig_fs::clone_file(&a, &b).is_ok();
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    ok
}

/// The processes that stand in one of `dirs`: their folder would be left behind by the switch.
fn standing_in(dirs: &[&Path]) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        // `self` and `thread-self` would name this process again.
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let Ok(cwd) = fs::read_link(entry.path().join("cwd")) else {
            continue;
        };
        if dirs.iter().any(|d| cwd.starts_with(d)) {
            let name = fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            found.push(tr!(es: "{} {} en {}", en: "{} {} in {}",
                entry.file_name().to_string_lossy(),
                name.trim(),
                cwd.display()
            ));
        }
    }
    found
}

/// `jigd` stopped for the length of a change: its lock is held, and the service is started again at
/// the end if this stopped it.
struct Stopped {
    restart: bool,
    _lock: Option<File>,
}

fn systemctl_user(verb: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", verb, "jigd"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Stopped {
    fn take(home: &Path) -> Result<Stopped, String> {
        let path = home.join("jigd.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| at(&path, &e))?;
        let mut restart = false;
        for attempt in 0..50 {
            if jig_fs::try_lock_exclusive(&lock).map_err(|e| at(&path, &e))? {
                let _ = fs::remove_file(home.join("jigd.sock"));
                return Ok(Stopped {
                    restart,
                    _lock: Some(lock),
                });
            }
            // Only when this home is in use: the service may be serving another one.
            if attempt == 0 {
                restart = systemctl_user("is-active") && systemctl_user("stop");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if restart {
            systemctl_user("start");
        }
        Err(
            tr!(es: "hay un jigd usando {}: páralo (`jig service uninstall`, `sudo systemctl stop jigd` o `pkill -x jigd`) y repite. No se cambió nada.", en: "a jigd is using {}: stop it (`jig service uninstall`, `sudo systemctl stop jigd` or `pkill -x jigd`) and retry. Nothing changed.",
                home.display()
            ),
        )
    }

    /// Closes the lock file, which lives in the home and would keep it from being unmounted.
    fn release_lock(&mut self) {
        self._lock = None;
    }

    fn resume(self) {
        let restart = self.restart;
        drop(self);
        if restart {
            systemctl_user("start");
        }
    }
}

/// Writes `text` as `/etc/fstab`, keeping the previous one in `/etc/fstab.jig-antes`.
fn write_fstab(text: &str, scratch: &Path) -> Result<(), String> {
    fs::write(scratch, text).map_err(|e| at(scratch, &e))?;
    let fstab = Path::new("/etc/fstab");
    let done = root_on(&["cp", "--"], &[fstab, Path::new("/etc/fstab.jig-antes")])
        .and_then(|()| root_on(&["cp", "--"], &[scratch, fstab]));
    let _ = fs::remove_file(scratch);
    done?;
    if Path::new("/run/systemd/system").is_dir() {
        root_on(&["systemctl", "daemon-reload"], &[])?;
    }
    Ok(())
}

fn read_fstab() -> Result<String, String> {
    match fs::read_to_string("/etc/fstab") {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(at(Path::new("/etc/fstab"), &e)),
    }
}

fn on_wsl() -> bool {
    fs::read_to_string("/proc/version").is_ok_and(|v| v.to_lowercase().contains("microsoft"))
}

const WSL_UNTESTED: Text = msg!(
    es: "Aviso: jig disco no se ha probado en WSL (ni con systemd ni sin él). WSL monta /etc/fstab al arrancar salvo que /etc/wsl.conf diga mountFsTab=false; comprueba tras reiniciar que `jig disco` dice «montado».\n",
    en: "Warning: jig disco has not been tested on WSL (with or without systemd). WSL mounts /etc/fstab on start unless /etc/wsl.conf says mountFsTab=false; after a restart, check that `jig disco` says “mounted”.\n",
);

/// A folder of its own on the disk of its parent: not a link, not already a mount.
fn plain_folder(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|e| at(path, &e));
        }
        Err(e) => return Err(at(path, &e)),
    };
    let parent = path.parent().unwrap_or(Path::new("/"));
    let above = fs::metadata(parent).map_err(|e| at(parent, &e))?;
    if !meta.is_dir() {
        return Err(
            tr!(es: "{} no es una carpeta (¿es un enlace?): jig disco solo mueve carpetas de verdad", en: "{} is not a folder (is it a link?): jig disco only moves real folders",
                path.display()
            ),
        );
    }
    if meta.dev() != above.dev() {
        return Err(
            tr!(es: "{} ya es un punto de montaje: jig disco no lo toca", en: "{} is already a mount point: jig disco does not touch it",
                path.display()
            ),
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// The commands.
// ------------------------------------------------------------------------------------------------

/// Runs `jig disco`.
pub fn run_cmd(cmd: &DiscoCmd, home_flag: Option<&str>, json_out: bool) -> u8 {
    let Some(home) = discover::default_home(home_flag) else {
        let word = msg!(es: "Falta JIG_HOME", en: "No JIG_HOME").get();
        let why = msg!(es: "no se pudo determinar (define JIG_HOME)", en: "could not determine it (set JIG_HOME)").get();
        err(&style::head(style::bad(word), why));
        return EXIT_USAGE;
    };
    if *cmd == DiscoCmd::Status {
        return status(&home, json_out);
    }
    if !cfg!(target_os = "linux") {
        let word = msg!(es: "Solo Linux", en: "Linux only").get();
        err(&style::head(
            style::bad(word),
            msg!(es: "jig disco es para discos sin reflink (ext4); en macOS (APFS) no hace falta", en: "jig disco is for disks without reflink (ext4); on macOS (APFS) it is not needed").get(),
        ));
        return EXIT_USAGE;
    }
    if is_root() && std::env::var_os("SUDO_USER").is_some() {
        let word = msg!(es: "Sin sudo", en: "No sudo").get();
        err(&style::head(
            style::bad(word),
            msg!(es: "ejecuta jig disco sin sudo: él lo pide solo para montar y para /etc/fstab", en: "run jig disco without sudo: it asks for it only to mount and for /etc/fstab").get(),
        ));
        return EXIT_USAGE;
    }
    let done = match cmd {
        DiscoCmd::Status => Ok(()),
        DiscoCmd::Create(options) => create(&home, options),
        DiscoCmd::Grow { gb, plan } => grow(&home, *gb, *plan),
        DiscoCmd::Undo { plan } => undo(&home, *plan),
    };
    match done {
        Ok(()) => 0,
        Err(message) => {
            err(&style::head(failed(), &message));
            EXIT_OTHER
        }
    }
}

fn failed() -> String {
    style::bad(msg!(es: "Falló", en: "Failed").get())
}

fn work_of(flag: Option<&str>) -> Option<PathBuf> {
    flag.map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("JIG_WORK")
                .filter(|w| !w.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("jig-work")))
}

/// Whether a disk file has all its blocks allocated.
fn reserved(image: &Path) -> bool {
    fs::metadata(image).is_ok_and(|m| m.blocks() * 512 >= m.len() / 100 * 95)
}

fn create(home: &Path, options: &Create) -> Result<(), String> {
    if Volume::of(home).map_err(|e| e.to_string())?.is_some() {
        return Err(msg!(es: "este hogar ya tiene un volumen: `jig disco` lo muestra", en: "this home already has a volume: `jig disco` shows it").get().into());
    }
    let work =
        work_of(options.work.as_deref()).ok_or(msg!(es: "no se pudo determinar la carpeta de trabajo", en: "could not determine the work folder").get())?;
    let home = std::path::absolute(home).map_err(|e| at(home, &e))?;
    let work = std::path::absolute(&work).map_err(|e| at(&work, &e))?;
    if work.starts_with(&home) || home.starts_with(&work) {
        return Err(
            msg!(es: "el hogar y la carpeta de trabajo no pueden estar una dentro de la otra", en: "the home and the work folder cannot be inside one another").get().into(),
        );
    }
    let parent = home
        .parent()
        .ok_or(msg!(es: "el hogar no puede ser la raíz", en: "the home cannot be the root").get())?
        .to_path_buf();
    may_mount()?;
    let fs_kind = match options.fs.as_deref() {
        Some(fs) => fs.to_string(),
        None if tool("mkfs.xfs").is_some() => "xfs".into(),
        None => "btrfs".into(),
    };
    let mkfs = tool(&format!("mkfs.{fs_kind}")).ok_or(
        msg!(es: "falta la herramienta para formatear: `sudo apt install xfsprogs` (o btrfs-progs)", en: "the formatting tool is missing: `sudo apt install xfsprogs` (or btrfs-progs)").get(),
    )?;
    let size = options.gb * GIB;
    let v = Volume {
        id: format!(
            "{:x}-{:x}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos())
        ),
        image: beside(&home, "img"),
        mountpoint: beside(&home, "disco"),
        home: home.clone(),
        work: work.clone(),
        fs: fs_kind.clone(),
    };
    let aside = (beside(&home, "antes-disco"), beside(&work, "antes-disco"));
    for taken in [&v.image, &aside.0, &aside.1] {
        if taken.symlink_metadata().is_ok() {
            return Err(
                tr!(es: "ya existe {}: es de una vez anterior. Bórralo o muévelo cuando no lo necesites y repite", en: "{} already exists: it is from an earlier time. Delete or move it when you no longer need it and retry",
                    taken.display()
                ),
            );
        }
    }
    if reflinks(&parent) {
        return Err(
            tr!(es: "el disco de {} ya comparte bloques (reflink): no hace falta un volumen", en: "the disk of {} already shares blocks (reflink): no volume is needed",
                parent.display()
            ),
        );
    }
    let mut tally = Tally::default();
    let mut seen = HashSet::new();
    for dir in [&home, &work] {
        if dir.symlink_metadata().is_ok() {
            measure(dir, &mut seen, &mut tally)?;
        }
    }
    let free = free_at(&parent).ok_or(
        msg!(es: "no se pudo leer el espacio libre (df)", en: "could not read the free space (df)")
            .get(),
    )?;
    let needed = tally.bytes + tally.bytes / 5 + 512 * MIB;
    if size < needed {
        return Err(
            tr!(es: "con {} GiB no caben {} de datos con holgura: usa --gb {} o más", en: "with {} GiB, {} of data do not fit with room to spare: use --gb {} or more",
                options.gb,
                human_bytes(tally.bytes),
                needed.div_ceil(GIB)
            ),
        );
    }
    let room = if options.reserve {
        size
    } else {
        tally.bytes + 256 * MIB
    };
    if free < room {
        return Err(
            tr!(es: "en {} quedan {} libres y hacen falta {} (la copia anterior se conserva hasta que la borres)", en: "{} has {} free and {} are needed (the earlier copy is kept until you delete it)",
                parent.display(),
                human_bytes(free),
                human_bytes(room)
            ),
        );
    }
    let word = msg!(es: "Volumen", en: "Volume").get();
    out(&style::head(
        style::good(word),
        &tr!(es: "{fs_kind} de {} GiB en {} ({})\n  se mueven {} y {} ({} en {} archivos); las rutas no cambian\n  \
             pedirá sudo para: montar ({}), dar la raíz del volumen a tu usuario, y añadir 3 líneas a /etc/fstab (copia en /etc/fstab.jig-antes)\n  \
             lo de ahora queda en {} y {} hasta que lo borres", en: "{fs_kind} of {} GiB at {} ({})\n  {} and {} move ({} in {} files); the paths do not change\n  \
             it will ask for sudo to: mount ({}), give the volume root to your user, and add 3 lines to /etc/fstab (copy in /etc/fstab.jig-antes)\n  \
             what is there now stays in {} and {} until you delete it",
            options.gb,
            v.image.display(),
            if options.reserve {
                msg!(es: "reservado entero", en: "fully reserved").get()
            } else {
                msg!(es: "disperso: ocupa solo lo escrito", en: "sparse: takes only what is written").get()
            },
            home.display(),
            work.display(),
            human_bytes(tally.bytes),
            tally.files,
            v.mountpoint.display(),
            aside.0.display(),
            aside.1.display(),
        ),
    ));
    if !options.reserve && size > free {
        out(&style::plain(
            &tr!(es: "aviso: el volumen puede crecer más que lo libre del disco ({}). Si ese disco se llena, el volumen falla al escribir; vigílalo con `jig disco` o usa --reservar", en: "warning: the volume can grow beyond what is free on the disk ({}). If that disk fills up, the volume fails on write; watch it with `jig disco` or use --reservar",
                human_bytes(free)
            ),
        ));
    }
    if on_wsl() {
        out(&style::plain(WSL_UNTESTED.get().trim_end()));
    }
    if options.plan {
        out(&style::plain(
            msg!(es: "--plan: no se cambió nada", en: "--plan: nothing changed").get(),
        ));
        return Ok(());
    }
    plain_folder(&home)?;
    plain_folder(&work)?;
    let stopped = Stopped::take(&home)?;
    let inside = standing_in(&[&home, &work]);
    if !inside.is_empty() {
        stopped.resume();
        return Err(
            tr!(es: "hay procesos dentro de las carpetas que se van a mover (sal o ciérralos y repite):\n  {}", en: "there are processes inside the folders to be moved (leave or close them and retry):\n  {}",
                inside.join("\n  ")
            ),
        );
    }
    let done =
        build(&v, size, options.reserve, &mkfs).and_then(|()| switch(&v, options.reserve, &aside));
    if done.is_err() {
        // Nothing was switched (or `switch` put it back): drop the new disk.
        let _ = root_on(&["umount"], &[&v.mountpoint]);
        let _ = fs::remove_dir(&v.mountpoint);
        let _ = fs::remove_file(&v.image);
    }
    stopped.resume();
    let files = done.map_err(
        |e| tr!(es: "{e}\nTodo sigue como estaba.", en: "{e}\nEverything is as it was."),
    )?;
    let word = msg!(es: "Listo", en: "Done").get();
    out(&style::head(
        style::good(word),
        &tr!(es: "{files}. {} y {} están en el volumen\n  \
             lo anterior sigue en {} y {}; cuando compruebes que todo va bien: rm -rf '{}' '{}'\n  \
             estado: jig disco · ampliar: jig disco ampliar --gb N · volver atrás: jig disco deshacer", en: "{files}. {} and {} are on the volume\n  \
             the old data is still in {} and {}; once you check all is well: rm -rf '{}' '{}'\n  \
             state: jig disco · grow: jig disco ampliar --gb N · go back: jig disco deshacer",
            home.display(),
            work.display(),
            aside.0.display(),
            aside.1.display(),
            aside.0.display(),
            aside.1.display(),
        ),
    ));
    if on_wsl() {
        out(&style::plain(WSL_UNTESTED.get().trim_end()));
    }
    Ok(())
}

/// Makes the disk file, formats and mounts it. Nothing of the person's is touched.
fn build(v: &Volume, size: u64, reserve: bool, mkfs: &Path) -> Result<(), String> {
    let image = File::create_new(&v.image).map_err(|e| at(&v.image, &e))?;
    jig_fs::os::set_mode(&v.image, 0o600).map_err(|e| at(&v.image, &e))?;
    image.set_len(size).map_err(|e| at(&v.image, &e))?;
    drop(image);
    let mut format = Command::new(mkfs);
    format.arg("-q");
    if v.fs == "xfs" {
        format.args(["-m", "reflink=1"]);
    }
    if reserve {
        run(Command::new("fallocate")
            .args(["-l", &size.to_string()])
            .arg(&v.image))?;
        // Formatting would give the blocks back.
        format.arg("-K");
    }
    run(format.arg(&v.image))?;
    fs::create_dir_all(&v.mountpoint).map_err(|e| at(&v.mountpoint, &e))?;
    let options = if reserve {
        "loop,nodiscard"
    } else {
        "loop,discard"
    };
    root_on(&["mount", "-o", options], &[&v.image, &v.mountpoint]).map_err(|e| {
        tr!(es: "{e}. Si es un contenedor o una máquina sin permiso para montar, jig disco no puede usarse aquí", en: "{e}. If this is a container or a machine without permission to mount, jig disco cannot be used here")
    })?;
    let owner = format!(
        "{}:{}",
        first_of(proc_field("Uid"))
            .ok_or(msg!(es: "no se pudo saber tu uid", en: "could not find out your uid").get())?,
        first_of(proc_field("Gid"))
            .ok_or(msg!(es: "no se pudo saber tu gid", en: "could not find out your gid").get())?
    );
    root_on(&["chown", &owner], &[&v.mountpoint])
}

/// Copies, compares and puts the volume in place of the two folders; on a failure they are as before.
fn switch(v: &Volume, reserve: bool, aside: &(PathBuf, PathBuf)) -> Result<String, String> {
    let (home_in, work_in) = (v.mountpoint.join("home"), v.mountpoint.join("work"));
    for dir in [&home_in, &work_in] {
        fs::create_dir(dir).map_err(|e| at(dir, &e))?;
    }
    let mut files = 0;
    for (from, to) in [(&v.home, &home_in), (&v.work, &work_in)] {
        files += copy_tree(from, to)?;
    }
    for dir in [&home_in, &work_in] {
        let marker = dir.join(VOLUME_MARKER);
        fs::write(&marker, &v.id).map_err(|e| at(&marker, &e))?;
    }
    root_on(&["sync"], &[])?;
    let record = record_path(&v.home);
    let before = read_fstab()?;
    let scratch = beside(&v.home, "fstab");
    fs::write(&record, v.to_record()).map_err(|e| at(&record, &e))?;
    let mut moved: Vec<(&Path, &Path)> = Vec::new();
    let mounted = (|| -> Result<(), String> {
        write_fstab(&fstab_with(&before, &fstab_block(v, reserve)), &scratch)?;
        for (dir, old) in [(&v.home, &aside.0), (&v.work, &aside.1)] {
            fs::rename(dir, old).map_err(|e| at(dir, &e))?;
            moved.push((dir, old));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|e| at(dir, &e))?;
        }
        root_on(&["mount"], &[&v.home])?;
        root_on(&["mount"], &[&v.work])?;
        if !v.mounted() {
            return Err(msg!(es: "el volumen no quedó montado donde debía", en: "the volume was not mounted where it should be").get().to_string());
        }
        Ok(())
    })();
    if let Err(e) = mounted {
        for (dir, old) in moved.iter().rev() {
            let _ = root_on(&["umount"], &[dir]);
            if fs::remove_dir(dir).is_ok() {
                let _ = fs::rename(old, dir);
            }
        }
        let _ = write_fstab(&before, &scratch);
        let _ = fs::remove_file(&record);
        return Err(e);
    }
    Ok(
        tr!(es: "{files} archivos copiados y comparados byte a byte", en: "{files} files copied and compared byte by byte"
        ),
    )
}

fn volume_of(home: &Path) -> Result<Volume, String> {
    let home = std::path::absolute(home).map_err(|e| at(home, &e))?;
    Volume::of(&home)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| msg!(es: "este hogar no tiene volumen (`jig disco crear --gb N`)", en: "this home has no volume (`jig disco crear --gb N`)").get().into())
}

fn mounted_volume(home: &Path) -> Result<Volume, String> {
    let v = volume_of(home)?;
    if !v.mounted() {
        return Err(jig_fs::check_volume(&v.home).err().unwrap_or_else(|| {
            msg!(es: "el volumen no está montado", en: "the volume is not mounted")
                .get()
                .into()
        }));
    }
    Ok(v)
}

fn grow(home: &Path, gb: u64, plan: bool) -> Result<(), String> {
    let v = mounted_volume(home)?;
    let size = gb * GIB;
    let now = fs::metadata(&v.image).map_err(|e| at(&v.image, &e))?.len();
    if size <= now {
        return Err(
            tr!(es: "el volumen ya es de {}: solo se puede ampliar", en: "the volume is already {}: it can only grow",
                human_bytes(now)
            ),
        );
    }
    let reserve = reserved(&v.image);
    if reserve && free_at(&v.image).is_some_and(|free| free < size - now) {
        return Err(msg!(es: "no hay sitio en el disco para reservar la ampliación", en: "there is no room on the disk to reserve the growth").get().into());
    }
    let word = msg!(es: "Ampliar", en: "Grow").get();
    out(&style::head(
        style::good(word),
        &tr!(es: "{} de {} a {gb} GiB, sin desmontar\n  pedirá sudo para avisar al disco y crecer el sistema de archivos", en: "{} from {} to {gb} GiB, without unmounting\n  it will ask for sudo to tell the disk and grow the file system",
            v.image.display(),
            human_bytes(now)
        ),
    ));
    if plan {
        return Ok(());
    }
    if reserve {
        run(Command::new("fallocate")
            .args(["-l", &size.to_string()])
            .arg(&v.image))?;
    } else {
        fs::OpenOptions::new()
            .write(true)
            .open(&v.image)
            .and_then(|f| f.set_len(size))
            .map_err(|e| at(&v.image, &e))?;
    }
    let device = output(
        Command::new("findmnt")
            .args(["-n", "-o", "SOURCE", "--mountpoint"])
            .arg(&v.mountpoint),
    )
    .filter(|d| d.starts_with("/dev/loop"))
    .ok_or(msg!(es: "no se encontró el dispositivo del volumen (findmnt)", en: "the device of the volume was not found (findmnt)").get())?;
    root_on(&["losetup", "-c", &device], &[])?;
    if v.fs == "xfs" {
        root_on(&["xfs_growfs"], &[&v.mountpoint])?;
    } else {
        root_on(&["btrfs", "filesystem", "resize", "max"], &[&v.mountpoint])?;
    }
    out(&style::head(
        style::good(msg!(es: "Ampliado", en: "Grown").get()),
        "",
    ));
    Ok(())
}

fn undo(home: &Path, plan: bool) -> Result<(), String> {
    let v = mounted_volume(home)?;
    let parent = v.home.parent().ok_or(
        msg!(es: "el hogar no puede ser la raíz", en: "the home cannot be the root").get(),
    )?;
    // lang:end
    let copies = (beside(&v.home, "de-disco"), beside(&v.work, "de-disco"));
    // lang:begin
    for taken in [&copies.0, &copies.1] {
        if taken.symlink_metadata().is_ok() {
            return Err(
                tr!(es: "ya existe {}: muévelo y repite", en: "{} already exists: move it and retry", taken.display()),
            );
        }
    }
    let mut tally = Tally::default();
    let mut seen = HashSet::new();
    for dir in [&v.home, &v.work] {
        measure(dir, &mut seen, &mut tally)?;
    }
    let free = free_at(parent).ok_or(
        msg!(es: "no se pudo leer el espacio libre (df)", en: "could not read the free space (df)")
            .get(),
    )?;
    // Without reflink every clone takes its whole size again.
    if free < tally.bytes + 256 * MIB {
        return Err(
            tr!(es: "sacar los datos del volumen necesita {} y en {} quedan {}", en: "taking the data out of the volume needs {} and {} has {} left",
                human_bytes(tally.bytes),
                parent.display(),
                human_bytes(free)
            ),
        );
    }
    let word = msg!(es: "Deshacer", en: "Undo").get();
    out(&style::head(
        style::good(word),
        &tr!(es: "se copian {} y {} ({}) de vuelta al disco normal, se comparan y se quitan los montajes y las líneas de /etc/fstab (pide sudo). El archivo {} se conserva", en: "{} and {} ({}) are copied back to the normal disk, compared, and the mounts and the /etc/fstab lines are removed (asks for sudo). The file {} is kept",
            v.home.display(),
            v.work.display(),
            human_bytes(tally.bytes),
            v.image.display()
        ),
    ));
    if plan {
        out(&style::plain(
            msg!(es: "--plan: no se cambió nada", en: "--plan: nothing changed").get(),
        ));
        return Ok(());
    }
    let mut stopped = Stopped::take(&v.home)?;
    let done = leave(&v, &copies, &mut stopped);
    stopped.resume();
    done?;
    let word = msg!(es: "Listo", en: "Done").get();
    out(&style::head(
        style::good(word),
        &tr!(es: "{} y {} vuelven a estar en el disco normal\n  cuando lo compruebes puedes borrar: rm '{}'; rmdir '{}'", en: "{} and {} are back on the normal disk\n  once you check it you can delete: rm '{}'; rmdir '{}'",
            v.home.display(),
            v.work.display(),
            v.image.display(),
            v.mountpoint.display()
        ),
    ));
    Ok(())
}

fn leave(v: &Volume, copies: &(PathBuf, PathBuf), stopped: &mut Stopped) -> Result<(), String> {
    let inside = standing_in(&[&v.home, &v.work]);
    if !inside.is_empty() {
        return Err(
            tr!(es: "hay procesos dentro de las carpetas (sal o ciérralos y repite):\n  {}", en: "there are processes inside the folders (leave or close them and retry):\n  {}",
                inside.join("\n  ")
            ),
        );
    }
    let pairs = [(&v.home, &copies.0), (&v.work, &copies.1)];
    let drop_copies = || {
        let _ = fs::remove_dir_all(&copies.0);
        let _ = fs::remove_dir_all(&copies.1);
    };
    for (from, to) in pairs {
        let copied = fs::create_dir(to)
            .map_err(|e| at(to, &e))
            .and_then(|()| copy_tree(from, to));
        if let Err(e) = copied {
            drop_copies();
            return Err(
                tr!(es: "{e}\nTodo sigue en el volumen.", en: "{e}\nEverything is still on the volume."),
            );
        }
    }
    for (_, to) in pairs {
        let _ = fs::remove_file(to.join(VOLUME_MARKER));
    }
    root_on(&["sync"], &[])?;
    // A `jigd` that starts now keeps the home busy and the unmount fails, which leaves all as it is.
    stopped.release_lock();
    let unmounted = root_on(&["umount"], &[&v.work]).and_then(|()| {
        root_on(&["umount"], &[&v.home]).inspect_err(|_| {
            let _ = root_on(&["mount"], &[&v.work]);
        })
    });
    if let Err(e) = unmounted {
        drop_copies();
        return Err(
            tr!(es: "{e}\nHay algo usando las carpetas; todo sigue en el volumen.", en: "{e}\nSomething is using the folders; everything is still on the volume."
            ),
        );
    }
    for (dir, copy) in pairs {
        // What was written under the mount while it was not there is kept.
        if fs::remove_dir(dir).is_err() {
            let under = beside(dir, "bajo-disco");
            fs::rename(dir, &under).map_err(|e| at(dir, &e))?;
        }
        fs::rename(copy, dir).map_err(|e| at(copy, &e))?;
    }
    let record = record_path(&v.home);
    fs::remove_file(&record).map_err(|e| at(&record, &e))?;
    let fstab = read_fstab()?;
    write_fstab(&fstab_without(&fstab, &v.id), &beside(&v.home, "fstab"))?;
    let _ = root_on(&["umount"], &[&v.mountpoint]);
    Ok(())
}

fn status(home: &Path, json_out: bool) -> u8 {
    let home = std::path::absolute(home).unwrap_or_else(|_| home.to_path_buf());
    let v = match Volume::of(&home) {
        Ok(v) => v,
        Err(e) => {
            err(&style::head(failed(), &e.to_string()));
            return EXIT_OTHER;
        }
    };
    let Some(v) = v else {
        let parent = home.parent().unwrap_or(Path::new("/"));
        let shares = cfg!(target_os = "linux") && reflinks(parent);
        if json_out {
            out(&format!(
                "{}\n",
                json!({"ok": true, "result": {"volume": null, "reflink": shares}})
            ));
        } else {
            let word = style::good(msg!(es: "Sin volumen", en: "No volume").get());
            out(&if !cfg!(target_os = "linux") {
                style::head(word, msg!(es: "jig disco es para Linux con un disco sin reflink; en macOS (APFS) no hace falta", en: "jig disco is for Linux on a disk without reflink; on macOS (APFS) it is not needed").get())
            } else if shares {
                style::head(word, msg!(es: "este disco ya comparte bloques (reflink), no hace falta", en: "this disk already shares blocks (reflink), it is not needed").get())
            } else {
                style::head(word, msg!(es: "el disco no comparte bloques: cada carpeta de trabajo es una copia entera", en: "the disk does not share blocks: each work folder is a full copy").get())
                    + &style::next(msg!(es: "jig disco crear --gb N   (--plan enseña qué haría)", en: "jig disco crear --gb N   (--plan shows what it would do)").get())
            });
        }
        return 0;
    };
    let mounted = v.mounted();
    let meta = fs::metadata(&v.image).ok();
    let size = meta.as_ref().map_or(0, fs::Metadata::len);
    let used_on_disk = meta.as_ref().map_or(0, |m| m.blocks() * 512);
    let free_below = free_at(v.image.parent().unwrap_or(Path::new("/")));
    let free_inside = mounted.then(|| free_at(&v.home)).flatten();
    let old: Vec<String> = [
        beside(&v.home, "antes-disco"),
        beside(&v.work, "antes-disco"),
    ]
    .iter()
    .filter(|p| p.is_dir())
    .map(|p| p.display().to_string())
    .collect();
    if json_out {
        out(&format!(
            "{}\n",
            json!({"ok": true, "result": {"volume": {
                "image": v.image, "fs": v.fs, "mounted": mounted, "size": size,
                "used_on_disk": used_on_disk, "free_inside": free_inside,
                "free_below": free_below, "old_copies": old,
            }}})
        ));
        return 0;
    }
    let word = if mounted {
        style::good(msg!(es: "Volumen montado", en: "Volume mounted").get())
    } else {
        style::bad(msg!(es: "Volumen SIN MONTAR", en: "Volume NOT MOUNTED").get())
    };
    let mut text = style::head(
        word,
        &tr!(es: "{} en {}", en: "{} at {}", v.fs, v.image.display()),
    );
    text.push_str(&style::plain(&tr!(
        es: "tamaño {}; ocupa {} en el disco; libre en el disco de debajo {}",
        en: "size {}; takes {} on disk; free on the underlying disk {}",
        human_bytes(size),
        human_bytes(used_on_disk),
        free_below.map_or("?".into(), human_bytes),
    )));
    if let Some(free) = free_inside {
        text.push_str(&style::plain(
            &tr!(es: "libre dentro del volumen: {}", en: "free inside the volume: {}",
                human_bytes(free)
            ),
        ));
        if !reserved(&v.image) && free_below.is_some_and(|below| below < free) {
            text.push_str(&style::plain(msg!(es: "aviso: el disco de debajo se llenará antes que el volumen; libera sitio en él (si se llena, el volumen falla al escribir)", en: "warning: the underlying disk will fill up before the volume; free space on it (if it fills up, the volume fails on write)").get()));
        }
    }
    if !old.is_empty() {
        text.push_str(&style::plain(&tr!(es: "la copia de antes del volumen sigue en {} (bórrala con rm -rf cuando no la quieras)", en: "the copy from before the volume is still in {} (delete it with rm -rf when you no longer want it)",
            old.join(msg!(es: " y ", en: " and ").get())
        )));
    }
    text.push_str(&style::detail(msg!(es: "ampliar: jig disco ampliar --gb N · volver atrás: jig disco deshacer", en: "grow: jig disco ampliar --gb N · go back: jig disco deshacer").get()));
    if !mounted {
        text.push_str(&style::next(&format!(
            "sudo mount '{}' && sudo mount '{}' && sudo mount '{}'",
            v.mountpoint.display(),
            v.home.display(),
            v.work.display()
        )));
    }
    out(&text);
    0
}

// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    fn volume() -> Volume {
        Volume {
            id: "7".into(),
            image: "/home/a b/.jig.img".into(),
            mountpoint: "/home/a b/.jig.disco".into(),
            home: "/home/a b/.jig".into(),
            work: "/home/a b/jig-work".into(),
            fs: "xfs".into(),
        }
    }

    #[test]
    fn the_fstab_block_goes_in_and_comes_out_leaving_the_rest_as_it_was() {
        let block = fstab_block(&volume(), false);
        assert!(block.contains(
            "/home/a\\040b/.jig.img /home/a\\040b/.jig.disco xfs loop,discard,nofail 0 0\n"
        ));
        assert!(block.contains(
            "/home/a\\040b/.jig.disco/work /home/a\\040b/jig-work none bind,nofail 0 0\n"
        ));
        assert!(fstab_block(&volume(), true).contains("xfs loop,nodiscard,nofail 0 0"));
        let before = "UUID=1 / ext4 defaults 0 1\n";
        let with = fstab_with(before, &block);
        assert_eq!(fstab_without(&with, "7"), before);
        assert_eq!(fstab_without(&with, "8"), with);
        assert_eq!(fstab_without(before, "7"), before);
        assert!(fstab_with("sin salto", &block).starts_with("sin salto\n# jig-disco 7\n"));
    }

    #[test]
    fn a_copy_that_differs_in_one_byte_or_one_name_is_not_accepted() {
        let root = tempfile::tempdir().unwrap();
        let (a, b) = (root.path().join("a"), root.path().join("b"));
        for dir in [&a, &b] {
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::write(dir.join("sub/f"), "uno").unwrap();
            jig_fs::os::symlink("sub/f", dir.join("l")).unwrap();
        }
        assert_eq!(compare(&a, &b), Ok(2));
        fs::write(b.join("sub/f"), "unu").unwrap();
        assert!(compare(&a, &b).unwrap_err().contains("bytes"));
        fs::write(b.join("sub/f"), "uno").unwrap();
        fs::write(b.join("de-mas"), "").unwrap();
        assert!(compare(&a, &b).is_err());
    }

    #[test]
    fn the_hint_is_said_once_and_only_where_a_volume_would_help() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join(".jig");
        fs::create_dir(&home).unwrap();
        assert_eq!(hint(&home, Some("clone"), true), None);
        assert_eq!(hint(&home, Some("copy"), false), None);
        assert!(hint(&home, Some("copy"), true).is_some());
        assert_eq!(hint(&home, Some("copy"), true), None);
    }
}
