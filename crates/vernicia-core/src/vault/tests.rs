//! Tests with generated data in temporary folders. The unit tests use a small scrypt work factor ([`slots::WORK`]).
//! `tests/vault.rs` runs the library as other crates get it, with the full one.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use age::scrypt;
use zeroize::Zeroize;

use super::meta::{FileEntry, META_MAX, Meta, Row, ThumbEntry, VALUE_MAX, Value};
use super::slots::*;
use super::*;

static NEVER: AtomicBool = AtomicBool::new(false);
const NO: &AtomicBool = &NEVER;
thread_local! {
    /// The error of the next flushes of a folder in this thread.
    pub(super) static SYNC_FAULT: Cell<Option<Errno>> = const { Cell::new(None) };
    /// The error of the next `flock` in this thread.
    pub(super) static LOCK_FAULT: Cell<Option<Errno>> = const { Cell::new(None) };
}
/// A child process of a test: `<work> <folder> <password>`.
const CHILD: &str = "VERNICIA_VAULT_TEST_CHILD";

/// A `.vernicia` folder that goes away at the end of the test.
struct Lib {
    path: PathBuf,
    fd: OwnedFd,
}

impl Lib {
    fn new(name: &str) -> Self {
        // The sandbox scripts set TMPDIR. Without it, the folder is in the target folder.
        let base = std::env::var_os("TMPDIR").map(PathBuf::from).or_else(|| {
            let exe = std::env::current_exe().ok()?;
            // A folder above the test program, in the build output of cargo.
            Some(exe.ancestors().nth(3)?.join("tmp"))
        });
        let path = base
            .expect("a folder for the tests")
            .join(format!("vernicia-vault-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self::at(path)
    }

    fn at(path: PathBuf) -> Self {
        let fd = File::open(&path).unwrap().into();
        Self { path, fd }
    }

    fn vault(&self) -> Vault {
        Vault::open(self.fd.as_fd()).unwrap().expect("a store")
    }

    fn lock(&self, password: &str) -> Result<Opened, Error> {
        self.lock_key(password, &Key::generate())
    }

    fn lock_key(&self, password: &str, key: &Key) -> Result<Opened, Error> {
        let free =
            FreePassword::check(Vault::open(self.fd.as_fd())?.as_ref(), secret(password), NO)?;
        let added = new_lock(self.fd.as_fd(), key, free, &|| Ok(()), NO)?;
        added.sync.unwrap();
        Ok(added.opened)
    }

    /// Opens the lock with `old`, and changes its password to `new`.
    fn change(&self, old: &str, new: &str) -> Result<Opened, Error> {
        let o = self.try_(old).opened.expect("the old password opens");
        let free = FreePassword::check(Some(&self.vault()), secret(new), NO)?;
        let (added, replaced) =
            change_password(self.fd.as_fd(), &o.key, &o.slot, free, &|| Ok(()), NO)?;
        assert!(replaced);
        added.sync.unwrap();
        Ok(added.opened)
    }

    fn try_(&self, password: &str) -> Tries {
        self.vault().try_password(&secret(password), NO).unwrap()
    }

    fn opens(&self, password: &str, key: &Key) -> bool {
        self.try_(password).opened.is_some_and(|o| o.key.same(key))
    }

    fn slot_dir(&self) -> PathBuf {
        self.path.join("vault/slots")
    }

    /// The path below `.vernicia`, the inode and the bytes of each regular file.
    fn files(&self) -> BTreeMap<PathBuf, (u64, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, Vec<u8>)>) {
            for e in fs::read_dir(dir).unwrap().map(Result::unwrap) {
                let t = e.file_type().unwrap();
                if t.is_dir() {
                    walk(&e.path(), out);
                } else if t.is_file() {
                    let ino = e.metadata().unwrap().ino();
                    out.insert(e.path(), (ino, fs::read(e.path()).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.path, &mut out);
        out
    }

    fn mtimes(&self) -> BTreeSet<(i64, i64)> {
        fs::read_dir(self.slot_dir())
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap())
            .map(|m| (m.mtime(), m.mtime_nsec()))
            .collect()
    }

    fn tmp_is_empty(&self) -> bool {
        fs::read_dir(self.path.join("vault/tmp"))
            .unwrap()
            .next()
            .is_none()
    }

    fn blob_path(&self, blob: Blob) -> PathBuf {
        let (sub, name) = blob.names();
        self.path.join("vault").join(sub).join(name)
    }

    /// Encrypts and places `plain`.
    fn put(&self, key: &Key, blob: Blob, plain: &[u8]) -> Stored {
        let v = self.vault();
        let p = v.encrypt(key, blob, plain, NO).unwrap();
        v.place(p).unwrap()
    }
}

impl Drop for Lib {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn secret(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

fn blob(part: Part) -> Blob {
    Blob {
        id: StoreId::random().unwrap(),
        part,
    }
}

fn data(n: usize) -> Vec<u8> {
    (0..n as u32)
        .map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()[3])
        .collect()
}

/// The hash of `b`, for the other test modules of the store.
pub(super) fn sha256(b: &[u8]) -> [u8; 32] {
    digest_of(b).sha256
}

fn digest_of(b: &[u8]) -> Digest {
    let mut h = Hasher::default();
    h.add(b);
    h.end()
}

/// A slot file that `age` made with another work factor, or with another content.
fn slot_with(password: &str, factor: u8, content: &str) -> Vec<u8> {
    let mut r = scrypt::Recipient::new(secret(password));
    r.set_work_factor(factor);
    encrypt_for(&r, content.as_bytes())
}

fn encrypt_for(r: &dyn age::Recipient, plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut w = Encryptor::with_recipients(once(r))
        .unwrap()
        .wrap_output(&mut out)
        .unwrap();
    w.write_all(plain).unwrap();
    w.finish().unwrap();
    out
}

fn start(work: &str, lib: &Path, password: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "vault::tests::child", "--nocapture"])
        .env(CHILD, format!("{work} {} {password}", lib.display()))
        .env_remove(vernicia_failpoint::ENV);
    c
}

/// The body of the child processes. It does nothing in a normal run.
#[test]
fn child() {
    let Ok(args) = std::env::var(CHILD) else {
        return;
    };
    let mut args = args.splitn(3, ' ');
    let (work, path, password) = (
        args.next().unwrap(),
        PathBuf::from(args.next().unwrap()),
        args.next().unwrap(),
    );
    match work {
        "lock" => {
            let lib = Lib::at(path);
            let r = lib.lock(password);
            // The parent uses the folder.
            std::mem::forget(lib);
            r.unwrap();
        }
        "change" => {
            let lib = Lib::at(path);
            let r = lib.change("the first password", password);
            std::mem::forget(lib);
            r.unwrap();
        }
        "blob" => {
            let lib = Lib::at(path);
            let key = lib.try_(password).opened.unwrap().key;
            lib.put(&key, blob(Part::File(0)), &data(100_000));
            std::mem::forget(lib);
        }
        "memory" => memory_child(password),
        "full" => full_disk_child(Lib::at(path), password),
        "read-only" => read_only_child(Lib::at(path), password),
        w => panic!("{w}"),
    }
    println!("child: done");
}

#[test]
fn passwords_have_12_characters_or_more() {
    let lib = Lib::new("short");
    let check = |p: &str| FreePassword::check(None, secret(p), NO).map(drop);
    assert_eq!(check("eleven char").unwrap_err().kind, Kind::Short);
    // 11 characters with more than 12 bytes.
    assert_eq!(check("ääääääääääa").unwrap_err().kind, Kind::Short);
    assert!(check("twelve chars").is_ok());
    assert!(!lib.path.join(DIR).exists());
}

/// Three picture locks in one store: each password opens its own key, and no new one changes a file of another one.
#[test]
fn three_locks_are_independent() {
    let lib = Lib::new("three");
    let passwords = ["first password", "second password", "third password"];
    let mut keys: Vec<Key> = Vec::new();
    let mut before = BTreeMap::new();
    for p in passwords {
        let o = lib.lock(p).unwrap();
        assert!(lib.vault().has_slot(&o));
        let after = lib.files();
        for (path, file) in &before {
            assert_eq!(after.get(path), Some(file), "a new lock changed a file");
        }
        let id = StoreId::random().unwrap();
        for part in [Part::File(0), Part::Thumb] {
            lib.put(&o.key, Blob { id, part }, &data(70_000));
        }
        keys.push(o.key);
        before = lib.files();
        assert!(lib.tmp_is_empty());
        assert_eq!(lib.mtimes().len(), 1, "the times of the slot files");
    }
    let slots = fs::read_dir(lib.slot_dir()).unwrap().count();
    assert!((5..=8).contains(&slots), "{slots}");
    for (n, p) in passwords.iter().enumerate() {
        let t = lib.try_(p);
        assert_eq!(t.tried, slots);
        let o = t.opened.expect("the password opens");
        assert!(!o.second);
        for (m, k) in keys.iter().enumerate() {
            assert_eq!(o.key.same(k), n == m);
        }
    }
    let t = lib.try_("a wrong password");
    assert!(t.opened.is_none());
    assert_eq!(t.tried, slots);
    for (path, (_, b)) in lib.files() {
        let mode = fs::metadata(&path).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        if path.starts_with(lib.slot_dir()) {
            assert_eq!(b.len(), SLOT_LEN);
        }
        // The recovery key and the public key of no picture lock are in a file.
        for k in &keys {
            let public = k.public().to_string();
            for text in [k.recovery().expose_secret(), public.as_str()] {
                let part = &text.as_bytes()[20..40];
                assert!(!b.windows(part.len()).any(|w| w == part));
            }
        }
    }
    assert_eq!(lib.files(), before, "a try changed a file");
}

/// The slot files of a new store: 1 real one and 2 to 5 dummies. Only one opens.
#[test]
fn a_new_store_has_3_to_6_slot_files() {
    let mut counts = BTreeSet::new();
    let mut places = HashSet::new();
    for n in 0..50 {
        let lib = Lib::new(&format!("count-{n}"));
        let o = lib.lock("the only password").unwrap();
        let slots = lib.vault().read_slots().unwrap();
        counts.insert(slots.len());
        assert_eq!(lib.mtimes().len(), 1);
        let t = lib.try_("the only password").opened.unwrap();
        assert!(t.key.same(&o.key) && !t.second);
        places.insert(slots.iter().position(|s| s.1 == t.slot.1).unwrap());
    }
    assert_eq!(counts, BTreeSet::from([3, 4, 5, 6]));
    assert!(places.len() > 2, "the real one has no fixed place");
}

#[test]
fn a_password_in_use_is_refused() {
    let lib = Lib::new("in-use");
    // The check is older than the first lock. The new lock tries the slot files that came later.
    let old = FreePassword::check(None, secret("the same password"), NO).unwrap();
    let first = lib.lock("the same password").unwrap();
    let before = lib.files();
    let e = lib.lock("the same password").unwrap_err();
    assert_eq!(
        (e.kind, e.text.as_str()),
        (Kind::InUse, "Choose another password.")
    );
    let e = new_lock(lib.fd.as_fd(), &Key::generate(), old, &|| Ok(()), NO).unwrap_err();
    assert_eq!(e.kind, Kind::InUse);
    assert_eq!(lib.files(), before);
    assert!(lib.opens("the same password", &first.key));
}

/// With 16 slot files, there is no new lock, and no file changes. More slot files from another store all get a try.
#[test]
fn the_limit_stops_a_new_lock_and_no_try() {
    let lib = Lib::new("limit");
    lib.lock("password number 0").unwrap();
    let mut n = 1;
    while fs::read_dir(lib.slot_dir()).unwrap().count() < SLOTS_MAX {
        lib.lock(&format!("password number {n}")).unwrap();
        n += 1;
    }
    let before = lib.files();
    let e = lib.lock("one more password").unwrap_err();
    assert_eq!(e.kind, Kind::TooMany);
    assert_eq!(lib.files(), before);
    for m in 0..4u8 {
        let password = format!("a merged password {m}");
        let key = Key::generate();
        let slot = slot_with(&password, WORK, key.recovery().expose_secret());
        fs::write(lib.slot_dir().join(hex(&[m; 16])), slot).unwrap();
        assert!(lib.opens(&password, &key));
    }
    // These names are not of vernicia.
    for other in ["notes.txt", "00", &"A".repeat(32)] {
        fs::write(lib.slot_dir().join(other), "x").unwrap();
    }
    for m in 0..n {
        let t = lib.try_(&format!("password number {m}"));
        assert!(t.opened.is_some());
        assert_eq!(t.tried, 20);
    }
}

#[test]
fn two_locks_with_one_password_give_the_mark() {
    let lib = Lib::new("second");
    let o = lib.lock("the same password").unwrap();
    let text = o.key.recovery();
    let other = Key::generate();
    // The same identity under the same password is one picture lock.
    let same = slot_with("the same password", WORK, text.expose_secret());
    fs::write(lib.slot_dir().join("f".repeat(32)), same).unwrap();
    assert!(!lib.try_("the same password").opened.unwrap().second);
    let slot = slot_with("the same password", WORK, other.recovery().expose_secret());
    fs::write(lib.slot_dir().join("0".repeat(32)), slot).unwrap();
    let t = lib.try_("the same password").opened.unwrap();
    assert!(t.second);
    assert!(t.key.same(&other), "the first name in byte order opens");
    // VLT-011: after a change of the password, each one has its own.
    lib.change("the same password", "the new password").unwrap();
    assert!(lib.opens("the new password", &other));
    let t = lib.try_("the same password").opened.unwrap();
    assert!(t.key.same(&o.key) && !t.second);
}

/// VLT-013: a change replaces one slot file, and each other file stays the same one. All slot files have one time.
#[test]
fn a_change_of_a_password_replaces_only_its_slot_file() {
    let lib = Lib::new("change");
    let a = lib.lock("the first password").unwrap();
    let b = lib.lock("the second password").unwrap();
    lib.put(&a.key, blob(Part::File(0)), &data(1000));
    let before = lib.files();
    for (new, kind) in [
        ("the second password", Kind::InUse),
        ("the first password", Kind::InUse),
        ("eleven char", Kind::Short),
    ] {
        let e = lib.change("the first password", new).unwrap_err();
        assert_eq!(e.kind, kind);
        if kind == Kind::InUse {
            assert_eq!(e.text, "Choose another password.");
        }
        assert_eq!(lib.files(), before);
    }
    // The check of the password is older than the lock that has it now.
    let old = FreePassword::check(None, secret("the second password"), NO).unwrap();
    let e = change_password(lib.fd.as_fd(), &a.key, &a.slot, old, &|| Ok(()), NO);
    let e = e.unwrap_err();
    assert_eq!(e.kind, Kind::InUse);
    assert_eq!(lib.files(), before);
    let own = lib.slot_dir().join(&a.slot.0);
    let new = lib
        .change("the first password", "the new password")
        .unwrap();
    let after = lib.files();
    let changed = |(p, f): &(&PathBuf, &(u64, Vec<u8>))| after.get(*p) != Some(f);
    let changed: Vec<_> = before.iter().filter(changed).map(|(p, _)| p).collect();
    assert_eq!((after.len(), changed), (before.len(), vec![&own]));
    assert_eq!(fs::metadata(&own).unwrap().mode() & 0o777, 0o600);
    assert_eq!(lib.mtimes().len(), 1);
    assert!(lib.vault().has_slot(&new) && !lib.vault().has_slot(&a));
    assert!(lib.try_("the first password").opened.is_none());
    assert!(lib.opens("the new password", &a.key));
    assert!(lib.opens("the second password", &b.key));

    // The slot file is not the one that the password opened, or it is gone: the new one gets its own name, and each other
    // file stays. Without the store, nothing changes.
    let change = |slot: &Slot, new: &str| {
        let free = FreePassword::check(None, secret(new), NO).unwrap();
        change_password(lib.fd.as_fd(), &a.key, slot, free, &|| Ok(()), NO)
    };
    let before = lib.files();
    let added = |p: &str| {
        let now = lib.files();
        assert!(before.iter().all(|(p, f)| *p == own || now[p] == *f));
        assert_eq!(lib.mtimes().len(), 1);
        let o = lib.try_(p).opened.expect("the new password opens");
        assert!(o.key.same(&a.key));
        fs::remove_file(lib.slot_dir().join(&o.slot.0)).unwrap();
        now.len()
    };
    let (r, replaced) = change(&a.slot, "one more password").unwrap();
    assert!(!replaced && lib.vault().has_slot(&r.opened));
    assert!(lib.opens("the new password", &a.key));
    assert_eq!(added("one more password"), before.len() + 1);
    fs::remove_file(&own).unwrap();
    assert!(!change(&new.slot, "one more password").unwrap().1);
    assert!(!own.exists());
    assert_eq!(added("one more password"), before.len());
    fs::write(&own, &new.slot.1).unwrap();
    fs::rename(lib.path.join(DIR), lib.path.join("away")).unwrap();
    let e = change(&new.slot, "one more password").unwrap_err();
    assert_eq!(e.kind, Kind::Missing);
    assert!(!lib.path.join(DIR).exists());
    fs::rename(lib.path.join("away"), lib.path.join(DIR)).unwrap();
    recover(lib.fd.as_fd()).unwrap();
    let bytes = |f: BTreeMap<PathBuf, (u64, Vec<u8>)>| -> Vec<_> {
        f.into_iter().map(|(p, (_, b))| (p, b)).collect()
    };
    assert_eq!(bytes(lib.files()), bytes(before));
}

#[test]
fn a_recovery_key_opens_and_gets_a_new_password() {
    let lib = Lib::new("recovery");
    let o = lib.lock("a forgotten password").unwrap();
    let text = o.key.recovery();
    let text = text.expose_secret();
    assert_eq!(text.len(), 77);
    assert!(text.starts_with("AGE-SECRET-KEY-PQ-1"));
    let key = Key::from_recovery(&format!(" {text}\n")).expect("the key is good");
    assert!(key.same(&o.key));
    for i in 0..text.len() {
        let mut b = text.as_bytes().to_vec();
        b[i] = if b[i] == b'Q' { b'P' } else { b'Q' };
        assert!(
            Key::from_recovery(&String::from_utf8(b).unwrap()).is_none(),
            "{i}"
        );
    }
    lib.lock_key("the new password", &key).unwrap();
    assert!(lib.opens("a forgotten password", &key));
    assert!(lib.opens("the new password", &key));
}

/// Hostile slot files. Each one with a right password would open without the check, and none changes.
#[test]
fn hostile_slot_files_get_no_try() {
    let lib = Lib::new("hostile-slots");
    let o = lib.lock("the good password").unwrap();
    let good = lib.vault().read_slots().unwrap().len();
    let text = Key::generate().recovery();
    let text = text.expose_secret();
    let p = "the hostile password";
    let dir = lib.slot_dir();
    let name = |n: u8| dir.join(hex(&[n; 16]));
    // The control: this one is good, and its password opens it.
    fs::write(name(0), slot_with(p, WORK, text)).unwrap();
    assert_eq!(lib.try_(p).tried, good + 1);
    assert!(lib.try_(p).opened.is_some());
    fs::remove_file(name(0)).unwrap();

    let outside = lib.path.join("outside");
    fs::write(&outside, slot_with(p, WORK, text)).unwrap();
    symlink(&outside, name(1)).unwrap();
    fs::hard_link(&outside, name(2)).unwrap();
    let status = Command::new("mkfifo").arg(name(3)).status().unwrap();
    assert!(status.success());
    fs::create_dir(name(4)).unwrap();
    // `age` takes a lower work factor, and it takes a higher one up to its own limit.
    fs::write(name(5), slot_with(p, WORK - 1, text)).unwrap();
    fs::write(name(6), slot_with(p, WORK + 1, text)).unwrap();
    let mut b = slot_with(p, WORK, text);
    b[55..57].copy_from_slice(b"30");
    fs::write(name(7), &b).unwrap();
    fs::write(name(8), &slot_with(p, WORK, text)[..SLOT_LEN - 1]).unwrap();
    let mut b = slot_with(p, WORK, text);
    b.push(0);
    fs::write(name(9), b).unwrap();
    fs::write(name(10), vec![b'A'; 1 << 20]).unwrap();
    fs::write(name(11), "").unwrap();
    let before = lib.files();
    let t = lib.try_(p);
    assert!(t.opened.is_none());
    assert_eq!(t.tried, good);
    assert!(lib.opens("the good password", &o.key));
    // A slot file of the right length that holds no identity.
    fs::write(name(12), slot_with(p, WORK, &"x".repeat(77))).unwrap();
    let t = lib.try_(p);
    assert!(t.opened.is_none());
    assert_eq!(t.tried, good + 1);
    fs::remove_file(name(12)).unwrap();
    recover(lib.fd.as_fd()).unwrap();
    assert_eq!(lib.files(), before);
}

/// The count of rounds of a mutation test: 1 in the gate, more by hand with `VERNICIA_VAULT_ROUNDS`.
fn rounds() -> u32 {
    std::env::var("VERNICIA_VAULT_ROUNDS").map_or(1, |v| v.parse().unwrap())
}

/// One changed bit in each byte of a slot file, and random splices: it never opens and never panics.
#[test]
fn a_changed_slot_file_does_not_open() {
    let key = Key::generate();
    let good = slot_with("the password", WORK, key.recovery().expose_secret());
    let pw = secret("the password");
    assert!(try_slot(&good, &pw).is_some_and(|k| k.same(&key)));
    for round in 0..rounds() {
        for i in 0..good.len() {
            let mut b = good.clone();
            b[i] ^= 1 << ((i as u32 + round) % 8);
            assert!(try_slot(&b, &pw).is_none(), "byte {i}, round {round}");
        }
        for _ in 0..50 {
            let b = splice(&good);
            assert!(b == good || try_slot(&b, &pw).is_none(), "{b:?}");
        }
    }
}

/// Copies, cuts or overwrites a random part.
fn splice(b: &[u8]) -> Vec<u8> {
    let r = random::<8>().unwrap();
    let at = |i: usize| usize::from(u16::from_le_bytes([r[i], r[i + 1]])) % b.len();
    let (from, to, len) = (at(0), at(2), 1 + at(4) % 64);
    let part = &b[from..(from + len).min(b.len())];
    let mut out = b.to_vec();
    match r[6] % 3 {
        0 => drop(out.splice(to..to, part.iter().copied())),
        1 => drop(out.drain(to..(to + len).min(b.len()))),
        _ => {
            for (o, p) in out[to..].iter_mut().zip(part) {
                *o = *p;
            }
        }
    }
    out
}

#[test]
fn the_count_of_tries_follows_cores_and_memory() {
    let gib = 1u64 << 30;
    // The memory of a try with the smaller factor of the unit tests.
    let mem = 1024u64 << WORK;
    assert_eq!(at_once(8, 16, 64 * gib), 8);
    assert_eq!(at_once(40, 64, 64 * gib), 16);
    assert_eq!(at_once(8, 2, 64 * gib), 2);
    assert_eq!(at_once(8, 16, 2 * 3 * mem), 3);
    assert_eq!(at_once(8, 16, 0), 1);
    assert_eq!(at_once(0, 16, gib), 1);
}

/// VLT-011: with one core, or with little free memory, the same password opens the same lock. No second thread runs, so
/// one try runs after the other.
#[test]
fn a_small_computer_tries_one_slot_file_at_a_time() {
    let lib = Lib::new("small-computer");
    let locks = ["the first password", "the second password"].map(|p| (p, lib.lock(p).unwrap()));
    let slots = lib.vault().read_slots().unwrap().len();
    assert!(slots >= 4, "control: {slots}");
    for computer in [(1, 64 << 30), (64, 0)] {
        COMPUTER.set(Some(computer));
        for (p, o) in &locks {
            TRIES.set(0);
            let t = lib.try_(p);
            assert_eq!((t.tried, TRIES.get()), (slots, slots), "{computer:?}");
            assert!(t.opened.unwrap().key.same(&o.key));
        }
        TRIES.set(0);
        assert!(lib.try_("a wrong password").opened.is_none());
        assert_eq!(TRIES.get(), slots);
    }
    COMPUTER.set(None);
}

#[test]
fn free_memory_reads_the_lowest_limit() {
    let lib = Lib::new("memory");
    let (proc, cg) = (lib.path.join("proc"), lib.path.join("cg"));
    fs::create_dir_all(proc.join("self")).unwrap();
    fs::create_dir_all(cg.join("a/b")).unwrap();
    assert_eq!(free_memory(&proc, &cg), None, "not known");
    fs::write(
        proc.join("meminfo"),
        "MemFree: 1 kB\nMemAvailable:   1000 kB\n",
    )
    .unwrap();
    assert_eq!(free_memory(&proc, &cg), Some(1_024_000));
    fs::write(proc.join("self/cgroup"), "0::/a/b\n").unwrap();
    fs::write(cg.join("a/b/memory.max"), "max\n").unwrap();
    assert_eq!(free_memory(&proc, &cg), Some(1_024_000));
    // A limit of the folder above applies too.
    fs::write(cg.join("a/memory.max"), "500000\n").unwrap();
    fs::write(cg.join("a/memory.current"), "100000\n").unwrap();
    assert_eq!(free_memory(&proc, &cg), Some(400_000));
    fs::write(cg.join("a/memory.current"), "600000\n").unwrap();
    assert_eq!(free_memory(&proc, &cg), Some(0));
    // On this computer, the value is known.
    assert!(free_memory(Path::new("/proc"), Path::new("/sys/fs/cgroup")) > Some(0));
}

#[test]
fn all_jobs_run_with_the_given_count_at_the_same_time() {
    use std::sync::atomic::AtomicUsize;
    let jobs: Vec<usize> = (0..20).collect();
    for limit in [1, 4] {
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let r = run_all(&jobs, limit, NO, |j| {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            now.fetch_sub(1, Ordering::SeqCst);
            j * 2
        });
        assert_eq!(r.unwrap(), (0..20).map(|j| j * 2).collect::<Vec<_>>());
        assert_eq!(most.into_inner(), limit);
    }
    let cancel = AtomicBool::new(false);
    let ran = AtomicUsize::new(0);
    let e = run_all(&jobs, 1, &cancel, |j| {
        ran.fetch_add(1, Ordering::Relaxed);
        cancel.store(*j == 2, Ordering::Relaxed);
    });
    assert_eq!(e.unwrap_err().kind, Kind::Cancelled);
    assert_eq!(ran.into_inner(), 3);
}

#[test]
fn another_holder_of_the_lock_gives_busy() {
    let lib = Lib::new("busy");
    lib.lock("the password").unwrap();
    let held = take_locks(&lib.fd, false, Duration::ZERO).unwrap();
    let e = take_locks(&lib.fd, false, Duration::ZERO).unwrap_err();
    assert_eq!(e.kind, Kind::Busy);
    // The recovery leaves the temp file of the holder.
    let temp = lib.path.join("vault/tmp/x");
    fs::write(&temp, "x").unwrap();
    recover(lib.fd.as_fd()).unwrap();
    assert!(temp.exists());
    drop(held);
    recover(lib.fd.as_fd()).unwrap();
    assert!(!temp.exists());
}

/// Several processes make a lock at the same time, also the first one of the store.
#[test]
fn processes_make_locks_at_the_same_time() {
    let lib = Lib::new("processes");
    let passwords: Vec<String> = (0..4).map(|n| format!("password of process {n}")).collect();
    let children: Vec<_> = passwords
        .iter()
        .map(|p| {
            start("lock", &lib.path, p)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for c in children {
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("child: done"));
    }
    let mut keys: Vec<Key> = Vec::new();
    for p in &passwords {
        let key = lib.try_(p).opened.expect("each lock is there").key;
        assert!(!keys.iter().any(|k| k.same(&key)));
        keys.push(key);
    }
    let slots = fs::read_dir(lib.slot_dir()).unwrap().count();
    assert!((6..=9).contains(&slots), "one set of dummies: {slots}");
    assert_eq!(lib.mtimes().len(), 1);
    assert!(lib.tmp_is_empty());
    assert!(!lib.path.join("vault.new").exists());
}

/// Runs the child with a failpoint and checks that it stopped there.
#[cfg(feature = "it")]
fn killed(work: &str, lib: &Lib, password: &str, point: &str) {
    use std::os::unix::process::ExitStatusExt;
    let out = start(work, &lib.path, password)
        .env(vernicia_failpoint::ENV, point)
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{point}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&format!("failpoint {point}: abort")));
}

/// VLT-010: another program puts a folder at `vault.new` during the work before the store. vernicia does not take it as
/// its own, makes no store and does not touch the folder. The control: the same call without the folder.
#[test]
fn a_foreign_new_folder_stops_the_first_lock() {
    let lib = Lib::new("foreign-new");
    let foreign = lib.path.join("vault.new");
    let lock = |put: bool| {
        let free = FreePassword::check(None, secret("the first password"), NO).unwrap();
        let prepare = || {
            if put {
                fs::create_dir(&foreign).unwrap();
                fs::write(foreign.join("notes"), b"x").unwrap();
            }
            Ok(())
        };
        new_lock(lib.fd.as_fd(), &Key::generate(), free, &prepare, NO).map(drop)
    };
    assert_eq!(lock(true).unwrap_err().kind, Kind::Unsafe);
    assert_eq!(fs::read_dir(&foreign).unwrap().count(), 1);
    assert!(!lib.path.join(DIR).exists());
    fs::remove_dir_all(&foreign).unwrap();
    lock(false).unwrap();
}

/// A kill at each step of the first lock leaves no store or a complete one. The next try works.
#[cfg(feature = "it")]
#[test]
fn a_kill_in_the_first_lock_leaves_no_store_or_a_complete_one() {
    let p = "the first password";
    for (point, complete) in [
        ("vault-store-after-dir", false),
        ("vault-store-after-mark", false),
        ("vault-store-after-slot", false),
        ("vault-store-before-rename", false),
        ("vault-store-after-rename", true),
        ("vault-slot-before-times", true),
    ] {
        let lib = Lib::new(point);
        killed("lock", &lib, p, point);
        recover(lib.fd.as_fd()).unwrap();
        assert_eq!(lib.path.join(DIR).exists(), complete, "{point}");
        assert_eq!(lib.path.join("vault.new").exists(), !complete, "{point}");
        if complete {
            assert!(lib.try_(p).opened.is_some(), "{point}");
        } else {
            let o = lib.lock(p).unwrap();
            assert!(lib.opens(p, &o.key), "{point}");
        }
        assert!(!lib.path.join("vault.new").exists());
        assert!(!lib.path.join(DIR).join(NEW_MARK).exists(), "{point}");
        assert_eq!(lib.mtimes().len(), 1, "{point}");
    }
}

/// A kill at each step of a later lock leaves the store as it was, or with the complete new lock.
#[cfg(feature = "it")]
#[test]
fn a_kill_in_a_later_lock_changes_no_other_lock() {
    let (a, b) = ("the first password", "the second password");
    for (point, complete) in [
        ("vault-slot-after-write", false),
        ("vault-slot-before-link", false),
        ("vault-place-two-names", true),
        ("vault-slot-after-link", true),
        ("vault-slot-before-times", true),
    ] {
        let lib = Lib::new(&format!("later-{point}"));
        let first = lib.lock(a).unwrap();
        lib.put(&first.key, blob(Part::File(0)), &data(1000));
        // The new slot file must differ in its time.
        for e in fs::read_dir(lib.slot_dir()).unwrap() {
            let f = File::open(e.unwrap().path()).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
        }
        let before = lib.files();
        killed("lock", &lib, b, point);
        assert_eq!(lib.mtimes().len(), 1 + usize::from(complete), "{point}");
        recover(lib.fd.as_fd()).unwrap();
        assert!(lib.tmp_is_empty(), "{point}");
        assert_eq!(lib.mtimes().len(), 1, "{point}");
        let after = lib.files();
        assert_eq!(after.len(), before.len() + usize::from(complete), "{point}");
        for (path, file) in &before {
            assert_eq!(after.get(path), Some(file), "{point}");
        }
        assert!(lib.opens(a, &first.key));
        assert_eq!(lib.try_(b).opened.is_some(), complete, "{point}");
    }
}

/// VLT-013: after a kill at each step of a change, exactly one of the two passwords opens the lock.
#[cfg(feature = "it")]
#[test]
fn a_kill_during_a_change_leaves_one_password() {
    let (a, b, new) = (
        "the first password",
        "the second password",
        "the new password",
    );
    for (point, complete) in [
        ("vault-slot-after-write", false),
        ("vault-slot-before-rename", false),
        ("vault-slot-after-rename", true),
        ("vault-slot-before-times", true),
    ] {
        let lib = Lib::new(&format!("change-{point}"));
        let first = lib.lock(a).unwrap();
        let second = lib.lock(b).unwrap();
        for e in fs::read_dir(lib.slot_dir()).unwrap() {
            let f = File::open(e.unwrap().path()).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
        }
        let before = lib.files();
        killed("change", &lib, new, point);
        assert_eq!(lib.mtimes().len(), 1 + usize::from(complete), "{point}");
        recover(lib.fd.as_fd()).unwrap();
        assert!(lib.tmp_is_empty(), "{point}");
        assert_eq!(lib.mtimes().len(), 1, "{point}");
        let own = lib.slot_dir().join(&first.slot.0);
        let after = lib.files();
        assert_eq!(after.len(), before.len(), "{point}");
        for (path, file) in &before {
            let same = after.get(path) == Some(file);
            assert_eq!(same, *path != own || !complete, "{point}");
        }
        assert_eq!(lib.opens(new, &first.key), complete, "{point}");
        assert_eq!(lib.opens(a, &first.key), !complete, "{point}");
        assert!(lib.opens(b, &second.key), "{point}");
    }
}

#[cfg(feature = "it")]
#[test]
fn a_kill_during_a_write_leaves_no_half_file() {
    let p = "the password";
    for (point, files) in [
        ("vault-blob-after-flush", 0),
        ("vault-place-two-names", 1),
        ("vault-blob-after-link", 1),
    ] {
        let lib = Lib::new(point);
        let key = lib.lock(p).unwrap().key;
        let before = lib.files();
        killed("blob", &lib, p, point);
        recover(lib.fd.as_fd()).unwrap();
        assert!(lib.tmp_is_empty());
        let mut after = lib.files();
        after.retain(|path, _| !before.contains_key(path));
        assert_eq!(after.len(), files, "{point}");
        for path in after.into_keys() {
            let file = File::open(path).unwrap();
            let (plain, _) = decrypt(file, &key, 1 << 20, &mut std::io::sink(), NO).unwrap();
            assert_eq!(plain, digest_of(&data(100_000)));
        }
    }
}

/// The recovery key and its raw bytes are in the memory while the key lives, and not after its drop. The password
/// too. The needles in the memory of the test are changed with XOR.
fn memory_child(password: &str) {
    const X: u8 = 0x5a;
    let hide = |b: &[u8]| b.iter().map(|c| c ^ X).collect::<Vec<u8>>();
    let found = |needle: &[u8]| {
        use std::os::unix::fs::FileExt;
        let mem = File::open("/proc/self/mem").unwrap();
        let mut hits = 0;
        let mut buf = vec![0u8; 1 << 16];
        for l in fs::read_to_string("/proc/self/maps").unwrap().lines() {
            let mut f = l.split(' ');
            let (range, perms) = (f.next().unwrap(), f.next().unwrap());
            if !perms.starts_with("rw") {
                continue;
            }
            let (a, b) = range.split_once('-').unwrap();
            let hex = |s| u64::from_str_radix(s, 16).unwrap();
            let own = buf.as_ptr() as u64;
            let (mut at, end) = (hex(a), hex(b));
            while at < end {
                let want = buf.len().min((end - at) as usize);
                // The first pages of a thread stack are a guard that cannot be read.
                let n = mem.read_at(&mut buf[..want], at).unwrap_or(0);
                if n < needle.len() {
                    at = (at | 0xfff) + 1;
                    continue;
                }
                for i in 0..=n - needle.len() {
                    let here = at + i as u64;
                    if buf[i] == needle[0] ^ X
                        && !(own..own + buf.len() as u64).contains(&here)
                        && buf[i..].iter().zip(needle).all(|(b, n)| *b == n ^ X)
                    {
                        hits += 1;
                    }
                }
                at += (n - needle.len() + 1) as u64;
            }
        }
        buf.zeroize();
        hits
    };
    // The 5-bit groups of Bech32 after the prefix, without the checksum of 6 characters.
    let raw = |text: &str| {
        let digits = "QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L";
        let (mut acc, mut bits, mut out) = (0u32, 0, Vec::new());
        for c in text["AGE-SECRET-KEY-PQ-1".len()..text.len() - 6].chars() {
            acc = (acc << 5 | digits.find(c).unwrap() as u32) & 0xfff;
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8 ^ X);
            }
        }
        out
    };
    let slot = {
        let text = Zeroizing::new(password.to_owned() + " in a child");
        let key = Key::generate();
        (
            clean_stack(|| encrypt_slot(secret(&text), &key)).unwrap(),
            hide(text.as_bytes()),
        )
    };
    let (slot, hidden_password) = slot;
    let make = || {
        SecretString::from(
            hidden_password
                .iter()
                .map(|b| (b ^ X) as char)
                .collect::<String>(),
        )
    };
    let password = make();
    let key = clean_stack(|| try_slot(&slot, &password)).unwrap();
    let text = key.recovery();
    let (hidden_raw, hidden_text) = (
        raw(text.expose_secret()),
        hide(text.expose_secret().as_bytes()),
    );
    // Each use of the key.
    let lib = Lib::new("memory-child");
    let new = lib.lock_key(password.expose_secret(), &key).unwrap();
    let b = blob(Part::File(0));
    let s = lib.put(&key, b, &data(1000));
    lib.vault().read_back(&key, &s, NO).unwrap();
    assert!(lib.try_(password.expose_secret()).opened.is_some());
    drop((new, lib));
    // The controls: the search finds each value that lives.
    assert!(found(&hidden_password) > 0, "the password");
    assert!(found(&hidden_text) > 0, "the text of the key");
    assert!(found(&hidden_raw) > 0, "the key");
    drop((text, password));
    drop(key);
    assert_eq!(found(&hidden_password), 0, "the password");
    assert_eq!(found(&hidden_text), 0, "the text of the key");
    assert_eq!(found(&hidden_raw), 0, "the key");
    // A panic in a step with a key. The control has no wipe.
    let panics = || {
        let mut many = [0u8; 32 << 10];
        for (m, h) in many.iter_mut().zip(hidden_raw.iter().cycle()) {
            *m = h ^ X;
        }
        std::hint::black_box(&many);
        panic!("a test");
    };
    let _ = std::panic::catch_unwind(panics);
    assert!(found(&hidden_raw) > 0, "the control");
    let _ = std::panic::catch_unwind(|| clean_stack(panics));
    assert_eq!(found(&hidden_raw), 0, "after a panic");
}

