//! The locked pictures in the window (ARCHITECTURE.md, section 3.12): the names of the actions, the texts, and the rules
//! of the dialog that need no widget. The glue is `src/vault.rs` of the crate `vernicia`.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use vernicia_core::vault::moves::{Failure, Moved, Note};
use vernicia_core::vault::view::{Found, How};
use vernicia_core::vault::{ExposeSecret, Kind, SecretString};

use crate::{ErrorMessage, clean};

/// The window action that locks the selected pictures (VLT-001).
pub const LOCK: &str = "lock-pictures";
/// The window action that asks for the password of the locked view (VLT-011).
pub const OPEN: &str = "open-locked-pictures";
/// The window action that closes the locked view (VLT-021).
pub const CLOSE: &str = "close-locked-pictures";
/// The window action that moves the selected pictures of the locked view into the library (VLT-004).
pub const UNLOCK: &str = "unlock-for-good";
/// The window action that gives the open lock a new password (VLT-013, VLT-014).
pub const PASSWORD: &str = "change-lock-password";

/// The action group of the dialog. It is on the dialog only: the session bus exports the actions of the window.
pub const GROUP: &str = "vault";
/// The main button of the page that shows.
pub const NEXT: &str = "next";
/// *New Lock* on the password page.
pub const NEW: &str = "new";
/// Closes the dialog, or stops the work that runs.
pub const CANCEL: &str = "cancel";
/// Goes to the page before the limits or the recovery key. On each other page, it is [`CANCEL`].
pub const BACK: &str = "back";
/// Saves the recovery key to a file.
pub const SAVE: &str = "save-key";

/// The keyboard shortcut of [`CLOSE`]: (detailed action name, accelerator).
pub fn shortcut() -> (String, String) {
    (format!("win.{CLOSE}"), "<Control>l".into())
}

/// A page of the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// The password of a lock that exists.
    Password,
    /// The new password, two times.
    New,
    /// VLT-041, only before the first lock.
    Limits,
    Recovery,
    Working,
    Report,
    /// The question before an unlock for good.
    Confirm,
    /// A lock or an unlock that did not end and cannot end.
    KeepBoth,
}

impl Page {
    /// The name of the child of the stack in `vault.blp`.
    pub fn child(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::New => "new",
            Self::Limits => "limits",
            Self::Recovery => "recovery",
            Self::Working => "working",
            Self::Report => "report",
            Self::Confirm => "confirm",
            Self::KeepBoth => "both",
        }
    }
}

/// VLT-041: the facts about what a lock does not protect, in groups with a heading.
pub const LIMITS: [(&str, &[&str]); 4] = [
    (
        "What other people can see",
        &[
            "A person can see that the folder of the locked pictures exists, how many files it has and how large they are.",
            "A lock with harmless pictures does not deceive a person who knows vernicia. The number of the picture files is \
             visible, also of the files that the shown password does not open.",
            "A person with two copies of the folder of the locked pictures from different days can see that a lock is new, \
             or that a password changed.",
        ],
    ),
    (
        "Copies that stay readable",
        &[
            "Old copies of a picture can stay readable: on the disk, in snapshots of the disk, in a cloud folder and in \
             backups that other programs made.",
            "vernicia deletes the names, dates and places from its database backups. A backup that it can never clean \
             keeps them. A restore of a backup before vernicia cleaned that backup brings them back too.",
            "After you restore an older database backup, a picture that you unlocked for good can be missing in the \
             library: its file is there, but it has no entry. Import Anyway brings it back, without its tags, albums and \
             history.",
        ],
    ),
    (
        "Your backup and your password",
        &[
            "The folder of the locked pictures has the only copy of a locked picture. Your backup needs the folder \
             .vernicia/vault of the library with all its files. When a small key file in it is damaged and you have no \
             recovery key, you lose all pictures of this lock.",
            "A short password makes the encryption weak. Without a recovery key, a forgotten password loses the pictures.",
        ],
    ),
    (
        "Other programs on this computer",
        &[
            "A program that runs as the same user can read the password or the open pictures.",
            "Some screen lockers, for example swaylock and i3lock, send no signal. The open pictures then stay open until \
             you lock them. Choose Lock Again before you leave the computer.",
            "While a slideshow runs, the screen does not lock by itself. The open pictures then stay open. Choose Lock \
             Again before you leave the computer.",
            "A cast or a drag gives a plain copy to other programs. They can keep it, make their own copies and record its \
             name. A device and a folder keep what they received. A device can go on to show a picture after you chose Lock \
             Again.",
            "Decrypted pictures can reach the swap (the part of the disk that the computer uses as memory). Use an \
             encrypted swap.",
        ],
    ),
];

