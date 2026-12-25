//! The background work of every trunk, on threads that do not grow with the number of trunks.
//!
//! A task is a closure that runs, says when it wants to run again and can be woken before that. One
//! timer thread waits for the next due task; each lane has a few worker threads that live only while
//! there is something of theirs to run, so a long run in one lane never delays another. A task never
//! runs twice at once, and one woken while it runs runs again.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::util::lock;

/// What shares a set of worker threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    /// Looking at tips: one battery at a time on the machine, so one worker (more while it waits
    /// for another machine).
    Verify,
    /// Approved changes that have not entered yet.
    Approvals,
    /// Search indexes, which are built one at a time.
    Search,
}

const LANES: usize = 3;
/// How long the timer waits after a worker could not be started.
const SPAWN_RETRY: Duration = Duration::from_secs(1);
/// How long a task that panicked waits.
const PANIC_RETRY: Duration = Duration::from_secs(5);

impl Lane {
    fn width(lane: usize) -> usize {
        [1, 4, 1][lane]
    }

    fn name(lane: usize) -> &'static str {
        ["jig-verify", "jig-approvals", "jig-search"][lane]
    }
}

/// What a task wants after a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Nothing until it is woken.
    Sleep,
    /// Run again after this long, or when woken.
    After(Duration),
    /// Run again within this long, at a moment shared with every task that asks for the same
    /// period: however many there are, the process wakes once for all of them.
    Within(Duration),
    /// Never again.
    Done,
}

type Work = Box<dyn FnMut() -> Next + Send>;

struct Entry {
    lane: usize,
    /// Lower goes first when several of a lane wait.
    rank: usize,
    /// `None` while it runs.
    work: Option<Work>,
    /// When the timer makes it ready.
    due: Option<Instant>,
    /// Its place among the ready ones.
    queued: Option<u64>,
    /// Woken while it ran.
    again: Option<Instant>,
}

#[derive(Default)]
struct State {
    tasks: HashMap<u64, Entry>,
    ready: [BTreeSet<(usize, u64, u64)>; LANES],
    timers: BTreeSet<(Instant, u64)>,
    workers: [usize; LANES],
    /// Workers started that have not taken a task yet.
    starting: [usize; LANES],
    /// Workers beyond the width of the lane, for those that are only waiting.
    extra: [usize; LANES],
    order: u64,
    next_id: u64,
    timer: bool,
}

