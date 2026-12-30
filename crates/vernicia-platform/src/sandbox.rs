//! The sandbox layers that a helper applies to itself before it reads input (ARC-010).
//!
//! Call `apply` from the main thread before the helper starts a thread or reads a request. The layers apply to the
//! calling thread and the threads that it starts later, so `apply` refuses a process with more than one thread.
//! It also refuses an open fd above 3: such an fd could give the helper a path or a socket past the layers.
//!
//! A decoder that needs more threads gets them inside `apply`, after Landlock and before seccomp. Each new thread
//! inherits the layers of the main thread. Then the seccomp filter goes to all threads in one step, and it allows no
//! new thread. So no thread of the helper can be outside a layer.

use landlock::{
    ABI, Access, AccessFs, AccessNet, LandlockStatus, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use rustix::fs::{Dir, Mode, OFlags, open};
use rustix::process::{Resource, Rlimit, setrlimit};
use rustix::thread::{UnshareFlags, set_no_new_privs, unshare_unsafe};
use seccompiler::{
    SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
    TargetArch,
};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use vernicia_proto::{Layer, MIN_LANDLOCK_ABI, landlock_abi_ok};

/// The highest Landlock ABI that this build knows. On a kernel with an ABI from `MIN_LANDLOCK_ABI` up to this ABI,
/// the ruleset handles each right that the kernel knows. Below `MIN_LANDLOCK_ABI`, the Landlock layer fails.
const LANDLOCK_ABI: ABI = ABI::V10;

/// What the helper may do after `apply`.
#[derive(Clone, Copy, Debug)]
pub struct Policy<'a> {
    /// RLIMIT_AS in bytes.
    pub address_space: u64,
    /// RLIMIT_NOFILE. A request frame can carry up to `channel::MAX_FDS` fds.
    pub open_files: u64,
    /// Folders that the helper may read below (video role: the GStreamer plugin folders). Empty: no path opens
    /// (image role). When it is not empty, seccomp also allows `openat` for read and executable mappings.
    pub read_dirs: &'a [&'a Path],
    /// The threads of the helper for its whole life, with the main thread. The filter allows no other thread.
    pub threads: u8,
}

/// The result of `apply`, for `Hello`.
#[derive(Debug)]
pub struct Applied {
    /// The layers that applied, in the order of `apply`.
    pub layers: Vec<Layer>,
    /// The Landlock ABI that the ruleset used, 0 when Landlock did not apply.
    pub landlock_abi: u8,
    /// The threads that the kernel counted before the seccomp filter, with the main thread.
    pub threads: u8,
}

/// The sandbox is not complete. The main process sends no work.
#[derive(Debug)]
pub enum SandboxError {
    /// The process has this number of threads, not 1 before the layers or not `Policy::threads` before seccomp. The
    /// sandbox is not complete.
    Threads(usize),
    /// These fds above 3 are open. No layer applied.
    OpenFds(Vec<i32>),
    /// The process state could not be read, or the threads did not start. The sandbox is not complete.
    Check(io::Error),
    /// A required layer did not apply. The helper reports `applied` in `Hello`.
    Layers {
        applied: Applied,
        /// Each required layer that did not apply, with the reason.
        failed: Vec<(Layer, io::Error)>,
    },
}

