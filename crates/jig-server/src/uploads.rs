//! Content a `land` with `files` names by hash instead of carrying: `blob_missing` says what the
//! server lacks and `blob_put` takes it in parts (P16 §4.2). A finished upload waits in
//! `<home>/uploads/<project>/`, outside every project, until a `land` names it or an hour passes.

// lang:file

use jig_fs::os::FileExt;
use jig_types::{msg, tr};
use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_types::{ErrorCode, Hash, JigError};
use serde_json::{Value, json};

use crate::background::{self, Lane, Next};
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

fn expired(meta: &std::fs::Metadata) -> bool {
    let age = meta.modified().ok().and_then(|at| at.elapsed().ok());
    age.is_some_and(|age| age > KEEP)
}

/// Drops what has waited for too long and says how much is left, in bytes and in files.
fn sweep(dir: &Path) -> (u64, usize) {
    #[cfg(test)]
    SWEEPS.set(SWEEPS.get() + 1);
    let mut left = 0;
    let mut files = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if expired(&meta) {
            let _ = std::fs::remove_file(entry.path());
        } else {
            left += meta.len();
            files += 1;
        }
    }
    (left, files)
}

/// How old a count may be before it is taken again, on a thread of its own.
const RECOUNT: Duration = Duration::from_secs(60);

/// What is known of a directory of uploads without listing it. Amounts are bytes and files.
#[derive(Default)]
struct Held {
    /// Never less than there is, and when it was last listed.
    count: Option<(u64, usize, Instant)>,
    /// The files of every part ever written here, whole: it only goes up, so that a listing knows
    /// what came while it listed.
    came: (u64, usize),
    /// The files of the parts being written now, whole.
    coming: (u64, usize),
}

/// One entry for each directory something was uploaded to.
///
/// Only [`Part::write`] adds to one of these directories, and it says so here before it touches the
/// disk. What leaves (a `land` took it, its hour passed) is not said: a count may be too high, never
/// too low, so it may only let something in. Whoever would refuse lists the directory ([`count`]).
static HELD: LazyLock<Mutex<HashMap<PathBuf, Held>>> = LazyLock::new(Default::default);

/// [`sweep`], remembered. A file written or renamed while it is listed may be missed: the remembered
/// count has those on top.
fn count(dir: &Path) -> (u64, usize) {
    let at = Instant::now();
    let (came, coming) = lock(&HELD)
        .get(dir)
        .map_or(Default::default(), |held| (held.came, held.coming));
    let (bytes, files) = sweep(dir);
    let mut all = lock(&HELD);
    let held = all.entry(dir.to_path_buf()).or_default();
    held.count = Some((
        bytes + coming.0 + (held.came.0 - came.0),
        files + coming.1 + (held.came.1 - came.1),
        at,
    ));
    (bytes, files)
}

/// At least what `dir` holds, in bytes and in files. It lists it only when nothing is known of it;
/// an old count is still enough, and has the uploads counted again on another thread.
fn at_most(home: &Path, dir: &Path) -> (u64, usize) {
    let known = lock(&HELD).get(dir).and_then(|held| held.count);
    let Some((bytes, files, at)) = known else {
        return count(dir);
    };
    if at.elapsed() > RECOUNT {
        recount_soon(home);
    }
    (bytes, files)
}

/// A part on its way into a directory, counted there from before it is written.
struct Adding<'a> {
    dir: &'a Path,
    whole: u64,
}

impl Adding<'_> {
    /// `bytes` more for `part`, a file of `dir`, which may be there already.
    fn new<'a>(dir: &'a Path, part: &Path, offset: u64, bytes: u64) -> Adding<'a> {
        let have = std::fs::metadata(part).ok().map(|m| m.len());
        let whole = have.unwrap_or(0).max(offset.saturating_add(bytes));
        let mut all = lock(&HELD);
        let held = all.entry(dir.to_path_buf()).or_default();
        held.came = (held.came.0.saturating_add(whole), held.came.1 + 1);
        held.coming = (held.coming.0.saturating_add(whole), held.coming.1 + 1);
        if let Some((b, f, _)) = &mut held.count {
            *b = b.saturating_add(bytes);
            *f += usize::from(have.is_none());
        }
        Adding { dir, whole }
    }
}

impl Drop for Adding<'_> {
    fn drop(&mut self) {
        if let Some(held) = lock(&HELD).get_mut(self.dir) {
            held.coming = (held.coming.0.saturating_sub(self.whole), held.coming.1 - 1);
        }
    }
}

/// What the uploads of `project` take, dropping the ones whose hour has passed.
pub(crate) fn waiting_bytes(home: &Path, project: &Project) -> u64 {
    waiting_contents(home, project)
        .saturating_add(crate::history::waiting_bytes(home, project.base_name()))
}

