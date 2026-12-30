//! IT-ARC-030: the pool never runs more than N jobs at the same time, with N = max(1, floor(cpus / 4)).

use std::num::NonZero;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use vernicia_core::pool::{Class, Pool, worker_count};

const CLASSES: [Class; 6] = [
    Class::VisibleThumbnail,
    Class::Neighbour,
    Class::Import,
    Class::StoredPreview,
    Class::Preload,
    Class::Ai,
];
/// A guard against a hang. No test waits for this time when the pool works.
const LIMIT: Duration = Duration::from_secs(30);
/// After `target` jobs run at the same time, each job stays this long or until a job above `target`
/// starts. An extra worker takes a queued job in this window. A correct pool passes for any value.
const WINDOW: Duration = Duration::from_millis(20);

fn nz(n: usize) -> NonZero<usize> {
    NonZero::new(n).expect("non-zero")
}

/// The most jobs that run at the same time in a pool with `n` helpers: n. With one helper, the extra source thread
/// runs one source job next to the helper thread.
fn most_jobs(n: usize) -> usize {
    if n == 1 { 2 } else { n }
}

#[derive(Default)]
struct Count {
    running: usize,
    max: usize,
    done: usize,
}

/// Submits `jobs` jobs of all classes. Each job holds its worker until `target` jobs ran at the same time,
/// and then for `WINDOW`, so a pool with more than `target` threads shows a maximum above `target`.
/// Returns the maximum.
fn max_running(pool: &Pool, jobs: usize, target: usize) -> usize {
    let state = Arc::new((Mutex::new(Count::default()), Condvar::new()));
    for i in 0..jobs {
        let state = Arc::clone(&state);
        pool.submit(CLASSES[i % CLASSES.len()], move || {
            let (m, cv) = &*state;
            let mut c = m.lock().unwrap();
            c.running += 1;
            c.max = c.max.max(c.running);
            cv.notify_all();
            let (c, _) = cv.wait_timeout_while(c, LIMIT, |c| c.max < target).unwrap();
            let (mut c, _) = cv
                .wait_timeout_while(c, WINDOW, |c| c.max <= target)
                .unwrap();
            c.running -= 1;
            c.done += 1;
            cv.notify_all();
        });
    }
    let (m, cv) = &*state;
    let (c, t) = cv
        .wait_timeout_while(m.lock().unwrap(), LIMIT, |c| c.done < jobs)
        .unwrap();
    assert!(!t.timed_out(), "jobs did not finish: {} of {jobs}", c.done);
    c.max
}

#[test]
fn worker_count_formula() {
    for (cpus, n) in [
        (1, 1),
        (3, 1),
        (4, 1),
        (7, 1),
        (8, 2),
        (15, 3),
        (16, 4),
        (64, 16),
    ] {
        assert_eq!(worker_count(nz(cpus)).get(), n, "cpus {cpus}");
    }
}

#[test]
fn busy_workers_never_exceed_n_for_3_8_16_cpus() {
    for (cpus, n) in [(3, 1), (8, 2), (16, 4)] {
        let pool = Pool::for_cpus(nz(cpus)).expect("pool");
        assert_eq!(pool.threads(), n);
        assert_eq!(
            max_running(&pool, 20 * n, most_jobs(n)),
            most_jobs(n),
            "cpus {cpus}"
        );
    }
}

#[test]
fn the_probe_sees_one_thread_above_n() {
    for n in [1, 2, 4] {
        let pool = Pool::new(nz(n + 1)).expect("pool");
        assert_eq!(max_running(&pool, 20 * n, n), n + 1, "n {n}");
    }
}

#[test]
fn busy_workers_never_exceed_n_for_the_real_cpu_count() {
    let cpus = std::thread::available_parallelism().expect("cpu count");
    let n = worker_count(cpus).get();
    let pool = Pool::from_system().expect("pool");
    assert_eq!(pool.threads(), n);
    assert_eq!(max_running(&pool, 20 * n, most_jobs(n)), most_jobs(n));
}

/// Holds the only worker of a one-thread pool until the returned sender sends.
fn block_worker(pool: &Pool) -> mpsc::Sender<()> {
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let (started_tx, started_rx) = mpsc::channel();
    pool.submit(Class::VisibleThumbnail, move || {
        started_tx.send(()).unwrap();
        let _ = gate_rx.recv_timeout(LIMIT);
    });
    started_rx.recv_timeout(LIMIT).expect("blocker started");
    gate_tx
}

