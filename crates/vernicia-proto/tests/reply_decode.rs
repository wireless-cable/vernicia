//! The main process reads a reply frame only through `check_reply`. This test fails when the source of a crate
//! other than `vernicia-proto` and the helper crate decodes a `Reply` directly.
//!
//! The scan is by line: `decode::<Reply>`, or a line that has both `Reply` and `decode(`. A decode that spreads
//! over more than one line or renames `decode` is not found.

use std::fs;
use std::path::{Path, PathBuf};

/// Crates that can decode a `Reply`: proto itself (`check_reply`) and the helper side.
const ALLOWED: [&str; 2] = ["vernicia-proto", "vernicia-helper"];

fn decodes_reply(line: &str) -> bool {
    line.contains("decode::<Reply>") || (line.contains("Reply") && line.contains("decode("))
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Each line in the `.rs` files below `dir` that decodes a `Reply`, as `path:line`.
fn matches(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    rust_files(dir, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        for (i, line) in text.lines().enumerate() {
            if decodes_reply(line) {
                found.push(format!("{}:{}", file.display(), i + 1));
            }
        }
    }
    found
}

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

#[test]
fn ut_no_reply_decode_outside_proto() {
    let mut found = Vec::new();
    let mut scanned = 0;
    for entry in fs::read_dir(crates_dir()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() && !ALLOWED.contains(&name.as_str()) {
            scanned += 1;
            found.extend(matches(&path));
        }
    }
    assert!(scanned >= 5, "only {scanned} crates scanned");
    assert!(found.is_empty(), "direct Reply decode: {found:?}");
}

/// Control: the scan finds the decode in `check_reply`.
#[test]
fn ut_reply_decode_scan_control() {
    let found = matches(&crates_dir().join("vernicia-proto/src"));
    assert!(found.iter().any(|f| f.contains("validate.rs")), "{found:?}");
    assert!(decodes_reply(
        "let r = vernicia_proto::decode::<Reply>(&f);"
    ));
    assert!(!decodes_reply(
        "let r = check_reply(&req, &f, role, &bufs);"
    ));
}