#[test]
fn keys_and_passwords_are_overwritten_in_memory() {
    let out = start("memory", Path::new("/"), "the password")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("child: done"));
}

#[test]
fn files_come_back_with_the_same_bytes() {
    let lib = Lib::new("round-trip");
    let key = lib.lock("the password").unwrap().key;
    let v = lib.vault();
    for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK, 200_000] {
        let plain = data(size);
        let b = blob(Part::File(1));
        let s = lib.put(&key, b, &plain);
        let on_disk = fs::read(lib.blob_path(b)).unwrap();
        assert!(on_disk.starts_with(HEADER_START));
        assert_eq!(s.plain, digest_of(&plain));
        assert_eq!(s.cipher, digest_of(&on_disk));
        v.read_back(&key, &s, NO).unwrap();
        assert_eq!(v.read(&key, b, &s.plain, Vec::new(), NO).unwrap(), plain);
        // A good file of the same key, but not the one that vernicia wrote.
        for in_plain in [true, false] {
            let mut other = s;
            let d = if in_plain {
                &mut other.plain
            } else {
                &mut other.cipher
            };
            d.sha256[0] ^= 1;
            assert_eq!(
                v.read_back(&key, &other, NO).unwrap_err().kind,
                Kind::Damaged
            );
        }
        let e = v.read_back(&Key::generate(), &s, NO).unwrap_err();
        assert_eq!(e.kind, Kind::NotOurs);
        assert_eq!(
            e.to_string(),
            "NotOurs: the key does not open a file in the folder of the locked pictures"
        );
    }
    assert!(lib.tmp_is_empty());
}

