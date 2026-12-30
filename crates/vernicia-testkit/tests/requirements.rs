//! UT-TST-001 and UT-TST-011: checks of the repository itself. The Tests lines of REQUIREMENTS.md name tests that
//! exist, and no photo, video or photo database is in the repository.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// Each `MUST` and `MUST NOT` requirement of `text` that has a fault in its Tests line: no line, a file that does not
/// exist, or a test name that is in no file of the line. `read` gives the text of a file. A test name is a word in
/// backticks of lower case letters, digits and at least one `_`. A line that names no file names no test.
fn faults(text: &str, read: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = Vec::new();
    for block in text.split("\n> **REQ-").skip(1) {
        let (id, rest) = block.split_once(' ').expect("an identifier");
        if !rest.starts_with("(MUST") {
            continue;
        }
        let block = rest.split("\n\n").next().expect("a block");
        let Some(line) = block
            .lines()
            .find_map(|l| l.strip_prefix("> **Tests:** "))
            .filter(|l| !l.trim().is_empty())
        else {
            out.push(format!("{id}: no Tests line"));
            continue;
        };
        let mut sources = Vec::new();
        for path in line
            .split(|c: char| !(c.is_ascii_alphanumeric() || "/_-.".contains(c)))
            .filter(|w| w.starts_with("crates/") && w.ends_with(".rs"))
        {
            match read(path) {
                Some(s) => sources.push(s),
                None => out.push(format!("{id}: no file {path}")),
            }
        }
        let is_test = |w: &&str| {
            w.contains('_')
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        };
        for name in line.split('`').skip(1).step_by(2).filter(is_test) {
            let f = format!("fn {name}(");
            if !sources.iter().any(|s| s.contains(&f)) {
                out.push(format!("{id}: no test {name} in the files of the line"));
            }
        }
    }
    out
}

/// UT-TST-001. The control: the check finds each fault in a small text.
#[test]
fn each_requirement_names_tests_that_exist() {
    let bad = "\n> **REQ-A-1 (MUST)** x\n> **Tests:** UT-A-1: `a_test` (crates/a/a.rs)\n\
               \n> **REQ-A-2 (MUST)** x\n> **Rationale:** no line\n\
               \n> **REQ-A-3 (MUST NOT)** x\n> **Tests:** `gone_test` (crates/a/a.rs), `a_test` (crates/a/b.rs)\n\
               \n> **REQ-A-4 (SHOULD)** x\n\n> **REQ-A-5 (MUST)** x\n> **Tests:** (planned) UT-A-5\n";
    let read = |p: &str| (p == "crates/a/a.rs").then(|| "fn a_test() {}".to_owned());
    assert_eq!(
        faults(bad, read),
        [
            "A-2: no Tests line",
            "A-3: no file crates/a/b.rs",
            "A-3: no test gone_test in the files of the line",
        ]
    );

    let text = std::fs::read_to_string(root().join("REQUIREMENTS.md")).unwrap();
    assert!(text.matches("\n> **REQ-").count() > 100);
    let files = std::cell::RefCell::new(HashMap::<String, Option<String>>::new());
    let found = faults(&text, |p| {
        let read = || std::fs::read_to_string(root().join(p)).ok();
        files
            .borrow_mut()
            .entry(p.to_owned())
            .or_insert_with(read)
            .clone()
    });
    assert!(files.borrow().len() > 10, "the check read no files");
    assert_eq!(found, Vec::<String>::new());
}

/// Each file below `dir` with an extension of a photo, a video or a database.
fn media(dir: &Path, out: &mut Vec<PathBuf>) {
    const KINDS: &str = " jpg jpeg png webp gif tif tiff bmp avif heic heif dng cr2 cr3 nef arw orf rw2 raf jxl mp4 \
                         mov mkv avi webm 3gp xmp db db-wal db-shm sqlite sqlite3 ";
    for e in std::fs::read_dir(dir).unwrap() {
        let (path, kind) = e.map(|e| (e.path(), e.file_type().unwrap())).unwrap();
        // The build output, the data of git and the crates of `cargo vendor` are not files of the repository.
        if path
            .file_name()
            .is_some_and(|n| n == "target" || n == ".git")
            || path == root().join("vendor")
        {
            continue;
        }
        if kind.is_dir() {
            media(&path, out);
        } else if let Some(e) = path.extension().and_then(|e| e.to_str())
            && KINDS.contains(&format!(" {} ", e.to_lowercase()))
        {
            out.push(path);
        }
    }
}

/// UT-TST-011: the work tree has no sample file and no Shotwell database, also not one that git ignores. Only the WebP
/// files in `docs/screenshots` are there. The control:
/// the check finds a photo and a database in a folder of the test.
#[test]
fn the_repository_has_no_photo_and_no_database() {
    let fx = vernicia_testkit::fixtures::Fixtures::new().unwrap();
    for name in ["20240501_120000.JPG", "photo.db", "notes.md"] {
        fx.write(name, b"x").unwrap();
    }
    let mut found = Vec::new();
    media(fx.dir(), &mut found);
    assert_eq!(found.len(), 2, "{found:?}");
    let mut found = Vec::new();
    media(root(), &mut found);
    // The pictures of the README. `tools/export-public.py` checks the content of each one.
    let shots = root().join("docs/screenshots");
    found.retain(|p| p.parent() != Some(&shots) || p.extension() != Some("webp".as_ref()));
    assert_eq!(found, Vec::<PathBuf>::new());
}
