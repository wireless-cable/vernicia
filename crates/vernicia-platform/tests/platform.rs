//! IT-ARC-010 (sandbox self-test), IT-ARC-011 (deadline and kill), the channel and the output buffers.
//!
//! This binary has no test harness: the sandbox layers need a process with one thread. The binary starts itself
//! again as the child (`child ...`). Each sandboxed try has a control: the same try in a child with no layer.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use vernicia_platform::channel::{Channel, ChannelError, Helper, MAX_FDS};
use vernicia_platform::helper::MAX_THREADS;
use vernicia_platform::outbuf::{OutBuf, OutMap, SEALS, SealError};
use vernicia_platform::sandbox::{self, Applied, Policy};
use vernicia_proto::{
    Bounded, Hello, Op, PROTO_VERSION, Payload, Reply, Request, Role, check_reply, encode,
};

const POLICY: Policy = Policy {
    address_space: 4 << 30,
    open_files: 256,
    read_dirs: &[],
    threads: 1,
};
/// The threads of a child with threads, with its main thread.
const THREADS: u8 = MAX_THREADS;
const SIGSYS: i32 = 31;
const SIGXFSZ: i32 = 25;
const SIGKILL: i32 = 9;
/// `F_SETSIG` of linux/fcntl.h. The libc crate does not export it.
const F_SETSIG: libc::c_int = 10;
const LONG: Duration = Duration::from_secs(20);

type TestResult = Result<(), String>;
type Test = (&'static str, fn() -> TestResult);

/// Test-name filters and `--list` are ignored: each run runs all tests.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("child") {
        child(args.leak()[1..].iter().map(String::as_str).collect());
        std::process::exit(0);
    }
    let tests: &[Test] = &[
        ("it_arc_010_connect", it_arc_010_connect),
        ("it_arc_010_open_write", it_arc_010_open_write),
        ("it_arc_010_execve", it_arc_010_execve),
        ("it_arc_010_file_write", it_arc_010_file_write),
        ("it_arc_010_hello_layers", it_arc_010_hello_layers),
        ("layer_landlock_no_open", layer_landlock_no_open),
        ("layer_landlock_read_dirs", layer_landlock_read_dirs),
        ("layer_rlimits_no_file_write", layer_rlimits_no_file_write),
        ("layer_seccomp_no_socket", layer_seccomp_no_socket),
        ("layer_seccomp_refuses_a_read", layer_seccomp_refuses_a_read),
        ("layer_net_namespace", layer_net_namespace),
        ("layer_cleared_env", layer_cleared_env),
        ("apply_refuses_threads", apply_refuses_threads),
        ("clear_env_refuses_threads", clear_env_refuses_threads),
        ("apply_refuses_open_fd", apply_refuses_open_fd),
        (
            "each_thread_is_in_the_sandbox",
            each_thread_is_in_the_sandbox,
        ),
        ("each_thread_has_landlock", each_thread_has_landlock),
        ("apply_counts_the_threads", apply_counts_the_threads),
        ("all_layers_noop", all_layers_noop),
        ("fcntl_setown_attack", fcntl_setown_attack),
        ("apply_not_dumpable", apply_not_dumpable),
        ("spawn_closes_fds", spawn_closes_fds),
        ("spawn_copies_no_page_tables", spawn_copies_no_page_tables),
        ("spawn_clears_env", spawn_clears_env),
        ("helper_fd_once", helper_fd_once),
        ("outmap_needs_size_seals", outmap_needs_size_seals),
        ("spawn_stderr_pipe", spawn_stderr_pipe),
        ("channel_fds_over_cap", channel_fds_over_cap),
        ("channel_frame_over_cap", channel_frame_over_cap),
        ("reply_with_fd_rejected", reply_with_fd_rejected),
        ("outbuf_seal", outbuf_seal),
        ("outbuf_mmap_write_sandboxed", outbuf_mmap_write_sandboxed),
        ("outbuf_busy_mapping", outbuf_busy_mapping),
        ("it_arc_011_deadline_kill", it_arc_011_deadline_kill),
        ("it_arc_011_closed_socket", it_arc_011_closed_socket),
    ];
    let mut failed = 0;
    for (name, test) in tests {
        match test() {
            Ok(()) => println!("test {name} ... ok"),
            Err(e) => {
                println!("test {name} ... FAILED: {e}");
                failed += 1;
            }
        }
    }
    println!("{} passed, {failed} failed", tests.len() - failed);
    if failed > 0 {
        std::process::exit(1);
    }
}

// ---- Parent side ----

fn tmp(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("platform");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn run_child(args: &[&str]) -> Output {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.arg("child").args(args).stdin(Stdio::null());
    // `apply` refuses an fd above 3. The test runner can pass more fds, for example a jobserver pipe.
    // SAFETY: close_range only closes fds of the child between fork and exec.
    #[expect(unsafe_code)]
    unsafe {
        cmd.pre_exec(
            || match libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            },
        )
    };
    cmd.output().unwrap()
}

/// The result line of a `try` child, or the signal or exit code when the child printed none.
fn outcome(o: &Output) -> String {
    let out = String::from_utf8_lossy(&o.stdout);
    let line = out.lines().find(|l| {
        ["SUCCEEDED", "FAILED", "SKIP"]
            .iter()
            .any(|p| l.starts_with(p))
    });
    match (line, o.status.signal()) {
        (Some(l), _) => l.to_owned(),
        (None, Some(s)) => format!("signal {s}"),
        (None, None) => format!("exit {:?}", o.status.code()),
    }
}