/// A sink that tells how many bytes it got and that it was dropped.
struct Spy(Rc<Cell<(usize, bool)>>);

impl Write for Spy {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.set((self.0.get().0 + b.len(), false));
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Spy {
    fn drop(&mut self) {
        self.0.set((self.0.get().0, true));
    }
}

/// Damage in the header, in each chunk and at each border of a chunk. `age` gives out the good chunks before the bad
/// one, and the caller never gets them.
#[test]
fn a_damaged_file_gives_no_data() {
    let lib = Lib::new("damaged");
    let key = lib.lock("the password").unwrap().key;
    let v = lib.vault();
    let b = blob(Part::File(0));
    let s = lib.put(&key, b, &data(3 * CHUNK + 100));
    let path = lib.blob_path(b);
    let good = fs::read(&path).unwrap();
    let start = header_end(&good).unwrap() + NONCE;
    let fails = |bytes: &[u8], what: &str| {
        fs::write(&path, bytes).unwrap();
        let seen = Rc::new(Cell::new((0, false)));
        let r = v.read(&key, b, &s.plain, Spy(seen.clone()), NO);
        let kind = r.map(drop).expect_err(what).kind;
        assert!(
            matches!(kind, Kind::Damaged | Kind::NotOurs),
            "{what}: {kind:?}"
        );
        assert_eq!(v.read_back(&key, &s, NO).unwrap_err().kind, kind, "{what}");
        assert!(seen.get().1, "{what}: the sink is gone");
        assert_eq!(fs::read(&path).unwrap(), bytes, "{what}: the file stays");
        seen.get().0
    };
    let mut out_before_the_error = 0;
    for n in 0..4 {
        let at = start + n * (CHUNK + 16);
        for (at, what) in [(at, "first byte"), (at + 50, "byte")] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            let got = fails(&bad, &format!("{what} of chunk {n}"));
            assert_eq!(got, n * CHUNK);
            out_before_the_error += got;
        }
        for cut in [at - 1, at, at + 1, at + 16] {
            fails(&good[..cut], &format!("cut at {cut}"));
        }
    }
    assert!(
        out_before_the_error > 0,
        "the control: age gives out good chunks"
    );
    for cut in [0, 10, start - NONCE, start - 1, good.len() - 1] {
        fails(&good[..cut], &format!("cut at {cut}"));
    }
    for more in [1, 16, 17, CHUNK + 16] {
        let mut long = good.clone();
        long.resize(good.len() + more, 0);
        fails(&long, &format!("{more} more bytes"));
    }
    fs::write(&path, &good).unwrap();
    v.read_back(&key, &s, NO).unwrap();
}

