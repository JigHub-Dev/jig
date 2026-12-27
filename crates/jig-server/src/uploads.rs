//! Content a `land` with `files` names by hash instead of carrying: `blob_missing` says what the
//! server lacks and `blob_put` takes it in parts (P16 §4.2). A finished upload waits in
//! `<home>/uploads/<project>/`, outside every project, until a `land` names it or an hour passes.

// lang:file

use jig_fs::os::FileExt;
use jig_types::{msg, tr};
use std::collections::HashMap;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_types::{ErrorCode, Hash, JigError};
use serde_json::{Value, json};

use crate::project::Project;
use crate::server::Server;
use crate::upload_events;
use crate::util::{Args, Result, lock};

/// The most bytes of content one `blob_put` carries.
pub(crate) const PART_MAX: usize = 2 * 1024 * 1024;
/// How long an upload nobody landed is kept.
const KEEP: Duration = Duration::from_secs(3600);
/// The most contents that wait in one project: empty parts take no bytes but do take files.
const MAX_WAITING: usize = 25_000;

/// The lock of one project's uploads: one writer at a time in each.
pub(crate) fn writer_of(dir: &Path) -> Arc<Mutex<()>> {
    static WRITING: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
        LazyLock::new(Default::default);
    Arc::clone(lock(&WRITING).entry(dir.to_path_buf()).or_default())
}

pub(crate) fn directory(home: &Path, project: &Project) -> PathBuf {
    home.join("uploads").join(project.base_name())
}

#[cfg(test)]
thread_local! {
    /// How many times [`sweep`] ran in this thread: each one lists and stats a whole directory.
    static SWEEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Drops what has waited for too long and says how much is left, in bytes and in files.
fn sweep(dir: &Path) -> (u64, usize) {
    #[cfg(test)]
    SWEEPS.set(SWEEPS.get() + 1);
    let mut left = 0;
    let mut files = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let old = meta
            .modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(entry.path());
        } else {
            left += meta.len();
            files += 1;
        }
    }
    (left, files)
}

/// What the uploads of `project` take, dropping the ones whose hour has passed.
pub(crate) fn waiting_bytes(home: &Path, project: &Project) -> u64 {
    waiting_contents(home, project)
        .saturating_add(crate::history::waiting_bytes(home, project.base_name()))
}

/// Those of them that wait for a `land`: not the histories on their way in, which have a quota
/// of their own ([`Project::check_staging_quota`]).
pub(crate) fn waiting_contents(home: &Path, project: &Project) -> u64 {
    sweep(&directory(home, project)).0
}

/// Drops the expired uploads of every project, at most once a minute.
fn sweep_all(home: &Path) {
    static LAST: LazyLock<Mutex<HashMap<PathBuf, Instant>>> = LazyLock::new(Default::default);
    {
        let mut last = lock(&LAST);
        let now = Instant::now();
        if last
            .get(home)
            .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(60))
        {
            return;
        }
        last.insert(home.to_path_buf(), now);
    }
    sweep_expired(home);
}

/// Drops the expired uploads of every project now.
pub(crate) fn sweep_expired(home: &Path) {
    for entry in std::fs::read_dir(home.join("uploads"))
        .into_iter()
        .flatten()
        .flatten()
    {
        sweep(&entry.path());
    }
}

/// Every waiting upload not written for `age`: the project it is for and its size. Reads only.
pub(crate) fn stale(home: &Path, age: Duration) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let entries = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect::<Vec<_>>()
    };
    let mut take = |dir: &Path, project: &dyn Fn(&str) -> Option<String>| {
        for (name, path) in entries(dir) {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let old = meta.is_file()
                && meta
                    .modified()
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|since| since >= age);
            if let Some(project) = project(&name).filter(|_| old) {
                out.push((project, meta.len()));
            }
        }
    };
    for (name, dir) in entries(&home.join("uploads")) {
        match name.as_str() {
            // `<owner>.<project>.<hash>[.part]`, of a project that does not exist yet.
            ".new" => take(&dir, &|file| {
                let file = file.strip_suffix(".part").unwrap_or(file);
                let (_, rest) = file.split_once('.')?;
                Some(rest.rsplit_once('.')?.0.to_string())
            }),
            // `<owner>.<project>/`, the contents of a history on its way in.
            crate::history::ROOMS => {
                for (room, path) in entries(&dir) {
                    let project = room.split_once('.').map(|(_, p)| p.to_string());
                    take(&path, &|_| project.clone());
                }
            }
            _ => take(&dir, &|_| Some(name.clone())),
        }
    }
    out
}

