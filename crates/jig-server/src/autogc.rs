//! The collector the server runs by itself (`[gc]` of `jigd.toml`): one project at a time, on a low
//! priority thread, only when the machine is quiet, one bounded batch per pass. It is the same
//! `gc --repack` a person asks for, so a `land` waits at most for one of its short closings.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use jig_store::BlobUsage;
use jig_types::JigError;
use serde::Deserialize;
use serde_json::json;

use crate::gc::{GcOptions, GcState};
use crate::project::Project;
use crate::server::Server;
use crate::util::{Result, now_ms};
use crate::verify::machine_quiet;

const MB: u64 = 1 << 20;

/// `[gc]` of `jigd.toml`. The defaults suit a server of 2 cores and 4 GB.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoGc {
    /// `false` turns the automatic collector off.
    pub auto: bool,
    /// Seconds between looks.
    pub check_every_s: u64,
    /// Loose megabytes that ask for a pass.
    pub loose_mb: u64,
    /// Loose files that ask for a pass.
    pub loose_count: u64,
    /// Hours after which anything loose is packed.
    pub max_age_h: u64,
    /// Seconds a project rests between passes.
    pub min_interval_s: u64,
    /// Both load averages must be below this (default: three quarters of the cores).
    pub idle_load_below: Option<f64>,
    /// Loose megabytes one pass packs.
    pub batch_mb: u64,
    /// Megabytes of reconstructed contents kept while packing.
    pub memory_mb: u64,
    /// The most temporary space a pass may take; old packs are merged only when the result fits.
    pub max_temp_mb: u64,
    /// Packs that ask for a merge.
    pub merge_packs: u64,
    /// Loose files younger than this stay loose.
    pub grace_s: u64,
}

impl Default for AutoGc {
    fn default() -> AutoGc {
        AutoGc {
            auto: true,
            check_every_s: 60,
            loose_mb: 128,
            loose_count: 5000,
            max_age_h: 24,
            min_interval_s: 300,
            idle_load_below: None,
            batch_mb: 128,
            memory_mb: 64,
            max_temp_mb: 1024,
            merge_packs: 8,
            grace_s: 600,
        }
    }
}

/// `[gc]` of `<home>/jigd.toml` (or `explicit`); the defaults when there is no file or table.
pub fn load_auto_gc(home: &Path, explicit: Option<&Path>) -> Result<AutoGc> {
    let path = explicit.map_or_else(
        || home.join(crate::util::NET_CONFIG_FILE),
        Path::to_path_buf,
    );
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(AutoGc::default());
        }
        Err(e) => return Err(e.into()),
    };
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        gc: AutoGc,
    }
    let file: File = toml::from_str(&text)
        .map_err(|e| JigError::invalid(format!("jigd.toml [gc]: {}", e.message())))?;
    Ok(file.gc)
}

impl AutoGc {
    /// Whether a project with `usage`, last collected `since` ago, wants a pass.
    fn due(&self, usage: BlobUsage, since: Duration) -> bool {
        if since < Duration::from_secs(self.min_interval_s) {
            return false;
        }
        if usage.packs >= self.merge_packs && self.merges(usage) {
            return true;
        }
        usage.loose_count > 0
            && (usage.loose_bytes >= self.loose_mb.saturating_mul(MB)
                || usage.loose_count >= self.loose_count
                || since >= Duration::from_secs(self.max_age_h.saturating_mul(3600)))
    }

    fn batch_bytes(&self) -> u64 {
        self.batch_mb.min(self.max_temp_mb).saturating_mul(MB)
    }

    /// Whether merging the old packs with one more batch fits in the temporary space.
    fn merges(&self, usage: BlobUsage) -> bool {
        let new = usage
            .pack_bytes
            .saturating_add(usage.loose_bytes.min(self.batch_bytes()));
        new <= self.max_temp_mb.saturating_mul(MB)
    }