#[test]
fn queue_runs_by_class_then_by_submit_order() {
    let pool = Pool::new(nz(1)).expect("pool");
    let gate = block_worker(&pool);
    let (tx, rx) = mpsc::channel();
    let order = [
        (Class::Ai, "ai"),
        (Class::Preload, "preload"),
        (Class::StoredPreview, "preview"),
        (Class::Import, "import-1"),
        (Class::VisibleThumbnail, "thumb-1"),
        (Class::Import, "import-2"),
        (Class::VisibleThumbnail, "thumb-2"),
    ];
    // Helper jobs: with N = 1, the extra thread would run the source jobs of `submit` at once.
    for (class, name) in order {
        let tx = tx.clone();
        pool.submit_with(class, move |_: &mut ()| tx.send(name).unwrap());
    }
    gate.send(()).unwrap();
    let got: Vec<_> = (0..order.len())
        .map(|_| rx.recv_timeout(LIMIT).expect("job ran"))
        .collect();
    assert_eq!(
        got,
        [
            "thumb-1", "thumb-2", "import-1", "import-2", "preview", "preload", "ai"
        ]
    );
}

#[test]
fn cancel_removes_a_queued_job() {
    let pool = Pool::new(nz(1)).expect("pool");
    let gate = block_worker(&pool);
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    let cancelled = pool.submit_with(Class::Import, move |_: &mut ()| {
        tx2.send("cancelled").unwrap()
    });
    pool.submit_with(Class::Ai, move |_: &mut ()| tx.send("last").unwrap());
    assert!(cancelled.cancel());
    assert!(!cancelled.cancel(), "a second cancel finds nothing");
    gate.send(()).unwrap();
    // The Ai job has the lowest class, so it runs after each other queued job.
    assert_eq!(rx.recv_timeout(LIMIT), Ok("last"));
}

#[test]
fn cancel_after_the_start_returns_false() {
    let pool = Pool::new(nz(1)).expect("pool");
    let (tx, rx) = mpsc::channel();
    let h = pool.submit(Class::Import, move || tx.send(()).unwrap());
    rx.recv_timeout(LIMIT).expect("job ran");
    assert!(!h.cancel());
}

#[test]
fn a_panic_in_a_job_keeps_the_worker() {
    let pool = Pool::new(nz(1)).expect("pool");
    pool.submit(Class::Import, || panic!("job panic for the test"));
    let (tx, rx) = mpsc::channel();
    pool.submit(Class::Import, move || tx.send(()).unwrap());
    assert_eq!(rx.recv_timeout(LIMIT), Ok(()));
}

/// A helper that counts the busy helpers of all pool threads, as `max_running` counts the jobs.
struct CountingHelper {
    id: usize,
    busy: bool,
}

/// IT-ARC-030 with helpers: a flood of helper jobs and plain jobs of all classes. At most N helpers are busy at the
/// same time, and each helper runs one job at a time. Control: `the_probe_sees_one_helper_above_n`.
fn max_busy_helpers(pool: &Pool<CountingHelper>, jobs: usize, target: usize) -> usize {
    let state = Arc::new((Mutex::new(Count::default()), Condvar::new()));
    for i in 0..jobs {
        let state = Arc::clone(&state);
        let class = CLASSES[i % CLASSES.len()];
        let hold = move |state: &(Mutex<Count>, Condvar)| {
            let (m, cv) = state;
            let mut c = m.lock().unwrap();
            c.running += 1;
            c.max = c.max.max(c.running);
            cv.notify_all();
            let (c, _) = cv.wait_timeout_while(c, LIMIT, |c| c.max < target).unwrap();
            let (mut c, _) = cv
                .wait_timeout_while(c, WINDOW, |c| c.max <= target)
                .unwrap();
            c.running -= 1;
            c.done += 1;
            cv.notify_all();
        };
        if i % 2 == 0 {
            pool.submit_with(class, move |h: &mut CountingHelper| {
                assert!(!h.busy, "helper {} got two jobs at once", h.id);
                h.busy = true;
                hold(&state);
                h.busy = false;
            });
        } else {
            pool.submit(class, move || hold(&state));
        }
    }
    let (m, cv) = &*state;
    let (c, t) = cv
        .wait_timeout_while(m.lock().unwrap(), LIMIT, |c| c.done < jobs)
        .unwrap();
    assert!(!t.timed_out(), "jobs did not finish: {} of {jobs}", c.done);
    c.max
}