/// Applies all layers of `policy`. The network namespace is best effort: it is in the list only when it applied.
/// A failed required layer does not stop the next layers.
///
/// `start` starts the other `policy.threads - 1` threads, and it returns when each one runs its own code: the filter
/// kills the process at a system call of a thread start. The threads must not end.
pub fn apply(
    policy: &Policy,
    start: impl FnOnce() -> io::Result<()>,
) -> Result<Applied, SandboxError> {
    match open_fds() {
        Ok(fds) if fds.iter().all(|&fd| fd <= 3) => {}
        Ok(fds) => return Err(SandboxError::OpenFds(fds)),
        Err(e) => return Err(SandboxError::Check(e)),
    }
    // Open until the last count: Landlock allows no open later.
    let mut tasks = tasks().map_err(SandboxError::Check)?;
    let mut expect = |want: usize| match count(&mut tasks) {
        Ok(n) if n == want => Ok(()),
        Ok(n) => Err(SandboxError::Threads(n)),
        Err(e) => Err(SandboxError::Check(e)),
    };
    expect(1)?;
    let mut layers = Vec::new();
    let mut failed = Vec::new();
    let mut layer = |l: Layer, r: io::Result<()>| match r {
        Ok(()) => layers.push(l),
        Err(e) => failed.push((l, e)),
    };
    layer(Layer::ClearedEnv, clear_env());
    // Before seccomp, which has no `unshare` in its allowlist, and before the other threads: the kernel refuses a new
    // user namespace to a process with more than one thread.
    if net_namespace().is_ok() {
        layer(Layer::NetNamespace, Ok(()));
    }
    // No core file, no ptrace or /proc/<pid>/mem access from other processes of the user, and the parent-death signal.
    layer(
        Layer::Rlimits,
        rlimits(policy.address_space, policy.open_files)
            .and_then(|()| not_dumpable())
            .and_then(|()| end_with_parent()),
    );
    layer(Layer::NoNewPrivs, no_new_privs());
    let mut landlock_abi = 0;
    let ll = landlock(policy.read_dirs).map(|abi| landlock_abi = abi);
    layer(Layer::Landlock, ll);
    // The new threads inherit each layer above. The namespace needs a process with one thread, so it comes before.
    start().map_err(SandboxError::Check)?;
    expect(policy.threads.into())?;
    drop(tasks);
    layer(Layer::Seccomp, seccomp(!policy.read_dirs.is_empty()));
    let applied = Applied {
        layers,
        landlock_abi,
        threads: policy.threads,
    };
    if failed.is_empty() {
        Ok(applied)
    } else {
        Err(SandboxError::Layers { applied, failed })
    }
}

/// The folder with one entry for each thread of this process.
fn tasks() -> io::Result<Dir> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(Dir::new(open("/proc/self/task", flags, Mode::empty())?)?)
}

/// The threads of this process now.
fn count(tasks: &mut Dir) -> io::Result<usize> {
    tasks.rewind();
    let mut n = 0;
    for entry in tasks {
        n += usize::from(!entry?.file_name().to_bytes().starts_with(b"."));
    }
    Ok(n)
}

/// The open fds, from /proc/self/fd, without the fd that reads the folder.
fn open_fds() -> io::Result<Vec<i32>> {
    use std::os::fd::AsRawFd;
    let dir = open(
        "/proc/self/fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let own = dir.as_raw_fd();
    let mut fds = Vec::new();
    for entry in Dir::new(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_str().map_err(io::Error::other)?;
        if let Ok(fd) = name.parse::<i32>()
            && fd != own
        {
            fds.push(fd);
        }
    }
    Ok(fds)
}

/// PR_SET_PDEATHSIG: the kernel sends SIGKILL to the helper when the thread that started it ends. After seccomp, no
/// call can change this. When that thread ended before this call, the channel is closed, and the send of `Hello` ends
/// the helper. The signal ends each thread of the helper, also after the end of its main thread.
fn end_with_parent() -> io::Result<()> {
    use rustix::process::{Signal, set_parent_process_death_signal};
    set_parent_process_death_signal(Some(Signal::KILL))?;
    Ok(())
}

/// PR_SET_DUMPABLE 0: no core file, and only a process with CAP_SYS_PTRACE can read the memory of the helper.
pub fn not_dumpable() -> io::Result<()> {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    Ok(())
}

/// Each block of 1 MiB or more goes back to the kernel at its free. By default, glibc raises this limit up to 32 MiB, and the
/// pixels of a closed locked picture then stay in the heap of a thread. `malloc_trim` does not free the end of such a heap.
/// Call it before the first thread.
#[allow(unsafe_code)]
pub fn free_large_blocks() {
    #[cfg(target_env = "gnu")]
    // SAFETY: the function only sets a parameter of the allocator.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
    }
}

/// PR_SET_DUMPABLE. 0: as [`not_dumpable`]. 1 is the normal state, in which the portal can read `/proc/<pid>/root`.
pub fn set_dumpable(on: bool) -> io::Result<()> {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};
    if !on {
        return not_dumpable();
    }
    set_dumpable_behavior(DumpableBehavior::Dumpable)?;
    Ok(())
}

/// Ends this process at once, with no handler and no core file. The end of a process that has a secret must not wait for
/// a thread that hangs.
pub fn end_now() -> ! {
    let _ = rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    // The signal did not work.
    std::process::abort()
}

/// RLIMIT_CORE 0: the kernel writes no core file of this process and of the processes that it starts.
pub fn no_core_file() -> io::Result<()> {
    let zero = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    setrlimit(Resource::Core, zero)?;
    Ok(())
}

