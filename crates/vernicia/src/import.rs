//! The import glue: the production `Media` of `core::import` through the pool helpers, and the binds of the import
//! dialog, the drop target and the import actions to `vernicia_viewmodel::import`. The import runs on its own thread
//! (`core::import::start`). The UI thread reads its progress at each tick of a timer and never waits for it.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::db::Db;
use vernicia_core::import::{self, Media, MediaKind, Probe, ProbeError, Report};
use vernicia_core::log::{Level, log};
use vernicia_core::pool::{Class, Pool};
use vernicia_core::thumbs::THUMB_EDGE;
use vernicia_platform::helper::{DEADLINE, HelperProc, ProcError};
use vernicia_proto::{ErrKind, HelperError, Motion, ProbeInfo};
use vernicia_viewmodel::import::{self as vm, Dialog, Sources};
use vernicia_viewmodel::library::Page;
use vernicia_viewmodel::source::drop_elsewhere;

use crate::grid::{LEAKED, Slot};
use crate::{App, RESOURCES, current, object, show};

/// The database and the pool helpers of the open library: what an import needs.
#[derive(Clone)]
pub(crate) struct Target {
    pub(crate) db: Arc<Db>,
    pub(crate) pool: Arc<Pool<Slot>>,
}

/// Drops `t` on a new thread: when it holds the last reference of a library, the drop waits for the jobs of the pool
/// and the writer of the database.
fn drop_off<T: Send + 'static>(t: T) {
    let spawn = |f: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new()
            .name("import-close".into())
            .spawn(f)
            .map(drop)
    };
    drop_elsewhere(t, spawn, &LEAKED);
}

/// The `Media` of the import: a pool job of the class `Import` sends `Probe`, then `Thumb` for the perceptual
/// hash and then `Motion` (LIB-047) to the helper of its thread (B1). The import calls it on a thread of its own
/// pool, which waits for the job.
struct HelperMedia {
    pool: Arc<Pool<Slot>>,
    /// The import is cancelled.
    stop: Arc<AtomicBool>,
}

impl HelperMedia {
    fn new(pool: &Arc<Pool<Slot>>) -> Self {
        Self {
            pool: Arc::clone(pool),
            stop: Arc::default(),
        }
    }
}

impl Media for HelperMedia {
    fn probe(&self, file: &File) -> Result<Probe, ProbeError> {
        let file = reopen(file)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let stop = Arc::clone(&self.stop);
        self.pool
            .submit_with(Class::Import, move |slot: &mut Slot| {
                let _ = tx.send(slot.0.stop_with(&stop, |h| probe(h, &file)));
            });
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => return r,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(not_done("the pool dropped the probe job".into()));
                }
                // The job can wait behind the thumbnails of the grid, which a cancel does not stop.
                Err(mpsc::RecvTimeoutError::Timeout) if self.stop.load(Ordering::Relaxed) => {
                    return Err(ProbeError::Stopped);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Opens the inode of `file` again for a read, through its magic link in `/proc/self/fd`. The helper gets a new open
/// file description, with its own file offset: it never moves the offset of the import. A failure says nothing about
/// the file, so the import skips it.
fn reopen(file: &File) -> Result<File, ProbeError> {
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|e| not_done(format!("cannot open the file again: {e}")))
}

/// No verdict on a file. The log gets the cause `why`, and the owner reads a plain sentence.
fn not_done(why: String) -> ProbeError {
    log(Level::Warn, "import", &why);
    ProbeError::NotDone("vernicia could not read the file now".into())
}

/// The probe, the perceptual hash and the video part of `file` in one helper. The video part comes last, so a part
/// that stops the helper does not cost the photo.
fn probe(h: &mut HelperProc, file: &File) -> Result<Probe, ProbeError> {
    let info = media_result(h.probe(file.as_fd()))?;
    let (_, phash) = media_result(h.thumb(file.as_fd(), THUMB_EDGE))?;
    let meta = file.metadata().map_err(|e| not_done(e.to_string()))?;
    let motion = media_result(h.motion(file.as_fd(), meta.len(), DEADLINE))?;
    Ok(probe_of(info, phash, motion))
}

/// A helper result for the import and the recovery. `Corrupt` and `TooLarge` from the helper, and a crash, a hang or a
/// bad reply on this file: the file is damaged (MED-004). `Unsupported`: no decoder reads it. Each other failure is
/// `NotDone` and says nothing about the file: a `Sandbox` or `Internal` reply (the helper cannot work), a request that
/// did not go out, and a helper that does not start, fails its sandbox check or gets a signal that also goes to the
/// app. The owner reads each reason, so the details go to the log only.
fn media_result<T>(r: Result<Result<T, HelperError>, ProcError>) -> Result<T, ProbeError> {
    Err(match r {
        Ok(Ok(v)) => return Ok(v),
        Ok(Err(e)) => match e.kind {
            ErrKind::Corrupt | ErrKind::TooLarge => ProbeError::Damaged(e.text),
            ErrKind::Unsupported => ProbeError::Unsupported,
            ErrKind::Sandbox | ErrKind::Internal => {
                not_done(format!("helper: {:?}: {}", e.kind, e.text))
            }
        },
        Err(ProcError::Stopped) => ProbeError::Stopped,
        Err(e @ (ProcError::Spawn(_) | ProcError::Hello(_) | ProcError::Usage(_))) => {
            not_done(format!("helper: {e:?}"))
        }
        Err(e) => {
            log(Level::Warn, "import", &format!("helper: {e:?}"));
            ProbeError::Damaged("vernicia could not read this file to its end".into())
        }
    })
}

/// IMP-011: the recovery of each import that did not end, with the probes of the pool helpers. The library open
/// calls it on its worker thread, after the open of the database and before an import. The message is for the
/// window, `None` when no import was left open.
pub(crate) fn recovery_at_open(
    db: &Db,
    pool: &Arc<Pool<Slot>>,
) -> Option<vernicia_viewmodel::ErrorMessage> {
    match import::recover(db, &HelperMedia::new(pool)) {
        Ok(r) => vm::recovery_message(&r),
        Err(e) => Some(vm::recovery_error(&e.to_string())),
    }
}

/// The `Probe` of core from the reply of the helper. The burst values (LIB-046) go to the fields of core, which the
/// import checks again. The import does not use `body_serial`. The image helper names no decoder: the format is
/// `image`.
fn probe_of(info: ProbeInfo, phash: [u8; 8], motion: Motion) -> Probe {
    Probe {
        kind: MediaKind::Photo,
        format: "image".into(),
        phash: Some(u64::from_be_bytes(phash)),
        subsec_ms: info.subsec_ms,
        burst_id: info.burst_id.clone(),
        seq_no: info.seq_no,
        info,
        motion,
    }
}

/// The widgets of the import dialog of `import.blp`, and its action group.
pub(crate) struct Widgets {
    dialog: adw::Window,
    stack: gtk::Stack,
    sources: gtk::Label,
    reason: gtk::Label,
    adopt: gtk::CheckButton,
    copy: gtk::CheckButton,
    move_: gtk::CheckButton,
    summary: gtk::Label,
    report: gtk::ListView,
    lines: gtk::StringList,
    actions: gio::SimpleActionGroup,
}

impl Widgets {
    pub(crate) fn new(window: &adw::ApplicationWindow) -> Self {
        let ib = gtk::Builder::from_resource(&format!("{RESOURCES}/import.ui"));
        let dialog: adw::Window = object(&ib, "dialog");
        dialog.set_transient_for(Some(window));
        // The actions of the dialog are on the dialog only: the session bus exports the actions of the window and
        // the app (`vm::IMPORT_GROUP`).
        let actions = gio::SimpleActionGroup::new();
        dialog.insert_action_group(vm::IMPORT_GROUP, Some(&actions));
        Self {
            dialog,
            stack: object(&ib, "stack"),
            sources: object(&ib, "sources"),
            reason: object(&ib, "reason"),
            adopt: object(&ib, "adopt"),
            copy: object(&ib, "copy"),
            move_: object(&ib, "move"),
            summary: object(&ib, "summary"),
            report: object(&ib, "report"),
            lines: gtk::StringList::new(&[]),
            actions,
        }
    }

