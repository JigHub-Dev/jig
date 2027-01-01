//! What a runner keeps for one project of one server: its working folders, its `HOME` (and so the tool caches
//! of its commands) and the contents it downloaded. Nothing of it is shared with another project.

// lang:file

use jig_types::{msg, tr};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use jig_types::{Hash, JigError, Result};

use crate::shell::reap_leftovers;

/// The folder of one project: `<runner>/projects/<hash of server, project id and org generation>/`.
pub(crate) struct Area {
    root: PathBuf,
}

impl Area {
    /// `server` is its public URL. A rename keeps the project's id and so the folder; a project created
    /// again, or one that changes group, starts an empty one.
    pub(crate) fn of(runner: &Path, server: &str, project_id: &str, group_generation: u64) -> Area {
        let server = server.trim_end_matches('/');
        let id = Hash::of(format!("{server}\n{project_id}\n{group_generation}").as_bytes());
        Area {
            root: runner.join("projects").join(&id.to_hex()[..16]),
        }
    }

    /// Where the runner notes what it wrote in a trunk's working folder: not inside it, where the job
    /// writes.
    pub(crate) fn written(&self, trunk: &str) -> PathBuf {
        self.root.join("state").join(format!("{trunk}.json"))
    }

    /// The `RUSTUP_HOME` of the project: settings, overrides, downloads and toolchains of its own. Each
    /// toolchain of `machine` is cloned in (copy on write where the filesystem can), never linked: what a
    /// job writes or installs stays with its project. One the machine updated is cloned again. Its HTML
    /// documentation stays behind (see [`DOCS`]).
    pub(crate) fn rustup(&self, machine: &Path) -> Result<PathBuf> {
        let own = self.root.join("rustup");
        let toolchains = own.join("toolchains");
        let marks = own.join("from-machine");
        let staging = own.join("staging");
        // What an interrupted clone left.
        if staging.symlink_metadata().is_ok() {
            std::fs::remove_dir_all(&staging)?;
        }
        for dir in [&toolchains, &marks, &staging] {
            std::fs::create_dir_all(dir)?;
        }
        let settings = own.join("settings.toml");
        if settings.symlink_metadata().is_err()
            && let Ok(bytes) = std::fs::read(machine.join("settings.toml"))
        {
            write_new(&settings, &bytes)?;
        }
        let installed = std::fs::read_dir(machine.join("toolchains"));
        for entry in installed.into_iter().flatten().flatten() {
            // A linked toolchain is cloned from where it points: a copy of the link would be shared.
            let Ok(source) = jig_fs::canonicalize(entry.path()) else {
                continue;
            };
            let (name, stamp) = (entry.file_name(), stamp(&source));
            let (mine, mark) = (toolchains.join(&name), marks.join(&name));
            let had = mine.symlink_metadata().is_ok();
            // Without a mark the project put it there itself.
            let copied = std::fs::read(&mark).ok();
            if had && copied.is_none_or(|c| c == stamp.as_bytes()) {
                continue;
            }
            // Made aside and renamed into place: the project never sees part of a toolchain.
            let aside = tempfile::tempdir_in(&staging)?;
            let part = aside.path().join(&name);
            if let Err(e) = clone_leaving_empty(&source, &part, DOCS) {
                eprintln!(
                    "{}",
                    tr!(
                            es: "jig runner: no pude copiar el toolchain {}: {e}; el proyecto instalará el suyo",
                            en: "jig runner: could not copy the toolchain {}: {e}; the project will install its own",
                        source.display()
                    )
                );
                continue;
            }
            // The machine changed it while it was copied: the next job tries again.
            if stamp != self::stamp(&source) {
                continue;
            }
            if had {
                std::fs::rename(&mine, aside.path().join("old"))?;
            }
            write_new(&mark, stamp.as_bytes())?;
            std::fs::rename(&part, &mine)?;
        }
        Ok(own)
    }