    fn options(&self, usage: BlobUsage) -> GcOptions {
        GcOptions {
            repack: true,
            grace: Duration::from_secs(self.grace_s),
            wait: Duration::from_secs(10),
            batch_bytes: Some(self.batch_bytes()),
            merge: usage.packs >= self.merge_packs && self.merges(usage),
            cache_bytes: usize::try_from(self.memory_mb.saturating_mul(MB)).unwrap_or(usize::MAX),
            ..GcOptions::default()
        }
    }

    fn quiet(&self, project: &Project) -> bool {
        let below = self.idle_load_below.unwrap_or_else(|| {
            std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64 * 0.75)
        });
        machine_quiet(project.batcher.busy(), jig_fs::load_averages(), below)
    }
}

/// Server start and the last pass of each project, for the ones that never had one.
pub(crate) struct Rounds {
    started: Instant,
    last: HashMap<String, Instant>,
}

impl Rounds {
    pub(crate) fn new() -> Rounds {
        Rounds {
            started: Instant::now(),
            last: HashMap::new(),
        }
    }
}

impl Server {
    /// One look at every project, collecting the ones that want it, one after another. Returns how
    /// many were collected.
    pub(crate) fn auto_gc_tick(&self, cfg: &AutoGc, rounds: &mut Rounds) -> usize {
        self.delete_backups.prune(&self.home);
        let mut collected = 0;
        for project in self.all_projects() {
            if project.is_retired() {
                continue;
            }
            let mut usage = project.store.blobs().usage();
            let state = GcState::read(project.store.root_dir());
            usage.loose_count = usage.loose_count.saturating_sub(state.tip_cache_files);
            usage.loose_bytes = usage.loose_bytes.saturating_sub(state.tip_cache_bytes);
            let recorded = state.last_unix_ms;
            let since = match rounds.last.get(&project.name) {
                Some(at) => at.elapsed(),
                None if recorded > 0 => Duration::from_millis(now_ms().saturating_sub(recorded)),
                // Never collected: its age counts from the start of the server, but it need not rest.
                None => rounds
                    .started
                    .elapsed()
                    .max(Duration::from_secs(cfg.min_interval_s)),
            };
            if !cfg.due(usage, since) || !cfg.quiet(&project) {
                continue;
            }
            rounds.last.insert(project.name.clone(), Instant::now());
            // A land of any project: they share the machine.
            let landing = || self.opened_projects().iter().any(|p| p.batcher.landing());
            match project.gc_giving_way(&cfg.options(usage), &landing) {
                Ok(done) => {
                    collected += 1;
                    self.log_event(json!({
                        "event": "auto_gc",
                        "project": project.name,
                        "ms": done["ms"],
                        "blocked_ms": done["blocked_ms"],
                        "loose_before": usage.loose_bytes,
                        "repack": done["repack"],
                    }));
                }
                Err(e) => self.log_event(json!({
                    "event": "auto_gc_failed",
                    "project": project.name,
                    "code": e.code,
                    "message": e.message,
                })),
            }
        }
        collected
    }