fn helpers(n: usize) -> Vec<CountingHelper> {
    (0..n)
        .map(|id| CountingHelper { id, busy: false })
        .collect()
}

#[test]
fn busy_helpers_never_exceed_n_under_a_mixed_flood() {
    for cpus in [3, 8, 16] {
        let n = worker_count(nz(cpus)).get();
        let pool = Pool::with_helpers(helpers(n)).expect("pool");
        assert_eq!(pool.threads(), n);
        assert_eq!(
            max_busy_helpers(&pool, 40 * n, most_jobs(n)),
            most_jobs(n),
            "cpus {cpus}"
        );
    }
}

#[test]
fn the_probe_sees_one_helper_above_n() {
    for n in [1, 2, 4] {
        let pool = Pool::with_helpers(helpers(n + 1)).expect("pool");
        assert_eq!(max_busy_helpers(&pool, 40 * n, n), n + 1, "n {n}");
    }
}

#[test]
fn a_pool_needs_a_helper() {
    assert!(Pool::<CountingHelper>::with_helpers(Vec::new()).is_err());
}

/// A source that hangs in its open holds no thumbnail, and its helper job runs after the open. An open with no file runs no
/// helper job. The drop of the pool ends while an open runs in it.
#[test]
fn a_hung_open_stops_no_thumbnail() {
    for n in [1, 2, 4] {
        let pool = Pool::with_helpers(helpers(n)).expect("pool");
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (tx, rx) = mpsc::channel();
        for i in 0..2 * n + 2 {
            let (g, tx) = (Arc::clone(&gate), tx.clone());
            let open = move || {
                drop(g.1.wait_while(g.0.lock().unwrap(), |go| !*go).unwrap());
                (i > 0).then_some(i)
            };
            pool.submit_after(Class::VisibleThumbnail, open, move |_, i| {
                tx.send(i).unwrap();
            });
        }
        let other = tx.clone();
        pool.submit_with(Class::VisibleThumbnail, move |_| other.send(100).unwrap());
        assert_eq!(rx.recv_timeout(LIMIT), Ok(100), "n {n}");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let mut done: Vec<_> = (0..2 * n + 1)
            .map(|_| rx.recv_timeout(LIMIT).expect("a job after its open"))
            .collect();
        done.sort();
        assert_eq!(done, (1..2 * n + 2).collect::<Vec<_>>());
        drop(pool);
    }
}

/// A helper job of a higher class overtakes the queued helper jobs of lower classes, and each job gets the helper of
/// its thread.
#[test]
fn helper_jobs_run_by_class() {
    let pool = Pool::with_helpers(helpers(1)).expect("pool");
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let (started_tx, started_rx) = mpsc::channel();
    pool.submit_with(Class::Ai, move |_: &mut CountingHelper| {
        started_tx.send(()).unwrap();
        let _ = gate_rx.recv_timeout(LIMIT);
    });
    started_rx.recv_timeout(LIMIT).expect("blocker started");
    let (tx, rx) = mpsc::channel();
    for (class, name) in [
        (Class::Ai, "ai"),
        (Class::Preload, "preload"),
        (Class::Import, "import"),
        (Class::Neighbour, "neighbour"),
        (Class::StoredPreview, "preview"),
        (Class::VisibleThumbnail, "thumb"),
    ] {
        let tx = tx.clone();
        pool.submit_with(class, move |h: &mut CountingHelper| {
            tx.send((name, h.id)).unwrap()
        });
    }
    gate_tx.send(()).unwrap();
    let got: Vec<_> = (0..6)
        .map(|_| rx.recv_timeout(LIMIT).expect("job ran"))
        .collect();
    assert_eq!(
        got,
        [
            ("thumb", 0),
            ("neighbour", 0),
            ("import", 0),
            ("preview", 0),
            ("preload", 0),
            ("ai", 0)
        ]
    );
}

