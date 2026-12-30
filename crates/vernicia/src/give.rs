//! The pictures that go to another program on a command of the user (B11): a drag from the grid (VIEW-041) and *Cast to
//! Device* with the program `sjurygg` (VIEW-040).
//!
//! The drag offers only types of files and no value of GTK. The check of the files reads the disk, so it runs on a worker
//! thread when the other program asks for the data, and not at the start of the drag.
//!
//! The cast starts `sjurygg` with no shell. The program can show its own window with the list of devices, so it can run for a
//! long time. Its service reads each file only when the turn of the file comes, after the program ended, so each path must stay
//! good after that.

use std::cell::{Cell, OnceCell, RefCell};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use vernicia_core::log::{Level, log};
use vernicia_platform::cast::{self, Failure};
use vernicia_platform::copies;
use vernicia_viewmodel::ErrorMessage;
use vernicia_viewmodel::grid::{self as vgrid, GridModel, To};
use vernicia_viewmodel::work as vw;

use crate::{App, current, filter_waits, grid_pane, selected, set_actions, show, trash, work};

/// The state of the casts.
#[derive(Default)]
pub struct Casts {
    /// The program, after the last look for it.
    pub program: RefCell<Option<PathBuf>>,
    /// The files of a cast are in work.
    prepares: Cell<bool>,
}

/// Connects the drag from the grid of the library, of an import and of the locked view, and looks for the program of the cast. The page of
/// the trash gives no file. The plain copies of a locked view that crashed go.
pub fn bind(app: &Rc<App>) {
    look(app);
    gio::spawn_blocking(|| {
        let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
            return;
        };
        if let Err(e) = copies::clean(Path::new(&dir)) {
            let what = format!("the runtime folder can have an old copy: {:?}", e.kind());
            log(Level::Warn, "window", &what);
        }
    });
    for pane in [&app.ui.pane, &app.events.pane] {
        let a = Rc::downgrade(app);
        pane.area.set_drag(move || {
            let app = a.upgrade().filter(|a| !filter_waits(a))?;
            let model = current(&app)?;
            let ids = model.ids(&selected(&app));
            let count = ids.len() as u64;
            let files: Files = glib::Object::new();
            let _ = files.imp().from.set(Drag {
                app: a.clone(),
                model: model.downgrade(),
                ids,
                got: OnceCell::new(),
                waits: RefCell::default(),
            });
            Some((files.upcast(), count))
        });
    }
}

/// The files for another program, or the reason why there are none.
type Given = Result<Vec<PathBuf>, String>;

/// The pictures of one drag.
struct Drag {
    app: Weak<App>,
    /// A reference would keep the pictures of a closed library.
    model: glib::WeakRef<GridModel>,
    ids: Vec<i64>,
    /// The target can ask more than one time, also while the pointer is only over it. Each new answer would make new copies of
    /// locked pictures, so all requests get this one.
    got: OnceCell<Given>,
    /// The requests that wait for `got`.
    waits: RefCell<Vec<gio::GioFutureResult<()>>>,
}

impl Files {
    fn drag(&self) -> Option<&Drag> {
        self.imp().from.get()
    }

    /// The app and the pictures, while the window still shows them.
    fn now(&self) -> Result<(Rc<App>, GridModel), String> {
        let now = || {
            let d = self.drag()?;
            let (app, model) = (d.app.upgrade()?, d.model.upgrade()?);
            is_current(&app, &model).then_some((app, model))
        };
        now().ok_or("vernicia shows other pictures now".into())
    }

    /// The checked paths. An error also shows in the window.
    async fn paths(&self) -> Given {
        self.now()?;
        let from = self.drag().ok_or("no pictures")?;
        if from.got.get().is_none() {
            gio::GioFuture::new(self, |files, _, send| files.ask(send)).await;
        }
        // The locked view can close during the work.
        self.now()?;
        from.got.get().cloned().ok_or("no pictures")?
    }