    pub(crate) fn start_auto_gc(self: &Arc<Self>, cfg: AutoGc) {
        if !cfg.auto {
            return;
        }
        let weak: Weak<Server> = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("jig-autogc".into())
            .spawn(move || {
                // Not at a lower priority: requests wait for this thread while it holds the gate, and
                // on a loaded machine a low one holds it for seconds.
                let mut rounds = Rounds::new();
                loop {
                    std::thread::sleep(Duration::from_secs(cfg.check_every_s.max(1)));
                    let Some(server) = weak.upgrade().filter(|s| !s.stopping()) else {
                        return;
                    };
                    server.auto_gc_tick(&cfg, &mut rounds);
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{PROBE, Stage};
    use serde_json::Value;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn call(server: &Server, op: &str, args: Value) -> Value {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = format!("t{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let line = json!({"id": id, "op": op, "args": args}).to_string();
        let reply = server.handle_line(line.as_bytes());
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    }

    fn fixture(files: usize) -> (Server, [tempfile::TempDir; 3]) {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        for i in 0..files {
            std::fs::write(
                src.path().join(format!("f{i}.txt")),
                format!("contenido {i}\n"),
            )
            .unwrap();
        }
        let server = Server::open(home.path(), work.path()).unwrap();
        call(
            &server,
            "import",
            json!({"project": "demo", "dir": src.path()}),
        );
        (server, [home, work, src])
    }

    #[test]
    fn a_pass_is_due_by_size_count_or_age_and_never_at_once() {
        let cfg = AutoGc::default();
        let usage = |loose_count, loose_bytes, packs| BlobUsage {
            loose_count,
            loose_bytes,
            packs,
            pack_bytes: MB,
        };
        let hour = Duration::from_secs(3600);
        assert!(!cfg.due(usage(10, 10, 1), hour));
        assert!(cfg.due(usage(cfg.loose_count, 10, 1), hour));
        assert!(cfg.due(usage(1, cfg.loose_mb * MB, 0), hour));
        assert!(cfg.due(usage(1, 1, 0), hour * 25));
        assert!(!cfg.due(usage(cfg.loose_count, 10, 1), Duration::from_secs(1)));
        assert!(cfg.due(usage(0, 0, cfg.merge_packs), hour));
        let tight = AutoGc {
            max_temp_mb: 1,
            ..AutoGc::default()
        };
        assert!(!tight.options(usage(9, MB, 9)).merge);
    }

    #[test]
    fn the_server_packs_by_itself_and_usage_follows() {
        let (server, _dirs) = fixture(20);
        let cfg = AutoGc {
            loose_count: 1,
            grace_s: 0,
            min_interval_s: 0,
            idle_load_below: Some(1e9),
            ..AutoGc::default()
        };
        let before = call(&server, "usage", json!({"project": "demo"}));
        assert!(before["loose_count"].as_u64().unwrap() >= 20, "{before}");
        assert_eq!(server.auto_gc_tick(&cfg, &mut Rounds::new()), 1);
        let after = call(&server, "usage", json!({"project": "demo"}));
        assert_eq!(after["loose_count"], 0, "{after}");
        assert_eq!(after["packs"], 1, "{after}");
        assert_eq!(after["recoverable_bytes"], 0, "{after}");
    }

    /// A land that never ends does not keep a collection from ending, nor from packing it all.
    #[test]
    fn a_collection_stands_aside_for_the_lands_and_still_ends() {
        let (server, _dirs) = fixture(1500);
        let project = server.all_projects().remove(0);
        let looks = std::cell::Cell::new(0);
        let landing = || {
            looks.set(looks.get() + 1);
            true
        };
        let options = GcOptions {
            repack: true,
            grace: Duration::ZERO,
            ..GcOptions::default()
        };
        let done = project.gc_giving_way(&options, &landing).unwrap();
        assert!(looks.get() > 1, "it never looked at who waits");
        assert!(
            done["repack"]["objects"].as_u64().unwrap() >= 1500,
            "{done}"
        );
        assert_eq!(loose_files(&project), 0);
    }

    /// Loose files in the store of the only project of `server`.
    fn loose_files(project: &Project) -> usize {
        std::fs::read_dir(project.store.root_dir().join("blobs"))
            .unwrap()
            .flatten()
            .filter(|shard| shard.file_name().len() == 2)
            .filter_map(|shard| std::fs::read_dir(shard.path()).ok())
            .map(|blobs| blobs.count())
            .sum()
    }

    /// Time this thread has spent on a processor: a busy machine does not add to it (0 outside Linux).
    fn cpu_time() -> Duration {
        let ns = std::fs::read_to_string("/proc/thread-self/schedstat")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse().ok());
        Duration::from_nanos(ns.unwrap_or(0))
    }

    /// Starts `agent` and returns what lands one new file of its each time it is called.
    fn lander(server: Arc<Server>, agent: String) -> impl FnMut() {
        let task = json!({"project": "demo", "task": agent, "agent": agent});
        let started = call(&server, "start", task);
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        let mut round = 0;
        move || {
            let file = path.join(format!("{agent}-{round}.txt"));
            std::fs::write(file, format!("{agent} {round}\n")).unwrap();
            let args = json!({"folder": started["folder"], "agent": agent, "motive": "m"});
            let landed = call(&server, "land", args);
            assert_eq!(landed["landed"], true, "{landed}");
            round += 1;
        }
    }

    /// What a folder remembers of its files (that their contents are stored) does not outlive a
    /// collection that takes one of those contents away: the land that follows stores it again.
    #[test]
    fn a_folder_looks_again_for_what_a_collection_took_away() {
        let (server, _dirs) = fixture(20);
        let project = server.all_projects().remove(0);
        let task = json!({"project": "demo", "task": "t", "agent": "a"});
        let started = call(&server, "start", task);
        let id = started["folder"].as_str().unwrap();
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        std::fs::write(path.join("mine.txt"), "only here\n").unwrap();
        // Old enough for its date to vouch for it.
        std::thread::sleep(Duration::from_millis(200));
        let remembered = project.with_folder(id, |ctx| {
            ctx.photo("land")?;
            ctx.card.photos.clear();
            ctx.save()
        });
        remembered.unwrap();
        let hash = jig_types::Hash::of(b"only here\n");
        assert!(project.store.blobs().contains(&hash));
        let _ = std::fs::remove_file(project.store.dir().join("cache").join(format!("{id}.json")));
        let options = GcOptions {
            grace: Duration::ZERO,
            ..GcOptions::default()
        };
        project.gc(&options).unwrap();
        assert!(!project.store.blobs().contains(&hash), "still stored");
        let args = json!({"folder": id, "agent": "a", "motive": "m"});
        assert_eq!(call(&server, "land", args)["landed"], true);
        assert_eq!(project.store.read(&hash).unwrap(), b"only here\n");
    }

    /// Deleted while its collection goes on, and its name taken by another project with the same
    /// contents at the same paths: the collection of the first touches nothing of the second.
    #[test]
    fn a_collection_of_a_deleted_project_leaves_the_next_of_its_name_alone() {
        let (server, dirs) = fixture(100);
        let server = Arc::new(server);
        let project = server.all_projects().remove(0);
        let (deleter, src) = (Arc::clone(&server), dirs[2].path().to_path_buf());
        let mut once = true;
        PROBE.with(|p| {
            *p.borrow_mut() = Some(Box::new(move |stage| {
                if matches!(stage, Stage::Removed) && std::mem::take(&mut once) {
                    let args = json!({"project": "demo", "confirm": "demo"});
                    call(&deleter, "project_delete", args);
                    call(&deleter, "import", json!({"project": "demo", "dir": src}));
                }
            }));
        });
        let options = GcOptions {
            repack: true,
            grace: Duration::ZERO,
            ..GcOptions::default()
        };
        let ended = project.gc(&options);
        PROBE.with(|p| p.borrow_mut().take());
        assert_eq!(ended.unwrap_err().code, jig_types::ErrorCode::NotFound);
        let out = dirs[1].path().join("out");
        call(&server, "export", json!({"project": "demo", "dest": out}));
        for i in 0..100 {
            let text = std::fs::read_to_string(out.join(format!("f{i}.txt"))).unwrap();
            assert_eq!(text, format!("contenido {i}\n"));
        }
    }

    /// The bound of the brake, told by what happens and not by the clock of a busy machine: the pack
    /// is written and what it made redundant removed with the gate open, each closing does a bounded
    /// amount of work, and agents land all along.
    #[test]
    fn a_collection_holds_the_lands_of_its_project_only_for_a_moment() {
        let (server, dirs) = fixture(1500);
        let server = Arc::new(server);
        let project = server.all_projects().remove(0);
        let mut land = lander(Arc::clone(&server), "between".into());
        // With folders the tip stays loose: the fixture's contents leave it, to be packed.
        let task = json!({"project": "demo", "task": "rewrite", "agent": "rewrite"});
        let started = call(&server, "start", task);
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        for i in 0..1500 {
            std::fs::write(path.join(format!("f{i}.txt")), format!("nuevo {i}\n")).unwrap();
        }
        let args = json!({"folder": started["folder"], "agent": "rewrite", "motive": "m"});
        assert_eq!(call(&server, "land", args)["landed"], true);
        // (loose files, processor time) at the closing in progress, and what each closing did.
        let holds = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(usize, Duration)>::new()));
        let landed = std::rc::Rc::new(std::cell::Cell::new(0));
        let (seen, count, watched) = (holds.clone(), landed.clone(), project.clone());
        let mut closing = (0, Duration::ZERO);
        let removals = std::rc::Rc::new(std::cell::Cell::new(0_usize));
        let steps = removals.clone();
        PROBE.with(|p| {
            *p.borrow_mut() = Some(Box::new(move |stage| match stage {
                Stage::Packed | Stage::Opened => {
                    assert!(
                        !watched.ext.gate.is_closed(),
                        "{stage:?}: the gate is closed"
                    );
                    land();
                    count.set(count.get() + 1);
                }
                Stage::Removed => {
                    assert!(!watched.ext.gate.is_closed(), "the gate is closed");
                    // One in ten: each land is a whole one.
                    if steps.get().is_multiple_of(10) {
                        land();
                        count.set(count.get() + 1);
                    }
                    steps.set(steps.get() + 1);
                }
                Stage::Closed => closing = (loose_files(&watched), cpu_time()),
                Stage::Opening => seen.borrow_mut().push((
                    closing.0 - loose_files(&watched),
                    cpu_time().saturating_sub(closing.1),
                )),
            }));
        });
        let done = call(
            &server,
            "gc",
            json!({"project": "demo", "grace_s": 0, "repack": true}),
        );
        PROBE.with(|p| p.borrow_mut().take());
        let holds = holds.borrow();
        assert_eq!(done["holds"].as_u64(), Some(holds.len() as u64), "{done}");
        let removals = removals.get();
        assert!(removals >= 1500 / 16, "{removals}");
        assert_eq!(landed.get(), holds.len() + 1 + removals.div_ceil(10));
        assert!(
            done["repack"]["loose_removed"].as_u64().unwrap() >= 1500,
            "{done}"
        );
        for (files, cpu) in holds.iter() {
            assert!(*files <= 1000, "one closing deleted {files} files");
            assert!(*cpu < Duration::from_secs(2), "one closing worked {cpu:?}");
        }

        // Agents land at will while collections run one after another: no land fails.
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let collector = scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    call(
                        &server,
                        "gc",
                        json!({"project": "demo", "grace_s": 0, "repack": true}),
                    );
                }
            });
            let agents: Vec<_> = (0..4)
                .map(|a| {
                    let server = Arc::clone(&server);
                    scope.spawn(move || {
                        let mut land = lander(server, format!("w{a}"));
                        (0..5).for_each(|_| land());
                    })
                })
                .collect();
            let results: Vec<_> = agents.into_iter().map(|agent| agent.join()).collect();
            stop.store(true, Ordering::SeqCst);
            collector.join().unwrap();
            assert!(results.iter().all(std::result::Result::is_ok));
        });
        // Nothing was lost: every land is in the trunk and its contents read back.
        let out = dirs[1].path().join("out");
        call(&server, "export", json!({"project": "demo", "dest": out}));
        let between = (0..landed.get()).map(|round| ("between".to_string(), round));
        let working = (0..4).flat_map(|a| (0..5).map(move |round| (format!("w{a}"), round)));
        for (agent, round) in between.chain(working) {
            let text = std::fs::read_to_string(out.join(format!("{agent}-{round}.txt"))).unwrap();
            assert_eq!(text, format!("{agent} {round}\n"));
        }
    }
}
