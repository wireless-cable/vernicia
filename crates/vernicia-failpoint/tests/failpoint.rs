//! The failpoint fires only with the feature `it`, by name in the environment or in the arguments. A build without
//! `it` has no failpoint name in its binary.
//!
//! This binary has no test harness: it starts itself again as the child (`child`) that passes the failpoint. With
//! `it`, the tests expect an abort. Without `it`, they expect a normal exit.

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};
use vernicia_failpoint::{ENV, arg, failpoint};

const SIGABRT: i32 = 6;
/// The child prints this after the failpoint.
const PASSED: &str = "child: after the failpoint";

/// The child comes to the failpoint two times.
const TWICE: &str = "twice";

type TestResult = Result<(), String>;
type Test = (&'static str, fn() -> TestResult);

fn main() {
    if std::env::args().nth(1).as_deref() == Some("child") {
        let times = if std::env::args().any(|a| a == TWICE) {
            2
        } else {
            1
        };
        for _ in 0..times {
            failpoint!("vernicia-failpoint-probe");
        }
        println!("{PASSED}");
        return;
    }
    let tests: &[Test] = &[
        ("fires_by_env", fires_by_env),
        ("fires_by_arg", fires_by_arg),
        ("fires_at_its_time", fires_at_its_time),
        ("hangs", hangs),
        ("other_name_passes", other_name_passes),
        ("name_in_binary_only_with_it", name_in_binary_only_with_it),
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
    println!("failpoint (it = {}): {failed} failed", cfg!(feature = "it"));
    std::process::exit(i32::from(failed > 0));
}

/// The failpoint name, made at run time. A literal here would put the name into the binary in each build.
fn probe_name() -> String {
    "eborp-tniopliaf-aicinrev".chars().rev().collect()
}

fn child(env: Option<&str>, args: &[String]) -> Output {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.arg("child").args(args).env_remove(ENV);
    if let Some(value) = env {
        cmd.env(ENV, value);
    }
    cmd.output().unwrap()
}

/// With `it`: an abort with the failpoint message and no output after it. Without `it`: a normal exit.
fn expect_fire(out: &Output) -> TestResult {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if cfg!(feature = "it") {
        let fired = out.status.signal() == Some(SIGABRT)
            && stderr.contains(&format!("failpoint {}: abort", probe_name()))
            && !stdout.contains(PASSED);
        fired
            .then_some(())
            .ok_or_else(|| format!("no abort: {:?}, {stderr}", out.status))
    } else {
        expect_pass(out)
    }
}

fn expect_pass(out: &Output) -> TestResult {
    let passed = out.status.success() && String::from_utf8_lossy(&out.stdout).contains(PASSED);
    passed.then_some(()).ok_or_else(|| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        format!("the child did not pass: {:?}, {stderr}", out.status)
    })
}

fn fires_by_env() -> TestResult {
    expect_fire(&child(Some(&format!("other,{}", probe_name())), &[]))
}

fn fires_by_arg() -> TestResult {
    expect_fire(&child(None, &[arg(&probe_name())]))
}

/// `<name>#2` passes the first time and fires the second time.
fn fires_at_its_time() -> TestResult {
    let second = format!("{}#2", probe_name());
    expect_pass(&child(Some(&second), &[]))?;
    expect_fire(&child(Some(&second), &[TWICE.into()]))
}

/// `hang:<name>` stops the child at the failpoint. Without `it`: a normal exit.
fn hangs() -> TestResult {
    use std::io::Read;
    let name = format!("hang:{}", probe_name());
    if !cfg!(feature = "it") {
        return expect_pass(&child(Some(&name), &[]));
    }
    let mut c = Command::new(std::env::current_exe().unwrap())
        .arg("child")
        .env(ENV, name)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let want = format!("failpoint {}: hang\n", probe_name());
    let mut text = vec![0; want.len()];
    let read = c.stderr.take().unwrap().read_exact(&mut text);
    let runs = c.try_wait().unwrap().is_none();
    c.kill().unwrap();
    c.wait().unwrap();
    let hangs = read.is_ok() && text == want.as_bytes() && runs;
    hangs.then_some(()).ok_or_else(|| "no hang".into())
}

/// The control of the tests above: the same child passes when no name or another name is active.
fn other_name_passes() -> TestResult {
    expect_pass(&child(None, &[]))?;
    expect_pass(&child(Some("other"), &[arg("other")]))
}

/// The binary has the failpoint name only with `it`. The control: the scan finds a literal that each build has.
fn name_in_binary_only_with_it() -> TestResult {
    let bin = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let has = |needle: &str| bin.windows(needle.len()).any(|w| w == needle.as_bytes());
    if !has(PASSED) {
        return Err("the scan does not find the control literal".into());
    }
    match (has(&probe_name()), cfg!(feature = "it")) {
        (true, true) | (false, false) => Ok(()),
        (found, it) => Err(format!(
            "failpoint name in the binary: {found}, feature it: {it}"
        )),
    }
}
