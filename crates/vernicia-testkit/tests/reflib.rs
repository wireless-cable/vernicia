//! IT-TST-012: the tool `mkreflib` makes a library that core opens, with a full thumbnail cache.

use std::path::Path;
use std::process::{Command, Output};

use vernicia_testkit::fixtures::Fixtures;
use vernicia_testkit::reflib::{check, folders};

/// `tools/test-it.sh` sets a `TMPDIR` in the work tree, which the tool refuses. Its private /tmp is outside.
fn outside_the_work_tree() -> Fixtures {
    Fixtures::new_in(Path::new("/tmp")).unwrap()
}

fn mkreflib(args: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mkreflib"))
        .args(args)
        .output()
        .expect("mkreflib")
}

/// 2,000 photos: the counts, the integrity check, the hash of some files, and a thumbnail from the cache for each
/// file. The controls: the check fails for a file with one other byte, and for a thumbnail that is not in the cache.
#[test]
fn the_reference_library_opens_with_a_full_cache() {
    let fx = outside_the_work_tree();
    let dir = fx.dir().join("ref");
    let out = mkreflib(&[&dir, Path::new("2000")]);
    assert!(out.status.success(), "{out:?}");
    let s = check(&dir).unwrap();
    assert_eq!(s.items, 2000, "{s:?}");
    assert!(s.files > 2000 && s.hashed >= 400, "{s:?}");
    assert!(s.bursts > 0 && s.cells < 2000, "{s:?}");
    assert!((1..2000).contains(&s.positions), "{s:?}");

    let (library, cache, _) = folders(&dir);
    let years = std::fs::read_dir(&library).unwrap().count();
    assert!(years > 10, "{years} entries in the library folder");

    // The first file of the library is in the sample of the check.
    let first = first_file(&library);
    let good = std::fs::read(&first).unwrap();
    let time = std::fs::metadata(&first).unwrap().modified().unwrap();
    let put = |bytes: &[u8]| {
        std::fs::write(&first, bytes).unwrap();
        let file = std::fs::File::options().write(true).open(&first).unwrap();
        file.set_modified(time).unwrap();
    };
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    put(&bad);
    let e = check(&dir).unwrap_err().to_string();
    assert!(e.contains("is not the file of its row"), "{e}");
    put(&good);
    check(&dir).unwrap();

    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::create_dir(&cache).unwrap();
    let e = check(&dir).unwrap_err().to_string();
    assert!(e.contains("not in the cache"), "{e}");
}

/// The file with the lowest path: the folders of the layout sort by date, and `.vernicia` is not one of them.
fn first_file(dir: &Path) -> std::path::PathBuf {
    let first = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| !p.ends_with(".vernicia"))
        .min()
        .unwrap();
    if first.is_dir() {
        first_file(&first)
    } else {
        first
    }
}

/// The tool writes nothing into a folder that is not empty or that is in a git work tree, and it needs a count above
/// 0. The control: the same command with an empty folder outside a work tree makes the library.
#[test]
fn a_used_folder_and_a_work_tree_are_refused() {
    let fx = outside_the_work_tree();
    let dir = fx.dir();
    let names = |d: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let refused = |args: &[&Path], text: &str| {
        let out = mkreflib(args);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && err.contains(text), "{out:?}");
    };
    let two = Path::new("2");

    let used = dir.join("used");
    std::fs::create_dir(&used).unwrap();
    std::fs::write(used.join("a"), "a").unwrap();
    refused(&[&used, two], "is not empty");
    assert_eq!(names(&used), ["a"]);

    let tree = dir.join("tree");
    std::fs::create_dir_all(tree.join(".git")).unwrap();
    std::fs::create_dir(tree.join("empty")).unwrap();
    refused(&[&tree.join("new"), two], "git work tree");
    refused(&[&tree.join("empty"), two], "git work tree");
    std::os::unix::fs::symlink(tree.join("empty"), dir.join("link")).unwrap();
    refused(&[&dir.join("link"), two], "git work tree");
    assert_eq!(names(&tree), [".git", "empty"]);
    assert!(names(&tree.join("empty")).is_empty());

    let empty = dir.join("empty");
    std::fs::create_dir(&empty).unwrap();
    refused(&[&empty, Path::new("0")], "usage");
    refused(&[], "usage");
    assert!(names(&empty).is_empty());
    let out = mkreflib(&[&empty, two]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(names(&empty), ["cache", "library", "state"]);
}