/// Runs `op` in a sandboxed child (`layers`) and in a control child with no layer. The control must succeed and
/// the sandboxed try must end as `want`.
fn sandboxed_fails(layers: &str, op: &[&str], want: &str) -> TestResult {
    thread_fails(layers, "none", op, want)
}

/// As [`sandboxed_fails`], with the layers of the control.
fn thread_fails(layers: &str, free: &str, op: &[&str], want: &str) -> TestResult {
    let mut control = vec!["try", free];
    control.extend(op);
    let got = outcome(&run_child(&control));
    if got != "SUCCEEDED" {
        return Err(format!("control: {got}"));
    }
    let mut args = vec!["try", layers];
    args.extend(op);
    let got = outcome(&run_child(&args));
    if got.starts_with(want) {
        println!("  {layers} {op:?}: {got} (control: SUCCEEDED)");
        Ok(())
    } else {
        Err(format!("{layers} {op:?}: {got}, want {want}"))
    }
}

fn listener() -> (TcpListener, String) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port().to_string();
    (l, port)
}

fn it_arc_010_connect() -> TestResult {
    let (_l, port) = listener();
    sandboxed_fails("all", &["connect", &port], &format!("signal {SIGSYS}"))
}

fn it_arc_010_open_write() -> TestResult {
    let path = tmp("open-write");
    let path = path.to_str().unwrap();
    sandboxed_fails("all", &["open-write", path], &format!("signal {SIGSYS}"))
}

fn it_arc_010_execve() -> TestResult {
    sandboxed_fails("all", &["execve"], &format!("signal {SIGSYS}"))
}

fn it_arc_010_file_write() -> TestResult {
    let path = tmp("file-write");
    let path = path.to_str().unwrap();
    sandboxed_fails("all", &["file-write", path], &format!("signal {SIGXFSZ}"))
}

/// The `Hello` of a sandboxed helper names each required layer and passes `check_reply`.
fn it_arc_010_hello_layers() -> TestResult {
    let mut h = spawn("hello");
    let frame = h.reply(LONG, &|| false).map_err(|e| format!("{e:?}"))?;
    let req = Request {
        seq: 0,
        op: Op::Hello,
    };
    let checked = check_reply(&req, &frame, Role::Image, &[]).map_err(|e| format!("{e:?}"))?;
    if let Ok(Payload::Hello(hello)) = checked.result()
        && hello.landlock_abi >= 1
    {
        println!(
            "  Hello layers: {:?}, Landlock ABI {}",
            &*hello.layers, hello.landlock_abi
        );
        Ok(())
    } else {
        Err(format!("{checked:?}"))
    }
}

fn layer_landlock_no_open() -> TestResult {
    let path = tmp("landlock-read");
    std::fs::write(&path, b"x").unwrap();
    sandboxed_fails(
        "landlock",
        &["open-read", path.to_str().unwrap()],
        "FAILED: Permission denied",
    )
}

