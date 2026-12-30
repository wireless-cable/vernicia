//! The store of locked pictures as other crates get it. The unit tests in `src/vault/tests.rs` have a small scrypt
//! work factor. The library of this test has the full one, as each build for users.

#![cfg(feature = "vault")]

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use vernicia_core::vault::slots::{FreePassword, SLOT_LEN, WORK, new_lock};
use vernicia_core::vault::{Blob, ExposeSecret, Key, Kind, Part, SecretString, StoreId, Vault};

static NO: AtomicBool = AtomicBool::new(false);
const PASSWORD: &str = "a password of the fixture";
/// The recovery key of the fixture. It is a public test vector and protects nothing.
const KEY_FILE: &str = "PUBLIC-TEST-VECTOR-recovery-key.txt";
const HEAD: &str = "\
# Public test vector. No person uses the password and the keys in this file, and they protect nothing.
# The password is in tests/vault.rs. Each path has its bytes in hex on the lines after it.
";
/// The store that the test `write_the_fixture` made.
const ID: &str = "5d7f0c5a9be34a0c8a1fd23b6f0e9c11";

/// The path of each file, and after it lines with a space and up to 50 bytes in hex. The repository holds text files
/// only.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vault-1.txt")
}

/// Writes the files of the fixture to a new folder. The recovery key is next to the store.
fn copy(name: &str) -> PathBuf {
    let to = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&to);
    let mut path = to.clone();
    for line in fs::read_to_string(fixture()).unwrap().lines() {
        if line.starts_with('#') {
            continue;
        }
        let Some(hex) = line.strip_prefix(' ') else {
            path = to.join(line);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(&path).unwrap();
            continue;
        };
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&bytes).unwrap();
    }
    to
}

fn secret(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

fn open(dir: &Path) -> Vault {
    let dotv = File::open(dir).unwrap();
    Vault::open(dotv.as_fd()).unwrap().expect("a store")
}

/// The metadata and the files of the fixture come back with the password and with the recovery key.
#[test]
fn the_recorded_store_opens() {
    let dir = copy("vault-recorded");
    let vault = open(&dir);
    let id = StoreId::parse(ID).unwrap();
    let t = vault.try_password(&secret(PASSWORD), &NO).unwrap();
    assert_eq!(
        t.tried,
        fs::read_dir(dir.join("vault/slots")).unwrap().count()
    );
    let from_password = t.opened.expect("the password opens").key;
    let text = fs::read_to_string(dir.join(KEY_FILE)).unwrap();
    let from_text = Key::from_recovery(&text).unwrap();
    assert_eq!(
        from_password.recovery().expose_secret(),
        from_text.recovery().expose_secret()
    );
    for key in [from_password, from_text] {
        let meta = vault.read_meta(&key, id, &NO).unwrap();
        assert_eq!(meta.files.len(), 1);
        assert_eq!(
            meta.files[0].path().unwrap(),
            Path::new("2024/05/fixture.bin")
        );
        let b = Blob {
            id,
            part: Part::File(0),
        };
        let digest = meta.files[0].digest().unwrap();
        let plain = vault.read(&key, b, &digest, Vec::new(), &NO).unwrap();
        assert_eq!(plain, fixture_bytes());
    }
    assert!(
        vault
            .try_password(&secret("a wrong password"), &NO)
            .unwrap()
            .opened
            .is_none()
    );
}

/// The library outside its unit tests writes slot files with the full work factor. The unit tests use 10.
#[test]
fn a_new_store_has_the_full_work_factor() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vault-new");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let dotv = File::open(&dir).unwrap();
    let free = FreePassword::check(None, secret(PASSWORD), &NO).unwrap();
    let opened = new_lock(dotv.as_fd(), &Key::generate(), free, &|| Ok(()), &NO)
        .unwrap()
        .opened;
    assert!(open(&dir).has_slot(&opened));
    assert_eq!(WORK, 18);
    let mut count = 0;
    for e in fs::read_dir(dir.join("vault/slots")).unwrap() {
        let b = fs::read(e.unwrap().path()).unwrap();
        assert_eq!(b.len(), SLOT_LEN);
        assert_eq!(&b[54..58], b" 18\n");
        count += 1;
    }
    assert!((3..=6).contains(&count));
    // The password of the first lock is in use.
    let e = FreePassword::check(Some(&open(&dir)), secret(PASSWORD), &NO)
        .err()
        .unwrap();
    assert_eq!(e.kind, Kind::InUse);
}

/// More than one chunk of `age`.
fn fixture_bytes() -> Vec<u8> {
    (0..70_000u32).map(|i| (i % 251) as u8).collect()
}

/// Makes the fixture new. Run it by hand only for a new version of the store format: the old fixture shows that a new
/// version still reads the old files.
#[test]
#[ignore = "writes the fixture"]
fn write_the_fixture() {
    use vernicia_core::vault::meta::{FileEntry, Meta, Row, Value};
    assert!(!fixture().exists(), "the old fixture is still there");
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vault-fixture");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let dotv = File::open(&dir).unwrap();
    let key = Key::generate();
    let free = FreePassword::check(None, secret(PASSWORD), &NO).unwrap();
    new_lock(dotv.as_fd(), &key, free, &|| Ok(()), &NO).unwrap();
    let vault = open(&dir);
    let id = StoreId::parse(ID).unwrap();
    let put = |part, bytes: &[u8]| {
        let p = vault.encrypt(&key, Blob { id, part }, bytes, &NO).unwrap();
        let s = vault.place(p).unwrap();
        vault.read_back(&key, &s, &NO).unwrap();
        s
    };
    let file = put(Part::File(0), &fixture_bytes());
    let path = Path::new("2024/05/fixture.bin");
    let files = vec![FileEntry::new(
        path,
        &file.plain,
        1_700_000_000_000_000_000,
        0o644,
    )];
    let row = Row::from([("title".to_owned(), Value::Text("A fixture".into()))]);
    let rows = [("item".to_owned(), vec![row])].into();
    let meta = Meta::new(id, 5, None, files, None, rows);
    put(Part::Meta, meta.to_toml(id).unwrap().as_bytes());
    fs::write(dir.join(KEY_FILE), key.recovery().expose_secret()).unwrap();
    let mut lines = Vec::new();
    let mut folders = vec![dir.clone()];
    while let Some(d) = folders.pop() {
        for e in fs::read_dir(d).unwrap().map(Result::unwrap) {
            let path = e.path();
            if e.file_type().unwrap().is_dir() {
                folders.push(path);
                continue;
            }
            let mut text = format!("{}\n", path.strip_prefix(&dir).unwrap().display());
            for part in fs::read(&path).unwrap().chunks(50) {
                let hex: String = part.iter().map(|b| format!("{b:02x}")).collect();
                text += &format!(" {hex}\n");
            }
            lines.push(text);
        }
    }
    lines.sort();
    fs::write(fixture(), HEAD.to_owned() + &lines.concat()).unwrap();
}