/// Those of them that wait for a `land`: not the histories on their way in, which have a quota
/// of their own ([`Project::check_staging_quota`]).
pub(crate) fn waiting_contents(home: &Path, project: &Project) -> u64 {
    count(&directory(home, project)).0
}

/// [`waiting_contents`] or something more, without listing them each time: enough to let something
/// in, not to refuse it.
pub(crate) fn waiting_at_most(home: &Path, project: &Project) -> u64 {
    at_most(home, &directory(home, project)).0
}

/// When the uploads of each home were last counted again.
static RECOUNTED: LazyLock<Mutex<HashMap<PathBuf, Instant>>> = LazyLock::new(Default::default);

/// Has the uploads of every project counted again and the expired ones dropped, at most once a
/// minute and on another thread: nobody who uploads waits for it.
fn recount_soon(home: &Path) {
    static HOMES: LazyLock<Mutex<BTreeSet<PathBuf>>> = LazyLock::new(Default::default);
    static TASK: OnceLock<background::Handle> = OnceLock::new();
    {
        let mut last = lock(&RECOUNTED);
        if last.get(home).is_some_and(|at| at.elapsed() < RECOUNT) {
            return;
        }
        last.insert(home.to_path_buf(), Instant::now());
    }
    lock(&HOMES).insert(home.to_path_buf());
    TASK.get_or_init(|| {
        background::spawn(Lane::Approvals, 0, None, || {
            let homes = std::mem::take(&mut *lock(&HOMES));
            homes.iter().for_each(|home| sweep_expired(home));
            Next::Sleep
        })
    })
    .wake();
}