/// VLT-022: a suspend stopped a lock before its first picture moved.
pub const STOPPED: &str = "The computer suspended, and the work stopped. No picture moved.";
/// VLT-022: vernicia does not get the signals of the login service.
pub const NO_SIGNALS: &str = "vernicia cannot find out when the computer suspends, and on some desktops also not when the \
    screen locks. The locked pictures can stay open until you choose Lock Again. Do this before you leave the computer.";
/// VLT-022: vernicia gets the signals, but no time before a suspend.
pub const NO_DELAY: &str = "vernicia cannot delay a suspend: the computer can suspend before the locked pictures close. Choose \
    Lock Again before you suspend the computer.";

/// VLT-011. It is the same without a store.
pub const WRONG: &str = "The password is not correct.";
pub const DIFFERENT: &str =
    "The two entries are different. Type the same password in the two fields.";
/// VLT-014: a recovery key that opens nothing.
pub const NO_PICTURE: &str =
    "This recovery key opens no picture. The key can be wrong, or its lock is empty.";
/// VLT-011: the only message that tells of another lock.
pub const SECOND: &str = "A second lock has the same password. This password cannot open it now. When you change the \
     password of this lock, the old password opens the second lock.";
pub const NOT_NOW: &str =
    "vernicia works in the library now. Wait until this work ends. Then try again.";
pub const NOTHING_SELECTED: &str =
    "No picture is selected. Select the pictures in the grid. Then try again.";
/// The library closed or changed while the dialog was open.
pub const NO_LIBRARY: &str = "No library is open.";
/// A worker thread stopped.
pub const INTERNAL: &str =
    "vernicia found an error in its own work. No file is lost. Close vernicia and start it again.";
pub const NEW_LOCK: &str = "vernicia made the new lock.";
/// The owner has the key of a try that ended with no lock.
pub const KEY_UNUSED: &str = "vernicia did not make a new lock, and no picture moved. The recovery key of this try opens nothing: destroy it.";
/// The dialog closed while the owner chose the file.
pub const KEY_NOT_SAVED: &str =
    "vernicia did not save the recovery key: the dialog of the lock closed before.";
pub const NO_NEW_LOCK: &str = "vernicia did not make a new lock, and no picture moved. The recovery key of this try opens nothing.";
/// `slots::Added::sync`.
pub const NOT_FLUSHED: &str = "The disk did not confirm the last write of the new lock. A power loss can destroy the lock. If you saved the recovery key, keep it.";
/// The file dialog of the desktop did not open.
pub const NO_FILE_DIALOG: &str = "The file dialog did not open, and vernicia saved nothing. Write the key down on paper. Then select \
    \"I wrote the key down\".";
pub const KEY_SAVED: &str = "vernicia saved the recovery key.";

/// The read of the library failed after the end of an unfinished lock.
pub const NO_ORDER: &str =
    "vernicia could not read the pictures of the library. Close vernicia and start it again.";

/// VLT-013: the view closed, and the report of the change has no page. `kind`: the error of `View::set_password`.
pub fn not_changed(kind: Kind) -> String {
    let mut t = String::from("vernicia did not change the password.");
    if kind == Kind::SlotGone {
        t += " The file of this lock is gone, or another program changed it. The old password possibly does not open the \
              lock. Keep the recovery key.";
    }
    t
}
/// The slot file of the open view is not there any more.
pub const SLOT_GONE: &str = "The file of this lock is gone, or another program changed it. Your password possibly does not open \
    the lock again. Before you choose Lock Again, choose Change Password in the main menu, or unlock the pictures for good.";
/// [`SLOT_GONE`] in a view that shows only a part of the pictures: an unlock of them does not save the others.
pub const SLOT_GONE_PART: &str = "The file of this lock is gone, or another program changed it. Your password possibly does \
    not open the lock again. Before you choose Lock Again, choose Change Password in the main menu. An unlock for good saves \
    only the pictures that show now. When the change of the password fails, unlock these pictures for good, and then set a \
    new password when the library has room for one more file of a lock. Keep the recovery key.";

