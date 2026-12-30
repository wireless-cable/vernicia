//! `failpoint!("name")`: a stop point for the crash tests of the IT tier.
//!
//! The macro expands to `#[cfg(feature = "it")]` code. The cfg applies to the crate that calls the macro, so a
//! build of that crate without its feature `it` has no failpoint code and no failpoint name.
//!
//! Each crate that calls `failpoint!` must declare `it = []` in its `[features]`. Without it, the lint
//! `unexpected_cfgs` warns at the macro, and the clippy gate (`-D warnings`) fails.
//!
//! With `it`, the process aborts at the failpoint when one of these names it:
//!
//! - The environment variable `VERNICIA_FAILPOINTS`, a comma-separated list. Use it for the main process.
//! - An argument `--it-failpoint=<name>`. Use it for a helper: the helper starts with a cleared environment. The
//!   parent adds [`arg`] to the helper command line.
//!
//! `<name>#<n>` stops at the time number `n` that the process comes to the failpoint. `<name>` alone is `<name>#1`.
//!
//! `hang:<name>` stops only the thread that comes to the failpoint, until the end of the process. It shows a disk that
//! gives no answer in the middle of a work. `slow:<name>` stops this thread for some seconds, so that a test can act
//! in the middle of a work.
//!
//! The process reads both once, at the first failpoint. Before the abort, it becomes not dumpable, so the abort
//! writes no core dump.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

/// The environment variable that names the active failpoints.
pub const ENV: &str = "VERNICIA_FAILPOINTS";
/// The argument prefix that names an active failpoint.
pub const ARG_PREFIX: &str = "--it-failpoint=";

/// Aborts the process when the failpoint `name` is active. Compiles to nothing without the feature `it` of the
/// crate that uses it.
#[macro_export]
macro_rules! failpoint {
    ($name:literal) => {{
        #[cfg(feature = "it")]
        $crate::hit($name);
    }};
}

/// The argument that activates the failpoint `name` in a helper.
pub fn arg(name: &str) -> String {
    format!("{ARG_PREFIX}{name}")
}

#[doc(hidden)]
pub fn hit(name: &str) {
    let hits = |prefix: &'static str| {
        let all = active()
            .iter()
            .filter(move |(n, ..)| n.strip_prefix(prefix) == Some(name));
        // Each one counts, also after a hit.
        all.filter(|(_, at, times)| times.fetch_add(1, Ordering::Relaxed) + 1 == *at)
            .count()
            > 0
    };
    if hits("slow:") {
        eprintln!("failpoint {name}: slow");
        std::thread::sleep(std::time::Duration::from_secs(4));
    }
    if hits("hang:") {
        eprintln!("failpoint {name}: hang");
        loop {
            std::thread::park();
        }
    }
    if hits("") {
        eprintln!("failpoint {name}: abort");
        let _ =
            rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
        std::process::abort();
    }
}

/// The names, the time number of each, and how often the process came to it.
type Active = Vec<(String, u32, AtomicU32)>;

fn active() -> &'static Active {
    static ACTIVE: OnceLock<Active> = OnceLock::new();
    ACTIVE.get_or_init(|| {
        let env = std::env::var(ENV).unwrap_or_default();
        let args = std::env::args_os().filter_map(|a| {
            a.to_str()
                .and_then(|a| a.strip_prefix(ARG_PREFIX))
                .map(str::to_owned)
        });
        env.split(',')
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .chain(args)
            .map(|n| match n.split_once('#') {
                Some((n, at)) => (
                    n.to_owned(),
                    at.parse().expect("a number"),
                    AtomicU32::new(0),
                ),
                None => (n, 1, AtomicU32::new(0)),
            })
            .collect()
    })
}