/// One changed bit in each byte of the header and of the nonce.
#[test]
fn a_changed_header_byte_gives_an_error() {
    let lib = Lib::new("header");
    let key = lib.lock("the password").unwrap().key;
    let b = blob(Part::File(0));
    lib.put(&key, b, &data(100));
    let good = fs::read(lib.blob_path(b)).unwrap();
    let start = header_end(&good).unwrap() + NONCE;
    let open = |i: &usize, change: u8| {
        let mut bad = good.clone();
        bad[*i] ^= change;
        let path = lib.path.join(format!("byte-{i}"));
        fs::write(&path, bad).unwrap();
        decrypt(
            File::open(&path).unwrap(),
            &key,
            100,
            &mut std::io::sink(),
            NO,
        )
    };
    assert!(open(&0, 0).is_ok(), "the control");
    for round in 0..rounds() {
        let bytes: Vec<usize> = (0..start).collect();
        let r = run_all(&bytes, 4, NO, |i| {
            open(i, 1 << ((*i as u32 + round) % 8)).map_err(|e| e.kind)
        });
        for (i, r) in r.unwrap().into_iter().enumerate() {
            assert!(
                matches!(r, Err(Kind::Damaged | Kind::NotOurs)),
                "byte {i}: {r:?}"
            );
        }
    }
}