/// PR_SET_NO_NEW_PRIVS: no exec gains privileges. Landlock and seccomp need it.
pub fn no_new_privs() -> io::Result<()> {
    set_no_new_privs(true)?;
    Ok(())
}

/// RLIMIT_AS, RLIMIT_FSIZE=0, RLIMIT_NOFILE and RLIMIT_CORE=0, each with the hard limit equal to the soft limit.
///
/// RLIMIT_FSIZE=0 stops each `write` and `ftruncate` that grows a regular file or a memfd: the kernel sends
/// SIGXFSZ, which ends the process. Output goes through a `MAP_SHARED` mapping of a memfd that the main process
/// sized. Stderr must be a pipe, not a regular file.
pub fn rlimits(address_space: u64, open_files: u64) -> io::Result<()> {
    let limit = |n: u64| Rlimit {
        current: Some(n),
        maximum: Some(n),
    };
    setrlimit(Resource::As, limit(address_space))?;
    setrlimit(Resource::Fsize, limit(0))?;
    setrlimit(Resource::Nofile, limit(open_files))?;
    setrlimit(Resource::Core, limit(0))?;
    Ok(())
}

/// Removes each environment variable. A decoder library then reads no configuration from the environment.
/// Refuses a process with more than one thread.
pub fn clear_env() -> io::Result<()> {
    match count(&mut tasks()?)? {
        1 => {}
        n => return Err(io::Error::other(format!("{n} threads"))),
    }
    let keys: Vec<_> = std::env::vars_os().map(|(k, _)| k).collect();
    for k in keys {
        // SAFETY: the process has one thread (checked above), so no other thread reads the environment.
        #[expect(unsafe_code)]
        unsafe {
            std::env::remove_var(k)
        };
    }
    match std::env::vars_os().next() {
        None => Ok(()),
        Some((k, _)) => Err(io::Error::other(format!("{} remains", k.display()))),
    }
}

/// A new user namespace and a new network namespace. The new network namespace has only a loopback interface,
/// and it is down. This fails when the system does not allow user namespaces.
pub fn net_namespace() -> io::Result<()> {
    // SAFETY: the flags do not include CLONE_FILES, so the fd table stays shared as before.
    #[expect(unsafe_code)]
    unsafe { unshare_unsafe(UnshareFlags::NEWUSER | UnshareFlags::NEWNET) }?;
    Ok(())
}

/// Landlock with all file and network rights handled and the abstract socket and signal scopes. Each folder in
/// `read_dirs` gets the read rights below it. With no folder, no path open succeeds. Returns the ABI that the
/// ruleset used: the lower of the kernel ABI and `LANDLOCK_ABI`. Fails when that ABI is below `MIN_LANDLOCK_ABI`.
pub fn landlock(read_dirs: &[&Path]) -> io::Result<u8> {
    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(LANDLOCK_ABI))
        .and_then(|r| r.handle_access(AccessNet::from_all(LANDLOCK_ABI)))
        .and_then(|r| r.scope(Scope::from_all(LANDLOCK_ABI)))
        .and_then(|r| r.create())
        .map_err(io::Error::other)?;
    for dir in read_dirs {
        let fd = PathFd::new(dir).map_err(io::Error::other)?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, AccessFs::from_read(LANDLOCK_ABI)))
            .map_err(io::Error::other)?;
    }
    let status = ruleset.restrict_self().map_err(io::Error::other)?;
    let abi = effective_abi(status.landlock)?;
    match status.ruleset {
        RulesetStatus::FullyEnforced | RulesetStatus::PartiallyEnforced => Ok(abi),
        ruleset => Err(io::Error::other(format!("not enforced: {ruleset:?}"))),
    }
}

/// The ABI that the ruleset used. An error when Landlock is not available or the ABI is below `MIN_LANDLOCK_ABI`:
/// then the abstract-socket and signal scopes do not apply.
fn effective_abi(status: LandlockStatus) -> io::Result<u8> {
    let abi = match status {
        LandlockStatus::Available { effective_abi, .. } => effective_abi as u8,
        _ => 0,
    };
    if landlock_abi_ok(abi) {
        Ok(abi)
    } else {
        Err(io::Error::other(format!(
            "Landlock ABI {abi} ({status:?}), the minimum is {MIN_LANDLOCK_ABI} (Linux 6.12)"
        )))
    }
}

