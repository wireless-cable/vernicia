//! The background worker pool: exactly N threads and one priority queue for all background image work.
//!
//! The busy count cannot exceed N: only the N pool threads run jobs, and each runs one job at a time. Each pool
//! thread owns one helper (`H`, the helper slot of the platform crate with its restart and backoff). A job gets the
//! helper of its thread, so at most N helpers are busy. The interactive lane (viewer and grid helpers) is outside
//! this pool.
//!
//! A job of `submit` (no helper) below `VisibleThumbnail` reads an import source, which can be a slow or hung file
//! system. With N above 1, at most N - 1 threads run such source jobs at the same time, so they never hold every
//! thread. With N = 1, one extra thread with no helper runs the source jobs, so the helper thread stays free for
//! thumbnails. Helper jobs read library files and can use all N threads.
//!
//! A job of `submit_yielding` has a stop flag. The pool sets it when a helper job of a higher class finds no free thread,
//! so a long job in the background does not hold up the pictures that the user looks at.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::num::NonZero;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;

use crate::log::{Level, log};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Spawn,
}

pub type Error = crate::error::Error<Kind>;

/// The job classes, highest priority first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    VisibleThumbnail,
    /// The pictures around the one that the viewer shows. The caller keeps one thread free of them.
    Neighbour,
    Import,
    StoredPreview,
    Preload,
    Ai,
}

/// N = max(1, floor(cpus / 4)).
pub fn worker_count(cpus: NonZero<usize>) -> NonZero<usize> {
    NonZero::new(cpus.get() / 4).unwrap_or(NonZero::<usize>::MIN)
}

type Job<H> = Box<dyn FnOnce(&mut H) + Send>;
/// A source job needs no helper, so the extra thread of a pool with N = 1 can run it.
type SourceJob = Box<dyn FnOnce() + Send>;

struct Entry<J> {
    /// Lower class first, then lower sequence number first.
    key: Reverse<(Class, u64)>,
    job: J,
}

impl<J> PartialEq for Entry<J> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl<J> Eq for Entry<J> {}
impl<J> PartialOrd for Entry<J> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<J> Ord for Entry<J> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

/// Gives the job with `key` the class `class` and keeps its sequence number. Returns `false` when the job is not in
/// `heap`.
fn set_class<J>(heap: &mut BinaryHeap<Entry<J>>, key: (Class, u64), class: Class) -> bool {
    let mut v = std::mem::take(heap).into_vec();
    let hit = v
        .iter_mut()
        .find(|e| e.key.0 == key)
        .map(|e| e.key.0.0 = class)
        .is_some();
    *heap = v.into();
    hit
}

struct State<H> {
    /// Helper jobs, and jobs of `VisibleThumbnail`.
    queue: BinaryHeap<Entry<Job<H>>>,
    /// Source jobs: jobs of `submit` below `VisibleThumbnail`.
    sources: BinaryHeap<Entry<SourceJob>>,
    next: u64,
    stop: bool,
    /// The running source jobs on the helper threads.
    busy_sources: usize,
    /// The most source jobs that run at the same time on the helper threads: N - 1.
    sources_max: usize,
    /// N = 1: the extra thread runs each source job, and the helper thread runs none.
    source_thread: bool,
    /// The helper threads that run a job.
    busy: usize,
    /// The class and the stop flag of each running job of `submit_yielding` that the pool did not stop yet.
    yielding: Vec<(Class, Arc<AtomicBool>)>,
}

impl<H> State<H> {
    /// After a new helper job of `class`: stops one running job of a lower class when each helper thread has work.
    fn make_way(&mut self, class: Class, helpers: usize) {
        if self.yielding.is_empty() {
            return;
        }
        let before = self.queue.iter().filter(|e| e.key.0.0 <= class).count();
        if self.busy + before > helpers
            && let Some(i) = self.yielding.iter().position(|y| y.0 > class)
        {
            self.yielding.swap_remove(i).1.store(true, Atomic::Relaxed);
        }
    }
}

struct Shared<H> {
    state: Mutex<State<H>>,
    /// The helper threads wait here.
    ready: Condvar,
    /// The extra source thread of a pool with N = 1 waits here.
    source_ready: Condvar,
}

impl<H> Shared<H> {
    /// A job never runs under the lock, so a poisoned lock still holds a consistent queue.
    fn lock(&self) -> MutexGuard<'_, State<H>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push_helper_job(
        self: &Arc<Self>,
        class: Class,
        helpers: usize,
        job: Job<H>,
    ) -> JobHandle<H> {
        let put = |s: &mut State<H>, e| {
            s.queue.push(e);
            s.make_way(class, helpers);
        };
        self.push(class, put, job)
    }

    fn push<J>(
        self: &Arc<Self>,
        class: Class,
        put: impl FnOnce(&mut State<H>, Entry<J>),
        job: J,
    ) -> JobHandle<H> {
        let mut state = self.lock();
        let key = (class, state.next);
        state.next += 1;
        let before = state.sources.len();
        put(
            &mut state,
            Entry {
                key: Reverse(key),
                job,
            },
        );
        let to_source_thread = state.source_thread && state.sources.len() != before;
        drop(state);
        if to_source_thread {
            self.source_ready.notify_one();
        } else {
            self.ready.notify_one();
        }
        JobHandle {
            key,
            shared: Arc::downgrade(self),
        }
    }
}