    /// The first request starts the work. The work goes on when its target goes, because another one can wait.
    fn ask(&self, send: gio::GioFutureResult<()>) {
        let Some(from) = self.drag() else { return };
        from.waits.borrow_mut().push(send);
        if from.waits.borrow().len() > 1 {
            return;
        }
        let files = self.clone();
        glib::spawn_future_local(async move {
            let Some(from) = files.drag() else { return };
            let got = match files.now() {
                Ok((_, model)) => {
                    let got = given(&model, from.ids.clone(), To::Drag, Arc::default()).await;
                    if let (Err(e), Ok((app, _))) = (&got, files.now()) {
                        report(&app, e.clone());
                    }
                    got.map_err(|e| e.what)
                }
                Err(e) => Err(e),
            };
            let _ = from.got.set(got);
            for send in from.waits.take() {
                send.resolve(());
            }
        });
    }
}

/// The window still shows the pictures of `model`. A locked view that closed shows no message about its pictures.
fn is_current(app: &App, model: &GridModel) -> bool {
    current(app).as_ref() == Some(model)
}

/// [`GridModel::give`] as a future, with the limit of a cast. A drag from the library has no limit: it gives only paths.
async fn given(
    model: &GridModel,
    ids: Vec<i64>,
    to: To,
    stop: Arc<AtomicBool>,
) -> Result<Vec<PathBuf>, ErrorMessage> {
    if to == To::Cast && ids.len() > vgrid::CAST_MAX {
        return Err(vgrid::too_many_to_cast(ids.len()));
    }
    let paths = gio::GioFuture::new(model, move |m, _, send| {
        m.give(ids, to, stop, Box::new(move |r| send.resolve(r)));
    });
    paths.await.map_err(|e: String| vgrid::give_error(to, &e))
}

/// Looks for the program on a worker thread, because a folder of the search path can be slow. The window has the action of the
/// cast only while the program is there. Each menu with the command calls this when it opens.
pub fn look(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    glib::spawn_future_local(async move {
        let found = gio::spawn_blocking(|| cast::find(&std::env::var_os("PATH")?)).await;
        let Some(app) = a.upgrade() else { return };
        let found = found.ok().flatten();
        let is_there = found.is_some();
        app.cast.program.replace(found);
        let window = &app.ui.window;
        match (is_there, window.lookup_action(vgrid::CAST)) {
            (true, None) => {
                let action = gio::SimpleAction::new(vgrid::CAST, None);
                action.set_enabled(false);
                action.connect_activate(move |_, _| {
                    if let Some(app) = a.upgrade() {
                        glib::spawn_future_local(start(app));
                    }
                });
                window.add_action(&action);
            }
            (false, Some(_)) => window.remove_action(vgrid::CAST),
            _ => {}
        }
        set_actions(&app);
    });
}

/// Sets the state of the action. `shown`: the grid or the viewer of the library shows, with no dialog over it.
pub fn update_action(app: &App, shown: bool) {
    let action = app.ui.window.lookup_action(vgrid::CAST);
    let action = action.and_downcast::<gio::SimpleAction>();
    // The page of the trash gives no file.
    app.full
        .cast
        .set_visible(action.is_some() && !trash::is_shown(app));
    if let Some(a) = action {
        let model = current(app).filter(|_| !trash::is_shown(app));
        let any = |m: GridModel| {
            if m.viewer_open() {
                // The device gets the current file of an item.
                return m.viewer_flipped().is_none_or(|p| p.version.is_none());
            }
            let grid = grid_pane(app).view.model();
            grid.is_some_and(|s| !s.selection().is_empty())
        };
        // The next picture of a slideshow can come right before the click.
        let free = can_cast(app) && !app.cast.prepares.get() && !app.full.moves();
        a.set_enabled(shown && free && model.is_some_and(any));
    }
}

/// False while a lock moves pictures out of the library.
fn can_cast(app: &App) -> bool {
    app.vault.in_view() || !app.vault.busy()
}

