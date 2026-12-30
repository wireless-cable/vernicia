//! The page of the trash (LIB-051) on a made-up trash and real libraries below the build output: the order and the numbers of its grid,
//! the texts of its cells, the confirmation and the result. A name in the trash is hostile (B10). No test reads a trash of the user.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use vernicia_core::db::Db;
use vernicia_core::item;
use vernicia_core::trash::{self as store, Desk};
use vernicia_viewmodel::trash::{self as vt, List, Outcome, Work, entry_of};

/// A name with markup and a character that turns the direction of the text.
const HOSTILE: &str = "<b>a\u{202e}gpj.jpg";

struct Fix {
    root: PathBuf,
    db: Db,
    desk: Desk,
}

impl Fix {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("vm-trash-{name}"));
        let _ = fs::remove_dir_all(&root);
        for d in ["lib/2024", "data/Trash/files", "data/Trash/info"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        Self {
            db: Db::open_at(&root.join("lib"), &root.join("state")).unwrap(),
            desk: Desk::new(root.join("data"), None),
            root,
        }
    }

    fn sql(&self, text: String) {
        let r = self.db.writer().call(move |c| c.execute_batch(&text));
        r.recv().unwrap().unwrap();
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.join("data/Trash/files").join(name)
    }

    /// The file manager deleted `/x/<name>` at the second `at` of a minute.
    fn toss(&self, name: &str, at: u32) {
        fs::write(self.file(name), [at as u8; 1000]).unwrap();
        let path: String = name.bytes().map(|b| format!("%{b:02X}")).collect();
        let text = format!("[Trash Info]\nPath=/x/{path}\nDeletionDate=2026-01-02T03:04:{at:02}\n");
        let info = self.root.join("data/Trash/info");
        fs::write(info.join(format!("{name}.trashinfo")), text).unwrap();
    }

    /// Adds photo `id` with the files `names` to the library and moves it to the trash.
    fn deleted(&self, id: i64, names: &[&str]) {
        self.sql(format!(
            "INSERT INTO item (id, kind, capture_ts, date_known, day) VALUES ({id}, 'photo', 0, 1, 0);"
        ));
        for (seq, name) in names.iter().enumerate() {
            let path = self.root.join("lib/2024").join(name);
            fs::write(&path, [id as u8; 1000]).unwrap();
            let m = fs::metadata(&path).unwrap();
            let mtime = m.mtime() * 1_000_000_000 + m.mtime_nsec();
            self.sql(format!(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format)
                   VALUES (CAST('2024/{name}' AS BLOB), '{name}', 1000, {mtime}, randomblob(32), 'jpeg');
                 INSERT INTO version (item_id, seq, file_id, created_ts) VALUES ({id}, {seq}, last_insert_rowid(), 0);"
            ));
        }
        let moved = store::trash(&self.db, &self.desk, &[id]).unwrap();
        assert_eq!(moved.done, [id], "{moved:?}");
    }

    fn list(&self, old: &List) -> List {
        let (cancel, mut seen) = (AtomicBool::new(false), Default::default());
        let page = store::open(&self.db, &self.desk, &cancel, &mut seen);
        List::next(&old.numbers(), page.unwrap().unwrap())
    }
}

fn ids(list: &List) -> Vec<i64> {
    list.order().iter().map(|e| e.id).collect()
}

fn names(list: &List) -> Vec<String> {
    let name = |id: &i64| list.caption(*id).unwrap().name;
    ids(list).iter().map(name).collect()
}