/// Random changes of the header: an error or, when the change kept the bytes, the good data. No panic.
#[test]
fn a_mutated_header_gives_an_error() {
    let lib = Lib::new("mutated");
    let key = lib.lock("the password").unwrap().key;
    let b = blob(Part::File(0));
    lib.put(&key, b, &data(500));
    let good = fs::read(lib.blob_path(b)).unwrap();
    let start = header_end(&good).unwrap() + NONCE;
    let path = lib.path.join("mutated");
    for _ in 0..rounds() * 300 {
        let mut head = splice(&good[..start]);
        for _ in 0..random::<1>().unwrap()[0] % 4 {
            head = splice(&head);
        }
        let same = head == good[..start];
        head.extend_from_slice(&good[start..]);
        fs::write(&path, &head).unwrap();
        let r = decrypt(
            File::open(&path).unwrap(),
            &key,
            1000,
            &mut std::io::sink(),
            NO,
        );
        assert_eq!(r.is_ok(), same);
    }
}

#[test]
fn hostile_picture_files_give_an_error() {
    let lib = Lib::new("hostile-files");
    let key = lib.lock("the password").unwrap().key;
    let v = lib.vault();
    let plain = data(100);
    let b = blob(Part::File(0));
    let s = lib.put(&key, b, &plain);
    let path = lib.blob_path(b);
    let good = fs::read(&path).unwrap();
    let outside = lib.path.join("outside");
    let read = || {
        v.read(&key, b, &s.plain, Vec::new(), NO)
            .map_err(|e| e.kind)
    };
    assert_eq!(read(), Ok(plain.clone()));

    fs::rename(&path, &outside).unwrap();
    assert_eq!(read(), Err(Kind::Missing));
    symlink(&outside, &path).unwrap();
    assert_eq!(read(), Err(Kind::Unsafe));
    fs::remove_file(&path).unwrap();
    fs::hard_link(&outside, &path).unwrap();
    assert_eq!(read(), Err(Kind::Unsafe));
    fs::remove_file(&path).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(), Err(Kind::Unsafe));
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(read(), Err(Kind::Unsafe));
    fs::remove_dir(&path).unwrap();

    // A header of 1 MiB: with a long line, with many stanzas, and with a good end behind the limit.
    let stanza = [HEADER_START, b"AAAA\n", "A".repeat(64).as_bytes(), b"\n"].concat();
    let mut long_line = HEADER_START.to_vec();
    long_line.resize(1 << 20, b'A');
    let mut stanzas = stanza.clone();
    while stanzas.len() < 1 << 20 {
        stanzas.extend_from_slice(b"-> a b\nAAAA\n");
    }
    let mut behind = stanzas.clone();
    behind.extend_from_slice(&good[header_end(&good).unwrap() - 48..]);
    // The end is in the limit for a search of the text, but the last line is not the end for a parser.
    let mut fake = stanza;
    fake.extend_from_slice(b"\n--- A\n");
    fake.resize(1 << 20, b'A');
    let pq = key.public();
    // The file of the older recipient type.
    let mut x = b"age-encryption.org/v1\n-> X25519 ".to_vec();
    x.extend_from_slice(&good[HEADER_START.len()..]);
    let mut pw = scrypt::Recipient::new(secret("the password"));
    pw.set_work_factor(WORK);
    for (bad, what) in [
        (long_line, "a long line"),
        (stanzas, "many stanzas"),
        (behind, "an end behind the limit"),
        (fake, "a false end"),
        (x, "only X25519"),
        (encrypt_for(&pw, &plain), "a passphrase"),
        (Vec::new(), "empty"),
    ] {
        // The parser gets no byte after the limit of the header, so its time is short.
        let mut tee = Tee::new(bad.as_slice());
        assert!(decrypt(&mut tee, &key, 1000, &mut std::io::sink(), NO).is_err());
        assert!(tee.hash.size <= 4096, "{what}");
        fs::write(&path, bad).unwrap();
        assert_eq!(read(), Err(Kind::Damaged), "{what}");
        assert!(path.exists());
    }
    // The controls: another file for this key is good, and other data gives an error.
    fs::write(&path, encrypt_for(&pq, &plain)).unwrap();
    assert_eq!(read(), Ok(plain));
    fs::write(&path, encrypt_for(&pq, &data(101))).unwrap();
    assert_eq!(read(), Err(Kind::Damaged));
    fs::write(&path, encrypt_for(&pq, &[0; 100])).unwrap();
    assert_eq!(read(), Err(Kind::Damaged));
}

