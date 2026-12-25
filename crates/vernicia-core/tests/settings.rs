//! Settings file read and write in a private folder below the build output, never the real config folder.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use vernicia_core::settings::{self, ImportMode, Settings};

fn private_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settings-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn missing_file_gives_defaults_and_no_message() {
    let l = settings::load(&private_dir("missing").join("vernicia/settings.toml"));
    assert_eq!(l.settings, Settings::default());
    assert!(l.messages.is_empty());
}

#[test]
fn save_then_load_gives_the_same_values() {
    let dir = private_dir("roundtrip");
    let path = dir.join("vernicia/settings.toml");
    let mut s = Settings {
        import_mode: ImportMode::Move,
        gpu: false,
        ..Settings::default()
    };
    settings::save(&path, &s).expect("first save");
    s.faces = false;
    settings::save(&path, &s).expect("save over the old file");
    let l = settings::load(&path);
    assert_eq!(l.settings, s);
    assert!(l.messages.is_empty());
    let names: Vec<_> = fs::read_dir(dir.join("vernicia"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["settings.toml"], "no temp file stays");
}

/// UT-SET-006: the switch *Use more memory* is off without a file and keeps each value through save and load.
#[test]
fn use_more_memory_round_trip() {
    let path = private_dir("more-memory").join("settings.toml");
    assert!(!settings::load(&path).settings.use_more_memory);
    for on in [true, false] {
        let s = Settings {
            use_more_memory: on,
            ..Settings::default()
        };
        settings::save(&path, &s).expect("save");
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains(&format!("use_more_memory = {on}"))
        );
        let l = settings::load(&path);
        assert_eq!(l.settings.use_more_memory, on);
        assert!(l.messages.is_empty());
    }
}

#[test]
fn save_keeps_the_temp_files_of_other_writers() {
    let dir = private_dir("foreign");
    let path = dir.join("settings.toml");
    // The temp names that the first saves of this process can take, so that a save must skip names.
    let foreign: Vec<_> = (0..1000)
        .map(|n| dir.join(format!("settings.toml.tmp-{}-{n}", std::process::id())))
        .collect();
    for f in &foreign {
        fs::write(f, "foreign").unwrap();
    }
    settings::save(&path, &Settings::default()).expect("save");
    assert_eq!(settings::load(&path).settings, Settings::default());
    for f in &foreign {
        assert_eq!(fs::read_to_string(f).unwrap(), "foreign");
    }
    assert_eq!(fs::read_dir(&dir).unwrap().count(), foreign.len() + 1);
}

#[test]
fn file_with_a_bad_value_gives_the_default_and_a_message() {
    let dir = private_dir("bad");
    let path = dir.join("settings.toml");
    fs::write(&path, "import_mode = \"shred\"\ngpu = false\n").unwrap();
    let l = settings::load(&path);
    assert_eq!(l.settings.import_mode, ImportMode::Copy);
    assert!(!l.settings.gpu);
    assert_eq!(l.messages.len(), 1);
}

#[test]
fn unreadable_path_gives_defaults_and_a_message() {
    let dir = private_dir("folder");
    let path = dir.join("settings.toml");
    fs::create_dir(&path).unwrap();
    let l = settings::load(&path);
    assert_eq!(l.settings, Settings::default());
    assert_eq!(l.messages.len(), 1);
}

#[test]
fn oversized_file_gives_defaults_and_a_message() {
    let dir = private_dir("big");
    let path = dir.join("settings.toml");
    fs::write(&path, format!("gpu = false\n#{}\n", "x".repeat(2 << 20))).unwrap();
    let l = settings::load(&path);
    assert_eq!(l.settings, Settings::default());
    assert_eq!(l.messages.len(), 1);
}