/// VIEW-040: gives the shown picture, or the selected ones in the order of the grid, to the program.
pub async fn start(app: Rc<App>) {
    let (Some(model), Some(program)) = (current(&app), app.cast.program.borrow().clone()) else {
        return;
    };
    let pics = model.pics(&selected(&app));
    // The action is off for another version than the current one. The device would get the current file.
    if pics.iter().any(|p| p.version.is_some()) {
        return;
    }
    let ids = pics.iter().map(|p| p.item).collect();
    app.cast.prepares.set(true);
    set_actions(&app);
    // The locked view tells nothing about its work, also not after its close.
    let work = (!app.vault.in_view()).then(|| work::start(&app, vw::CAST, vw::Kind::Cancellable));
    let cancel = work.as_ref().map(|w| Arc::clone(&w.1)).unwrap_or_default();
    let paths = given(&model, ids, To::Cast, Arc::clone(&cancel)).await;
    if let Some((id, _)) = work {
        work::finish(&app, id);
    }
    app.cast.prepares.set(false);
    set_actions(&app);
    if !is_current(&app, &model) || cancel.load(Ordering::Relaxed) {
        return;
    }
    let paths = match paths {
        Ok(p) => p,
        Err(e) => return report(&app, e),
    };
    // A lock can have the pictures now, or the user or a slideshow chose other ones.
    let on = app.ui.window.lookup_action(vgrid::CAST);
    if !on.is_some_and(|a| a.is_enabled()) || model.pics(&selected(&app)) != pics {
        let why = "the selection or the window changed before the files were ready";
        return report(&app, vgrid::give_error(To::Cast, why));
    }
    // The program can run for as long as its window shows. A reference would keep the library open.
    let m = model.downgrade();
    drop(model);
    let a = Rc::downgrade(&app);
    drop(app);
    let end = gio::spawn_blocking(move || run(&program, &paths))
        .await
        .unwrap_or_else(|_| Err("the worker thread stopped".into()));
    if let (Err(e), Some(app), Some(m)) = (end, a.upgrade(), m.upgrade())
        && is_current(&app, &m)
    {
        report(&app, vgrid::cast_error(&e));
    }
}

fn report(app: &App, e: ErrorMessage) {
    if !app.has_left() {
        app.main.borrow_mut().push_error(e);
        show(app);
    }
}

/// Runs the program until it ends, on a worker thread.
fn run(program: &Path, paths: &[PathBuf]) -> Result<(), String> {
    let own: &[&str] = match crate::OWN_RENDERER.load(Ordering::Relaxed) {
        true => &["GSK_RENDERER"],
        false => &[],
    };
    cast::run(program, paths, own).map_err(|e| match e {
        Failure::Start(e) => {
            let e = vernicia_core::trash::no_code(&e.to_string());
            format!("the program sjurygg did not start: {e}")
        }
        Failure::Ended(text) => vgrid::cast_reason(&text),
    })
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Files {
        pub(super) from: OnceCell<Drag>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Files {
        const NAME: &'static str = "VerniciaFiles";
        type Type = super::Files;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for Files {}

    impl ContentProviderImpl for Files {
        /// Each type that GTK can write from a list of files, also the one of the portal for a program in a sandbox. Not plain
        /// text: it has a line end of a file name as it is, and a terminal can take it as a command. In the locked view, no other
        /// process can look into this one, and the portal then refuses each file. So its types are not there.
        fn formats(&self) -> gdk::ContentFormats {
            let all = gdk::ContentFormats::for_type(gdk::FileList::static_type());
            let all = all.union_serialize_mime_types().mime_types();
            let add = |b: gdk::ContentFormatsBuilder, m: &glib::GString| b.add_mime_type(m);
            let app = self.from.get().and_then(|d| d.app.upgrade());
            let locked = app.is_some_and(|a| a.vault.in_view());
            let bad = |m: &str| {
                m.starts_with("text/plain") || locked && m.starts_with("application/vnd.portal")
            };
            let files = all.iter().filter(|m| !bad(m));
            files.fold(gdk::ContentFormats::builder(), add).build()
        }

        fn write_mime_type_future(
            &self,
            mime: &str,
            stream: &gio::OutputStream,
            priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>>>> {
            let (files, mime, stream) = (self.obj().clone(), mime.to_owned(), stream.clone());
            Box::pin(async move {
                let failed = |e: &str| glib::Error::new(gio::IOErrorEnum::Failed, e);
                let paths = files.paths().await.map_err(|e| failed(&e))?;
                let list: Vec<_> = paths.iter().map(gio::File::for_path).collect();
                let list = gdk::FileList::from_array(&list).to_value();
                gdk::content_serialize_future(&stream, &mime, &list, priority).await
            })
        }
    }
}

glib::wrapper! {
    pub struct Files(ObjectSubclass<imp::Files>) @extends gdk::ContentProvider;
}