impl State {
    /// Makes the sleeping task `id` run at `at` (now if it is past), or earlier if it already would.
    fn schedule(&mut self, id: u64, at: Instant) {
        let Some(e) = self.tasks.get_mut(&id) else {
            return;
        };
        if e.queued.is_some() {
            return;
        }
        if e.work.is_none() {
            e.again = Some(e.again.map_or(at, |t| t.min(at)));
            return;
        }
        if e.due.is_some_and(|due| due <= at) {
            return;
        }
        if let Some(due) = e.due.take() {
            self.timers.remove(&(due, id));
        }
        if at <= Instant::now() {
            self.order += 1;
            e.queued = Some(self.order);
            self.ready[e.lane].insert((e.rank, self.order, id));
        } else {
            e.due = Some(at);
            self.timers.insert((at, id));
        }
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
static CHANGED: Condvar = Condvar::new();

/// A task, to wake it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Handle(u64);

impl Handle {
    /// Runs the task as soon as its lane can (again, if it is running).
    pub(crate) fn wake(self) {
        self.wake_in(Duration::ZERO);
    }

    /// Runs the task within `delay`; a run already due sooner stays.
    pub(crate) fn wake_in(self, delay: Duration) {
        lock(&STATE).schedule(self.0, Instant::now() + delay);
        CHANGED.notify_all();
    }
}

/// Adds a task. With `first` it runs after that long; without it, when it is woken.
pub(crate) fn spawn(
    lane: Lane,
    rank: usize,
    first: Option<Duration>,
    work: impl FnMut() -> Next + Send + 'static,
) -> Handle {
    let mut st = lock(&STATE);
    st.next_id += 1;
    let id = st.next_id;
    let entry = Entry {
        lane: lane as usize,
        rank,
        work: Some(Box::new(work)),
        due: None,
        queued: None,
        again: None,
    };
    st.tasks.insert(id, entry);
    if let Some(first) = first {
        st.schedule(id, Instant::now() + first);
    }
    if !st.timer {
        // Tried again by the next `spawn` if it cannot start.
        st.timer = std::thread::Builder::new()
            .name("jig-timer".into())
            .spawn(timer)
            .is_ok();
    }
    drop(st);
    CHANGED.notify_all();
    Handle(id)
}

/// Lets `lane` run one task more while the guard lives: its holder is only waiting.
pub(crate) fn widen(lane: Lane) -> Wider {
    lock(&STATE).extra[lane as usize] += 1;
    CHANGED.notify_all();
    Wider(lane as usize)
}

pub(crate) struct Wider(usize);

impl Drop for Wider {
    fn drop(&mut self) {
        let mut st = lock(&STATE);
        st.extra[self.0] = st.extra[self.0].saturating_sub(1);
    }
}

fn timer() {
    let mut st = lock(&STATE);
    loop {
        let now = Instant::now();
        while let Some(&(due, id)) = st.timers.first() {
            if due > now {
                break;
            }
            st.timers.pop_first();
            if let Some(e) = st.tasks.get_mut(&id) {
                e.due = None;
            }
            st.schedule(id, due);
        }
        let mut failed = false;
        for lane in 0..LANES {
            while st.ready[lane].len() > st.starting[lane]
                && st.workers[lane] < Lane::width(lane) + st.extra[lane]
            {
                let spawned = std::thread::Builder::new()
                    .name(Lane::name(lane).into())
                    .spawn(move || worker(lane));
                if spawned.is_err() {
                    failed = true;
                    break;
                }
                st.workers[lane] += 1;
                st.starting[lane] += 1;
            }
        }
        let mut wait = st.timers.first().map(|&(due, _)| due - now);
        if failed {
            wait = Some(wait.map_or(SPAWN_RETRY, |w| w.min(SPAWN_RETRY)));
        }
        st = match wait {
            Some(wait) => {
                CHANGED
                    .wait_timeout(st, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => CHANGED.wait(st).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

/// The first multiple of `period`, counted from one origin for the whole process, after `now`.
fn boundary(now: Instant, period: Duration) -> Instant {
    static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
    let now = now.max(*ORIGIN);
    let step = period.as_nanos().max(1);
    let into = now.duration_since(*ORIGIN).as_nanos() % step;
    now + Duration::from_nanos((step - into) as u64)
}

/// Whether the task has a run coming: due later, ready or asked for again.
#[cfg(test)]
pub(crate) fn scheduled(task: Handle) -> bool {
    let st = lock(&STATE);
    let e = st.tasks.get(&task.0);
    e.is_some_and(|e| e.due.is_some() || e.queued.is_some() || e.again.is_some())
}

/// Runs the ready tasks of `lane` and ends when there are none left.
fn worker(lane: usize) {
    let mut st = lock(&STATE);
    st.starting[lane] = st.starting[lane].saturating_sub(1);
    loop {
        if st.workers[lane] > Lane::width(lane) + st.extra[lane] {
            break;
        }
        let Some((_, _, id)) = st.ready[lane].pop_first() else {
            break;
        };
        let Some(e) = st.tasks.get_mut(&id) else {
            continue;
        };
        e.queued = None;
        let Some(mut work) = e.work.take() else {
            continue;
        };
        drop(st);
        let next = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut work))
            .unwrap_or(Next::After(PANIC_RETRY));
        if next == Next::Done {
            // Dropped outside the lock: what it holds may be the last of a project.
            drop(work);
            st = lock(&STATE);
            st.tasks.remove(&id);
        } else {
            st = lock(&STATE);
            let Some(e) = st.tasks.get_mut(&id) else {
                continue;
            };
            e.work = Some(work);
            let again = e.again.take();
            let then = match next {
                Next::After(wait) => Some(Instant::now() + wait),
                Next::Within(period) => Some(boundary(Instant::now(), period)),
                _ => None,
            };
            if let Some(at) = again.into_iter().chain(then).min() {
                st.schedule(id, at);
            }
        }
        CHANGED.notify_all();
    }
    st.workers[lane] -= 1;
    CHANGED.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const LIMIT: Duration = Duration::from_secs(4);

    #[test]
    fn tasks_of_one_period_share_the_moment_and_none_waits_longer() {
        let period = Duration::from_secs(120);
        // The first call fixes the origin.
        boundary(Instant::now(), period);
        let now = Instant::now();
        let first = boundary(now, period);
        assert!(first > now && first <= now + period);
        // Asked a moment later, the same wake-up serves it.
        assert_eq!(boundary(now + (first - now) / 2, period), first);
        assert_eq!(boundary(first, period), first + period);
    }

    #[test]
    fn a_long_run_delays_no_other_lane_and_no_wake_is_lost() {
        let (entered, is_in) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let (ran, runs) = mpsc::channel();
        let slow = spawn(Lane::Search, 0, Some(Duration::ZERO), move || {
            let _ = entered.send(());
            let _ = held.recv_timeout(LIMIT);
            let _ = ran.send("slow");
            Next::Sleep
        });
        is_in.recv_timeout(LIMIT).expect("the slow task starts");

        let (other, others) = mpsc::channel();
        spawn(Lane::Approvals, 0, Some(Duration::ZERO), move || {
            let _ = other.send(());
            Next::After(Duration::from_millis(10))
        });
        others.recv_timeout(LIMIT).expect("another lane runs");
        others.recv_timeout(LIMIT).expect("and runs again in time");

        // Woken while it runs: it runs once more after it ends.
        slow.wake();
        release.send(()).unwrap();
        assert_eq!(runs.recv_timeout(LIMIT), Ok("slow"));
        is_in.recv_timeout(LIMIT).expect("the wake was kept");
        release.send(()).unwrap();
        assert_eq!(runs.recv_timeout(LIMIT), Ok("slow"));
    }
}