/// A file that gave no value stays under a new name at the next save, also one with no read permission, and never over
/// an older one. When it cannot stay, nothing changes. Controls: a missing file and a file with one bad value are not
/// lost.
#[test]
fn a_lost_file_stays_beside_the_new_one() {
    let dir = private_dir("lost");
    let path = dir.join("settings.toml");
    let missing = settings::load(&path);
    assert!(!missing.lost());
    assert_eq!(settings::save_beside(&path, &Settings::default()), Ok(None));
    fs::write(&path, "gpu = 1\n").unwrap();
    assert!(!settings::load(&path).lost());
    for (n, text) in [(1, "gpu = fal"), (2, "library_folder = \"/photos")] {
        fs::write(&path, text).unwrap();
        if n == 2 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        assert!(settings::load(&path).lost());
        let old = dir.join(format!("settings.toml.old-{n}"));
        let kept = settings::save_beside(&path, &Settings::default());
        assert_eq!(kept, Ok(Some(old.clone())));
        fs::set_permissions(&old, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&old).unwrap(), text);
        assert!(settings::load(&path).messages.is_empty());
    }
    assert_eq!(
        fs::read_to_string(dir.join("settings.toml.old-1")).unwrap(),
        "gpu = fal"
    );

    // The save fails after its rename, because it cannot open the folder for the sync: the old file stays. Control: a
    // save that fails before its rename leaves one name.
    fs::write(&path, "gpu = fal").unwrap();
    let count = || fs::read_dir(&dir).unwrap().count();
    let before = count();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
    let failed = settings::save_beside(&path, &Settings::default());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(failed.unwrap_err().kind, settings::Kind::Io);
    assert!(!settings::load(&path).lost(), "control: the rename ran");
    let old = dir.join("settings.toml.old-3");
    assert_eq!(fs::read_to_string(&old).unwrap(), "gpu = fal");
    assert_eq!(count(), before + 1);

    // A folder gets no second name.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(settings::load(&path).lost());
    let before = fs::read_dir(&dir).unwrap().count();
    assert!(settings::save_beside(&path, &Settings::default()).is_err());
    assert!(path.is_dir());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), before);
}

#[test]
fn save_to_a_folder_that_cannot_exist_fails_with_io() {
    let dir = private_dir("nofolder");
    fs::write(dir.join("file"), "").unwrap();
    let e = settings::save(&dir.join("file/settings.toml"), &Settings::default()).unwrap_err();
    assert_eq!(e.kind, settings::Kind::Io);
}

#[test]
fn a_fifo_gives_defaults_and_a_message_and_does_not_block() {
    let dir = private_dir("fifo");
    let path = dir.join("settings.toml");
    let st = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .expect("mkfifo");
    assert!(st.success());
    let (tx, rx) = mpsc::channel();
    let p = path.clone();
    std::thread::spawn(move || tx.send(settings::load(&p)).unwrap());
    let l = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("load returned within 2 s");
    assert_eq!(l.settings, Settings::default());
    assert_eq!(l.messages.len(), 1);
}

#[test]
fn a_symlinked_settings_file_is_read() {
    let dir = private_dir("symlink");
    fs::write(dir.join("real.toml"), "gpu = false\n").unwrap();
    std::os::unix::fs::symlink("real.toml", dir.join("settings.toml")).unwrap();
    let l = settings::load(&dir.join("settings.toml"));
    assert!(!l.settings.gpu);
    assert!(l.messages.is_empty());
}

/// The umask of this process, from `/proc/self/status`.
fn umask() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("Umask:")).unwrap();
    u32::from_str_radix(line["Umask:".len()..].trim(), 8).unwrap()
}

#[test]
fn a_new_folder_is_0700_and_the_file_is_0600() {
    // With a umask that masks all group and other bits, a missing mode passes too.
    assert_ne!(umask() & 0o077, 0o077, "run the test with umask 022");
    let dir = private_dir("modes");
    let path = dir.join("vernicia/settings.toml");
    settings::save(&path, &Settings::default()).expect("save");
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.join("vernicia")), 0o700);
    assert_eq!(mode(&path), 0o600);
}

#[test]
fn parallel_saves_never_give_a_load_the_defaults() {
    let dir = private_dir("parallel");
    let path = dir.join("settings.toml");
    let a = Settings {
        gpu: false,
        ..Settings::default()
    };
    let b = Settings {
        faces: false,
        ..Settings::default()
    };
    settings::save(&path, &a).expect("first save");
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = [a.clone(), b.clone()]
        .into_iter()
        .map(|s| {
            let path = path.clone();
            std::thread::spawn(move || {
                for _ in 0..200 {
                    settings::save(&path, &s).expect("save");
                }
            })
        })
        .collect();
    let reader = {
        let (path, stop) = (path.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut loads = 0;
            while !stop.load(Ordering::Relaxed) {
                let l = settings::load(&path);
                assert!(l.messages.is_empty(), "{:?}", l.messages);
                assert!(l.settings == a || l.settings == b, "{:?}", l.settings);
                loads += 1;
            }
            loads
        })
    };
    let saved = writers.into_iter().map(|w| w.join()).collect::<Vec<_>>();
    stop.store(true, Ordering::Relaxed);
    let read = reader.join();
    assert!(saved.iter().all(Result::is_ok), "a save failed");
    assert!(read.expect("reader") > 0);
    let names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["settings.toml"], "no temp file stays");
}