/// The pool. `H` is the helper that each thread owns. A pool for jobs with no helper has `H = ()`.
pub struct Pool<H = ()> {
    shared: Arc<Shared<H>>,
    threads: Vec<JoinHandle<()>>,
    /// N.
    helpers: usize,
}

/// Identifies one submitted job.
pub struct JobHandle<H = ()> {
    /// The class and the sequence number. `set_class` changes the class.
    key: (Class, u64),
    shared: Weak<Shared<H>>,
}

impl<H> JobHandle<H> {
    /// Removes the job from the queue. Returns `false` when the job already started or the pool is gone.
    /// A started closure runs to its end. Its helper can have a stop of its own.
    pub fn cancel(&self) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let mut state = shared.lock();
        let before = state.queue.len() + state.sources.len();
        // `retain` drops the closure of the job under the pool lock. The drop of a closure must not use the pool.
        state.queue.retain(|e| e.key.0 != self.key);
        state.sources.retain(|e| e.key.0 != self.key);
        state.queue.len() + state.sources.len() != before
    }

    /// Gives a queued job another class. The job keeps its sequence number, so a job that goes back to its old
    /// class gets its old place again. A source job stays a source job. Returns `false` when the job already
    /// started or the pool is gone.
    pub fn set_class(&mut self, class: Class) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let mut state = shared.lock();
        let state = &mut *state;
        let hit = set_class(&mut state.queue, self.key, class)
            || set_class(&mut state.sources, self.key, class);
        if hit {
            self.key.0 = class;
        }
        hit
    }
}

impl Pool {
    /// Starts exactly `threads` worker threads with no helper.
    pub fn new(threads: NonZero<usize>) -> Result<Self, Error> {
        Self::with_helpers(vec![(); threads.get()])
    }

    /// A pool for `cpus` logical CPUs, with `worker_count(cpus)` threads.
    pub fn for_cpus(cpus: NonZero<usize>) -> Result<Self, Error> {
        Self::new(worker_count(cpus))
    }

    /// A pool for the CPU count of `std::thread::available_parallelism`, or 1 CPU when it fails.
    pub fn from_system() -> Result<Self, Error> {
        Self::for_cpus(system_cpus())
    }
}

/// Gives the calling thread the lowest CPU class, for long work in the background. The I/O class of Linux follows it. The
/// thread never gets its old class back, so call it only on a thread of its own.
pub fn lowest_priority() {
    // For Linux, the process id 0 is the calling thread.
    if let Err(e) = rustix::process::setpriority_process(None, 19) {
        log(Level::Debug, "pool", &format!("no low priority: {e}"));
    }
}

/// The CPU count of `std::thread::available_parallelism`, or 1 CPU when it fails.
pub fn system_cpus() -> NonZero<usize> {
    std::thread::available_parallelism().unwrap_or(NonZero::<usize>::MIN)
}