/// The size of the content `hash` once it is in the store of `project`, bringing it from the uploads
/// when it waits there (where it stays with `keep`); `None` when the server does not have it.
pub(crate) fn take(home: &Path, project: &Project, hash: &Hash, keep: bool) -> Result<Option<u64>> {
    if project.store.blobs().contains(hash) {
        return Ok(Some(project.store.blobs().read_verified(hash)?.len() as u64));
    }
    let waiting = directory(home, project).join(hash.to_hex());
    match std::fs::read(&waiting) {
        Ok(bytes) if project.store.put_bytes(&bytes)? == *hash => {
            // It is the store's now, and counted there.
            if !keep {
                let _ = std::fs::remove_file(&waiting);
            }
            Ok(Some(bytes.len() as u64))
        }
        Ok(_) => Err(JigError::corrupt(
            msg!(
                es: "una subida guardada no coincide con su hash",
                en: "a stored upload does not match its hash"
            )
            .get(),
        )),
        // Another `land` may have taken it between the two looks.
        Err(e) if e.kind() == NotFound => {
            if project.store.blobs().contains(hash) {
                Ok(Some(project.store.blobs().read_verified(hash)?.len() as u64))
            } else {
                Ok(None)
            }
        }
        Err(e) => Err(e.into()),
    }
}

impl Server {
    /// `blob_missing(project, hashes)`: which of them a `land` could not name yet.
    pub(crate) fn blob_missing(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let dir = directory(&self.home, &project);
        let mut missing = Vec::new();
        for text in args
            .0
            .get("hashes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let hash = Hash::from_hex(text)?;
            if !project.store.blobs().contains(&hash) && !dir.join(hash.to_hex()).is_file() {
                missing.push(text);
            }
        }
        Ok(json!({"missing": missing}))
    }

    /// `blob_put(project, hash, offset, data, last)`: one part of one content. Sending a part again
    /// writes the same bytes in the same place.
    pub(crate) fn blob_put(&self, args: &Args<'_>) -> Result<Value> {
        self.blob_part(args, "blob_put")
    }

    /// `blob_put`, said in the diary as `op` when it takes more than one part.
    pub(crate) fn blob_part(&self, args: &Args<'_>, op: &'static str) -> Result<Value> {
        self.refuse_disk_full()?;
        let project = self.project(args.str("project")?)?;
        project.ensure_open()?;
        let part = Part::of(args)?;
        let max = project.land_max.load(Ordering::Relaxed);
        part.check_max(max)?;
        let dir = directory(&self.home, &project);
        let name = part.hash.to_hex();
        let upload = dir.join(&name);
        let held = part.offset.saturating_add(part.data.len() as u64);
        if project.store.blobs().contains(&part.hash) {
            upload_events::ended(&upload, "stored", held);
            return Ok(json!({"stored": true}));
        }
        let backstop = max.saturating_mul(2);
        let outcome = part.write(&self.home, &dir, &name, backstop, &|| Ok(()), &|more| {
            project.check_quota_with(more)
        });
        match &outcome {
            Ok(answer) if answer["stored"] == true => upload_events::ended(&upload, "stored", held),
            Ok(_) => upload_events::holds(&upload, &project, op, args, held),
            Err(e) if e.code == ErrorCode::QuotaExceeded => {
                upload_events::ended(&upload, "rejected", 0)
            }
            // A part that may be sent again.
            Err(_) => {}
        }
        outcome
    }
}

/// One part of an upload, as a request carries it.
pub(crate) struct Part {
    pub(crate) hash: Hash,
    offset: u64,
    data: Vec<u8>,
    last: bool,
}

impl Part {
    pub(crate) fn of(args: &Args<'_>) -> Result<Part> {
        let hash = Hash::from_hex(args.str("hash")?)?;
        let offset = args.u64("offset")?;
        let data = STANDARD.decode(args.str("data")?).map_err(|e| {
            JigError::invalid(tr!(es: "data ilegible ({e})", en: "unreadable data ({e})"))
        })?;
        if data.len() > PART_MAX {
            return Err(JigError::invalid(tr!(
                    es: "una parte lleva como mucho {PART_MAX} bytes",
                    en: "a part carries at most {PART_MAX} bytes"))
            .with_details(json!({"reason": "too_large", "max_part": PART_MAX})));
        }
        Ok(Part {
            hash,
            offset,
            data,
            last: args.flag("last"),
        })
    }

    /// The content, when this one part is all of it and it has the hash it says.
    pub(crate) fn whole(&self) -> Option<&[u8]> {
        (self.offset == 0 && self.last && Hash::of(&self.data) == self.hash).then_some(&self.data)
    }

    /// Refuses a content that would pass `max` bytes.
    pub(crate) fn check_max(&self, max: u64) -> Result<()> {
        if self.offset.saturating_add(self.data.len() as u64) <= max {
            return Ok(());
        }
        Err(JigError::invalid(tr!(
                es: "un contenido no pasa de {max} bytes",
                en: "a content cannot exceed {max} bytes"))
        .with_details(json!({"reason": "land_too_large", "max": max})))
    }