    /// True while the import dialog is over the main window.
    pub fn is_open(&self) -> bool {
        self.dialog.is_visible()
    }

    /// The main window closed. The dialog is a window of its own.
    pub(crate) fn destroy(&self) {
        self.dialog.destroy();
    }
}

/// The widgets of one report line of `import-row.blp`.
struct Row {
    root: gtk::Widget,
    text: gtk::Label,
    anyway: gtk::Button,
}

/// Adds the import actions, the drop target (IMP-001) and the report rows.
pub(crate) fn bind(app: &Rc<App>) {
    let window = &app.ui.window;
    let a = app.clone();
    let folder = gio::ActionEntry::builder(vm::IMPORT_FOLDER)
        .activate(move |_: &adw::ApplicationWindow, _, _| choose_folder(&a))
        .build();
    let a = app.clone();
    let paths = gio::ActionEntry::builder(vm::IMPORT_PATHS)
        .parameter_type(Some(&Vec::<Vec<u8>>::static_variant_type()))
        .activate(move |_: &adw::ApplicationWindow, _, param| {
            let list = param
                .and_then(|v| v.get::<Vec<Vec<u8>>>())
                .unwrap_or_default();
            let items = list
                .into_iter()
                .map(|b| (!b.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(b))))
                .collect();
            sort(&a, items);
        })
        .build();
    window.add_action_entries([folder, paths]);

    let a = app.clone();
    let mode = gio::ActionEntry::<gio::SimpleActionGroup>::builder(vm::IMPORT_MODE)
        .parameter_type(Some(glib::VariantTy::STRING))
        .state("copy".to_variant())
        .activate(move |_, _, param| {
            let name = param.and_then(|v| v.str()).unwrap_or_default();
            a.importer.borrow_mut().set_mode(name);
            show_dialog(&a);
        })
        .build();
    let a = app.clone();
    let start = gio::ActionEntry::<gio::SimpleActionGroup>::builder(vm::IMPORT_START)
        .activate(move |_, _, _| {
            a.importer.borrow_mut().start();
            show_dialog(&a);
            run_next(&a);
        })
        .build();
    let a = app.clone();
    let close = gio::ActionEntry::<gio::SimpleActionGroup>::builder(vm::IMPORT_CLOSE)
        .activate(move |_, _, _| {
            a.importer.borrow_mut().close();
            show_dialog(&a);
        })
        .build();
    let a = app.clone();
    let anyway = gio::ActionEntry::<gio::SimpleActionGroup>::builder(vm::IMPORT_ANYWAY)
        .parameter_type(Some(glib::VariantTy::UINT32))
        .activate(move |_, _, param| {
            let index = param.and_then(|v| v.get::<u32>()).unwrap_or(u32::MAX);
            if a.importer.borrow_mut().anyway(index as usize) {
                show_dialog(&a);
                run_next(&a);
            }
        })
        .build();
    app.import_ui
        .actions
        .add_action_entries([mode, start, close, anyway]);

    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let a = app.clone();
    drop.connect_drop(move |_, value, _, _| {
        let Ok(list) = value.get::<gdk::FileList>() else {
            return false;
        };
        sort(&a, list.files().iter().map(|f| f.path()).collect());
        true
    });
    window.add_controller(drop);

    let a = app.clone();
    app.import_ui
        .dialog
        .connect_visible_notify(move |_| crate::set_actions(&a));
    let a = app.clone();
    app.import_ui.dialog.connect_close_request(move |_| {
        a.importer.borrow_mut().close();
        glib::Propagation::Proceed
    });
    let factory = gtk::SignalListItemFactory::new();
    let a = Rc::downgrade(app);
    factory.connect_setup(move |_, obj| {
        let Some(li) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let rb = gtk::Builder::from_resource(&format!("{RESOURCES}/import-row.ui"));
        let row = Row {
            root: object(&rb, "row"),
            text: object(&rb, "text"),
            anyway: object(&rb, "anyway"),
        };
        li.set_child(Some(&row.root));
        let a = a.clone();
        li.connect_item_notify(move |li| {
            let Some(app) = a.upgrade() else { return };
            let pos = li.position();
            let line = app.importer.borrow().lines().get(pos as usize).cloned();
            let Some(line) = line else { return };
            row.text.set_text(&line.text);
            row.anyway.set_visible(line.has_anyway());
            row.anyway.set_action_target_value(Some(&pos.to_variant()));
        });
    });
    let ui = &app.import_ui;
    ui.report.set_factory(Some(&factory));
    ui.report
        .set_model(Some(&gtk::NoSelection::new(Some(ui.lines.clone()))));
}