/// The Landlock ABI of the running kernel, 0 when Landlock is not built in or not enabled. The main process uses it
/// to tell the owner that the helpers cannot start.
pub fn kernel_abi() -> u8 {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_ulong = 1;
    // SAFETY: with a null attribute pointer, size 0 and LANDLOCK_CREATE_RULESET_VERSION, the kernel reads no memory
    // and makes no ruleset. It returns the ABI version or -1.
    #[expect(unsafe_code)]
    let v = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    u8::try_from(v.max(0)).unwrap_or(u8::MAX)
}

/// The system calls of a helper after `apply`, for each thread. No `socket`, `connect`, `open`, `execve`, `clone`,
/// `ptrace`, `kill`, `prctl` or `unshare`. A call outside the list kills the process.
///
/// `newfstatat` and `statx` also accept a path. A condition on AT_EMPTY_PATH does not stop that: the kernel
/// resolves a path that is not empty also with AT_EMPTY_PATH. Landlock does not control stat. So the helper sees
/// the existence and the metadata (size, mode, times) of each path, and which PIDs exist (`/proc/<pid>`). It reads
/// no file content.
const ALLOWED: &[libc::c_long] = &[
    libc::SYS_read,
    libc::SYS_readv,
    libc::SYS_pread64,
    libc::SYS_write,
    libc::SYS_writev,
    libc::SYS_lseek,
    libc::SYS_close,
    libc::SYS_fstat,
    libc::SYS_newfstatat,
    libc::SYS_statx,
    libc::SYS_recvmsg,
    libc::SYS_sendmsg,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_madvise,
    libc::SYS_brk,
    libc::SYS_futex,
    libc::SYS_sched_yield,
    libc::SYS_getrandom,
    libc::SYS_clock_gettime,
    libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep,
    libc::SYS_restart_syscall,
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigaction,
    libc::SYS_sigaltstack,
    libc::SYS_getpid,
    libc::SYS_gettid,
    libc::SYS_exit,
    libc::SYS_exit_group,
];

/// Write and create flags of `openat`. `O_TMPFILE` without its `O_DIRECTORY` part, so a folder open stays allowed.
const OPEN_WRITE_FLAGS: libc::c_int = libc::O_WRONLY
    | libc::O_RDWR
    | libc::O_CREAT
    | libc::O_TRUNC
    | (libc::O_TMPFILE & !libc::O_DIRECTORY);

/// The `fcntl` commands of a helper. Each other command kills the process. F_SETOWN, F_SETSIG and F_SETFL with
/// O_ASYNC could make the kernel send a signal to any process of the user.
const FCNTL: &[libc::c_int] = &[
    // The close-on-exec flag (Rust std, rustix).
    libc::F_GETFD,
    libc::F_SETFD,
    // Read the status flags (rustix `Dir::read_from`).
    libc::F_GETFL,
    // `try_clone` of an fd (Rust std).
    libc::F_DUPFD_CLOEXEC,
    // The size seal check of `OutMap::new`.
    libc::F_GET_SEALS,
];

/// A seccomp allowlist that kills the process on any other call. `tgkill` only to this process and only with SIGABRT
/// (abort): the main process takes the end by some other signals for a signal of the user, not for a crash. No other
/// allowed call sends a signal that the caller chooses. `fcntl` only with a command of `FCNTL`.
/// `mmap` and `mprotect` without PROT_EXEC, unless `read_files`. With `read_files`, also `openat` without write
/// or create flags, and `getdents64`.
///
/// Without `read_files`, `std::thread::available_parallelism` works: a decoder can ask for the count of the CPUs. It calls
/// `sched_getaffinity` for its own thread (pid 0), and it opens the cgroup files. That open gives EACCES, and std goes on. An
/// `openat` with a write or create flag kills the process also then.
pub fn seccomp(read_files: bool) -> io::Result<()> {
    if !read_files {
        refuse_open()?;
    }
    let cond = |arg, op, value| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, value)
            .and_then(|c| SeccompRule::new(vec![c]))
            .map(|r| vec![r])
    };
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = ALLOWED.iter().map(|&n| (n, vec![])).collect();
    let no_exec = || cond(2, SeccompCmpOp::MaskedEq(libc::PROT_EXEC as u64), 0);
    let build = || -> Result<_, seccompiler::BackendError> {
        let pid = u64::from(std::process::id());
        let is = |arg, v| SeccompCondition::new(arg, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, v);
        let abort = SeccompRule::new(vec![is(0, pid)?, is(2, libc::SIGABRT as u64)?])?;
        rules.insert(libc::SYS_tgkill, vec![abort]);
        let fcntl = FCNTL
            .iter()
            .map(|&c| {
                SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, c as u64)
                    .and_then(|c| SeccompRule::new(vec![c]))
            })
            .collect::<Result<_, _>>()?;
        rules.insert(libc::SYS_fcntl, fcntl);
        if read_files {
            rules.insert(libc::SYS_mmap, vec![]);
            rules.insert(libc::SYS_mprotect, vec![]);
            rules.insert(libc::SYS_getdents64, vec![]);
        } else {
            rules.insert(libc::SYS_sched_getaffinity, cond(0, SeccompCmpOp::Eq, 0)?);
            rules.insert(libc::SYS_mmap, no_exec()?);
            rules.insert(libc::SYS_mprotect, no_exec()?);
        }
        // Without `read_files`, `refuse_open` answers the call that passes here.
        let write = OPEN_WRITE_FLAGS as u64;
        rules.insert(libc::SYS_openat, cond(2, SeccompCmpOp::MaskedEq(write), 0)?);
        Ok(rules)
    };
    let rules = build().map_err(io::Error::other)?;
    filter(rules, SeccompAction::KillProcess, SeccompAction::Allow)
}