/// Drops the expired uploads of every project now, and counts the rest.
pub(crate) fn sweep_expired(home: &Path) {
    let uploads = home.join("uploads");
    let there = std::fs::read_dir(&uploads).into_iter().flatten().flatten();
    let mut dirs: BTreeSet<PathBuf> = there.map(|e| e.path()).collect();
    // Those of a project that was deleted too: nothing waits there any more.
    dirs.extend(
        lock(&HELD)
            .keys()
            .filter(|d| d.starts_with(&uploads))
            .cloned(),
    );
    for dir in dirs {
        count(&dir);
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
        recount_soon(home);
        // Its own hour may have passed with nobody having dropped it yet.
        for file in [&dir.join(name), &part] {
            if std::fs::metadata(file).is_ok_and(|meta| expired(&meta)) {
                let _ = std::fs::remove_file(file);
            }
        }
        // Nor is anybody refused for what is there only because it has not been dropped.
        if admit().is_err() {
            count(dir);
            admit()?;
        }
        let left = at_most(home, dir);
        let full = |(bytes, files): (u64, usize)| {
            bytes > backstop || (files >= MAX_WAITING && !part.exists())
        };
        // What was counted before may refuse too much, never too little: listed again only to refuse.
        if full(left) && full(count(dir)) {
            return Err(crate::util::busy(
                msg!(
                    es: "hay demasiadas subidas sin entrar en este proyecto; entra lo que subiste o espera una hora",
                    en: "too many uploads not yet landed in this project; land what you uploaded or wait an hour"
                ).get(),
            ));
        }
        let _adding = Adding::new(dir, &part, self.offset, self.data.len() as u64);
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
    fn a_part_does_not_list_its_directory_and_counts_what_admit_left() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("uploads/p");
        let put = |name: &str, bytes: usize, admit: &dyn Fn() -> Result<()>| {
            let part = Part {
                hash: Hash::of(b"x"),
                offset: 0,
                data: vec![0; bytes],
                last: false,
            };
            part.write(home.path(), &dir, name, 10, admit, &|_| Ok(()))
        };
        // No count on another thread in the middle, which would have some of it twice.
        lock(&RECOUNTED).insert(home.path().to_path_buf(), Instant::now());
        put("n", 1, &|| Ok(())).unwrap();
        let before = SWEEPS.get();
        for n in 0..5 {
            put(&format!("n{n}"), 1, &|| Ok(())).unwrap();
        }
        assert_eq!(SWEEPS.get(), before, "nothing is near a limit");
        let (most, there) = (at_most(home.path(), &dir), sweep(&dir));
        assert!(most.0 >= there.0 && most.1 >= there.1, "{most:?} {there:?}");
        put("otra", 100, &|| Ok(())).unwrap();
        assert!(put("n", 1, &|| Ok(())).is_err(), "over the backstop");
        // What leaves without a word is seen before refusing, and counted right from then on.
        put("n", 1, &|| Ok(std::fs::remove_file(dir.join("otra.part"))?)).unwrap();
        let before = SWEEPS.get();
        put("n", 1, &|| Ok(())).unwrap();
        assert_eq!(SWEEPS.get(), before);
    }

    #[test]
    fn a_count_is_never_under_what_there_is_while_parts_arrive() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("uploads/p");
        std::fs::create_dir_all(&dir).unwrap();
        // Two parts each: the second one renames the file, which a listing under way may miss.
        let part = |offset: u64, data: &[u8], last| Part {
            hash: Hash::of(b"0123456789x"),
            offset,
            data: data.to_vec(),
            last,
        };
        let going = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while going.load(Ordering::SeqCst) {
                    count(&dir);
                }
            });
            let mut under = None;
            for n in 0..400 {
                let name = format!("n{n}");
                for part in [part(0, b"0123456789", false), part(10, b"x", true)] {
                    part.write(home.path(), &dir, &name, u64::MAX, &|| Ok(()), &|_| Ok(()))
                        .unwrap();
                }
                let (bytes, files) = at_most(home.path(), &dir);
                if bytes < (n + 1) * 11 || files <= n as usize {
                    under.get_or_insert((n, bytes, files));
                }
            }
            going.store(false, Ordering::SeqCst);
            assert_eq!(under, None);
        });
        assert_eq!(count(&dir), (4400, 400));
        assert_eq!(at_most(home.path(), &dir), (4400, 400));
    }

    #[test]
    fn an_old_count_is_taken_again_without_the_upload_waiting() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("uploads/p");
        let put = |name: &str| {
            let part = Part {
                hash: Hash::of(b"x"),
                offset: 0,
                data: b"x".to_vec(),
                last: true,
            };
            part.write(home.path(), &dir, name, 1000, &|| Ok(()), &|_| Ok(()))
                .unwrap();
        };
        let age = |name: &str| {
            let file = std::fs::File::options().write(true).open(dir.join(name));
            let long_ago = std::time::SystemTime::now() - 2 * KEEP;
            file.unwrap().set_modified(long_ago).unwrap();
        };
        put("a");
        put("b");
        count(&dir);
        age("a");
        age("b");
        lock(&RECOUNTED).remove(home.path());
        let before = SWEEPS.get();
        // Written again, not said to be there and dropped a moment later.
        put("b");
        assert_eq!(SWEEPS.get(), before, "the upload listed the directory");
        let until = Instant::now() + Duration::from_secs(20);
        while dir.join("a").exists() || at_most(home.path(), &dir).1 > 2 {
            assert!(Instant::now() < until, "nobody dropped what expired");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dir.join("b").exists());
    }

    #[test]
    fn the_quota_holds_with_many_uploads_waiting() {
        let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = Server::open(home.path(), work.path()).unwrap();
        let ask =
            |op: &str, args: Value| server.handle_value(json!({"id": "", "op": op, "args": args}));
        let made = ask(
            "project_create",
            json!({"project": "p", "files": [{"path": "a", "content": "a"}]}),
        );
        assert_eq!(made["ok"], true, "{made}");
        // Past what a remembered number may let in, so that both ways of asking are used.
        let quota: u64 = 96 * 1024 * 1024;
        lock(&RECOUNTED).insert(home.path().to_path_buf(), Instant::now());
        let set = ask(
            "project_quota",
            json!({"project": "p", "quota_bytes": quota}),
        );
        assert_eq!(set["ok"], true, "{set}");
        let put = |n: u32| {
            let mut data = vec![0; PART_MAX];
            data[..4].copy_from_slice(&n.to_le_bytes());
            let hash = Hash::of(&data).to_hex();
            let args = json!({"project": "p", "hash": hash, "offset": 0, "last": true,
                              "data": STANDARD.encode(&data)});
            (ask("blob_put", args), hash)
        };
        let mut sent = Vec::new();
        let refused = loop {
            let before = SWEEPS.get();
            let (answer, hash) = put(sent.len() as u32);
            if answer["ok"] != true {
                break answer;
            }
            if (1..8).contains(&sent.len()) {
                assert_eq!(SWEEPS.get(), before, "far from the limit");
            }
            sent.push(hash);
            assert!((sent.len() * PART_MAX) as u64 <= quota, "over the quota");
        };
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert!(
            ((sent.len() + 2) * PART_MAX) as u64 > quota,
            "refused too soon: {}",
            sent.len()
        );
        // One that leaves makes room for one at once.
        let dir = directory(home.path(), &server.project("p").unwrap());
        std::fs::remove_file(dir.join(&sent[0])).unwrap();
        assert_eq!(put(9_000).0["ok"], true);
        assert_eq!(put(9_001).0["error"]["code"], "QuotaExceeded");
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