    /// Refuses to work through a link where the runner keeps the project's things: nothing is written
    /// wherever it points.
    pub(crate) fn refuse_links(&self) -> Result<()> {
        let parents = self.root.parent().into_iter().map(Path::to_path_buf);
        let own = ["work", "state", "blobs", "home", "rustup", "tasks", "fresh"]
            .map(|d| self.root.join(d));
        for path in parents.chain([self.root.clone()]).chain(own) {
            if path.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                return Err(JigError::invalid(tr!(
                        es: "{} es un enlace o un archivo: el runner no trabaja a través de él",
                        en: "{} is a link or a file: the runner does not work through it",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    /// The working folder of a trunk, kept between runs.
    pub(crate) fn work(&self, trunk: &str) -> PathBuf {
        self.root.join("work").join(trunk)
    }

    /// Where the job `name` of `[tasks]` works: folder, `HOME` and note of what was written, apart
    /// from the verification's so that neither leaves anything for the other. With `fresh`, a new
    /// place that goes away with the answer's guard.
    pub(crate) fn job_place(&self, name: &str, fresh: bool) -> Result<JobPlace> {
        let (base, guard) = if fresh {
            let all = self.root.join("fresh");
            // What a runner that died left.
            if all.symlink_metadata().is_ok() {
                std::fs::remove_dir_all(&all)?;
            }
            std::fs::create_dir_all(&all)?;
            let guard = tempfile::tempdir_in(&all)?;
            (guard.path().to_path_buf(), Some(guard))
        } else {
            let base = self.root.join("tasks").join(name);
            if base.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                std::fs::remove_file(&base)?;
            }
            std::fs::create_dir_all(&base)?;
            (base, None)
        };
        let home = base.join("home");
        if home.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
            std::fs::remove_file(&home)?;
        }
        Ok(JobPlace {
            work: base.join("work"),
            home,
            written: base.join("written.json"),
            _guard: guard,
        })
    }

    /// The `HOME` of the project's commands, kept between runs.
    pub(crate) fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn blob(&self, hash: &Hash) -> PathBuf {
        self.root.join("blobs").join(hash.to_hex())
    }

    /// The cached content of `hash`, checked against it. An entry that does not match is discarded, so the
    /// caller downloads it again.
    pub(crate) fn cached(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let path = self.blob(hash);
        let why = match std::fs::read(&path) {
            Ok(bytes) if Hash::of(&bytes) == *hash => return Ok(Some(bytes)),
            Ok(_) => msg!(es: "no coincide con su hash", en: "does not match its hash")
                .get()
                .to_string(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => tr!(es: "no se puede leer ({e})", en: "cannot be read ({e})"),
        };
        eprintln!(
            "{}",
            tr!(
                    es: "jig runner: el contenido {hash} de la caché {why}: lo descarto y lo vuelvo a pedir",
                    en: "jig runner: the cached content {hash} {why}: discarding it and fetching it again"
            )
        );
        std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir_all(&path))?;
        Ok(None)
    }

    /// Stores downloaded content, only if it is what `hash` says.
    pub(crate) fn keep(&self, hash: &Hash, bytes: &[u8]) -> Result<()> {
        if Hash::of(bytes) != *hash {
            return Err(JigError::invalid(tr!(
                    es: "el contenido {hash} no llegó entero",
                    en: "content {hash} did not arrive whole"
            )));
        }
        std::fs::create_dir_all(self.root.join("blobs"))?;
        write_new(&self.blob(hash), bytes)
    }
}

/// See [`Area::job_place`].
pub(crate) struct JobPlace {
    pub(crate) work: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) written: PathBuf,
    /// Removes a fresh place when dropped.
    _guard: Option<tempfile::TempDir>,
}

/// The HTML documentation of a toolchain: tens of thousands of files that no build reads. rustup lists
/// it as this one directory, so leaving it empty keeps the component updatable and removable.
const DOCS: &[&str] = &["share", "doc", "rust", "html"];

/// Clones the tree `from` to `to`, which must not exist, with the directory at `empty` below it created
/// with nothing inside.
fn clone_leaving_empty(from: &Path, to: &Path, empty: &[&str]) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    if let Some((first, rest)) = empty.split_first() {
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let (source, target) = (entry.path(), to.join(entry.file_name()));
            let kind = entry.file_type()?;
            if kind.is_dir() && entry.file_name() == *first {
                clone_leaving_empty(&source, &target, rest)?;
            } else if kind.is_dir() {
                if jig_fs::clone_dir(&source, &target).is_err() {
                    // Another volume, or a filesystem that cannot clone: a full copy.
                    if target.symlink_metadata().is_ok() {
                        std::fs::remove_dir_all(&target)?;
                    }
                    copy_tree(&source, &target)?;
                }
            } else if kind.is_symlink() {
                jig_fs::os::symlink(std::fs::read_link(&source)?, &target)?;
            } else if kind.is_file() {
                jig_fs::clone_or_copy_file(&source, &target)?;
            }
        }
    }
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())
}

