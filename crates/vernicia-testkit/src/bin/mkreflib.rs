//! `mkreflib <folder> [count]`: makes the reference library of the performance tests in `folder`, then checks it.
//! `mkreflib --check <folder>`: only checks it.

use std::path::Path;
use std::process::ExitCode;

use vernicia_testkit::reflib::{COUNT, Summary, check, make};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 2 && args[0] == "--check" {
        return report(check(Path::new(&args[1])));
    }
    let count = match args.get(1) {
        Some(n) => n.to_str().and_then(|n| n.parse().ok()).filter(|n| *n > 0),
        None => Some(COUNT),
    };
    let (Some(folder), Some(count), None) = (args.first(), count, args.get(2)) else {
        eprintln!("usage: mkreflib <folder> [count], or mkreflib --check <folder>");
        return ExitCode::from(2);
    };
    let folder = Path::new(folder);
    report(make(folder, count).and_then(|()| check(folder)))
}

fn report(result: vernicia_testkit::reflib::Result<Summary>) -> ExitCode {
    match result {
        Ok(summary) => {
            println!("{summary:?}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("mkreflib: {e}");
            ExitCode::FAILURE
        }
    }
}