/// The newest delete is first, and an entry with no date is last. An entry keeps its number in a new list, so the grid keeps its cell.
/// Control: a new entry gets a number that no entry had.
#[test]
fn the_grid_has_the_newest_delete_first() {
    let f = Fix::new("order");
    for (name, at) in [("a.jpg", 5), ("b.mp4", 9), ("c.jpg", 5)] {
        f.toss(name, at);
    }
    fs::write(f.file("none.png"), b"x").unwrap();
    f.deleted(1, &["now.jpg"]);
    let first = f.list(&List::default());
    assert_eq!(
        names(&first),
        ["now.jpg", "b.mp4", "a.jpg", "c.jpg", "none.png"]
    );
    assert_eq!(ids(&first)[0], -1, "the item of the library");
    let order = first.order();
    assert!(
        (order.windows(2)).all(|w| (-w[0].capture_ts, w[0].id) < (-w[1].capture_ts, w[1].id)),
        "the order of the grid: {order:?}"
    );

    fs::remove_file(f.file("b.mp4")).unwrap();
    f.toss("d.jpg", 7);
    let next = f.list(&first);
    assert_eq!(
        names(&next),
        ["now.jpg", "d.jpg", "a.jpg", "c.jpg", "none.png"]
    );
    let (old, new) = (ids(&first), ids(&next));
    assert_eq!((new[0], &new[2..]), (old[0], &old[2..]));
    assert!(!old.contains(&new[1]));
}

/// The grid sees another file under the same name. Control: with no change, the file is the same. The library gives the length and the
/// path, and the number of the entry comes back from the file.
#[test]
fn a_cell_has_a_new_picture_when_its_file_changed() {
    let f = Fix::new("cells");
    f.toss("a.jpg", 5);
    f.toss("v.mp4", 4);
    f.deleted(1, &["now.jpg"]);
    let first = f.list(&List::default());
    let all = ids(&first);
    let rows = first.rows(&all);
    let videos: Vec<bool> = rows.iter().map(|r| r.video).collect();
    assert_eq!(videos, [false, false, true]);
    let file = |l: &List, i: usize| l.rows(&all)[i].file.clone().unwrap();
    for (i, id) in all.iter().enumerate() {
        assert_eq!(entry_of(&file(&first, i)), *id);
    }
    assert_eq!(file(&first, 0).rel_path, PathBuf::from("2024/now.jpg"));
    assert_eq!(file(&f.list(&first), 1), file(&first, 1), "control");
    fs::write(f.file("a.jpg"), b"other").unwrap();
    let next = f.list(&first);
    let new = next.rows(&ids(&next)[1..2]).remove(0).file.unwrap();
    assert_ne!(new.sha256, file(&first, 1).sha256);

    let d = item::details(&f.db.reader().unwrap(), 1).unwrap();
    assert!(d.is_some());
    let d = first.details(all[0], d).unwrap();
    assert_eq!(
        (d.id, d.name.as_str(), d.file),
        (-1, "now.jpg", Some(file(&first, 0)))
    );
    let d = first.details(all[1], None).unwrap();
    assert_eq!((d.name.as_str(), d.bytes), ("a.jpg", Some(1000)));
}

/// The user selected one picture. Another one that gets its name in the trash is a new entry, so no command takes it. Control: with no
/// change, the entry stays.
#[test]
fn another_file_with_the_same_name_is_a_new_entry() {
    let f = Fix::new("swap");
    f.toss("a.jpg", 5);
    let first = f.list(&List::default());
    let old = ids(&first);
    let same = f.list(&first);
    assert_eq!(same.picks(Work::Delete, &old), [0], "control");
    fs::write(f.file("a.new"), vec![1; 1000]).unwrap();
    fs::rename(f.file("a.new"), f.file("a.jpg")).unwrap();
    let next = f.list(&same);
    assert_eq!(names(&next), ["a.jpg"]);
    assert_eq!(next.picks(Work::Delete, &old), [0; 0]);
}

/// *Restore* takes the photos of the library and *Import* the others, also from a mixed choice.
#[test]
fn restore_and_import_share_a_choice() {
    let f = Fix::new("picks");
    f.toss("a.jpg", 5);
    f.deleted(1, &["now.jpg"]);
    let list = f.list(&List::default());
    let all = ids(&list);
    let of = |work| {
        let page = list.page().unwrap();
        let picks = list.picks(work, &all).into_iter();
        picks.map(|i| page.entries[i].item).collect::<Vec<_>>()
    };
    assert_eq!(of(Work::Restore), [Some(1)]);
    assert_eq!(of(Work::Import), [None]);
    assert_eq!(of(Work::Delete), [Some(1), None]);
    assert!(list.picks(Work::Delete, &[77]).is_empty());
}