impl<H: Send + 'static> Pool<H> {
    /// Starts one worker thread for each helper. Each thread owns its helper, so at most `helpers.len()` helpers
    /// are busy. Use `worker_count` for the length. With one helper, the pool also starts one thread with no helper
    /// for the source jobs.
    pub fn with_helpers(helpers: Vec<H>) -> Result<Self, Error> {
        if helpers.is_empty() {
            return Err(Error::new(Kind::Spawn, "a pool needs at least one thread"));
        }
        let n = helpers.len();
        let mut pool = Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    queue: BinaryHeap::new(),
                    sources: BinaryHeap::new(),
                    next: 0,
                    stop: false,
                    busy_sources: 0,
                    sources_max: n - 1,
                    source_thread: n == 1,
                    busy: 0,
                    yielding: Vec::new(),
                }),
                ready: Condvar::new(),
                source_ready: Condvar::new(),
            }),
            threads: Vec::with_capacity(n + 1),
            helpers: n,
        };
        let spawn = |name: String, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.clone())
                .spawn(f)
                .map_err(|e| Error::new(Kind::Spawn, format!("cannot start {name}: {e}")))
        };
        for (i, mut helper) in helpers.into_iter().enumerate() {
            let shared = Arc::clone(&pool.shared);
            let t = spawn(
                format!("pool-{i}"),
                Box::new(move || work(&shared, Some(&mut helper))),
            )?;
            pool.threads.push(t);
        }
        if n == 1 {
            let shared = Arc::clone(&pool.shared);
            let t = spawn("pool-sources".into(), Box::new(move || work(&shared, None)))?;
            pool.threads.push(t);
        }
        Ok(pool)
    }

    /// N: the count of helper threads. The extra source thread of a pool with N = 1 is not in this count.
    pub fn threads(&self) -> usize {
        self.helpers
    }

    /// Queues a job that needs no helper and reads an import source, for example import hashing and copying. Below
    /// `VisibleThumbnail`, at most N - 1 such jobs run at the same time. With N = 1, the extra source thread runs
    /// them one at a time.
    pub fn submit(&self, class: Class, job: impl FnOnce() + Send + 'static) -> JobHandle<H> {
        if class == Class::VisibleThumbnail {
            return self.shared.push(
                class,
                |s, e| s.queue.push(e),
                Box::new(move |_: &mut H| job()) as Job<H>,
            );
        }
        (self.shared).push(class, |s, e| s.sources.push(e), Box::new(job) as SourceJob)
    }

    /// Queues a job that gets the helper of the thread that runs it.
    pub fn submit_with(
        &self,
        class: Class,
        job: impl FnOnce(&mut H) + Send + 'static,
    ) -> JobHandle<H> {
        (self.shared).push_helper_job(class, self.helpers, Box::new(job))
    }

    /// Runs `open` as a source job, and then `job` with its result as a helper job of `class`. Thus an open that hangs holds no
    /// thread that the thumbnails need. Without a result, `job` does not run. The handle is the one of the source job.
    pub fn submit_after<T: Send + 'static>(
        &self,
        class: Class,
        open: impl FnOnce() -> Option<T> + Send + 'static,
        job: impl FnOnce(&mut H, T) + Send + 'static,
    ) -> JobHandle<H> {
        // Not the pool: its last owner waits for each thread, so a job must not own it.
        let (shared, helpers) = (Arc::downgrade(&self.shared), self.helpers);
        self.submit(Class::Import, move || {
            let Some(t) = open() else { return };
            if let Some(s) = shared.upgrade() {
                s.push_helper_job(class, helpers, Box::new(move |h| job(h, t)));
            }
        })
    }

    /// As [`Pool::submit_with`], for a long job that can start again later. The pool sets `stop` when a helper job of a
    /// higher class needs the thread. The job must then end soon.
    pub fn submit_yielding(
        &self,
        class: Class,
        stop: Arc<AtomicBool>,
        job: impl FnOnce(&mut H) + Send + 'static,
    ) -> JobHandle<H> {
        let shared = Arc::downgrade(&self.shared);
        self.submit_with(class, move |h| {
            let Some(s) = shared.upgrade() else { return };
            {
                let mut state = s.lock();
                // A higher job that came between the start of this one and this line.
                if state.queue.peek().is_some_and(|e| e.key.0.0 < class) {
                    stop.store(true, Atomic::Relaxed);
                } else {
                    state.yielding.push((class, Arc::clone(&stop)));
                }
            }
            let result = catch_unwind(AssertUnwindSafe(|| job(h)));
            (s.lock().yielding).retain(|e| !Arc::ptr_eq(&e.1, &stop));
            if let Err(e) = result {
                std::panic::resume_unwind(e);
            }
        })
    }
}

impl<H> Drop for Pool<H> {
    /// Drops the queued jobs and waits for the running jobs to end.
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.stop = true;
        // `clear` drops the closures of the jobs under the pool lock. The drop of a closure must not use the pool.
        state.queue.clear();
        state.sources.clear();
        drop(state);
        self.shared.ready.notify_all();
        self.shared.source_ready.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// The loop of a pool thread. `helper` is `None` on the extra source thread of a pool with N = 1: that thread runs
/// only source jobs.
fn work<H>(shared: &Shared<H>, mut helper: Option<&mut H>) {
    enum Run<H> {
        Helper(Entry<Job<H>>),
        Source(Entry<SourceJob>),
    }
    loop {
        let mut state = shared.lock();
        let run = loop {
            if state.stop {
                return;
            }
            // The highest job of the two queues; a source job only below the limit.
            let take_source = match (&helper, state.queue.peek(), state.sources.peek()) {
                (None, _, s) => s.is_some(),
                (Some(_), q, Some(s)) => {
                    !state.source_thread
                        && state.busy_sources < state.sources_max
                        && q.is_none_or(|q| s.key > q.key)
                }
                (Some(_), _, None) => false,
            };
            if take_source {
                state.busy_sources += usize::from(helper.is_some());
                state.busy += usize::from(helper.is_some());
                break Run::Source(state.sources.pop().expect("peeked"));
            }
            if helper.is_some()
                && let Some(e) = state.queue.pop()
            {
                state.busy += 1;
                break Run::Helper(e);
            }
            let cv = if helper.is_some() {
                &shared.ready
            } else {
                &shared.source_ready
            };
            state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
        };
        drop(state);
        let source = matches!(run, Run::Source(_));
        let (key, result) = match run {
            Run::Helper(e) => {
                let h = helper.as_deref_mut().expect("a helper thread");
                (e.key.0, catch_unwind(AssertUnwindSafe(|| (e.job)(h))))
            }
            Run::Source(e) => (e.key.0, catch_unwind(AssertUnwindSafe(e.job))),
        };
        let (class, seq) = key;
        if result.is_err() {
            log(
                Level::Error,
                "pool",
                &format!("job {seq} of class {class:?} panicked"),
            );
        }
        // This thread takes the next job itself, so no other thread needs a wake-up.
        if helper.is_some() {
            let mut state = shared.lock();
            state.busy -= 1;
            state.busy_sources -= usize::from(source);
        }
    }
}