#[test]
fn a_write_never_replaces_and_leaves_nothing_after_an_error() {
    let lib = Lib::new("write");
    let key = lib.lock("the password").unwrap().key;
    let v = lib.vault();
    let b = blob(Part::File(0));
    lib.put(&key, b, b"first");
    let before = lib.files();
    let p = v.encrypt(&key, b, &b"second"[..], NO).unwrap();
    assert_eq!(p.stored().plain.size, 6);
    assert!(!lib.tmp_is_empty(), "the control: the temp file exists");
    assert!(v.place(p).is_err());
    assert_eq!(lib.files(), before);

    struct Fails(u32);
    impl Read for Fails {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.0 += 1;
            match self.0 {
                1..3 => Ok(b.len()),
                _ => Err(std::io::Error::other("SECRET-MARKER")),
            }
        }
    }
    let e = v.encrypt(&key, b, Fails(0), NO).unwrap_err();
    assert_eq!(e.kind, Kind::Io);
    assert!(!e.text.contains("MARKER"));
    let e = v
        .encrypt(&key, b, &b"x"[..], &AtomicBool::new(true))
        .unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
    assert_eq!(lib.files(), before);
}

#[test]
fn an_unknown_version_changes_nothing() {
    let lib = Lib::new("version");
    let o = lib.lock("the password").unwrap();
    let format = lib.path.join("vault/format");
    assert_eq!(fs::read(&format).unwrap(), b"vernicia-vault 1\n");
    for (text, kind) in [
        ("vernicia-vault 2\n", Kind::Version),
        ("vernicia-vault 1\nmore", Kind::Version),
        ("something", Kind::Damaged),
        ("", Kind::Damaged),
    ] {
        fs::write(&format, text).unwrap();
        fs::write(lib.path.join("vault/tmp/x"), "x").unwrap();
        let before = lib.files();
        assert_eq!(Vault::open(lib.fd.as_fd()).unwrap_err().kind, kind);
        let free = FreePassword::check(None, secret("another password"), NO).unwrap();
        let e = new_lock(lib.fd.as_fd(), &o.key, free, &|| Ok(()), NO).unwrap_err();
        assert_eq!(e.kind, kind);
        assert_eq!(recover(lib.fd.as_fd()).unwrap_err().kind, kind);
        assert_eq!(lib.files(), before);
    }
    // An empty folder at the name of the store is no new store, and vernicia does not replace it.
    let lib = Lib::new("empty-store");
    fs::create_dir(lib.path.join(DIR)).unwrap();
    assert_eq!(lib.lock("the password").unwrap_err().kind, Kind::Missing);
    assert!(lib.files().is_empty());
}

/// A `vault.new` that is not certainly unfinished stays with all its files, and no lock is made.
#[test]
fn only_an_unfinished_store_is_deleted() {
    let slot = format!("slots/{}", "a".repeat(32));
    let slot = slot.as_str();
    let marked = ["unfinished", "format", slot];
    for (what, files, goes) in [
        ("unfinished", marked.to_vec(), true),
        ("only the mark", vec!["unfinished"], true),
        ("empty", vec![], true),
        (
            "a complete store with no pictures",
            vec!["format", slot],
            false,
        ),
        (
            "a complete store with pictures",
            vec!["format", slot, "ab/x.0"],
            false,
        ),
        (
            "the mark and pictures",
            [&marked[..], &["ab/x.0"]].concat(),
            false,
        ),
        (
            "the mark and a foreign file",
            [&marked[..], &["a.jpg"]].concat(),
            false,
        ),
        (
            "a foreign file in slots",
            [&marked[..], &["slots/a.jpg"]].concat(),
            false,
        ),
        ("a file in tmp", [&marked[..], &["tmp/x"]].concat(), false),
    ] {
        let lib = Lib::new("new-dir");
        let new = lib.path.join("vault.new");
        fs::create_dir_all(new.join("tmp")).unwrap();
        if what == "empty" {
            fs::remove_dir(new.join("tmp")).unwrap();
        }
        for f in &files {
            fs::create_dir_all(new.join(f).parent().unwrap()).unwrap();
            fs::write(new.join(f), "x").unwrap();
        }
        let before = lib.files();
        let r = lib.lock("the password");
        if goes {
            r.unwrap();
            assert!(!new.exists(), "{what}");
            assert!(!lib.path.join("vault/unfinished").exists(), "{what}");
        } else {
            assert_eq!(r.unwrap_err().kind, Kind::Unsafe, "{what}");
            assert_eq!(lib.files(), before, "{what}");
            assert!(!lib.path.join(DIR).exists(), "{what}");
        }
    }
    // A store that vernicia made and a person renamed.
    let lib = Lib::new("renamed");
    let o = lib.lock("the password").unwrap();
    fs::rename(lib.path.join(DIR), lib.path.join("vault.new")).unwrap();
    let before = lib.files();
    assert_eq!(lib.lock("the password").unwrap_err().kind, Kind::Unsafe);
    assert_eq!(lib.files(), before);
    fs::rename(lib.path.join("vault.new"), lib.path.join(DIR)).unwrap();
    assert!(lib.opens("the password", &o.key));
}