/// The report of a new password for the open lock (VLT-013, VLT-014). `flushed`: `View::set_password`.
pub fn password_set(how: How, flushed: bool) -> String {
    let mut t = String::from(match how {
        How::ByKey => {
            "vernicia set the new password. The old password still opens this lock too, because vernicia does not know which \
         file has the old password.\n\nWhen another person knows the old password, unlock the pictures for good. Then lock \
         them again with a new lock."
        }
        How::SlotGone => {
            "vernicia set the new password, and it opens this lock. The file of the password before it was gone, or another \
         program changed it. Thus a password that another computer set can open this lock too. When the old file comes back, \
         the old password opens it too. If you have a recovery key, it still works."
        }
        How::Replaced => {
            "vernicia changed the password. If you have a recovery key, it still works.\n\nWhen a sync program puts the old \
         file of this lock back, the old password is right again, and the new one is wrong.\n\nA copy of the old folder of the locked \
         pictures, for example in a backup, still opens with the old password. When another person knows the old password \
         and can have a copy, unlock the pictures for good. Then lock them again with a new lock."
        }
    });
    if !flushed {
        t += "\n\nThe disk did not confirm the last write. ";
        t += match how {
            How::ByKey => {
                "After a power loss, only the old password can be right. Keep the recovery key."
            }
            How::SlotGone => {
                "After a power loss, no password can be right. Unlock the pictures for good now."
            }
            How::Replaced => {
                "After a power loss, only the old password can be right. Keep the old password until the next start of the \
                 computer."
            }
        };
    }
    t
}

/// The text of the page of a new password: for a new lock (`None`), or for the open one. `true`: the recovery key opened it.
pub fn new_text(of_open_lock: Option<bool>) -> String {
    let rule = "Each password is allowed. A long one protects better: a person with a copy of the locked pictures can guess a short one.";
    match of_open_lock {
        None => format!("Choose the password of the new lock. {rule}"),
        Some(false) => format!("Choose a new password for this lock. {rule}"),
        Some(true) => format!(
            "You opened this lock with its recovery key. You can choose a new password for it now. {rule} To do this later, \
             choose Cancel. Then use Change Password in the main menu."
        ),
    }
}

/// The text of the password page.
pub fn password_text(lock: Option<usize>) -> String {
    match lock {
        Some(n) => format!(
            "Selected: {n}. Type the password of a lock. For a first lock or one more lock, choose New Lock. The pictures \
             leave the library, and you see them again only with this password."
        ),
        None => "Type the password of a lock. You can also type its recovery key.".into(),
    }
}

/// The question before an unlock for good.
pub fn confirm_text(n: usize) -> String {
    format!(
        "Selected: {n}. vernicia moves these pictures back into the library as normal files. Each program can then read them."
    )
}

/// The refusal of an import while locked pictures show or move (VLT-021).
pub fn import_refused() -> ErrorMessage {
    ErrorMessage {
        what: "vernicia did not import the files: it works with other pictures now.".into(),
        action: "Go back to the library. Then import the files again.".into(),
    }
}

/// The message about the backups that vernicia cannot clean (VLT-031).
pub fn backup_message(n: &Note) -> ErrorMessage {
    ErrorMessage {
        what: n.0.clone(),
        action: String::new(),
    }
}

/// What the owner must know after the open of the locked view. `None`: each picture shows. `slot_gone`:
/// `View::slot_gone`.
pub fn found_text(f: &Found, second: bool, slot_gone: bool) -> Option<String> {
    let mut all = Vec::new();
    if slot_gone {
        let t = if f.complete {
            SLOT_GONE
        } else {
            SLOT_GONE_PART
        };
        all.push(t.to_owned());
    }
    if !f.complete {
        all.push(
            "This lock has more pictures than vernicia can show with the free memory. The view shows a part of them. No \
             picture is lost."
                .to_owned(),
        );
    }
    if f.bad > 0 {
        all.push(format!(
            "Pictures that vernicia cannot show because their data is damaged: {}. vernicia deleted nothing.",
            f.bad
        ));
    }
    if second {
        all.push(SECOND.to_owned());
    }
    (!all.is_empty()).then(|| all.join("\n\n"))
}