/// Copies the tree `from` to `to`, which must not exist: modes are kept and links are recreated, never
/// followed.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            jig_fs::os::symlink(std::fs::read_link(&source)?, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &target)?;
        }
    }
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())
}

/// What tells one state of a toolchain from the next: its release and the components it has.
fn stamp(toolchain: &Path) -> String {
    let rustlib = toolchain.join("lib").join("rustlib");
    let mut seen = Vec::new();
    for name in ["multirust-channel-manifest.toml", "components"] {
        seen.extend(std::fs::read(rustlib.join(name)).unwrap_or_default());
        seen.push(0);
    }
    Hash::of(&seen).to_hex()
}

/// Writes `path` through a new file of an unguessable name: a link left at either is replaced, never
/// followed.
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Removes what runners kept before each project had its own folder: the working folders
/// `work/<project>~<trunk>/` and the contents in `cache/blobs/`. Only what a runner wrote there is
/// taken (`--dir` may name a folder with other things), and every removal is logged.
pub(crate) fn remove_old_layout(runner: &Path) {
    let log = |path: &Path, done: std::io::Result<()>| match done {
        Ok(()) => eprintln!(
            "{}",
            tr!(
                    es: "jig runner: borro {}, de la disposición anterior",
                    en: "jig runner: removing {}, from the previous layout",
                path.display()
            )
        ),
        Err(e) => eprintln!(
            "{}",
            tr!(
            es: "jig runner: no pude borrar {}: {e}",
            en: "jig runner: could not remove {}: {e}", path.display())
        ),
    };
    let entries = |dir: &Path| {
        // A link is not followed: what it points to is not the runner's.
        let real = std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
        let list = real.then(|| std::fs::read_dir(dir).ok()).flatten();
        list.into_iter().flatten().flatten()
    };
    let work = runner.join("work");
    for entry in entries(&work) {
        let path = entry.path();
        let folder = entry.file_type().is_ok_and(|t| t.is_dir());
        let ours = entry.file_name().to_string_lossy().contains('~') && path.join(".jig").is_dir();
        if folder && ours {
            reap_leftovers(&path);
            log(&path, std::fs::remove_dir_all(&path));
        }
    }
    let blobs = runner.join("cache").join("blobs");
    let mut contents = 0;
    for entry in entries(&blobs) {
        let name = entry.file_name();
        let stem = name.to_string_lossy();
        let stem = stem.strip_suffix(".tmp").unwrap_or(&stem);
        if Hash::from_hex(stem).is_ok() && std::fs::remove_file(entry.path()).is_ok() {
            contents += 1;
        }
    }
    if contents > 0 {
        eprintln!(
            "{}",
            tr!(
                    es: "jig runner: borro {contents} contenidos de {}, de la disposición anterior",
                    en: "jig runner: removing {contents} contents from {}, from the previous layout",
                blobs.display()
            )
        );
    }
    // Only if nothing else is left in them.
    for dir in [work, blobs, runner.join("cache")] {
        let _ = std::fs::remove_dir(dir);
    }
}