/// A photo with a missing file has a mark. A hostile name is one line of plain text in the cell and in the result, and a reason has no
/// number of the system.
#[test]
fn a_cell_and_a_result_have_plain_words() {
    let f = Fix::new("texts");
    f.toss(HOSTILE, 5);
    f.deleted(1, &["p.jpg", "p_edit.jpg"]);
    fs::remove_file(f.file("p_edit.jpg")).unwrap();
    let list = f.list(&List::default());
    let captions: Vec<_> = ids(&list)
        .iter()
        .map(|id| list.caption(*id).unwrap())
        .collect();
    assert_eq!(captions[0].mark, Some("File missing"));
    assert!(
        captions[0].label.ends_with(", 1 file is missing"),
        "{captions:?}"
    );
    assert_eq!(captions[1].mark, None);
    assert!(
        captions[1]
            .label
            .contains(", deleted 2026-01-02, not in the library")
    );
    let page = list.page().unwrap();
    assert!(page.entries.iter().any(|e| e.name == HOSTILE), "control");
    let picks = list.picks(Work::Delete, &ids(&list));
    let out = Outcome {
        done: vec![],
        failed: vec![(picks[1], "why\n\u{202e}not (os error 13)".into())],
    };
    let line = &vt::report(Work::Delete, &page, &picks, &out).stay[0];
    for text in [&captions[1].name, &captions[1].label, line] {
        assert!(
            !text.contains(['\n', '\u{202e}']) && text.contains("gpj.jpg"),
            "{text:?}"
        );
    }
    assert!(!line.contains("os error"), "{line}");
    assert!(
        !vt::failed("read", "no (os error 5)")
            .what
            .contains("os error")
    );
}

/// The confirmation has the number and the size. It tells that nobody can undo the delete, and that files of other kinds stay.
#[test]
fn the_confirmation_has_the_number_and_the_size() {
    let f = Fix::new("confirm");
    f.toss("a.jpg", 5);
    f.toss("b.jpg", 6);
    let list = f.list(&List::default());
    let page = list.page().unwrap();
    let (heading, body) = vt::confirm_text(true, &page, &[0, 1]);
    assert_eq!(heading, "Empty the Trash?");
    let rest = "Nobody can undo this. Files of other kinds stay in the trash.";
    assert!(
        body.contains("2 items (2.0") && body.ends_with(rest),
        "{body}"
    );
    let (heading, body) = vt::confirm_text(false, &page, &[1]);
    assert_eq!(heading, "Delete 1 Item for Good?");
    assert!(
        body.contains("deletes “a.jpg” (1.0") && body.ends_with(rest),
        "{body}"
    );
}

/// The result counts what went, names each entry that stays, and tells how many had no turn before a cancel.
#[test]
fn the_result_names_each_entry_that_stays() {
    let f = Fix::new("result");
    for (i, name) in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"].iter().enumerate() {
        f.toss(name, 10 - i as u32);
    }
    let page = f.list(&List::default()).page().unwrap();
    let out = Outcome {
        done: vec![0, 1],
        failed: vec![(2, "it is not in the trash now".into())],
    };
    let r = vt::report(Work::Delete, &page, &[0, 1, 2, 3], &out);
    assert!(r.text.starts_with("2 items deleted for good (2.0"), "{r:?}");
    assert!(r.text.ends_with("Cancelled: 1 item did not change."));
    assert_eq!(r.stay, ["c.jpg: it is not in the trash now"]);
    assert_eq!(r.heading().unwrap(), "1 Item Stays in the Trash");
    let out = Outcome {
        done: vec![3],
        failed: vec![],
    };
    for (work, text) in [
        (Work::Import, "1 item imported."),
        (Work::Restore, "1 item restored."),
    ] {
        let r = vt::report(work, &page, &[3], &out);
        assert_eq!((r.text.as_str(), r.heading()), (text, None));
    }
}