/// The most failures and notes that a report names.
const LINES_MAX: usize = 200;

/// The report of a lock (`lock`) or of an unlock for good.
pub fn moved_text<F, T>(lock: bool, m: &Moved<F, T>) -> String {
    let n = m.done.len();
    let mut all = vec![match lock {
        true => format!("Pictures that vernicia locked: {n}."),
        false => format!("Pictures that vernicia moved into the library: {n}."),
    }];
    match &m.stopped {
        Some(e) if e.kind == Kind::Cancelled => {
            all.push("The work stopped. The other pictures did not move.".into());
        }
        Some(e) => all.push(format!(
            "The work stopped, and the other pictures did not move. {}",
            clean(&e.text)
        )),
        None => {}
    }
    if !m.failed.is_empty() {
        all.push(format!("Pictures that did not move: {}.", m.failed.len()));
    }
    let failed = m.failed.iter().map(|(_, e)| &e.text);
    all.extend(lines(failed.chain(m.notes.iter().map(|n| &n.0))));
    all.join("\n\n")
}

/// The result of an unlock for good whose view closed before its end. It has no name: the pictures are locked again.
pub fn closed_text<F, T>(m: &Moved<F, T>) -> String {
    let mut t = format!(
        "The locked pictures closed during the work. Pictures that vernicia moved into the library: {}.",
        m.done.len()
    );
    if !m.failed.is_empty() {
        t += &format!(" Pictures that did not move: {}.", m.failed.len());
    }
    match &m.stopped {
        Some(e) if e.kind == Kind::Waits => {
            t += " The move of one picture did not end. No file is lost, but no other picture can move and no import can \
                  start before it ends. Open the library again.";
        }
        Some(_) => t += " The other pictures stay in the lock.",
        None => {}
    }
    if !m.notes.is_empty() {
        t += &format!(" Messages that do not show here: {}.", m.notes.len());
    }
    t
}

/// The report of the notes of a recovery (VLT-003).
pub fn notes_text(notes: &[Note]) -> String {
    lines(notes.iter().map(|n| &n.0))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// True when the report `text` shows the message `n`: a long report leaves some out.
pub fn shows(text: &str, n: &Note) -> bool {
    let n = clean(&n.0);
    text.split("\n\n").any(|p| p == n)
}

fn lines<'a>(all: impl Iterator<Item = &'a String>) -> impl Iterator<Item = String> {
    let mut all = all.map(|t| clean(t));
    let first: Vec<_> = all.by_ref().take(LINES_MAX).collect();
    let more = all.count();
    let more = (more > 0).then(|| format!("Messages that do not show here: {more}."));
    first.into_iter().chain(more)
}

/// The text of the offer to keep both files (`moves::keep_both`). `stay`: the messages about changed files.
pub fn keep_both_text(e: &Failure, stay: &[Note]) -> String {
    let own = format!(
        "{}\n\nWhen this message shows again after you corrected the cause, choose Keep Both.",
        clean(&e.text)
    );
    match stay {
        [] => own,
        _ => format!("{own}\n\n{}", notes_text(stay)),
    }
}

/// The reason of a thumbnail or a full picture that does not show in the locked view. Only the text about the size and the
/// memory comes from core: it names no file.
pub fn unreadable(kind: Kind, text: &str) -> String {
    match kind {
        Kind::TooLarge | Kind::Memory => text.to_owned(),
        Kind::Cancelled => "the locked view is closed".into(),
        _ => "vernicia cannot read this picture: its encrypted file is damaged or not there".into(),
    }
}

const NO_MEMORY: &str = "the computer has not enough free memory for more copies. A new start of the locked view deletes the \
    old copies";

/// VLT-025: the reason why a picture of the locked view does not go to another program. It names no file.
pub fn no_copy(kind: Kind) -> String {
    match kind {
        Kind::TooLarge => {
            "a file has more than 1 GiB. Unlock the item for good to use it in another program"
        }
        Kind::Memory | Kind::Full => NO_MEMORY,
        Kind::Cancelled => "the locked view is closed",
        _ => "the encrypted file of a picture is damaged or not there",
    }
    .into()
}

/// VLT-025: the most locked pictures of one drag or one cast.
pub const COPIES_MAX: usize = 1000;