/// A filter that answers each `openat` with EACCES: the kernel does not run it. It allows each other call, and the kernel
/// takes the strictest answer of all filters. So a call that [`seccomp`] kills stays a kill.
fn refuse_open() -> io::Result<()> {
    let rules = BTreeMap::from([(libc::SYS_openat, vec![])]);
    let eacces = SeccompAction::Errno(libc::EACCES as u32);
    filter(rules, SeccompAction::Allow, eacces)
}

/// Gives a filter to all threads: `matched` for a call of `rules`, else `other`.
fn filter(
    rules: BTreeMap<i64, Vec<SeccompRule>>,
    other: SeccompAction,
    matched: SeccompAction,
) -> io::Result<()> {
    let build = || -> Result<seccompiler::BpfProgram, seccompiler::BackendError> {
        let arch = TargetArch::try_from(std::env::consts::ARCH)?;
        SeccompFilter::new(rules, other, matched, arch)?.try_into()
    };
    let program = build().map_err(io::Error::other)?;
    seccompiler::apply_filter_all_threads(&program).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The minimum check with a faked kernel ABI: ABI 5 (Linux 6.10 and 6.11), ABI 1 and a kernel without Landlock fail,
    /// ABI 6 and later pass.
    #[test]
    fn landlock_minimum_abi() {
        let status = |abi| LandlockStatus::Available {
            effective_abi: abi,
            kernel_abi: None,
        };
        for low in [ABI::V1, ABI::V5] {
            let e = effective_abi(status(low)).unwrap_err().to_string();
            assert!(e.contains("minimum is 6 (Linux 6.12)"), "{e}");
        }
        for none in [LandlockStatus::NotEnabled, LandlockStatus::NotImplemented] {
            assert!(effective_abi(none).is_err(), "{none:?}");
        }
        assert_eq!(effective_abi(status(ABI::V6)).unwrap(), 6);
        assert_eq!(effective_abi(status(LANDLOCK_ABI)).unwrap(), 10);
        let newer = LandlockStatus::Available {
            effective_abi: LANDLOCK_ABI,
            kernel_abi: Some(11),
        };
        assert_eq!(effective_abi(newer).unwrap(), 10);
    }

    /// The ABI of the running kernel, from the landlock crate and from `kernel_abi`. A ruleset with one right
    /// restricts only a new thread, which then ends. `restrict_self` does not ask for LANDLOCK_RESTRICT_SELF_TSYNC,
    /// so the other test threads stay free.
    #[test]
    fn landlock_kernel_abi() {
        let status = std::thread::spawn(|| {
            Ruleset::default()
                .handle_access(AccessFs::Execute)
                .and_then(|r| r.create())
                .and_then(|r| r.restrict_self())
                .map(|s| s.landlock)
        })
        .join()
        .unwrap()
        .unwrap();
        let ours = kernel_abi();
        eprintln!("landlock crate: {status:?}; kernel_abi(): {ours}");
        let LandlockStatus::Available {
            effective_abi,
            kernel_abi,
        } = status
        else {
            panic!("Landlock is not available: {status:?}");
        };
        let crate_abi = kernel_abi.unwrap_or(effective_abi as i32);
        assert_eq!(i32::from(ours), crate_abi);
        assert!(landlock_abi_ok(ours), "kernel ABI {ours}");
    }
}