/// The folder dialog of IMP-002. GTK uses the portal when it has one.
fn choose_folder(app: &Rc<App>) {
    let dialog = gtk::FileDialog::builder()
        .title("Choose a Folder to Import")
        .modal(true)
        .build();
    let a = app.clone();
    dialog.select_folder(Some(&app.ui.window), gio::Cancellable::NONE, move |r| {
        if let Some(path) = r.ok().and_then(|f| f.path()) {
            let a = a.clone();
            glib::spawn_future_local(async move {
                let folder = gio::spawn_blocking(move || {
                    let id = import::folder_id(&path);
                    vm::Folder::new(path, id, None)
                });
                let s = Sources {
                    folders: folder.await.into_iter().collect(),
                    ignored: 0,
                };
                propose(&a, s);
            });
        }
    });
}

/// Sorts the items of a drop on a worker thread, because it reads the file types (IMP-001).
fn sort(app: &Rc<App>, items: Vec<Option<PathBuf>>) {
    let a = app.clone();
    glib::spawn_future_local(async move {
        let s = gio::spawn_blocking(move || vm::sources(items))
            .await
            .unwrap_or_default();
        propose(&a, s);
    });
}

/// Gives `s` to the import view model. The library open calls it again with the sources that waited for it.
pub(crate) fn propose(app: &Rc<App>, s: Sources) {
    if app.vault.busy() {
        app.main
            .borrow_mut()
            .push_error(vernicia_viewmodel::vault::import_refused());
        show(app);
        return;
    }
    if let Some(e) = vm::ignored_message(s.ignored) {
        app.main.borrow_mut().push_error(e);
    }
    let folder = app
        .import_to
        .borrow()
        .as_ref()
        .map(|t| t.db.library().to_owned());
    let library = match (&folder, app.library.borrow().page()) {
        (Some(f), _) => vm::Library::Open(f),
        (None, Page::Opening(_)) => vm::Library::Opening,
        (None, _) => vm::Library::None,
    };
    let message = app.importer.borrow_mut().propose(s, library);
    if let Some(e) = message {
        app.main.borrow_mut().push_error(e);
    }
    show_dialog(app);
    show(app);
}

/// Copies the state of the import view model into the dialog. The state of the mode action is a copy of the mode
/// of the view model.
fn show_dialog(app: &App) {
    if app.has_left() {
        return;
    }
    let (dialog, sources, summary, lines, mode, in_place) = {
        let i = app.importer.borrow();
        let lines: Vec<String> = i.lines().iter().map(|l| l.text.clone()).collect();
        let mode = i.mode_name();
        (
            i.dialog(),
            i.mode_text(),
            i.summary(),
            lines,
            mode,
            i.in_place(),
        )
    };
    let ui = &app.import_ui;
    if let Some(action) = ui.actions.lookup_action(vm::IMPORT_MODE) {
        action.change_state(&mode.to_variant());
    }
    if dialog == Dialog::Hidden {
        ui.dialog.set_visible(false);
        return;
    }
    ui.sources.set_text(&sources);
    let reason = in_place.unwrap_or_default();
    ui.reason.set_text(reason);
    ui.reason.set_visible(in_place.is_some());
    ui.adopt.set_visible(in_place.is_some());
    // AT-SPI gives no description for the relation `described-by`, so the two choices get the text as a property.
    for choice in [&ui.copy, &ui.move_] {
        choice.set_sensitive(in_place.is_none());
        choice.update_property(&[gtk::accessible::Property::Description(reason)]);
    }
    ui.summary.set_text(&summary);
    let texts: Vec<&str> = lines.iter().map(String::as_str).collect();
    ui.lines.splice(0, ui.lines.n_items(), &texts);
    ui.stack.set_visible_child_name(dialog.child());
    ui.dialog.present();
}

/// Starts the next request of the view model. A timer copies its progress into the status line and passes a cancel
/// of the status line to the import (IMP-013).
pub(crate) fn run_next(app: &Rc<App>) {
    let Some(req) = app.importer.borrow_mut().next_request() else {
        return;
    };
    let stopped = |why: String| Report {
        stopped: Some(why),
        ..Report::default()
    };
    let Some(target) = app.import_to.borrow().clone() else {
        finished(app, None, stopped("no library is open".into()), None);
        return;
    };
    let stopped = |why: String| Report {
        rebuild_open: target.db.rebuilding(),
        ..stopped(why)
    };
    let started = Pool::from_system()
        .map_err(|e| e.to_string())
        .and_then(|pool| {
            let media = Arc::new(HelperMedia::new(&target.pool));
            import::start(Arc::clone(&target.db), Arc::new(pool), media, req, None)
                .map_err(|e| e.to_string())
        });
    let handle = match started {
        Ok(h) => h,
        Err(e) => {
            let report = stopped(e);
            finished(app, Some(target), report, None);
            return;
        }
    };
    let (label, _, _) = app.importer.borrow().progress(&handle.progress());
    let flag = app.main.borrow_mut().start(label);
    show(app);
    let a = app.clone();
    let mut handle = Some(handle);
    let mut target = Some(target);
    glib::timeout_add_local(Duration::from_millis(100), move || {
        let Some(h) = handle.as_ref() else {
            return glib::ControlFlow::Break;
        };
        let tick = a
            .importer
            .borrow_mut()
            .tick(flag.load(Ordering::Relaxed), h);
        if let Some((label, done, total)) = tick {
            if let Some(op) = a.main.borrow_mut().operation_mut() {
                op.set_label(label);
                op.set_progress(done, total);
            }
            show(&a);
            return glib::ControlFlow::Continue;
        }
        let report = handle.take().map(import::Import::wait).unwrap_or_default();
        finished(&a, target.take(), report, Some(Arc::clone(&flag)));
        glib::ControlFlow::Break
    });
}