/// VLT-025: the reason when one command would copy `n` pictures, which are more than [`COPIES_MAX`].
pub fn too_many_copies(n: usize) -> String {
    format!("one command copies at most {COPIES_MAX} locked pictures, and {n} are selected")
}

/// VLT-025: the reason when the folder for the copies cannot be made.
pub fn no_folder(kind: std::io::ErrorKind) -> String {
    use std::io::ErrorKind::*;
    match kind {
        Unsupported => {
            "the runtime folder of your session (XDG_RUNTIME_DIR) is not in memory, and vernicia writes no locked picture \
             to a disk"
        }
        PermissionDenied => "other users can open the runtime folder of your session (XDG_RUNTIME_DIR)",
        StorageFull | QuotaExceeded | OutOfMemory => NO_MEMORY,
        _ => "vernicia cannot use the runtime folder of your session (XDG_RUNTIME_DIR)",
    }
    .into()
}

/// VLT-014: writes the recovery key to a new file that only the user can read. A file in the library folder is refused,
/// also through another path of the same folder. An existing file stays.
pub fn save_key(path: &Path, library: &Path, key: &SecretString) -> Result<(), String> {
    let id = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino()));
    let bad = |e: std::io::Error| format!("vernicia did not save the recovery key: {e}.");
    let folder = path.parent().filter(|_| path.is_absolute());
    let folder = folder.ok_or("vernicia did not save the recovery key: this is no file.")?;
    let folder = folder.canonicalize().map_err(bad)?;
    let library = id(library).map_err(bad)?;
    for dir in folder.ancestors() {
        if id(dir).map_err(bad)? == library {
            return Err(
                "Choose a folder outside the library: a copy of the library must not have the key of its pictures."
                    .into(),
            );
        }
    }
    let name = path.file_name().ok_or("this is no file")?;
    let file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(folder.join(name));
    let mut file = match file {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(
                "A file with this name exists. vernicia does not replace it. Choose another name."
                    .into(),
            );
        }
        f => f.map_err(bad)?,
    };
    file.write_all(key.expose_secret().as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::File::open(&folder)?.sync_all())
        .map_err(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(kind: Kind, text: &str) -> Failure {
        Failure {
            kind,
            text: text.into(),
        }
    }

    /// VLT-041: the twelve points, each with the words that carry its fact.
    #[test]
    fn the_limits_have_each_point() {
        let facts: [&[&str]; 13] = [
            &["exists", "how many files", "how large"],
            &["does not deceive", "number"],
            &["two copies", "password changed"],
            &[
                "disk",
                "snapshots",
                "cloud folder",
                "backups that other programs",
            ],
            &["never clean", "names, dates and places", "restore"],
            &[
                "unlocked for good",
                "no entry",
                "Import Anyway",
                "tags, albums and history",
            ],
            &["only copy", ".vernicia/vault", "recovery key"],
            &["short password", "forgotten password"],
            &["same user"],
            &["screen lockers", "no signal", "Lock Again"],
            &["slideshow", "does not lock by itself", "Again"],
            &[
                "cast",
                "drag",
                "plain copy",
                "record its name",
                "after you chose",
            ],
            &["swap", "encrypted swap"],
        ];
        let all: Vec<_> = LIMITS.iter().flat_map(|g| g.1).collect();
        assert_eq!(all.len(), facts.len());
        for (text, words) in all.iter().zip(facts) {
            for w in words {
                assert!(text.contains(w), "{w}: {text}");
            }
        }
    }

    /// VLT-011: no text of the locked view tells how many locks there are. Only one message tells of another one.
    #[test]
    fn only_one_text_tells_of_another_lock() {
        let found = |bad, complete| Found {
            items: 3,
            bad,
            complete,
        };
        assert_eq!(found_text(&found(0, true), false, false), None);
        let bad = found_text(&found(2, false), false, false).unwrap();
        assert!(bad.contains(": 2.") && bad.contains("a part of them"));
        assert!(!bad.contains("second lock"));
        assert_eq!(
            found_text(&found(0, true), true, false).as_deref(),
            Some(SECOND)
        );
        assert_eq!(
            found_text(&found(0, true), false, true).as_deref(),
            Some(SLOT_GONE)
        );
        let part = found_text(&found(0, false), false, true).unwrap();
        assert!(part.contains(SLOT_GONE_PART) && !part.contains(SLOT_GONE));
        assert!(!not_changed(Kind::Cancelled).contains("recovery key"));
        assert!(not_changed(Kind::SlotGone).contains("Keep the recovery key."));
        for t in [
            WRONG,
            NO_PICTURE,
            &password_set(How::ByKey, false),
            &password_set(How::Replaced, false),
            &password_set(How::SlotGone, false),
            SLOT_GONE,
            SLOT_GONE_PART,
            &not_changed(Kind::SlotGone),
            &new_text(None),
            &new_text(Some(true)),
            &new_text(Some(false)),
            &password_text(None),
            &password_text(Some(4)),
        ] {
            assert!(!t.contains("second") && !t.contains("locks"), "{t}");
        }
    }

    /// The report has the counts, the reason of a stop, and each failure and note with no control character.
    #[test]
    fn the_report_names_each_failure() {
        let mut m: Moved<i64, i64> = Moved::default();
        m.done.push((1, 1));
        assert_eq!(moved_text(true, &m), "Pictures that vernicia locked: 1.");
        m.failed.push((2, failure(Kind::Io, "a\u{202e}.jpg: no")));
        m.notes.push(Note("b.jpg stays".into()));
        m.stopped = Some(failure(Kind::Full, "The disk is full."));
        let t = moved_text(false, &m);
        for part in [
            "into the library: 1.",
            "did not move: 1.",
            "a\\u{202e}.jpg: no",
            "b.jpg stays",
            "The disk is full.",
        ] {
            assert!(t.contains(part), "{part}: {t}");
        }
        let t = closed_text(&m);
        assert!(
            t.contains("library: 1.") && t.contains("did not move: 1.") && t.contains("here: 1.")
        );
        assert!(t.contains("stay in the lock") && !t.contains("jpg"), "{t}");
        m.stopped = Some(failure(Kind::Waits, "c.jpg: waits"));
        let t = closed_text(&m);
        assert!(t.contains("no import can") && !t.contains("jpg"), "{t}");
        m.stopped = Some(failure(Kind::Cancelled, "cancelled"));
        assert!(!moved_text(true, &m).contains("cancelled"));
        m.notes = vec![Note("n".into()); LINES_MAX + 9];
        m.notes[1] = Note("a\u{202e}b".into());
        m.notes[LINES_MAX + 1] = Note("late".into());
        let long = notes_text(&m.notes);
        assert!(shows(&long, &m.notes[0]) && shows(&long, &m.notes[1]));
        assert!(!shows(&long, &m.notes[LINES_MAX + 1]) && !shows(&long, &Note("a".into())));
        assert!(moved_text(true, &m).ends_with("do not show here: 10."));
    }

    /// The reason of a picture never has the text of an error that can name a file.
    #[test]
    fn a_reason_names_no_file() {
        assert_eq!(unreadable(Kind::TooLarge, "too large"), "too large");
        assert!(!unreadable(Kind::Io, "2024/a.jpg").contains("a.jpg"));
    }

    /// VLT-014: the key goes to a new file for the user only, never into the library, also not through a symlink.
    #[test]
    fn a_recovery_key_goes_to_a_new_file_outside_the_library() {
        let root = std::env::temp_dir().join(format!("vernicia-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join("lib");
        std::fs::create_dir_all(lib.join("2024")).unwrap();
        std::os::unix::fs::symlink(lib.join("2024"), root.join("link")).unwrap();
        let key = SecretString::from("THE KEY");
        for bad in [
            lib.join("k"),
            lib.join("2024/k"),
            root.join("link/k"),
            "k".into(),
        ] {
            assert!(save_key(&bad, &lib, &key).is_err(), "{bad:?}");
            assert!(!bad.exists());
        }
        let good = root.join("k");
        save_key(&good, &lib, &key).unwrap();
        assert_eq!(std::fs::read(&good).unwrap(), b"THE KEY\n");
        assert_eq!(std::fs::metadata(&good).unwrap().mode() & 0o777, 0o600);
        let e = save_key(&good, &lib, &SecretString::from("OTHER")).unwrap_err();
        assert!(e.contains("Choose another name"), "{e}");
        assert_eq!(std::fs::read(&good).unwrap(), b"THE KEY\n");
        std::fs::remove_dir_all(root).unwrap();
    }
}