/// With N = 2, import source jobs (no helper) that hang hold only one thread: the other thread stays free for a
/// visible thumbnail. Control: the second source job runs only after the first ends.
#[test]
fn a_visible_job_runs_while_imports_hang() {
    let pool = Pool::new(nz(2)).expect("pool");
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let (started_tx, started_rx) = mpsc::channel();
    for i in 0..2 {
        let (gate, started) = (Arc::clone(&gate_rx), started_tx.clone());
        pool.submit(Class::Import, move || {
            started.send(i).unwrap();
            let _ = gate.lock().unwrap().recv();
        });
    }
    assert_eq!(started_rx.recv_timeout(LIMIT), Ok(0));
    let (tx, rx) = mpsc::channel();
    pool.submit(Class::VisibleThumbnail, move || tx.send(()).unwrap());
    assert_eq!(
        rx.recv_timeout(LIMIT),
        Ok(()),
        "the visible job ran while the import hangs"
    );
    assert!(started_rx.try_recv().is_err(), "only one import runs");
    gate_tx.send(()).unwrap();
    assert_eq!(started_rx.recv_timeout(LIMIT), Ok(1));
    drop(gate_tx);
}

/// Helper jobs of a class below `VisibleThumbnail` (thumbnails of library files) use all N threads at once: the
/// limit applies only to source jobs.
#[test]
fn helper_jobs_of_a_low_class_use_all_threads() {
    let n = 2;
    let pool = Pool::with_helpers(helpers(n)).expect("pool");
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let (started_tx, started_rx) = mpsc::channel();
    for _ in 0..n {
        let (gate, started) = (Arc::clone(&gate_rx), started_tx.clone());
        pool.submit_with(Class::Import, move |h: &mut CountingHelper| {
            started.send(h.id).unwrap();
            // Only one job can hold the gate lock; the other job already sent its start.
            let _ = gate.lock().unwrap().recv();
        });
    }
    for _ in 0..n {
        started_rx
            .recv_timeout(LIMIT)
            .expect("each helper job runs at the same time");
    }
    drop(gate_tx);
}

/// With N = 1, an import source job (no helper) that hangs runs on the extra source thread: the helper thread stays
/// free, and a visible thumbnail runs. Control: the second source job runs only after the first ends.
#[test]
fn with_one_helper_a_visible_job_runs_while_a_source_hangs() {
    let pool = Pool::with_helpers(helpers(1)).expect("pool");
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let (started_tx, started_rx) = mpsc::channel();
    for i in 0..2 {
        let (gate, started) = (Arc::clone(&gate_rx), started_tx.clone());
        pool.submit(Class::Import, move || {
            started.send(i).unwrap();
            let _ = gate.lock().unwrap().recv();
        });
    }
    assert_eq!(started_rx.recv_timeout(LIMIT), Ok(0));
    let (tx, rx) = mpsc::channel();
    pool.submit_with(Class::VisibleThumbnail, move |h: &mut CountingHelper| {
        tx.send(h.id).unwrap()
    });
    assert_eq!(
        rx.recv_timeout(LIMIT),
        Ok(0),
        "the helper ran a visible thumbnail while the source hangs"
    );
    assert!(started_rx.try_recv().is_err(), "only one source job runs");
    gate_tx.send(()).unwrap();
    assert_eq!(started_rx.recv_timeout(LIMIT), Ok(1));
    drop(gate_tx);
}

/// `set_class` moves a queued job to another class. A job that goes back to its old class gets its old place, because
/// it keeps its sequence number. Control: `set_class` of a running job returns `false`.
#[test]
fn set_class_moves_a_queued_job() {
    let pool = Pool::with_helpers(helpers(1)).expect("pool");
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let (started_tx, started_rx) = mpsc::channel();
    let mut running = pool.submit_with(Class::Import, move |_: &mut CountingHelper| {
        started_tx.send(()).unwrap();
        let _ = gate_rx.recv_timeout(LIMIT);
    });
    started_rx.recv_timeout(LIMIT).expect("blocker started");
    assert!(!running.set_class(Class::VisibleThumbnail));
    let (tx, rx) = mpsc::channel();
    let mut jobs: Vec<_> = ["a", "b", "c", "d"]
        .into_iter()
        .map(|name| {
            let tx = tx.clone();
            pool.submit_with(Class::Import, move |_: &mut CountingHelper| {
                tx.send(name).unwrap()
            })
        })
        .collect();
    assert!(jobs[2].set_class(Class::VisibleThumbnail));
    assert!(jobs[1].set_class(Class::VisibleThumbnail));
    assert!(jobs[1].set_class(Class::Import));
    gate_tx.send(()).unwrap();
    let got: Vec<_> = (0..4)
        .map(|_| rx.recv_timeout(LIMIT).expect("job ran"))
        .collect();
    assert_eq!(got, ["c", "a", "b", "d"]);
}