    /// Writes the part into `<dir>/<name>`, unless `dir` already holds more than `backstop` bytes.
    /// `admit` may refuse the upload once the expired ones are gone, and `room` says whether so many
    /// more bytes still fit; both run while nobody else writes in `dir`.
    pub(crate) fn write(
        &self,
        home: &Path,
        dir: &Path,
        name: &str,
        backstop: u64,
        admit: &dyn Fn() -> Result<()>,
        room: &dyn Fn(u64) -> Result<()>,
    ) -> Result<Value> {
        let part = dir.join(format!("{name}.part"));
        let writer = writer_of(dir);
        let _one = lock(&writer);
        std::fs::create_dir_all(dir)?;
        sweep_all(home);
        let left = sweep(dir);
        admit()?;
        let full = |(bytes, files): (u64, usize)| {
            bytes > backstop || (files >= MAX_WAITING && !part.exists())
        };
        // `admit` only takes files away: what was counted before it may refuse too much, never too
        // little, so it is counted again only to refuse.
        if full(left) && full(sweep(dir)) {
            return Err(crate::util::busy(
                msg!(
                    es: "hay demasiadas subidas sin entrar en este proyecto; entra lo que subiste o espera una hora",
                    en: "too many uploads not yet landed in this project; land what you uploaded or wait an hour"
                ).get(),
            ));
        }
        self.store_in(dir, name, room)
    }

    /// Writes the part into `<dir>/<name>` with nothing else looked at; the caller holds the writer
    /// of `dir`.
    pub(crate) fn store_in(
        &self,
        dir: &Path,
        name: &str,
        room: &dyn Fn(u64) -> Result<()>,
    ) -> Result<Value> {
        let done = dir.join(name);
        let part = dir.join(format!("{name}.part"));
        if done.is_file() {
            return Ok(json!({"stored": true}));
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&part)?;
        let have = file.metadata()?.len();
        if self.offset > have {
            return Err(JigError::invalid(tr!(
                    es: "esa subida va por {have}: la parte siguiente empieza ahí",
                    en: "that upload is at {have}: the next part starts there"
            ))
            .with_details(json!({"reason": "offset", "next": have})));
        }
        let end = self.offset + self.data.len() as u64;
        room(end.saturating_sub(have))?;
        file.write_all_at(&self.data, self.offset)?;
        if !self.last {
            return Ok(json!({"stored": false, "next": have.max(end)}));
        }
        file.set_len(end)?;
        if Hash::of_reader(std::fs::File::open(&part)?)? != self.hash {
            std::fs::remove_file(&part)?;
            return Err(JigError::invalid(
                msg!(
                    es: "lo subido no coincide con su hash: súbelo de nuevo desde 0",
                    en: "the upload does not match its hash: upload it again from 0"
                )
                .get(),
            )
            .with_details(json!({"reason": "hash_mismatch"})));
        }
        jig_fs::fsync_submit(&file)?;
        std::fs::rename(&part, &done)?;
        Ok(json!({"stored": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_lists_its_directory_once_and_counts_what_admit_left() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("uploads/p");
        let part = Part {
            hash: Hash::of(b"x"),
            offset: 0,
            data: b"x".to_vec(),
            last: false,
        };
        let put = |admit: &dyn Fn() -> Result<()>| {
            part.write(home.path(), &dir, "n", 10, admit, &|_| Ok(()))
        };
        // The first one of a home also drops the expired ones of every project.
        put(&|| Ok(())).unwrap();
        let before = SWEEPS.get();
        put(&|| Ok(())).unwrap();
        assert_eq!(SWEEPS.get() - before, 1);
        let other = dir.join("otra");
        std::fs::write(&other, [0; 100]).unwrap();
        assert!(put(&|| Ok(())).is_err(), "over the backstop");
        put(&|| Ok(std::fs::remove_file(&other)?)).unwrap();
    }

    #[test]
    fn a_writer_of_one_project_does_not_stop_the_others() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for name in ["a", "b"] {
            let src = tempfile::tempdir().unwrap();
            std::fs::write(src.path().join("f"), name).unwrap();
            let line =
                json!({"id": "", "op": "import", "args": {"project": name, "dir": src.path()}});
            assert_eq!(server.handle_value(line)["ok"], true);
        }
        let writer = writer_of(&directory(home.path(), &server.project("a").unwrap()));
        let held = lock(&writer);
        let (done, seen) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let args = json!({"project": "b", "hash": Hash::of(b"x").to_hex(), "offset": 0,
                                  "data": STANDARD.encode(b"x"), "last": true});
                let line = json!({"id": "", "op": "blob_put", "args": args});
                let _ = done.send(server.handle_value(line));
            });
            let answer = seen.recv_timeout(Duration::from_secs(10));
            drop(held);
            assert_eq!(answer.expect("b waited for a")["ok"], true);
        });
    }
}
