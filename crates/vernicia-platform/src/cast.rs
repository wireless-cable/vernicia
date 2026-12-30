//! The start of the program `sjurygg` (VIEW-040, B11). The program can show its own window with the list of devices, so a run
//! can take long. Its exit status and its text are foreign input.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::{MemfdFlags, memfd_create};

const PROGRAM: &str = "sjurygg";
/// The most bytes of the error text that a run gives: the last ones.
const TEXT_MAX: u64 = 4096;

/// Why a cast failed.
#[derive(Debug)]
pub enum Failure {
    /// The program did not start.
    Start(io::Error),
    /// It ended with an error. The end of its error text, which can have each byte.
    Ended(Vec<u8>),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Start(e)
    }
}

/// The program in the folders of the search path `path`. A relative folder depends on the folder where vernicia started, so
/// it does not count. Call it on a worker thread: a folder can be on a slow disk.
pub fn find(path: &OsStr) -> Option<PathBuf> {
    let is_program = |p: &PathBuf| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(PROGRAM))
        .find(is_program)
}

/// Runs `program cast -- files` with no shell, until it ends. Its service can read the files after that. The program does not
/// get the variables `unset`.
pub fn run(program: &Path, files: &[PathBuf], unset: &[&str]) -> Result<(), Failure> {
    // A file and not a pipe: a service that the program starts can keep its end of a pipe open for good.
    let text = File::from(memfd_create("cast", MemfdFlags::CLOEXEC).map_err(io::Error::from)?);
    let mut command = Command::new(program);
    for name in unset {
        command.env_remove(name);
    }
    let status = command
        .args(["cast", "--"])
        .args(files)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(text.try_clone()?)
        .status()?;
    if status.success() {
        return Ok(());
    }
    let len = text.metadata().map_or(0, |m| m.len());
    let mut end = vec![0; len.min(TEXT_MAX) as usize];
    let read = text.read_at(&mut end, len.saturating_sub(TEXT_MAX));
    end.truncate(read.unwrap_or(0));
    Err(Failure::Ended(end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A child writes `file`. This process never has it open for write: a child that another test starts at that moment would
    /// inherit it, and a start of `file` would then give "Text file busy".
    fn program(file: &Path, text: &str, mode: u32) {
        let plain = file.with_extension("txt");
        fs::write(&plain, text).unwrap();
        let mut c = Command::new("install");
        c.arg(format!("--mode={mode:o}")).args([&*plain, file]);
        assert!(c.status().unwrap().success());
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vernicia-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_program_is_an_executable_file_in_an_absolute_folder() {
        let base = folder("find");
        let dir = |n: &str| base.join(n);
        for n in ["plain", "folder/sjurygg", "good"] {
            fs::create_dir_all(dir(n)).unwrap();
        }
        program(&dir("plain/sjurygg"), "", 0o644);
        program(&dir("good/sjurygg"), "", 0o755);
        let find = |dirs: &[PathBuf]| find(&std::env::join_paths(dirs).unwrap());
        let bad = ["none", "plain", "folder"].map(dir);
        assert_eq!(find(&bad), None);
        let up = "../".repeat(40) + dir("good").to_str().unwrap().trim_start_matches('/');
        assert!(Path::new(&up).join(PROGRAM).is_file(), "the control");
        assert_eq!(find(&[up.into(), "".into()]), None);
        let all = [&bad[..], &[dir("good")]].concat();
        assert_eq!(find(&all), Some(dir("good/sjurygg")));
        fs::remove_dir_all(&base).unwrap();
    }

    /// Each path is one argument with the same bytes, after `cast` and `--`.
    #[test]
    fn a_file_name_is_no_option_and_no_shell_text() {
        let base = folder("args");
        let (fake, out) = (base.join(PROGRAM), base.join("out"));
        let script = "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"${0%/*}/out\"\n";
        program(&fake, script, 0o755);
        let names = [
            "-rf",
            "--device=x",
            "a b",
            "it's \"$HOME\" `id`; *",
            "two\nlines",
        ];
        let files: Vec<_> = names.iter().map(|n| Path::new("/pics").join(n)).collect();
        run(&fake, &files, &[]).unwrap();
        let want: String = ["cast", "--"]
            .into_iter()
            .chain(files.iter().map(|f| f.to_str().unwrap()))
            .flat_map(|a| [a, "\0"])
            .collect();
        assert_eq!(fs::read_to_string(&out).unwrap(), want);
        fs::remove_dir_all(&base).unwrap();
    }

    /// The control: `cargo test` gives the variable to the test, and the test gives it to the program.
    #[test]
    fn the_program_does_not_get_a_variable_of_vernicia() {
        const NAME: &str = "CARGO_MANIFEST_DIR";
        let base = folder("env");
        let fake = base.join(PROGRAM);
        program(&fake, &format!("#!/bin/sh\ntest -z \"${NAME}\"\n"), 0o755);
        let r = run(&fake, &[], &[]);
        assert!(matches!(r, Err(Failure::Ended(_))), "{r:?}");
        run(&fake, &[], &[NAME]).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    /// The end of the text comes back, also when a service of the program keeps its output open.
    #[test]
    fn an_error_has_the_end_of_the_text() {
        let base = folder("error");
        let fake = base.join(PROGRAM);
        program(
            &fake,
            "#!/bin/sh\nsleep 60 & echo $! > \"${0%/*}/pid\"\nhead -c 9000 /dev/zero >&2\necho 'sjurygg: no' >&2\nexit 1\n",
            0o755,
        );
        let start = std::time::Instant::now();
        let r = run(&fake, &[], &[]);
        assert!(start.elapsed().as_secs() < 30, "it waited for the service");
        let Err(Failure::Ended(text)) = r else {
            panic!("{r:?}")
        };
        assert!(text.len() == 4096 && text.ends_with(b"\0sjurygg: no\n"));
        let pid = fs::read_to_string(base.join("pid")).unwrap();
        Command::new("kill").arg(pid.trim()).status().unwrap();
        assert!(matches!(
            run(&base.join("none"), &[], &[]),
            Err(Failure::Start(_))
        ));
        fs::remove_dir_all(&base).unwrap();
    }
}