/// The variables that keep a job apart: the project's `HOME` and `RUSTUP_HOME`, and a `TMPDIR` of the
/// job's own. They are not a sandbox: a command still writes whatever the runner's user can write.
pub(crate) fn job_env(area: &Area, tmp: &Path) -> Result<Vec<(String, String)>> {
    let text = |p: &Path| p.to_string_lossy().into_owned();
    let mut env = vec![
        ("HOME".to_string(), text(&area.home())),
        ("TMPDIR".to_string(), text(tmp)),
    ];
    let machine = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rustup")))
        .filter(|p| p.is_dir());
    if let Some(machine) = machine {
        env.push(("RUSTUP_HOME".to_string(), text(&area.rustup(&machine)?)));
    }
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_project_of_each_server_has_its_own_folder() {
        let runner = Path::new("/r");
        let areas = [
            Area::of(runner, "https://one.test", "a", 0),
            Area::of(runner, "https://two.test", "a", 0),
            // Another project, or the same name created again.
            Area::of(runner, "https://one.test", "b", 0),
            // Changed group.
            Area::of(runner, "https://one.test", "a", 1),
        ];
        for (i, a) in areas.iter().enumerate() {
            for b in &areas[i + 1..] {
                assert_ne!(a.home(), b.home());
                assert_ne!(a.work("principal"), b.work("principal"));
                assert_ne!(a.blob(&Hash::of(b"x")), b.blob(&Hash::of(b"x")));
            }
        }
        let same = Area::of(runner, "https://one.test/", "a", 0);
        assert_eq!(same.home(), areas[0].home());
    }

    #[test]
    fn a_cached_content_that_is_not_its_hash_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let area = Area::of(dir.path(), "https://one.test", "a", 0);
        let hash = Hash::of(b"good");
        assert!(area.keep(&hash, b"bad").is_err());
        assert!(area.cached(&hash).unwrap().is_none());
        area.keep(&hash, b"good").unwrap();
        assert_eq!(area.cached(&hash).unwrap().as_deref(), Some(&b"good"[..]));
        std::fs::write(area.blob(&hash), b"bad").unwrap();
        assert!(area.cached(&hash).unwrap().is_none());
        assert!(!area.blob(&hash).exists());
    }

    #[test]
    fn each_project_has_its_own_rustup_settings_and_toolchains() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("rustup");
        std::fs::create_dir_all(machine.join("toolchains/stable")).unwrap();
        std::fs::write(machine.join("settings.toml"), "machine").unwrap();
        let [one, two] = ["a", "b"].map(|p| {
            let area = Area::of(dir.path(), "https://one.test", p, 0);
            area.rustup(&machine).unwrap()
        });
        std::fs::write(one.join("settings.toml"), "one").unwrap();
        for kept in [machine.join("settings.toml"), two.join("settings.toml")] {
            assert_eq!(std::fs::read_to_string(kept).unwrap(), "machine");
        }
        assert!(two.join("toolchains/stable").is_dir());
    }

    #[test]
    fn a_toolchain_is_cloned_without_its_html_documentation() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("rustup");
        let toolchain = machine.join("toolchains/stable");
        for file in [
            "bin/rustc",
            "share/doc/rust/html/std/index.html",
            "share/doc/rust/COPYRIGHT.html",
            "share/doc/cargo/README.md",
        ] {
            let path = toolchain.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        let area = Area::of(dir.path(), "https://one.test", "a", 0);
        let own = area.rustup(&machine).unwrap().join("toolchains/stable");
        for file in [
            "bin/rustc",
            "share/doc/rust/COPYRIGHT.html",
            "share/doc/cargo/README.md",
        ] {
            assert_eq!(std::fs::read_to_string(own.join(file)).unwrap(), file);
        }
        let html = own.join("share/doc/rust/html");
        assert_eq!(std::fs::read_dir(html).unwrap().count(), 0);
    }

    #[test]
    fn what_a_job_writes_in_a_toolchain_stays_in_its_project() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("rustup");
        let bin = machine.join("toolchains/stable/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("rustc"), "real").unwrap();
        let area = |p: &str| Area::of(dir.path(), "https://one.test", p, 0);
        let (one, two) = (area("a"), area("b"));
        let poisoned = one
            .rustup(&machine)
            .unwrap()
            .join("toolchains/stable/bin/rustc");
        std::fs::write(&poisoned, "poisoned").unwrap();
        let other = two
            .rustup(&machine)
            .unwrap()
            .join("toolchains/stable/bin/rustc");
        for kept in [bin.join("rustc"), other] {
            assert_eq!(std::fs::read_to_string(kept).unwrap(), "real");
        }
        // The project keeps its own until the machine's changes.
        one.rustup(&machine).unwrap();
        assert_eq!(std::fs::read_to_string(&poisoned).unwrap(), "poisoned");
        let rustlib = machine.join("toolchains/stable/lib/rustlib");
        std::fs::create_dir_all(&rustlib).unwrap();
        std::fs::write(rustlib.join("components"), "clippy").unwrap();
        one.rustup(&machine).unwrap();
        assert_eq!(std::fs::read_to_string(&poisoned).unwrap(), "real");
    }

    #[cfg(unix)]
    #[test]
    fn a_full_copy_keeps_modes_and_links() {
        use jig_fs::os::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        std::fs::create_dir_all(from.join("bin")).unwrap();
        std::fs::write(from.join("bin/rustc"), "real").unwrap();
        let run = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(from.join("bin/rustc"), run).unwrap();
        jig_fs::os::symlink("rustc", from.join("bin/link")).unwrap();
        let to = dir.path().join("to");
        copy_tree(&from, &to).unwrap();
        let mode = std::fs::metadata(to.join("bin/rustc"))
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::read_link(to.join("bin/link")).unwrap(),
            Path::new("rustc")
        );
        std::fs::write(to.join("bin/rustc"), "other").unwrap();
        assert_eq!(
            std::fs::read_to_string(from.join("bin/rustc")).unwrap(),
            "real"
        );
    }

    #[test]
    fn a_job_works_apart_from_verification_and_a_fresh_place_goes_away() {
        let dir = tempfile::tempdir().unwrap();
        let area = Area::of(dir.path(), "https://one.test", "a", 0);
        let kept = area.job_place("deploy", false).unwrap();
        assert_ne!(kept.work, area.work("principal"));
        assert_ne!(kept.home, area.home());
        let fresh = area.job_place("deploy", true).unwrap();
        assert_ne!(fresh.home, kept.home);
        std::fs::create_dir_all(&fresh.home).unwrap();
        let home = fresh.home.clone();
        drop(fresh);
        assert!(!home.exists());
    }

    #[test]
    fn a_linked_work_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let area = Area::of(dir.path(), "https://one.test", "a", 0);
        area.refuse_links().unwrap();
        let work = area.work("principal");
        let parent = work.parent().unwrap();
        std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
        jig_fs::os::symlink(dir.path(), parent).unwrap();
        assert!(area.refuse_links().is_err());
    }

    #[test]
    fn writing_replaces_a_link_and_leaves_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let (victim, at) = (dir.path().join("victim"), dir.path().join("at"));
        std::fs::write(&victim, "precious").unwrap();
        jig_fs::os::symlink(&victim, &at).unwrap();
        write_new(&at, b"new").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert_eq!(std::fs::read(&at).unwrap(), b"new");
    }

    #[test]
    fn the_old_layout_goes_and_nothing_else_does() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("work/demo~principal");
        std::fs::create_dir_all(old.join(".jig")).unwrap();
        let blob = dir.path().join("cache/blobs").join(Hash::of(b"x").to_hex());
        std::fs::create_dir_all(dir.path().join("cache/blobs")).unwrap();
        std::fs::write(&blob, "x").unwrap();
        let mine = dir.path().join("work/notes");
        std::fs::create_dir_all(&mine).unwrap();
        remove_old_layout(dir.path());
        assert!(!old.exists() && !blob.exists() && !dir.path().join("cache").exists());
        assert!(mine.is_dir());
    }
}