/// After the new name exists, an error of a flush does not hide the lock.
#[test]
fn a_failed_flush_still_gives_the_lock() {
    let lib = Lib::new("unsynced");
    lib.lock("the first password").unwrap();
    let key = Key::generate();
    let free = FreePassword::check(Some(&lib.vault()), secret("the second password"), NO).unwrap();
    SYNC_FAULT.set(Some(Errno::IO));
    let r = new_lock(lib.fd.as_fd(), &key, free, &|| Ok(()), NO);
    SYNC_FAULT.set(None);
    let r = r.unwrap();
    assert_eq!(r.sync.unwrap_err().kind, Kind::Io);
    assert!(r.opened.key.same(&key));
    assert!(lib.opens("the second password", &key));
    // Before the new name exists, it is an error, and there is no store.
    let lib = Lib::new("unsynced-store");
    SYNC_FAULT.set(Some(Errno::NOSPC));
    let r = lib.lock("the first password");
    SYNC_FAULT.set(None);
    assert_eq!(r.unwrap_err().kind, Kind::Full);
    assert!(!lib.path.join(DIR).exists());
    lib.lock("the first password").unwrap();
}

#[test]
fn a_file_system_without_locks_gives_an_error() {
    let lib = Lib::new("no-flock");
    for store in [false, true] {
        let before = lib.files();
        for (e, kind) in [
            (Errno::OPNOTSUPP, Kind::NoLock),
            (Errno::NOLCK, Kind::NoLock),
            (Errno::WOULDBLOCK, Kind::Busy),
            (Errno::IO, Kind::Io),
        ] {
            LOCK_FAULT.set(Some(e));
            let r = lib.lock("one more password");
            LOCK_FAULT.set(None);
            assert_eq!(r.unwrap_err().kind, kind);
            assert_eq!(lib.path.join(DIR).exists(), store);
            assert_eq!(lib.files(), before);
        }
        lib.lock(&format!("the password {store}")).unwrap();
    }
}

#[test]
fn a_cancel_stops_the_tries() {
    let lib = Lib::new("cancel");
    let o = lib.lock("the password").unwrap();
    let yes = AtomicBool::new(true);
    let password = secret("the password");
    let e = lib.vault().try_password(&password, &yes).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
    let before = lib.files();
    let free = FreePassword::check(Some(&lib.vault()), secret("another password"), NO).unwrap();
    let e = new_lock(lib.fd.as_fd(), &o.key, free, &|| Ok(()), &yes).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
    assert_eq!(lib.files(), before);
}

/// The shell ignores SIGXFSZ, so a write above the size limit gives an error, as on a full disk.
#[test]
fn a_full_disk_leaves_the_store_as_it_was() {
    let lib = Lib::new("full");
    let o = lib.lock("the password").unwrap();
    lib.put(&o.key, blob(Part::File(0)), &data(1000));
    let before = lib.files();
    let c = start("full", &lib.path, "the password");
    let out = Command::new("sh")
        .args(["-c", "trap '' XFSZ; exec \"$@\"", "sh"])
        .arg(c.get_program())
        .args(c.get_args())
        .envs(c.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("child: done"));
    recover(lib.fd.as_fd()).unwrap();
    assert_eq!(lib.files(), before);
    assert!(lib.opens("the password", &o.key));
}

fn full_disk_child(lib: Lib, password: &str) {
    use rustix::process::{Resource, Rlimit, setrlimit};
    let key = lib.try_(password).opened.unwrap().key;
    let v = lib.vault();
    // The control: with no limit, the file is written.
    drop(
        v.encrypt(&key, blob(Part::File(0)), &data(100_000)[..], NO)
            .unwrap(),
    );
    let limit = |n| {
        let maximum = rustix::process::getrlimit(Resource::Fsize).maximum;
        setrlimit(
            Resource::Fsize,
            Rlimit {
                current: Some(n),
                maximum,
            },
        )
        .unwrap();
    };
    limit(50_000);
    let e = v
        .encrypt(&key, blob(Part::File(0)), &data(100_000)[..], NO)
        .unwrap_err();
    assert_eq!(e.kind, Kind::Full);
    limit(100);
    assert_eq!(lib.lock("another password").unwrap_err().kind, Kind::Full);
    std::mem::forget(lib);
}