/// An import ended. The names of the items of the report load on a worker thread. A cancel of the status line in that
/// time drops the requests that wait (`cancel`). Then the next request starts, or the report shows and the grid loads
/// the new order.
fn finished(
    app: &Rc<App>,
    target: Option<Target>,
    report: Report,
    cancel: Option<Arc<AtomicBool>>,
) {
    let ids = vm::item_ids(&report);
    let a = app.clone();
    glib::spawn_future_local(async move {
        let db = target.as_ref().map(|t| Arc::clone(&t.db));
        let names =
            gio::spawn_blocking(move || db.map(|db| vm::names(&db, &ids)).unwrap_or_default())
                .await
                .unwrap_or_default();
        {
            let mut i = a.importer.borrow_mut();
            if a.has_left() || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                i.cancel();
            }
            i.finished(report, names);
        }
        let busy = a.importer.borrow().busy();
        if busy {
            run_next(&a);
        } else {
            a.main.borrow_mut().finish();
            if let Some(t) = target.as_ref().filter(|_| !a.has_left()) {
                reload(&a, t);
            }
        }
        if let Some(t) = target {
            drop_off(t);
        }
        show_dialog(&a);
        show(&a);
    });
}

/// Loads the grid order of `t` on a worker thread into the grid model, when `t` is still the open library.
fn reload(app: &Rc<App>, t: &Target) {
    let db = Arc::clone(&t.db);
    let a = app.clone();
    glib::spawn_future_local(async move {
        let d = Arc::clone(&db);
        let entries =
            gio::spawn_blocking(move || d.reader().and_then(|r| vernicia_core::grid::entries(&r)))
                .await;
        let same = a
            .import_to
            .borrow()
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(&t.db, &db));
        drop_off(db);
        // The close of the locked view reads the order again.
        let same = same && !a.vault.in_view();
        if let (true, Ok(Ok(entries)), Some(model)) = (same, entries, current(&a)) {
            model.reload(entries);
        }
        show(&a);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use vernicia_proto::{CaptureTime, Size};

    fn info() -> ProbeInfo {
        ProbeInfo {
            size: Size {
                width: 4,
                height: 3,
            },
            orientation: 1,
            capture_time: Some(CaptureTime {
                local: 1_714_564_800,
                offset: None,
            }),
            gps: None,
            make: None,
            model: None,
            lens: None,
            exposure_time: None,
            f_number: None,
            focal_length: None,
            iso: None,
            embedded_preview: None,
            subsec_ms: Some(5),
            burst_id: Some("B-1".into()),
            seq_no: Some(3),
            body_serial: Some("S9".into()),
        }
    }

    /// LIB-046: the burst values of the helper go to the fields of core that the import reads. The perceptual hash
    /// is the big-endian `u64` of the helper (`phash::phash(..).to_be_bytes()`).
    #[test]
    fn the_probe_of_core_has_the_values_of_the_helper() {
        let p = probe_of(info(), [1, 2, 3, 4, 5, 6, 7, 8], Motion::None);
        assert_eq!(p.phash, Some(0x0102_0304_0506_0708));
        assert_eq!(
            (p.subsec_ms, p.burst_id.as_deref(), p.seq_no),
            (Some(5), Some("B-1"), Some(3))
        );
        assert_eq!((p.kind, p.format.as_str()), (MediaKind::Photo, "image"));
        assert_eq!(p.info, info());
    }

    /// The helper reads through a new open file description: a read of it does not move the offset of the import,
    /// and a move of the offset of the import does not move its offset. A file that cannot be opened again (a
    /// socket) is skipped.
    #[test]
    fn the_helper_gets_its_own_file_offset() {
        use std::io::{Read, Seek, SeekFrom};
        let path = std::env::temp_dir().join(format!("vernicia-reopen-{}", std::process::id()));
        std::fs::write(&path, b"0123456789").unwrap();
        let mut file = File::open(&path).unwrap();
        file.seek(SeekFrom::Start(4)).unwrap();
        let mut other = reopen(&file).unwrap();
        let mut buf = [0u8; 3];
        other.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"012");
        file.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"456");
        std::fs::remove_file(&path).unwrap();
        let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let sock = File::from(std::os::fd::OwnedFd::from(sock));
        assert!(matches!(reopen(&sock), Err(ProbeError::NotDone(_))));
    }

    /// `Corrupt` and `TooLarge` from the helper, and a crash on the file, give a damaged file. `Sandbox` and
    /// `Internal`, a helper that cannot start and a request that did not go out say nothing about the file. Each reason is plain
    /// text for the owner.
    #[test]
    fn helper_failures_map_to_the_probe_errors() {
        let err = |kind, text: &str| -> Result<Result<(), HelperError>, ProcError> {
            Ok(Err(HelperError {
                kind,
                text: text.into(),
            }))
        };
        assert_eq!(
            media_result(err(ErrKind::Unsupported, "x")),
            Err(ProbeError::Unsupported)
        );
        assert_eq!(
            media_result(err(ErrKind::Corrupt, "bad huffman")),
            Err(ProbeError::Damaged("bad huffman".into()))
        );
        assert_eq!(
            media_result(err(ErrKind::TooLarge, "too many pixels")),
            Err(ProbeError::Damaged("too many pixels".into()))
        );
        let not_done = Err(ProbeError::NotDone(
            "vernicia could not read the file now".into(),
        ));
        for kind in [ErrKind::Sandbox, ErrKind::Internal] {
            assert_eq!(media_result(err(kind, "x")), not_done);
        }
        for e in [
            ProcError::Spawn(std::io::Error::other("s")),
            ProcError::Hello(vernicia_proto::Error::Proto),
            ProcError::Usage("u"),
        ] {
            assert_eq!(media_result::<()>(Err(e)), not_done);
        }
        assert_eq!(
            media_result::<()>(Err(ProcError::LogBudget)),
            Err(ProbeError::Damaged(
                "vernicia could not read this file to its end".into()
            ))
        );
        assert_eq!(media_result::<u8>(Ok(Ok(7))), Ok(7));
        let stopped = media_result::<()>(Err(ProcError::Stopped));
        assert_eq!(stopped, Err(ProbeError::Stopped));
    }

    /// The tests with the real sandboxed helper (`cargo test --features it` builds it next to the test program).
    #[cfg(feature = "it")]
    mod it {
        use super::*;
        use std::num::NonZero;
        use std::path::Path;

        use sha2::{Digest, Sha256};
        use vernicia_core::import::{Mode, Outcome, Request, Skip};
        use vernicia_platform::helper::LogFactory;
        use vernicia_testkit::fixtures::{
            Exif, apple_maker_note, jpeg_of, motion_jpeg, motion_xmp, mp4, quadrants,
            samsung_trailer, scene,
        };

        /// The pool helpers of the app: `vernicia-helper` of the build folder of the test program (a folder above
        /// it).
        fn helper_pool() -> Arc<Pool<Slot>> {
            helper_pool_with(&[])
        }

        /// [`helper_pool`] with the arguments `args` of the helpers.
        fn helper_pool_with(args: &[&str]) -> Arc<Pool<Slot>> {
            let slots = (0..2)
                .map(|_| helper(args, Box::new(|| Box::new(|_: &[u8]| {}))))
                .map(Slot)
                .collect();
            Arc::new(Pool::with_helpers(slots).unwrap())
        }

        fn helper(args: &[&str], log: LogFactory) -> HelperProc {
            let exe = std::env::current_exe().unwrap();
            let helper = exe
                .ancestors()
                .map(|d| d.join("vernicia-helper"))
                .find(|h| h.is_file())
                .unwrap_or_else(|| {
                    panic!(
                        "no vernicia-helper above {}: run `cargo test --workspace --features it`",
                        exe.display()
                    )
                });
            HelperProc::new(&helper, args, vernicia_proto::Role::Image, log).unwrap()
        }

        /// New empty folders below the private temp folder of the run.
        fn root(name: &str) -> PathBuf {
            let d =
                std::env::temp_dir().join(format!("vernicia-app-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            for f in ["lib", "src", "state"] {
                std::fs::create_dir_all(d.join(f)).unwrap();
            }
            d
        }

        fn exif(date: &str, make: &str, note: Option<Vec<u8>>) -> Exif {
            Exif {
                date: Some(date.into()),
                make: Some(make.into()),
                model: Some("Cam".into()),
                maker_note: note,
                ..Exif::default()
            }
        }

        /// IMP-002, LIB-014, LIB-015 and LIB-046 through the real sandboxed helper: the probe, the perceptual hash and
        /// the burst identifier come from the helper. A copy with the same bytes is a duplicate, a recompressed copy
        /// with the same capture second is a near duplicate, two frames with the Apple BurstUUID of the testkit form
        /// one burst, and a text file is skipped.
        #[test]
        fn the_import_probes_through_the_pool_helpers() {
            let d = root("import");
            let src = d.join("src");
            let a = exif("2024:05:01 12:00:00", "Fixture", None);
            let a_bytes = jpeg_of(&scene(640, 480, 0), 90, &a);
            std::fs::write(src.join("a.jpg"), &a_bytes).unwrap();
            std::fs::create_dir(src.join("copy")).unwrap();
            std::fs::write(src.join("copy/a.jpg"), &a_bytes).unwrap();
            std::fs::write(
                src.join("a_small.jpg"),
                jpeg_of(&scene(640, 480, 0), 50, &a),
            )
            .unwrap();
            for (name, seed) in [("b1.jpg", 0), ("b2.jpg", 1)] {
                let e = exif(
                    "2024:05:02 08:00:00",
                    "Apple",
                    Some(apple_maker_note(b"BURST-1")),
                );
                std::fs::write(src.join(name), jpeg_of(&scene(640, 480, seed), 90, &e)).unwrap();
            }
            std::fs::write(src.join("notes.txt"), b"not a photo").unwrap();
            let db = Arc::new(Db::open_at(&d.join("lib"), &d.join("state")).unwrap());
            let r = import::start(
                Arc::clone(&db),
                Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap()),
                Arc::new(HelperMedia::new(&helper_pool())),
                Request::new(&src, import::folder_id(&src), Mode::Copy),
                None,
            )
            .unwrap()
            .wait();
            let c = r.counts();
            assert_eq!(
                (c.imported, c.duplicate, c.skipped, c.failed),
                (3, 2, 1, 0),
                "{r:#?}"
            );
            assert_eq!(
                r.outcome("notes.txt"),
                Some(&Outcome::Skipped(Skip::Unsupported))
            );
            let item = |p: &str| match r.outcome(p) {
                Some(Outcome::Imported { item }) => Some(*item),
                _ => None,
            };
            let a_item = item("a.jpg")
                .or(item("copy/a.jpg"))
                .expect("one copy of a.jpg imports");
            let dup = if item("a.jpg").is_some() {
                "copy/a.jpg"
            } else {
                "a.jpg"
            };
            assert_eq!(
                r.outcome(dup),
                Some(&Outcome::Duplicate { item: Some(a_item) })
            );
            assert_eq!(
                r.outcome("a_small.jpg"),
                Some(&Outcome::NearDuplicate { item: a_item })
            );
            let (b1, b2) = (item("b1.jpg").unwrap(), item("b2.jpg").unwrap());
            assert_eq!(r.bursts, [(b1.min(b2), 2)], "{r:#?}");
            let (format, burst): (String, String) = db
                .reader()
                .unwrap()
                .query_row(
                    &format!(
                        "SELECT f.format, i.camera_burst FROM item i JOIN version v ON v.item_id = i.id \
                         JOIN file f ON f.id = v.file_id WHERE i.id = {b1}"
                    ),
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!((format.as_str(), burst.as_str()), ("image", "BURST-1"));
            drop(db);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// IT-LIB-015: the six files of the acceptance through the real sandboxed helper. The library has a photo.
        /// Three copies with its capture time are duplicates of it: a recompressed one, one with half the width and
        /// height, and one with other EXIF values and an XMP packet. A copy with no capture time is a new item and a
        /// possible duplicate. The controls: another photo with the same capture time, and another photo with no
        /// capture time, are new items and not in the list.
        #[test]
        fn near_copies_through_the_real_helper() {
            let d = root("near");
            let (first, src) = (d.join("first"), d.join("src"));
            std::fs::create_dir(&first).unwrap();
            let photo = scene(640, 480, 0);
            let mut small = scene(320, 240, 1);
            for (x, y, p) in small.enumerate_pixels_mut() {
                *p = *photo.get_pixel(2 * x, 2 * y);
            }
            let dated = exif("2024:05:01 12:00:00", "Fixture", None);
            let changed = Exif {
                make: Some("Editor".into()),
                lens: Some("Another lens".into()),
                iso: Some(800),
                ..dated.clone()
            };
            let undated = Exif {
                date: None,
                ..dated.clone()
            };
            let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="5"/></rdf:RDF></x:xmpmeta>"#;
            std::fs::write(first.join("photo.jpg"), jpeg_of(&photo, 90, &dated)).unwrap();
            for (name, bytes) in [
                ("1_recompressed.jpg", jpeg_of(&photo, 50, &dated)),
                ("2_resized.jpg", jpeg_of(&small, 90, &dated)),
                (
                    "3_metadata.jpg",
                    motion_jpeg(&jpeg_of(&photo, 90, &changed), xmp, &[], &[]),
                ),
                ("4_other.jpg", jpeg_of(&scene(640, 480, 1), 90, &dated)),
                ("5_undated.jpg", jpeg_of(&photo, 90, &undated)),
                (
                    "6_other_undated.jpg",
                    jpeg_of(&quadrants(640, 480), 90, &undated),
                ),
            ] {
                std::fs::write(src.join(name), bytes).unwrap();
            }
            let db = Arc::new(Db::open_at(&d.join("lib"), &d.join("state")).unwrap());
            let pool = helper_pool();
            let run = |dir: &Path| {
                import::start(
                    Arc::clone(&db),
                    Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap()),
                    Arc::new(HelperMedia::new(&pool)),
                    Request::new(dir, import::folder_id(dir), Mode::Copy),
                    None,
                )
                .unwrap()
                .wait()
            };
            let r = run(&first);
            let Some(Outcome::Imported { item }) = r.outcome("photo.jpg") else {
                panic!("{r:#?}");
            };
            let r = run(&src);
            for name in ["1_recompressed.jpg", "2_resized.jpg", "3_metadata.jpg"] {
                let want = Outcome::NearDuplicate { item: *item };
                assert_eq!(r.outcome(name), Some(&want), "{name}: {r:#?}");
            }
            for name in ["4_other.jpg", "5_undated.jpg", "6_other_undated.jpg"] {
                assert!(
                    matches!(r.outcome(name), Some(Outcome::Imported { .. })),
                    "{name}: {r:#?}"
                );
            }
            assert_eq!(r.possible, [(PathBuf::from("5_undated.jpg"), *item)]);
            drop(db);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// Sends the signal `name` to each of `pids`, and waits until each one ended. It does not reap them.
        fn end_by(name: &str, pids: &[u32]) {
            let status = std::process::Command::new("kill")
                .args(["-s", name])
                .args(pids.iter().map(u32::to_string))
                .status()
                .unwrap();
            assert!(status.success());
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            for pid in pids {
                let stat = || std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
                while !stat().contains(") Z ") {
                    assert!(std::time::Instant::now() < end, "{name} did not end {pid}");
                    std::thread::yield_now();
                }
            }
        }

        /// A signal ends each idle helper of the pool: the next probe gets a new helper and no error. Control: a SIGKILL
        /// of each helper is a crash.
        #[test]
        fn a_probe_after_a_signal_to_each_idle_helper() {
            let d = root("idle");
            let path = d.join("a.jpg");
            std::fs::write(
                &path,
                jpeg_of(
                    &scene(64, 48, 0),
                    90,
                    &exif("2024:05:01 12:00:00", "F", None),
                ),
            )
            .unwrap();
            let file = File::open(&path).unwrap();
            let pool = helper_pool();
            let media = HelperMedia::new(&pool);
            for signal in ["HUP", "INT", "TERM", "KILL"] {
                // Each of the two threads has one job at the same time, so each slot gets a helper.
                let both = Arc::new(std::sync::Barrier::new(2));
                let (tx, rx) = mpsc::channel();
                for _ in 0..2 {
                    let (both, tx, file) = (both.clone(), tx.clone(), reopen(&file).unwrap());
                    pool.submit_with(Class::Import, move |s: &mut Slot| {
                        both.wait();
                        let warm = probe(&mut s.0, &file).is_ok();
                        let _ = tx.send((warm, s.0.pid()));
                    });
                }
                let pids: Vec<u32> = (0..2)
                    .map(|_| match rx.recv().unwrap() {
                        (true, Some(pid)) => pid,
                        e => panic!("control: {e:?}"),
                    })
                    .collect();
                end_by(signal, &pids);
                let got = media.probe(&file);
                if signal == "KILL" {
                    assert!(matches!(got, Err(ProbeError::Damaged(_))), "{got:?}");
                } else {
                    assert!(got.is_ok(), "{signal}: {got:?}");
                }
            }
            drop(media);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// LIB-047: a signal that also goes to the app ends the helper while it looks for the video part. The probe is
        /// not done, with a reason in plain words. Control: after a SIGKILL, the part is damaged.
        #[test]
        fn a_part_that_is_not_done_is_no_verdict() {
            let d = root("motion-signal");
            let path = d.join("a.jpg");
            let mut photo = jpeg_of(
                &scene(64, 48, 0),
                90,
                &exif("2024:05:01 12:00:00", "F", None),
            );
            photo.push(b'!');
            std::fs::write(&path, photo).unwrap();
            let file = File::open(&path).unwrap();
            for signal in ["TERM", "KILL"] {
                let (tx, rx) = mpsc::channel();
                let log = Box::new(move || {
                    let tx = tx.clone();
                    Box::new(move |line: &[u8]| {
                        let _ = tx.send(line.to_vec());
                    }) as _
                });
                let mut h = helper(&["--it-motion", "hang"], log);
                h.probe(file.as_fd()).unwrap().unwrap();
                let pid = h.pid().unwrap();
                let got = std::thread::scope(|s| {
                    s.spawn(move || {
                        while rx.recv_timeout(DEADLINE).unwrap() != b"stderr: hang" {}
                        let pid = pid.to_string();
                        let kill = std::process::Command::new("kill")
                            .args(["-s", signal, &pid])
                            .status();
                        assert!(kill.unwrap().success());
                    });
                    probe(&mut h, &file)
                });
                match signal {
                    "TERM" => assert!(matches!(got, Err(ProbeError::NotDone(_))), "{got:?}"),
                    _ => assert!(
                        matches!(got.as_ref().unwrap().motion, Motion::Damaged(_)),
                        "{got:?}"
                    ),
                }
            }
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// LIB-047 and ARC-011 through the real sandboxed helper. The import of a motion photo writes its part. A
        /// photo whose part crashes the helper or gives a hostile range, and a photo with a cut video, are normal
        /// photos with a capture time, no failed mark and a report line. Each other file imports. Control: helpers
        /// with no test action give each photo its part, also the one that crashed them.
        #[test]
        fn a_part_that_crashes_the_helper_gives_a_normal_photo() {
            let video = mp4(&[
                (b"ftyp", b"mp42\0\0\0\0isommp42"),
                (b"mdat", &[0x5a; 300]),
                (b"moov", &[0x11; 64]),
            ]);
            // `end` is the last byte of the file. The test action of the helper runs for a file that ends with `!`.
            let photo = |minute: u32, seed: u32, end: &[u8]| {
                let mut trailer = samsung_trailer(&[(0x0a01, b"Image_UTC_Data", b"1700000000000")]);
                trailer.extend(end);
                let back = (video.len() + trailer.len()).to_string();
                let items = [
                    ("image/jpeg", "Primary", "0", "0"),
                    ("video/mp4", "MotionPhoto", &back, "0"),
                ];
                let e = exif(&format!("2024:05:01 12:{minute:02}:00"), "Fixture", None);
                let still = jpeg_of(&scene(320, 240, seed), 90, &e);
                motion_jpeg(&still, &motion_xmp(&items, "1500000"), &video, &trailer)
            };
            let good = photo(1, 0, b"");
            let files = [
                ("a_bad.jpg", photo(0, 0, b"!")),
                ("b_good.jpg", good.clone()),
                ("c_cut.jpg", {
                    let b = photo(2, 1, b"");
                    b[..b.len() - 300].to_vec()
                }),
                (
                    "d_normal.jpg",
                    jpeg_of(
                        &scene(320, 240, 1),
                        90,
                        &exif("2024:05:01 12:03:00", "Fixture", None),
                    ),
                ),
            ];
            for (action, bad) in [
                (&[][..], false),
                (&["--it-motion", "abort"][..], true),
                (&["--it-motion", "1:9000000"][..], true),
            ] {
                let d = root("motion");
                let src = d.join("src");
                for (name, b) in &files {
                    std::fs::write(src.join(name), b).unwrap();
                }
                let db = Arc::new(Db::open_at(&d.join("lib"), &d.join("state")).unwrap());
                let r = import::start(
                    Arc::clone(&db),
                    Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap()),
                    Arc::new(HelperMedia::new(&helper_pool_with(action))),
                    Request::new(&src, import::folder_id(&src), Mode::Copy),
                    None,
                )
                .unwrap()
                .wait();
                assert_eq!(r.counts().imported, 4, "{action:?} {r:#?}");
                let mut named: Vec<_> = r.parts.iter().map(|p| p.0.to_str().unwrap()).collect();
                named.sort();
                let want = if bad {
                    vec!["a_bad.jpg", "c_cut.jpg"]
                } else {
                    vec!["c_cut.jpg"]
                };
                assert_eq!(named, want, "{action:?} {r:#?}");
                let reader = db.reader().unwrap();
                let rows: Vec<(String, [Option<i64>; 3])> = reader
                    .prepare(
                        "SELECT f.name, f.motion_offset, f.motion_len, f.motion_still_us FROM file f \
                         JOIN version v ON v.file_id = f.id JOIN item i ON i.id = v.item_id \
                         WHERE f.state = 'ok' AND i.date_known = 1 AND i.width = 320 ORDER BY f.name",
                    )
                    .unwrap()
                    .query_map([], |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?])))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let part = |b: &[u8]| {
                    let at = b.windows(8).position(|w| &w[4..] == b"ftyp").unwrap();
                    [Some(at as i64), Some(video.len() as i64), Some(1_500_000)]
                };
                for ((name, b), row) in files.iter().zip(&rows) {
                    let want = match *name {
                        "a_bad.jpg" if !bad => part(b),
                        "b_good.jpg" => part(b),
                        _ => [None; 3],
                    };
                    assert_eq!(row.0, *name);
                    assert_eq!(row.1, want, "{action:?} {name}");
                }
                assert_eq!(rows.len(), 4);
                drop(reader);
                drop(db);
                std::fs::remove_dir_all(&d).unwrap();
            }
        }

        /// Two pool helpers that hang at the video part of a file with the mark `!`, and a receiver that gets a message
        /// for each hang. True in the flag is the close of the library.
        fn hanging_pool() -> (Arc<Pool<Slot>>, mpsc::Receiver<()>, Arc<AtomicBool>) {
            let (tx, rx) = mpsc::channel();
            let stop = Arc::<AtomicBool>::default();
            let slots = (0..2)
                .map(|_| {
                    let tx = tx.clone();
                    let log = Box::new(move || {
                        let tx = tx.clone();
                        Box::new(move |l: &[u8]| {
                            if l.ends_with(b"hang") {
                                let _ = tx.send(());
                            }
                        }) as _
                    });
                    let mut h = helper(&["--it-motion", "hang"], log);
                    h.stop = Arc::clone(&stop);
                    Slot(h)
                })
                .collect();
            (Arc::new(Pool::with_helpers(slots).unwrap()), rx, stop)
        }

        fn count(db: &Db, sql: &str) -> i64 {
            let r = db.reader().unwrap();
            r.query_row(sql, [], |r| r.get(0)).unwrap()
        }

        /// IMP-013: a cancel ends the probe that hangs in its helper, long before its deadline. The photo stays at the
        /// source, is not done in the report, and has no row and no temp file. The helpers then work for the next job,
        /// and a later import gets the photo. A probe that waits behind another job of the pool ends too.
        #[test]
        fn a_cancel_ends_the_probe_that_runs() {
            let d = root("cancel-probe");
            let src = d.join("src");
            let mut bytes = jpeg_of(
                &scene(64, 48, 0),
                90,
                &exif("2024:05:01 12:00:00", "F", None),
            );
            // The helper hangs at a file that ends with this mark.
            bytes.push(b'!');
            std::fs::write(src.join("a.jpg"), &bytes).unwrap();
            let db = Arc::new(Db::open_at(&d.join("lib"), &d.join("state")).unwrap());
            let start = |pool: &Arc<Pool<Slot>>| {
                import::start(
                    Arc::clone(&db),
                    Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap()),
                    Arc::new(HelperMedia::new(pool)),
                    Request::new(&src, import::folder_id(&src), Mode::Move),
                    None,
                )
                .unwrap()
            };
            let (pool, hangs, _) = hanging_pool();
            let run = start(&pool);
            hangs.recv().unwrap();
            let t = std::time::Instant::now();
            run.cancel();
            let r = run.wait();
            assert!(t.elapsed() < DEADLINE / 2, "{:?}", t.elapsed());
            assert_eq!(r.not_done, [PathBuf::from("a.jpg")], "{r:?}");
            assert!(r.cancelled && r.entries.is_empty(), "{r:?}");
            assert!(src.join("a.jpg").is_file());
            assert_eq!(count(&db, "SELECT count(*) FROM file"), 0);
            assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 0);
            let temps = std::fs::read_dir(d.join("lib/.vernicia/tmp")).unwrap();
            assert_eq!(temps.count(), 0);

            // Both helpers work again: the two jobs are in the pool at the same time.
            let both = Arc::new(std::sync::Barrier::new(2));
            let (tx, rx) = mpsc::channel();
            for _ in 0..2 {
                let (both, tx) = (Arc::clone(&both), tx.clone());
                pool.submit_with(Class::Import, move |s: &mut Slot| {
                    both.wait();
                    let ping = s.0.request(vernicia_proto::Op::Ping, &[], vec![], DEADLINE);
                    let _ = tx.send((ping.is_ok(), s.0.crashes()));
                });
            }
            assert_eq!([rx.recv().unwrap(), rx.recv().unwrap()], [(true, 0); 2]);

            let (busy, ready) = (mpsc::channel::<()>(), mpsc::channel());
            let hold = Arc::new(std::sync::Mutex::new(busy.1));
            for _ in 0..2 {
                let (hold, ready) = (Arc::clone(&hold), ready.0.clone());
                pool.submit_with(Class::VisibleThumbnail, move |_: &mut Slot| {
                    ready.send(()).unwrap();
                    let _ = hold.lock().unwrap().recv();
                });
            }
            ready.1.recv().unwrap();
            ready.1.recv().unwrap();
            let media = HelperMedia::new(&pool);
            media.stop();
            let file = File::open(src.join("a.jpg")).unwrap();
            assert_eq!(media.probe(&file), Err(ProbeError::Stopped));
            drop(busy.0);

            let r = start(&helper_pool()).wait();
            assert!(!src.join("a.jpg").exists(), "{r:?}");
            assert_eq!(
                count(&db, "SELECT count(*) FROM file WHERE state = 'ok'"),
                1
            );
            drop(db);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// IMP-011: the close of the library ends the probe of the recovery that hangs. The file waits with no row and
        /// no failed mark, and the next open finishes it.
        #[test]
        fn the_close_ends_the_probe_of_the_recovery() {
            let d = root("recover-stop");
            let lib = d.join("lib");
            let mut bytes = jpeg_of(&scene(64, 48, 1), 90, &Exif::default());
            bytes.push(b'!');
            std::fs::write(lib.join("a.jpg"), &bytes).unwrap();
            let sha: String = Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let db = Db::open_at(&lib, &d.join("state")).unwrap();
            let sql = format!(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0); \
                 INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) \
                 VALUES (7, x'2f78', CAST('a.jpg' AS BLOB), x'{sha}', 'renamed', {})",
                bytes.len()
            );
            db.writer()
                .call(move |c| c.execute_batch(&sql))
                .recv()
                .unwrap()
                .unwrap();
            let (pool, hangs, stop) = hanging_pool();
            let stopper = std::thread::spawn(move || {
                hangs.recv().unwrap();
                stop.store(true, Ordering::Relaxed);
                std::time::Instant::now()
            });
            recovery_at_open(&db, &pool).expect("a message");
            let t = stopper.join().unwrap().elapsed();
            assert!(t < DEADLINE / 2, "{t:?}");
            assert_eq!(count(&db, "SELECT count(*) FROM file"), 0);
            assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 1);
            recovery_at_open(&db, &helper_pool()).expect("a message");
            assert_eq!(
                count(&db, "SELECT count(*) FROM file WHERE state = 'ok'"),
                1
            );
            drop(db);
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// IMP-011: the recovery at the open finishes a journal row at `renamed` with the probe of the real helper,
        /// and gives the message for the window. With helpers that cannot work, the file waits with no row and no
        /// failed mark. Control: a last open finds nothing to recover.
        #[test]
        fn the_open_recovers_an_import_with_the_pool_helpers() {
            let d = root("recover");
            let lib = d.join("lib");
            let bytes = jpeg_of(
                &scene(320, 240, 1),
                90,
                &exif("2024:05:01 12:00:00", "Fixture", None),
            );
            std::fs::create_dir_all(lib.join("2024/05/01")).unwrap();
            std::fs::write(lib.join("2024/05/01/left.jpg"), &bytes).unwrap();
            let sha: String = Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let db = Db::open_at(&lib, &d.join("state")).unwrap();
            let sql = format!(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0); \
                 INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) \
                 VALUES (7, x'2f78', CAST('2024/05/01/left.jpg' AS BLOB), x'{sha}', 'renamed', {})",
                bytes.len()
            );
            db.writer()
                .call(move |c| c.execute_batch(&sql))
                .recv()
                .unwrap()
                .unwrap();
            let m =
                recovery_at_open(&db, &helper_pool_with(&["--it-hello", "x"])).expect("a message");
            assert!(m.what.contains("could not check 1 file"), "{m:?}");
            assert!(
                m.what
                    .contains(": vernicia could not read the file now. The"),
                "{m:?}"
            );
            let files: i64 = db
                .reader()
                .unwrap()
                .query_row("SELECT count(*) FROM file", [], |r| r.get(0))
                .unwrap();
            assert_eq!(files, 0, "the file has a row with no probe");
            let pool = helper_pool();
            let m = recovery_at_open(&db, &pool).expect("a message");
            assert!(
                m.what
                    .starts_with("An import did not end. vernicia finished 1 file of it"),
                "{m:?}"
            );
            let items: i64 = db
                .reader()
                .unwrap()
                .query_row("SELECT count(*) FROM item WHERE width = 320", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(items, 1, "the probe of the helper gave the size");
            assert_eq!(recovery_at_open(&db, &pool), None);
            assert!(Path::new(&lib.join("2024/05/01/left.jpg")).is_file());
            drop(db);
            std::fs::remove_dir_all(&d).unwrap();
        }
    }
}