/// Video role: a read below a named folder works, a read outside and a write below fail.
fn layer_landlock_read_dirs() -> TestResult {
    let dir = tmp("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let inside = dir.join("lib.so");
    std::fs::write(&inside, b"x").unwrap();
    let outside = tmp("outside");
    std::fs::write(&outside, b"x").unwrap();
    let video = format!("video:{}", dir.display());
    let got = outcome(&run_child(&[
        "try",
        &video,
        "open-read",
        inside.to_str().unwrap(),
    ]));
    if got != "SUCCEEDED" {
        return Err(format!("read inside: {got}"));
    }
    sandboxed_fails(
        &video,
        &["open-read", outside.to_str().unwrap()],
        "FAILED: Permission denied",
    )?;
    // seccomp allows `openat` only without write and create flags.
    sandboxed_fails(
        &video,
        &["open-write", dir.join("new").to_str().unwrap()],
        &format!("signal {SIGSYS}"),
    )
}

fn layer_rlimits_no_file_write() -> TestResult {
    let path = tmp("rlimit-write");
    sandboxed_fails(
        "rlimits",
        &["file-write", path.to_str().unwrap()],
        &format!("signal {SIGXFSZ}"),
    )
}

fn layer_seccomp_no_socket() -> TestResult {
    let (_l, port) = listener();
    sandboxed_fails("seccomp", &["connect", &port], &format!("signal {SIGSYS}"))
}

/// With no Landlock, seccomp alone stops a read: EACCES and no kill. An open for a write is a kill. The count of the CPUs
/// works in the full sandbox, in the main thread and in the last thread of the pool, and the question for the CPUs of
/// another process is a kill.
fn layer_seccomp_refuses_a_read() -> TestResult {
    let path = tmp("seccomp-read");
    std::fs::write(&path, b"x").unwrap();
    let path = path.to_str().unwrap();
    let kill = format!("signal {SIGSYS}");
    sandboxed_fails("seccomp", &["open-read", path], "FAILED: Permission denied")?;
    sandboxed_fails("seccomp", &["open-write", path], &kill)?;
    sandboxed_fails("all", &["cpus-of-pid"], &kill)?;
    for layers in ["seccomp", "all", "threads:0", "threads:7"] {
        let got = outcome(&run_child(&["try", layers, "cpus"]));
        if got != "SUCCEEDED" {
            return Err(format!("{layers} cpus: {got}"));
        }
    }
    Ok(())
}

/// Best effort: the result goes into the output either way.
fn layer_net_namespace() -> TestResult {
    let (_l, port) = listener();
    let got = outcome(&run_child(&["try", "netns", "connect", &port]));
    if got.starts_with("SKIP") {
        println!("  net namespace not available: {got}");
        return Ok(());
    }
    sandboxed_fails("netns", &["connect", &port], "FAILED")
}

fn layer_cleared_env() -> TestResult {
    let o = Command::new(std::env::current_exe().unwrap())
        .args(["child", "try", "env", "env"])
        .env("VERNICIA_PROBE", "1")
        .output()
        .unwrap();
    let got = outcome(&o);
    let control = Command::new(std::env::current_exe().unwrap())
        .args(["child", "try", "none", "env"])
        .env("VERNICIA_PROBE", "1")
        .output()
        .unwrap();
    let control = outcome(&control);
    if got == "SUCCEEDED" && control.starts_with("FAILED") {
        Ok(())
    } else {
        Err(format!("cleared: {got}, control: {control}"))
    }
}

/// Fail closed: with a second thread, no layer applies and `apply` names the failure. Control: one thread.
fn apply_refuses_threads() -> TestResult {
    let control = outcome(&run_child(&["try", "all", "noop"]));
    let got = outcome(&run_child(&["try", "threaded", "noop"]));
    if control == "SUCCEEDED" && got.starts_with("FAILED layers") && got.contains("Threads(2)") {
        Ok(())
    } else {
        Err(format!("threaded: {got}, control: {control}"))
    }
}

/// The probes of the sandbox in each thread of a helper with `THREADS` threads, 0 is the main thread. Also a new process,
/// a new thread and a process in new namespaces. The control is the same probe in the same thread with no layer.
fn each_thread_is_in_the_sandbox() -> TestResult {
    let (_l, port) = listener();
    let path = tmp("thread-write");
    let path = path.to_str().unwrap();
    let sigsys = format!("signal {SIGSYS}");
    for k in 0..THREADS {
        let fails = |op: &[&str], want: &str| {
            thread_fails(&format!("threads:{k}"), &format!("free:{k}"), op, want)
        };
        fails(&["connect", &port], &sigsys)?;
        fails(&["open-write", path], &sigsys)?;
        fails(&["execve"], &sigsys)?;
        fails(&["file-write", path], &format!("signal {SIGXFSZ}"))?;
        fails(&["fork"], &sigsys)?;
        fails(&["thread"], &sigsys)?;
        let namespace = ["fork-namespace"];
        let control = outcome(&run_child(&["try", &format!("free:{k}"), namespace[0]]));
        if control == "SUCCEEDED" {
            fails(&namespace, &sigsys)?;
        } else {
            println!("  no user namespace here: {control}");
        }
        // The layers let the threads work.
        let got = outcome(&run_child(&["try", &format!("threads:{k}"), "noop"]));
        if got != "SUCCEEDED" {
            return Err(format!("noop in thread {k}: {got}"));
        }
    }
    Ok(())
}

/// A thread with no Landlock is the risk of a helper with threads: Landlock restricts only the thread that asks for it.
/// `apply` starts the threads after Landlock, so each one inherits it. The probe uses a policy with a read folder, because
/// its seccomp filter lets a read open reach Landlock. Control: threads that start before Landlock can open the file.
fn each_thread_has_landlock() -> TestResult {
    let dir = tmp("thread-plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let inside = dir.join("lib.so");
    let outside = tmp("thread-outside");
    for f in [&inside, &outside] {
        std::fs::write(f, b"x").unwrap();
    }
    let (inside, outside) = (inside.to_str().unwrap(), outside.to_str().unwrap());
    for k in 0..THREADS {
        let video = format!("video-threads:{k}:{}", dir.display());
        let got = outcome(&run_child(&["try", &video, "open-read", inside]));
        if got != "SUCCEEDED" {
            return Err(format!("read inside: {got}"));
        }
        let op = ["open-read", outside];
        let control = match k {
            0 => "free:0".into(),
            k => format!("late-landlock:{k}"),
        };
        thread_fails(&video, &control, &op, "FAILED: Permission denied")?;
    }
    Ok(())
}

/// Fail closed: a start that gives another count of threads than the policy, or that fails, gives no helper. The same is
/// true when one thread cannot get the seccomp filter.
fn apply_counts_the_threads() -> TestResult {
    for (spec, want) in [
        ("start:6", "Threads(7)"),
        ("start:8", "Threads(9)"),
        ("start:fails", "Check"),
        ("own-filter", "failed: [(Seccomp, "),
        ("own-filter", "ThreadSync("),
    ] {
        let got = outcome(&run_child(&["try", spec, "noop"]));
        if !got.starts_with("FAILED layers") || !got.contains(want) {
            return Err(format!("{spec}: {got}"));
        }
    }
    let control = outcome(&run_child(&["try", "start:7", "noop"]));
    match control == "SUCCEEDED" {
        true => Ok(()),
        false => Err(format!("control: {control}")),
    }
}

/// `clear_env` alone also refuses a second thread, which could read the environment during the change.
fn clear_env_refuses_threads() -> TestResult {
    let control = outcome(&run_child(&["try", "env", "noop"]));
    let got = outcome(&run_child(&["try", "threaded-env", "noop"]));
    if control == "SUCCEEDED" && got.starts_with("FAILED layers") {
        Ok(())
    } else {
        Err(format!("threaded: {got}, control: {control}"))
    }
}

/// Fail closed: an fd above 3 at `apply` could give the helper a path or a socket.
fn apply_refuses_open_fd() -> TestResult {
    let control = outcome(&run_child(&["try", "all", "noop"]));
    let got = outcome(&run_child(&["try", "extra-fd", "noop"]));
    if control == "SUCCEEDED" && got.starts_with("FAILED layers") && got.contains("OpenFds") {
        Ok(())
    } else {
        Err(format!("extra fd: {got}, control: {control}"))
    }
}

/// A sandboxed child that only prints: a SIGSYS here is a missing allowlist entry of the Rust runtime.
fn all_layers_noop() -> TestResult {
    match outcome(&run_child(&["try", "all", "noop"])) {
        s if s == "SUCCEEDED" => Ok(()),
        s => Err(s),
    }
}

fn victim() -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["child", "victim"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

/// F_SETOWN, F_SETSIG(SIGKILL) and O_ASYNC on a socket make the next frame kill any process of the user.
/// Seccomp alone stops it (no Landlock signal scope). Control: with no layer, the victim dies.
fn fcntl_setown_attack() -> TestResult {
    let mut v = victim();
    let got = outcome(&run_child(&["try", "none", "setown", &v.id().to_string()]));
    if got != "SUCCEEDED" {
        v.kill().ok();
        v.wait().ok();
        return Err(format!("control: {got}"));
    }
    let status = v.wait().unwrap();
    if status.signal() != Some(SIGKILL) {
        return Err(format!("control victim: {status:?}"));
    }
    let mut v = victim();
    let got = outcome(&run_child(&[
        "try",
        "seccomp",
        "setown",
        &v.id().to_string(),
    ]));
    let alive = v.try_wait().unwrap().is_none();
    v.kill().ok();
    v.wait().ok();
    if got == format!("signal {SIGSYS}") && alive {
        println!("  seccomp setown: {got} (control: victim killed)");
        Ok(())
    } else {
        Err(format!("{got}, victim alive {alive}"))
    }
}

/// After `apply` no process of the user can read the memory of the helper (/proc/<pid>/environ needs the same
/// access check as ptrace read). Control: a helper with no layer.
fn apply_not_dumpable() -> TestResult {
    let read = |case: &str| {
        let mut h = spawn(case);
        h.send(b"ping", &[]).unwrap();
        h.reply(LONG, &|| false).unwrap();
        std::fs::read(format!("/proc/{}/environ", h.id())).map(drop)
    };
    match (read("echo-plain"), read("echo")) {
        (Ok(()), Err(e)) if e.kind() == ErrorKind::PermissionDenied => Ok(()),
        (control, got) => Err(format!("sandboxed: {got:?}, control: {control:?}")),
    }
}

/// An fd of the main process without FD_CLOEXEC does not reach the helper.
fn spawn_closes_fds() -> TestResult {
    let (_r, w) = pipe();
    rustix::io::fcntl_setfd(&w, rustix::io::FdFlags::empty()).unwrap();
    let mut h = spawn("list-fds");
    let got = h.reply(LONG, &|| false).map_err(|e| format!("{e:?}"))?;
    let got = String::from_utf8_lossy(&got).into_owned();
    if got == "0 1 2 3" {
        Ok(())
    } else {
        Err(format!("helper fds: {got}"))
    }
}

/// The start of a helper does not fork this process: a fork makes each page read-only, so the next write to each page is
/// a page fault. In the window process, this stopped the UI thread at each start. Control: the first write to the pages
/// gives a fault for each page.
fn spawn_copies_no_page_tables() -> TestResult {
    use rustix::mm::{Advice, MapFlags, ProtFlags, madvise, mmap_anonymous, munmap};
    const PAGES: usize = 4096;
    let faults = || -> usize {
        let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
        // Field 10, `minflt`. The name in field 2 ends at the last `)`.
        let rest = &stat[stat.rfind(')').unwrap() + 2..];
        rest.split(' ').nth(7).unwrap().parse().unwrap()
    };
    // SAFETY: a new private mapping. Only the writes below use it, and they stay inside it.
    #[expect(unsafe_code)]
    let mem = unsafe {
        let flags = ProtFlags::READ | ProtFlags::WRITE;
        let mem =
            mmap_anonymous(std::ptr::null_mut(), PAGES * 4096, flags, MapFlags::PRIVATE).unwrap();
        // A huge page would hide the faults.
        madvise(mem, PAGES * 4096, Advice::LinuxNoHugepage).unwrap();
        mem.cast::<u8>()
    };
    let write = || {
        let before = faults();
        for i in 0..PAGES {
            // SAFETY: as above.
            #[expect(unsafe_code)]
            unsafe {
                mem.add(i * 4096).write_volatile(1)
            };
        }
        faults() - before
    };
    let first = write();
    let mut h = spawn("list-fds");
    h.reply(LONG, &|| false).map_err(|e| format!("{e:?}"))?;
    let after = write();
    // SAFETY: the mapping from above. Nothing uses it after this line.
    #[expect(unsafe_code)]
    unsafe { munmap(mem.cast(), PAGES * 4096) }.unwrap();
    if first >= PAGES && after < PAGES / 10 {
        Ok(())
    } else {
        Err(format!(
            "{first} faults at the first write, {after} after the start of a helper"
        ))
    }
}

/// The helper gets only the variables that the main process names.
fn spawn_clears_env() -> TestResult {
    let mut h = spawn_env("env", &[("VERNICIA_PROBE", "1")]);
    let got = h.reply(LONG, &|| false).map_err(|e| format!("{e:?}"))?;
    let got = String::from_utf8_lossy(&got).into_owned();
    if got == "VERNICIA_PROBE" {
        Ok(())
    } else {
        Err(format!("helper environment: {got}"))
    }
}

/// stderr of a sandboxed helper is a pipe to the main process. Stdout is /dev/null.
fn spawn_stderr_pipe() -> TestResult {
    let mut h = spawn("stderr");
    h.reply(LONG, &|| false).map_err(|e| format!("{e:?}"))?;
    let mut log = String::new();
    h.take_stderr()
        .ok_or("no stderr pipe")?
        .take(4096)
        .read_to_string(&mut log)
        .ok();
    if log.contains("helper log line") {
        Ok(())
    } else {
        Err(format!("stderr: {log:?}"))
    }
}

fn helper_fd_once() -> TestResult {
    let mut h = spawn("fd-twice");
    match h.reply(LONG, &|| false) {
        Ok(f) if f == b"refused" => Ok(()),
        other => Err(format!("{other:?}")),
    }
}

/// A memfd without F_SEAL_SHRINK could shrink under the mapping (SIGBUS). Control: an `OutBuf`.
fn outmap_needs_size_seals() -> TestResult {
    use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
    let raw = memfd_create("raw", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
    ftruncate(&raw, 4096).unwrap();
    let buf = OutBuf::new(4096).unwrap();
    match (OutMap::new(buf.as_fd()), OutMap::new(raw.as_fd())) {
        (Ok(_), Err(_)) => Ok(()),
        (control, got) => Err(format!("raw: {got:?}, control: {control:?}")),
    }
}

/// True when no write end of the pipe is open anywhere: a read gives end of file, not `WouldBlock`.
fn writers_closed(r: &mut File) -> bool {
    rustix::io::ioctl_fionbio(&*r, true).unwrap();
    matches!(r.read(&mut [0]), Ok(0))
}

fn pipe() -> (File, OwnedFd) {
    let (r, w) = std::io::pipe().unwrap();
    (File::from(OwnedFd::from(r)), OwnedFd::from(w))
}

fn channel_fds_over_cap() -> TestResult {
    let (a, b) = Channel::pair().map_err(|e| e.to_string())?;
    let b = Channel::from(b);
    // Control: with room for two fds, both come, and the pipe still has writers.
    let (mut r, w) = pipe();
    b.send(b"x", &[w.as_fd(), w.as_fd()]).unwrap();
    drop(w);
    let (_, fds) = a.recv(2).unwrap();
    if fds.len() != 2 || writers_closed(&mut r) {
        return Err(format!("control: {} fds", fds.len()));
    }
    drop(fds);
    let (mut r, w) = pipe();
    b.send(b"x", &[w.as_fd(), w.as_fd()]).unwrap();
    drop(w);
    match a.recv(1) {
        Err(ChannelError::ControlTruncated) if writers_closed(&mut r) => Ok(()),
        other => Err(format!("{other:?}")),
    }
}

fn channel_frame_over_cap() -> TestResult {
    let (a, b) = Channel::pair().map_err(|e| e.to_string())?;
    let b = Channel::from(b);
    // Control: a frame of MAX_FRAME bytes passes.
    b.send(&vec![1; vernicia_proto::MAX_FRAME], &[]).unwrap();
    let (frame, _) = a.recv(0).unwrap();
    if frame.len() != vernicia_proto::MAX_FRAME {
        return Err(format!("control: {} bytes", frame.len()));
    }
    b.send(&vec![1; vernicia_proto::MAX_FRAME + 1], &[])
        .unwrap();
    match a.recv(0) {
        Err(ChannelError::Truncated) => Ok(()),
        other => Err(format!("{other:?}")),
    }
}

fn spawn(case: &str) -> Helper {
    spawn_env(case, &[])
}

fn spawn_env(case: &str, env: &[(&str, &str)]) -> Helper {
    let exe = std::env::current_exe().unwrap();
    Helper::spawn(&exe, &["child", "helper", case], env).unwrap()
}

/// N5: the helper sends the received pipe end back in its reply. The main process rejects the reply, and no
/// write end of the pipe stays open.
fn reply_with_fd_rejected() -> TestResult {
    let (mut r, w) = pipe();
    let mut h = spawn("reply-fd");
    h.send(b"take", &[w.as_fd()]).unwrap();
    drop(w);
    let got = h.reply(LONG, &|| false);
    let status = h.try_wait().unwrap();
    match got {
        Err(ChannelError::ControlTruncated) if writers_closed(&mut r) && status.is_some() => Ok(()),
        other => Err(format!("{other:?}, status {status:?}")),
    }
}

fn outbuf_seal() -> TestResult {
    let buf = OutBuf::new(4096).unwrap();
    File::from(rustix::io::dup(&buf).unwrap())
        .write_all(b"before")
        .unwrap();
    let sealed = buf.seal().map_err(|e| format!("{e:?}"))?;
    let seals = rustix::fs::fcntl_get_seals(&sealed).unwrap();
    let write = File::from(rustix::io::dup(&sealed).unwrap()).write_all(b"after");
    let resize = rustix::fs::ftruncate(&sealed, 8192);
    // MFD_NOEXEC_SEAL (Linux 6.3 and later) adds F_SEAL_EXEC.
    let exec = seals.contains(rustix::fs::SealFlags::EXEC);
    if sealed.len().get() == 4096
        && seals.contains(SEALS)
        && exec
        && write.is_err()
        && resize.is_err()
    {
        Ok(())
    } else {
        Err(format!("{:?} {seals:?} {write:?} {resize:?}", sealed.len()))
    }
}

/// The probe of the design: a write through a `MAP_SHARED` mapping of a memfd that the main process sized works
/// under RLIMIT_FSIZE=0 and the full sandbox. Then the main process seals the buffer and reads the bytes.
fn outbuf_mmap_write_sandboxed() -> TestResult {
    let buf = OutBuf::new(3 * 4096 + 5).unwrap();
    let mut h = spawn("write-out");
    h.send(b"write", &[buf.as_fd()]).unwrap();
    let reply = h
        .reply(LONG, &|| false)
        .map_err(|e| format!("reply: {e:?}"))?;
    if reply != b"done" {
        return Err(format!("reply {reply:?}"));
    }
    let sealed = buf.seal().map_err(|e| format!("{e:?}"))?;
    let mut bytes = vec![0; sealed.len().get() as usize];
    sealed.read_at(0, &mut bytes).map_err(|e| e.to_string())?;
    let want: Vec<u8> = (0..bytes.len()).map(pattern).collect();
    if bytes.len() as u64 == sealed.len().get() && bytes == want {
        println!(
            "  mmap write under RLIMIT_FSIZE=0: {} bytes written and read back",
            bytes.len()
        );
        Ok(())
    } else {
        Err("content differs".into())
    }
}

fn pattern(i: usize) -> u8 {
    (i % 251) as u8
}

/// The helper keeps its writable mapping after the reply. F_SEAL_WRITE fails with EBUSY, and the seal fails
/// closed. Control: the same buffer seals after the kill removes the mapping.
fn outbuf_busy_mapping() -> TestResult {
    let buf = OutBuf::new(4096).unwrap();
    let keep = rustix::io::dup(&buf).unwrap();
    let mut h = spawn("keep-map");
    h.send(b"write", &[buf.as_fd()]).unwrap();
    h.reply(LONG, &|| false)
        .map_err(|e| format!("reply: {e:?}"))?;
    let got = buf.seal();
    if !matches!(got, Err(SealError::Busy)) {
        return Err(format!("{got:?}"));
    }
    h.kill();
    match rustix::fs::fcntl_add_seals(&keep, SEALS) {
        Ok(()) => Ok(()),
        Err(e) => Err(format!("control: {e:?}")),
    }
}

fn it_arc_011_deadline_kill() -> TestResult {
    // Control: a helper that answers gives its reply before the deadline.
    let mut h = spawn("echo");
    h.send(b"ping", &[]).unwrap();
    match h.reply(LONG, &|| false) {
        Ok(f) if f == b"ping" => {}
        other => return Err(format!("control: {other:?}")),
    }
    drop(h);
    let mut h = spawn("silent");
    h.send(b"ping", &[]).unwrap();
    let got = h.reply(Duration::from_millis(300), &|| false);
    let status = h.try_wait().unwrap();
    match (got, status.and_then(|s| s.signal())) {
        (Err(ChannelError::Timeout), Some(SIGKILL)) => Ok(()),
        (got, sig) => Err(format!("{got:?}, signal {sig:?}")),
    }
}

/// A helper that ends before its reply: the reply fails at once and the child is reaped.
fn it_arc_011_closed_socket() -> TestResult {
    let mut h = spawn("exit");
    h.send(b"ping", &[]).ok();
    let got = h.reply(LONG, &|| false);
    let status = h.try_wait().unwrap();
    match got {
        Err(ChannelError::Closed) if status.is_some() => Ok(()),
        other => Err(format!("{other:?}, status {status:?}")),
    }
}

fn hello_reply(applied: Applied) -> Vec<u8> {
    encode(&Reply {
        seq: 0,
        result: Ok(Payload::Hello(Hello {
            proto: PROTO_VERSION,
            role: Role::Image,
            layers: Bounded::new(applied.layers).unwrap(),
            landlock_abi: applied.landlock_abi,
            threads: applied.threads,
        })),
    })
    .unwrap()
}

// ---- Child side ----

fn child(args: Vec<&'static str>) {
    match args.as_slice() {
        ["try", layers, op @ ..] => try_op(layers, op.to_vec()),
        ["helper", case] => helper(case),
        ["victim"] => loop {
            std::thread::park();
        },
        _ => panic!("child args {args:?}"),
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Starts `n` threads that run each job that they get. Returns when each one is ready.
fn start(n: u8) -> Vec<mpsc::Sender<Job>> {
    let one = |_| {
        let (tx, jobs) = mpsc::channel::<Job>();
        std::thread::spawn(move || jobs.into_iter().for_each(|job| job()));
        run_on(&tx, || ());
        tx
    };
    (0..n).map(one).collect()
}

/// Runs `f` on the thread of `tx`, and waits for its end.
fn run_on(tx: &mpsc::Sender<Job>, f: impl FnOnce() + Send + 'static) {
    let (done, end) = mpsc::channel();
    tx.send(Box::new(move || {
        f();
        done.send(()).unwrap();
    }))
    .unwrap();
    end.recv().unwrap();
}

/// Applies the layers of `spec`. Gives the thread that runs the probe, or `None` for the main thread.
fn layers(spec: &str) -> Result<Option<mpsc::Sender<Job>>, String> {
    let e = |e: std::io::Error| e.to_string();
    // Applies all layers with `n` new threads, for a policy with `THREADS` threads.
    let apply = |n: Result<u8, std::num::ParseIntError>, read_dirs: &[&Path]| {
        let policy = Policy {
            threads: THREADS,
            read_dirs,
            ..POLICY
        };
        let mut threads = vec![];
        sandbox::apply(&policy, || {
            threads = start(n.map_err(std::io::Error::other)?);
            Ok(())
        })
        .map_err(|e| format!("{e:?}"))?;
        Ok::<_, String>(threads)
    };
    // The thread `k` of a spec: 0 is the main thread.
    let pick = |mut t: Vec<mpsc::Sender<Job>>, k: &str| match k.parse::<usize>().unwrap() {
        0 => None,
        k => Some(t.swap_remove(k - 1)),
    };
    match spec.split_once(':').unwrap_or((spec, "")) {
        ("threads", k) => return Ok(pick(apply(Ok(THREADS - 1), &[])?, k)),
        ("video-threads", rest) => {
            let (k, dir) = rest.split_once(':').unwrap();
            return Ok(pick(apply(Ok(THREADS - 1), &[Path::new(dir)])?, k));
        }
        ("free", k) => return Ok(pick(start(THREADS - 1), k)),
        ("late-landlock", k) => {
            let threads = start(THREADS - 1);
            sandbox::no_new_privs()
                .and_then(|()| sandbox::landlock(&[]))
                .map_err(e)?;
            return Ok(pick(threads, k));
        }
        ("start", n) => return Ok(pick(apply(n.parse(), &[])?, "0")),
        // One of the new threads has a filter of its own, so it cannot get the filter of the others.
        ("own-filter", _) => {
            let policy = Policy {
                threads: 2,
                ..POLICY
            };
            let mut threads = vec![];
            sandbox::apply(&policy, || {
                threads = start(1);
                run_on(&threads[0], || {
                    // SECCOMP_RET_ALLOW for each call.
                    let allow = seccompiler::sock_filter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: 0x7fff_0000,
                    };
                    seccompiler::apply_filter(&[allow]).unwrap();
                });
                Ok(())
            })
            .map_err(|e| format!("{e:?}"))?;
        }
        _ => {}
    }
    match spec {
        "none" => {}
        "all" => drop(sandbox::apply(&POLICY, || Ok(())).map_err(|e| format!("{e:?}"))?),
        "landlock" => drop(sandbox::landlock(&[]).map_err(e)?),
        // No core file and no journal entry for the SIGXFSZ of this child.
        "rlimits" => sandbox::rlimits(POLICY.address_space, POLICY.open_files)
            .and_then(|()| sandbox::not_dumpable())
            .map_err(e)?,
        "seccomp" => {
            // No core file for the SIGSYS of this child.
            sandbox::not_dumpable()
                .and_then(|()| sandbox::no_new_privs())
                .and_then(|()| sandbox::seccomp(false))
                .map_err(e)?
        }
        "threaded" => {
            std::thread::spawn(|| {
                loop {
                    std::thread::park();
                }
            });
            drop(sandbox::apply(&POLICY, || Ok(())).map_err(|e| format!("{e:?}"))?);
        }
        "threaded-env" => {
            std::thread::spawn(|| {
                loop {
                    std::thread::park();
                }
            });
            sandbox::clear_env().map_err(e)?
        }
        "extra-fd" => {
            // The lowest free fd is 3, so the second open gives fd 4.
            let fds = [
                File::open("/dev/null").map_err(e)?,
                File::open("/dev/null").map_err(e)?,
            ];
            let r = sandbox::apply(&POLICY, || Ok(())).map_err(|e| format!("{e:?}"));
            drop(fds);
            drop(r?);
        }
        "netns" => sandbox::net_namespace().map_err(|e| format!("SKIP {e}"))?,
        "env" => sandbox::clear_env().map_err(e)?,
        video => {
            let dir = Path::new(video.strip_prefix("video:").unwrap());
            let policy = Policy {
                read_dirs: &[dir],
                ..POLICY
            };
            sandbox::apply(&policy, || Ok(())).map_err(|e| format!("{e:?}"))?;
        }
    }
    Ok(None)
}

fn try_op(spec: &str, op: Vec<&'static str>) {
    // Opened before the layers: a write needs no path access.
    let mut pre = match op.as_slice() {
        ["file-write", path] => Some(File::create(path).unwrap()),
        _ => None,
    };
    let pair = match op.as_slice() {
        ["setown", _] => Some(Channel::pair().unwrap()),
        _ => None,
    };
    let thread = match layers(spec) {
        Ok(t) => t,
        Err(e) if e.starts_with("SKIP") => return println!("{e}"),
        Err(e) => return println!("FAILED layers: {e}"),
    };
    let run = move || match probe(&op, pre.as_mut(), pair) {
        Ok(()) => println!("SUCCEEDED"),
        Err(e) => println!("FAILED: {e}"),
    };
    match thread {
        Some(t) => run_on(&t, run),
        None => run(),
    }
}

fn probe(
    op: &[&str],
    pre: Option<&mut File>,
    pair: Option<(Channel, OwnedFd)>,
) -> std::io::Result<()> {
    match op {
        ["connect", port] => TcpStream::connect(format!("127.0.0.1:{port}")).map(drop),
        ["open-write", path] => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map(drop),
        ["open-read", path] => File::open(path).map(drop),
        ["file-write", _] => pre.unwrap().write_all(b"x"),
        ["execve"] => exec_echo(),
        ["fork"] => clone_process(0),
        ["fork-namespace"] => clone_process(libc::CLONE_NEWUSER | libc::CLONE_NEWNET),
        ["thread"] => std::thread::Builder::new().spawn(|| ()).map(drop),
        ["cpus"] => std::thread::available_parallelism().map(drop),
        ["cpus-of-pid"] => {
            let me = rustix::process::getpid();
            rustix::thread::sched_getaffinity(Some(me))
                .map(drop)
                .map_err(Into::into)
        }
        ["noop"] => Ok(()),
        ["setown", pid] => {
            let (a, b) = pair.unwrap();
            // `send` uses sendmsg, which is in the allowlist.
            setown_attack(&a, pid.parse().unwrap()).map(|()| {
                let _ = Channel::from(b).send(b"x", &[]);
            })
        }
        ["env"] => match std::env::vars_os().next() {
            None => Ok(()),
            Some(_) => Err(ErrorKind::Other.into()),
        },
        _ => panic!("op {op:?}"),
    }
}

/// Starts a process that ends at once, with `flags` for its namespaces.
fn clone_process(flags: libc::c_int) -> std::io::Result<()> {
    // SAFETY: with a null stack and no CLONE_VM, `clone` works as `fork`. The new process calls only `_exit`.
    #[expect(unsafe_code)]
    let pid = unsafe {
        let pid = libc::syscall(libc::SYS_clone, flags | libc::SIGCHLD, 0, 0, 0, 0);
        if pid == 0 {
            libc::_exit(0);
        }
        pid
    };
    match pid {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Asks for SIGKILL to `pid` when the socket has input.
fn setown_attack(sock: &Channel, pid: i32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = sock.as_fd().as_raw_fd();
    let ok = |r: libc::c_int| {
        if r == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(r)
        }
    };
    // SAFETY: fcntl on an fd that `sock` owns, with integer arguments.
    #[expect(unsafe_code)]
    unsafe {
        ok(libc::fcntl(fd, libc::F_SETOWN, pid))?;
        ok(libc::fcntl(fd, F_SETSIG, libc::SIGKILL))?;
        let flags = ok(libc::fcntl(fd, libc::F_GETFL))?;
        ok(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_ASYNC))?;
    }
    Ok(())
}

/// On success the process becomes `echo SUCCEEDED`.
fn exec_echo() -> std::io::Result<()> {
    let prog = CString::new("/bin/echo").unwrap();
    let arg = CString::new("SUCCEEDED").unwrap();
    let argv = [prog.as_ptr(), arg.as_ptr(), std::ptr::null()];
    // SAFETY: `argv` is a null-terminated array of C strings that live until the call returns.
    #[expect(unsafe_code)]
    unsafe {
        libc::execv(prog.as_ptr(), argv.as_ptr())
    };
    Err(std::io::Error::last_os_error())
}

fn helper(case: &str) {
    let chan = Channel::from_helper_fd().unwrap();
    let applied = match case {
        "exit" | "silent" | "list-fds" | "env" | "fd-twice" | "echo-plain" => None,
        _ => Some(sandbox::apply(&POLICY, || Ok(())).unwrap()),
    };
    match case {
        "exit" => {}
        "list-fds" => chan.send(open_fds().as_bytes(), &[]).unwrap(),
        "env" => {
            let names: Vec<String> = std::env::vars_os()
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect();
            chan.send(names.join(" ").as_bytes(), &[]).unwrap();
        }
        "fd-twice" => {
            let again = Channel::from_helper_fd();
            let reply: &[u8] = if again.is_err() { b"refused" } else { b"twice" };
            chan.send(reply, &[]).unwrap();
            // A second owner of fd 3 must not close it.
            std::mem::forget(again);
        }
        "hello" => chan.send(&hello_reply(applied.unwrap()), &[]).unwrap(),
        "stderr" => {
            eprintln!("helper log line");
            chan.send(b"done", &[]).unwrap();
        }
        "silent" => while chan.recv(MAX_FDS).is_ok() {},
        "echo" | "echo-plain" => {
            while let Ok((frame, _)) = chan.recv(MAX_FDS) {
                chan.send(&frame, &[]).unwrap();
            }
        }
        "reply-fd" => {
            let (_, fds) = chan.recv(MAX_FDS).unwrap();
            chan.send(b"here", &[fds[0].as_fd()]).unwrap();
            drop(fds);
            while chan.recv(MAX_FDS).is_ok() {}
        }
        "write-out" | "keep-map" => {
            let (_, fds) = chan.recv(MAX_FDS).unwrap();
            let mut map = OutMap::new(fds[0].as_fd()).unwrap();
            for (i, b) in map.iter_mut().enumerate() {
                *b = pattern(i);
            }
            // The offset of the memfd is shared with the main process. A reader that uses it would read nothing.
            rustix::fs::seek(&fds[0], rustix::fs::SeekFrom::End(0)).unwrap();
            if case == "keep-map" {
                chan.send(b"done", &[]).unwrap();
                while chan.recv(MAX_FDS).is_ok() {}
            }
            drop(map);
            chan.send(b"done", &[]).unwrap();
        }
        _ => panic!("helper case {case}"),
    }
}

/// The open fds of this process, from /proc/self/fd, without the fd that reads the folder.
fn open_fds() -> String {
    use std::os::fd::AsRawFd;
    let dir = rustix::fs::open(
        "/proc/self/fd",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let own = dir.as_raw_fd();
    let mut fds: Vec<i32> = rustix::fs::Dir::new(dir)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str().ok()?.parse().ok())
        .filter(|&n| n != own)
        .collect();
    fds.sort();
    fds.iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}