/// On a read-only file system, the store opens and gives the data. The modes that a sync program made wider stay.
#[test]
fn a_read_only_store_opens() {
    // The build sandbox of the Flatpak allows no `unshare`. A failure on another system stays a failure.
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: no unshare in the Flatpak build sandbox");
        return;
    }
    let lib = Lib::new("read-only");
    let o = lib.lock("the password").unwrap();
    lib.put(&o.key, blob(Part::Meta), b"some data");
    fs::remove_dir(lib.path.join("vault/tmp")).unwrap();
    let mut paths = vec![lib.path.join(DIR)];
    while let Some(p) = paths.pop() {
        if p.is_dir() {
            paths.extend(fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    let c = start("read-only", &lib.path, "the password");
    let mount =
        "mount --bind \"$1\" \"$1\" && mount -o remount,bind,ro \"$1\" && shift && exec \"$@\"";
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", mount, "sh"])
        .arg(&lib.path)
        .arg(c.get_program())
        .args(c.get_args())
        .envs(c.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("child: done"));
}

fn read_only_child(lib: Lib, password: &str) {
    assert!(fs::write(lib.path.join("x"), "x").is_err(), "the control");
    let key = lib.try_(password).opened.unwrap().key;
    let v = lib.vault();
    let [id] = v.ids().unwrap()[..] else {
        panic!("one item");
    };
    let b = Blob {
        id,
        part: Part::Meta,
    };
    let plain = v.read(&key, b, &digest_of(b"some data"), Vec::new(), NO);
    assert_eq!(plain.unwrap(), b"some data");
    assert!(!lib.path.join("vault/tmp").exists());
    std::mem::forget(lib);
}

#[test]
fn very_many_files_have_a_cap() {
    let lib = Lib::new("many-items");
    lib.lock("the password").unwrap();
    for n in 0..5000u32 {
        let id = StoreId(
            [[n as u8; 1].as_slice(), &[0; 11], &n.to_be_bytes()]
                .concat()
                .try_into()
                .unwrap(),
        );
        let path = lib.blob_path(Blob {
            id,
            part: Part::Meta,
        });
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        fs::write(path.with_extension("0"), "").unwrap();
    }
    // This name is in the folder of another id.
    fs::write(
        lib.path
            .join("vault/00")
            .join(format!("{}.m", "f".repeat(32))),
        "",
    )
    .unwrap();
    assert_eq!(lib.vault().ids().unwrap().len(), 5000);
    let dir: OwnedFd = File::open(lib.path.join("vault/00")).unwrap().into();
    let meta = |f: &str| f.ends_with(".m");
    let all = names(&dir, meta).unwrap().len();
    assert_eq!(names_max(&dir, all, meta).unwrap().len(), all);
    let e = names_max(&dir, all - 1, meta).unwrap_err();
    assert_eq!(e.kind, Kind::Damaged);
}

/// One text in two Unicode forms is one password. The slot file has the NFC form for the standard tool.
#[test]
fn a_password_has_the_nfc_form() {
    let lib = Lib::new("nfc");
    let (nfc, nfd) = (
        "Sch\u{f6}ne Gr\u{fc}\u{df}e",
        "Scho\u{308}ne Gru\u{308}\u{df}e",
    );
    let o = lib.lock(nfd).unwrap();
    assert!(lib.opens(nfc, &o.key) && lib.opens(nfd, &o.key));
    let Slot(_, slot) = &o.slot;
    assert!(try_slot(slot, &secret(nfc)).is_some());
    assert!(try_slot(slot, &secret(nfd)).is_none(), "the control");
    // 11 characters in NFC, 13 without.
    let e = FreePassword::check(None, secret(&nfd[..nfd.len() - 3]), NO).err();
    assert_eq!(e.unwrap().kind, Kind::Short);
}

fn meta(id: StoreId) -> Meta {
    let row = Row::from([
        ("title".into(), Value::Text("Ein Bild \"x\"\n\u{0}".into())),
        ("rating".into(), Value::Int(-5)),
        ("lat".into(), Value::Real(47.0)),
        ("big".into(), Value::Real(f64::INFINITY)),
        ("phash".into(), Value::blob(&[0, 255, 7])),
    ]);
    Meta::new(
        id,
        5,
        Some(StoreId([7; 16])),
        vec![
            FileEntry::new(Path::new("2024/05/a.jpg"), &digest_of(b"a"), -1, 0o100_644),
            FileEntry::new(
                Path::new(std::ffi::OsStr::new("2024/05/ä.xmp")),
                &digest_of(b"b"),
                i64::MAX,
                0o600,
            ),
        ],
        Some(ThumbEntry::new(&digest_of(b"t"))),
        BTreeMap::from([("item".into(), vec![row.clone(), row])]),
    )
}

#[test]
fn metadata_comes_back_and_belongs_to_its_name() {
    use std::os::unix::ffi::OsStrExt;
    let lib = Lib::new("meta");
    let key = lib.lock("the password").unwrap().key;
    let v = lib.vault();
    let id = StoreId::random().unwrap();
    let mut m = meta(id);
    let raw = Path::new(std::ffi::OsStr::from_bytes(b"2024/\xff.jpg"));
    m.files
        .push(FileEntry::new(raw, &digest_of(b"c"), 0, 0o777));
    let text = m.to_toml(id).unwrap();
    let b = Blob {
        id,
        part: Part::Meta,
    };
    lib.put(&key, b, text.as_bytes());
    let back = v.read_meta(&key, id, NO).unwrap();
    assert_eq!(back, m);
    assert_eq!(back.files[2].path().unwrap(), raw);
    assert_eq!(back.files[0].digest(), Some(digest_of(b"a")));
    assert_eq!(back.files[0].mode, 0o644);
    assert_eq!(back.burst(), Some(StoreId([7; 16])));
    assert_eq!(v.ids().unwrap(), [id]);
    // A copy at a second name.
    let other = Blob {
        id: StoreId::random().unwrap(),
        part: Part::Meta,
    };
    fs::create_dir_all(lib.blob_path(other).parent().unwrap()).unwrap();
    fs::copy(lib.blob_path(b), lib.blob_path(other)).unwrap();
    assert_eq!(v.ids().unwrap().len(), 2);
    let e = v.read_meta(&key, other.id, NO).unwrap_err();
    assert_eq!(e.kind, Kind::BadMeta);
    assert_eq!(v.read_meta(&key, id, NO).unwrap(), m);
    // Two swapped files of an item.
    let (x, y) = (blob(Part::File(0)), blob(Part::File(1)));
    let (sx, sy) = (lib.put(&key, x, b"xxxx"), lib.put(&key, y, b"yyyy"));
    let (px, py, t) = (lib.blob_path(x), lib.blob_path(y), lib.path.join("t"));
    fs::rename(&px, &t).unwrap();
    fs::rename(&py, &px).unwrap();
    fs::rename(&t, &py).unwrap();
    for (b, s) in [(x, sx), (y, sy)] {
        let e = v.read(&key, b, &s.plain, Vec::new(), NO).unwrap_err();
        assert_eq!(e.kind, Kind::Damaged);
    }
}

/// Each crafted text gives an error that has nothing of the text. The control is the text without the change.
#[test]
fn crafted_metadata_is_refused() {
    let id = StoreId([0xab; 16]);
    let good = meta(id).to_toml(id).unwrap();
    assert_eq!(Meta::parse(good.as_bytes(), id).unwrap(), meta(id));
    let sha = hex(&digest_of(b"a").sha256);
    let path = r#"path = "2024/05/a.jpg""#;
    let (own, burst) = ("ab".repeat(16), "07".repeat(16));
    let cases: Vec<(&str, String)> = vec![
        ("version = 1", "version = 2".into()),
        (&own, "ac".repeat(16)),
        (&burst, "7".into()),
        (path, r#"path = "../MARKER""#.into()),
        (path, r#"path = "/MARKER""#.into()),
        (path, r#"path = "a/../MARKER""#.into()),
        (path, r#"path = ".vernicia/MARKER""#.into()),
        (path, r#"path = "a//MARKER""#.into()),
        (path, r#"path = "MARKER\u0000""#.into()),
        (path, r#"path = """#.into()),
        (path, "path = 5".into()),
        (path, r#"path = { hex = "2e2e" }"#.into()),
        (path, r#"path = { hex = "6" }"#.into()),
        (path, r#"path = "2024/05/ä.xmp""#.into()),
        (path, format!("path = {:?}", "a".repeat(5000))),
        ("size = 1", "size = -1".into()),
        ("mode = 420", "mode = 2541".into()),
        ("mode = 420", "mode = -1".into()),
        (&sha, sha[1..].into()),
        (&sha, sha.to_uppercase()),
        ("rating = -5", "MARKER = 1\nMARKER = 1".into()),
        ("rating = -5", "\"MARKER; drop\" = 1".into()),
        ("rating = -5", format!("{} = 1", "a".repeat(65))),
        ("rating = -5", "rating = [1]".into()),
        ("rating = -5", "rating = nan".into()),
        (
            "rating = -5",
            format!("a = {:?}", "x".repeat(VALUE_MAX + 1)),
        ),
        ("schema = 5", "schema = 5\nMARKER = 1".into()),
        (
            "schema = 5",
            format!("schema = 5\nx = {}", "[".repeat(100_000)),
        ),
    ];
    for (from, to) in cases {
        assert!(good.contains(from), "{from}");
        let e = Meta::parse(good.replacen(from, &to, 1).as_bytes(), id).unwrap_err();
        assert_eq!(e.kind, Kind::BadMeta);
        assert!(!e.text.contains("MARKER") && e.text.len() < 120, "{e}");
    }
    let long = vec![b'#'; META_MAX + 1];
    assert_eq!(Meta::parse(&long, id).unwrap_err().kind, Kind::BadMeta);
    assert_eq!(Meta::parse(b"\xff", id).unwrap_err().kind, Kind::BadMeta);
    // vernicia writes no metadata that it cannot read.
    let mut m = meta(id);
    m.files.clear();
    assert_eq!(m.to_toml(id).unwrap_err().kind, Kind::BadMeta);
    let mut m = meta(id);
    m.files = vec![FileEntry::new(
        Path::new(".vernicia/x"),
        &digest_of(b""),
        0,
        0,
    )];
    assert_eq!(m.to_toml(id).unwrap_err().kind, Kind::BadMeta);
    // Too large for a lock: one value, or all rows.
    let text = |n| Row::from([("title".to_owned(), Value::Text("x".repeat(n)))]);
    for rows in [vec![text(VALUE_MAX + 1)], vec![text(VALUE_MAX); 5]] {
        let mut m = meta(id);
        m.rows.insert("item".into(), rows);
        assert_eq!(m.to_toml(id).unwrap_err().kind, Kind::TooLarge);
    }
    let mut m = meta(id);
    m.rows.insert("item".into(), vec![text(VALUE_MAX); 3]);
    assert!(m.to_toml(id).is_ok(), "the control");
}

/// A large real item fits: 50 versions with sidecars, 300 faces with their box and name, 1000 changes.
/// The embedding of a face is not in the metadata.
#[test]
fn the_metadata_of_a_large_item_fits() {
    let id = StoreId([1; 16]);
    let path = |n| format!("2024/05/a picture with a long name-{n}.jpg.xmp");
    let files =
        (0..100).map(|n| FileEntry::new(Path::new(&path(n)), &digest_of(b"a"), i64::MAX, 0o644));
    let row = |t: &str, n: usize| {
        let mut r: Row = (0..8)
            .map(|c| (format!("a_column_{c}"), Value::Real(0.123_456_789)))
            .collect();
        r.insert(t.into(), Value::blob(&vec![7; n]));
        r
    };
    let rows = BTreeMap::from([
        ("face".into(), vec![row("box", 32); 300]),
        ("history".into(), vec![row("new_value", 60); 1000]),
    ]);
    let text = Meta::new(id, 5, None, files.collect(), None, rows)
        .to_toml(id)
        .unwrap();
    println!("{} bytes", text.len());
}

/// The cap of the metadata file applies before the decryption, and the plain cap after it.
#[test]
fn long_metadata_is_refused() {
    let lib = Lib::new("long-meta");
    let key = lib.lock("the password").unwrap().key;
    let v = lib.vault();
    for (size, text) in [
        (
            META_MAX,
            "the metadata of a locked picture: it is not the TOML of an item",
        ),
        (
            META_MAX + 1,
            "a file in the folder of the locked pictures is too long",
        ),
        (
            META_MAX + CHUNK,
            "a metadata file in the folder of the locked pictures is too long",
        ),
    ] {
        let b = blob(Part::Meta);
        lib.put(&key, b, &vec![b'a'; size]);
        assert_eq!(v.read_meta(&key, b.id, NO).unwrap_err().text, text);
    }
}

#[test]
fn a_folder_that_others_can_read_gets_its_mode_back() {
    let lib = Lib::new("mode");
    lib.lock("the password").unwrap();
    let dir = lib.path.join(DIR);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    lib.vault();
    assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
}

/// More slot files than the process can open at the same time. All of them get the same time.
#[test]
fn equal_times_needs_few_open_files() {
    let lib = Lib::new("many-files");
    lib.lock("the password").unwrap();
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    let count = limit.current.unwrap_or(1024).min(4096) + 10;
    for n in 0..count {
        fs::write(lib.slot_dir().join(format!("{n:032x}")), "x").unwrap();
    }
    assert!(lib.mtimes().len() > 1, "the control");
    recover(lib.fd.as_fd()).unwrap();
    assert_eq!(lib.mtimes().len(), 1);
}

/// By hand: the memory and the time of the parser for the worst texts of the largest size.
#[test]
#[ignore = "a measurement"]
fn measure_hostile_metadata() {
    let id = StoreId([1; 16]);
    for part in ["[],", "{},", "1,", "{a=1},"] {
        let text = format!("x = [{}]", part.repeat((META_MAX - 10) / part.len()));
        let t = Instant::now();
        assert!(Meta::parse(text.as_bytes(), id).is_err());
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let peak = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
        println!("{part} {:?} {peak}", t.elapsed());
    }
}
