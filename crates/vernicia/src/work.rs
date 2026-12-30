//! The widgets of the current work (UI-008): the button at the right end of the bar and its list. `vm::work` holds the works. A
//! timer reads them only while one runs, a few times in a second, so a step of a work never comes to the UI thread.

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::work::Count;
use vernicia_viewmodel::work::{self as vm, Kind, Line, Works};

use crate::{App, RESOURCES, object, shown_pane};

pub(crate) struct Widgets {
    /// For the signals of the rows.
    app: OnceCell<Weak<App>>,
    button: gtk::MenuButton,
    text: gtk::Label,
    /// The circle while the total is not known.
    spinner: adw::Spinner,
    /// The circle with the part that is done.
    ring: gtk::DrawingArea,
    part: Rc<Cell<f64>>,
    popover: gtk::Popover,
    /// The widget of the window that had the keys before the button and its list.
    before: glib::WeakRef<gtk::Widget>,
    list: gtk::Box,
    rows: RefCell<Vec<Row>>,
    pub(crate) works: RefCell<Works>,
    /// The timer runs, or its start waits in the main loop.
    awake: Arc<AtomicBool>,
    /// A thread of a work starts the timer with it. No group has it, so no other program reaches it.
    wake: gio::SimpleAction,
}

struct Row {
    id: u32,
    root: gtk::Box,
    name: gtk::Label,
    count: gtk::Label,
    detail: gtk::Label,
    cancel: gtk::Button,
    bar: gtk::ProgressBar,
}

impl Widgets {
    pub(crate) fn new(b: &gtk::Builder) -> Self {
        let lb = gtk::Builder::from_resource(&format!("{RESOURCES}/work.ui"));
        let w = Self {
            app: OnceCell::new(),
            button: object(b, "work"),
            text: object(b, "work_text"),
            spinner: object(b, "work_spinner"),
            ring: object(b, "work_ring"),
            // No part, so that the first one is new.
            part: Rc::new(Cell::new(-1.0)),
            popover: object(&lb, "popover"),
            before: glib::WeakRef::new(),
            list: object(&lb, "list"),
            rows: RefCell::default(),
            works: RefCell::default(),
            awake: Arc::default(),
            wake: gio::SimpleAction::new("wake", None),
        };
        w.button.set_popover(Some(&w.popover));
        let part = Rc::clone(&w.part);
        w.ring.set_draw_func(move |area, c, width, height| {
            use std::f64::consts::{FRAC_PI_2, TAU};
            let color = area.color();
            let (x, y) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
            let line = x.min(y) / 3.0;
            c.set_line_width(line);
            for (alpha, end) in [(0.25, 1.0), (1.0, part.get())] {
                c.set_source_color(&color.with_alpha(color.alpha() * alpha));
                c.new_path();
                c.arc(
                    x,
                    y,
                    x.min(y) - line / 2.0,
                    -FRAC_PI_2,
                    end * TAU - FRAC_PI_2,
                );
                let _ = c.stroke();
            }
        });
        w
    }

    /// `f` is the button or a widget of its list.
    fn has(&self, f: &gtk::Widget) -> bool {
        f == &self.button || f.is_ancestor(&self.button)
    }
}

/// Connects the signals of the widgets.
pub(crate) fn bind(app: &Rc<App>) {
    let _ = app.work.app.set(Rc::downgrade(app));
    let a = Rc::downgrade(app);
    app.work.wake.connect_activate(move |_, _| {
        if let Some(app) = a.upgrade() {
            run(&app);
        }
    });
    let a = Rc::downgrade(app);
    app.work.popover.connect_visible_notify(move |_| {
        if let Some(app) = a.upgrade() {
            show(&app);
        }
    });
    let a = Rc::downgrade(app);
    app.ui.window.connect_focus_widget_notify(move |_| {
        if let Some(app) = a.upgrade()
            && let Some(w) = focus(&app).filter(|w| !app.work.has(w))
        {
            app.work.before.set(Some(&w));
        }
    });
}

fn focus(app: &App) -> Option<gtk::Widget> {
    gtk::prelude::GtkWindowExt::focus(&app.ui.window)
}

/// Shows the works of these counts from now on.
pub(crate) fn watch(app: &App, counts: Vec<(&'static str, Kind, Arc<Count>)>) {
    for (name, kind, count) in counts {
        app.work.works.borrow_mut().watch(name, kind, &count);
        let awake = Arc::clone(&app.work.awake);
        let wake: glib::SendWeakRef<_> = app.work.wake.downgrade().into();
        let start = move || {
            if !awake.swap(true, Ordering::SeqCst) {
                let wake = wake.clone();
                glib::MainContext::default().invoke(move || {
                    if let Some(w) = wake.upgrade() {
                        w.activate(None);
                    }
                });
            }
        };
        count.on_start(start.clone());
        // The work can run before this line.
        start();
    }
}

/// Adds a work that this thread ends with [`finish`]. A true flag means that the user cancelled.
pub(crate) fn start(app: &Rc<App>, name: &str, kind: Kind) -> (u32, Arc<AtomicBool>) {
    let work = (app.work.works.borrow_mut()).start(name, kind, Instant::now());
    if !app.work.awake.swap(true, Ordering::SeqCst) {
        run(app);
    }
    work
}

pub(crate) fn finish(app: &App, id: u32) {
    app.work.works.borrow_mut().finish(id);
    show(app);
}

/// The timer. It ends when no work runs. `awake` is true at the call.
fn run(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    glib::timeout_add_local(vm::TICK, move || {
        let Some(app) = a.upgrade().filter(|a| !a.has_left()) else {
            return glib::ControlFlow::Break;
        };
        let w = &app.work;
        let tick = || w.works.borrow_mut().tick(Instant::now());
        let mut runs = tick();
        if !runs {
            w.awake.store(false, Ordering::SeqCst);
            // A work that started before the line above saw a timer that runs.
            runs = tick() && !w.awake.swap(true, Ordering::SeqCst);
        }
        show(&app);
        match runs {
            true => glib::ControlFlow::Continue,
            false => glib::ControlFlow::Break,
        }
    });
}

/// Copies the works into the widgets. While the window shows, locks or unlocks locked pictures, it shows no work at all: a
/// number that stops then tells nothing (UI-008).
pub(crate) fn show(app: &App) {
    let (w, v) = (&app.work, &app.vault);
    let lines = match v.busy() || v.dialog_open() {
        true => Vec::new(),
        false => w.works.borrow().lines(Instant::now()),
    };
    let Some(first) = lines.first() else {
        let keys = focus(app).is_some_and(|f| w.has(&f));
        w.popover.popdown();
        w.button.set_visible(false);
        // Else no widget gets the next key.
        if keys && !(w.before.upgrade()).is_some_and(|b| b.is_mapped() && b.grab_focus()) {
            shown_pane(app).view.grab_focus();
        }
        return;
    };
    w.text.set_text(&vm::text(&lines));
    w.spinner.set_visible(first.fraction.is_none());
    w.ring.set_visible(first.fraction.is_some());
    if let Some(f) = first.fraction.filter(|f| *f != w.part.replace(*f)) {
        w.ring.queue_draw();
        // AT-SPI has a value only for the range widgets of GTK, so the percent is the description.
        let percent = format!("{} %", (f * 100.0).floor());
        let percent = gtk::accessible::Property::Description(&percent);
        w.ring.update_property(&[percent]);
    }
    w.button.set_visible(true);
    if w.popover.is_visible() {
        show_list(app, &lines);
    }
}

fn show_list(app: &App, lines: &[Line]) {
    let list = &app.work.list;
    let mut old = app.work.rows.take();
    let mut rows: Vec<Row> = Vec::new();
    for l in lines {
        let row = match old.iter().position(|r| r.id == l.id) {
            Some(at) => old.remove(at),
            None => Row::new(app, l),
        };
        row.show(l);
        let before = rows.last().map(|r| r.root.clone());
        if row.root.prev_sibling() != before.clone().map(|b| b.upcast()) {
            list.reorder_child_after(&row.root, before.as_ref());
        }
        rows.push(row);
    }
    old.iter().for_each(|r| list.remove(&r.root));
    app.work.rows.replace(rows);
}

impl Row {
    fn new(app: &App, l: &Line) -> Self {
        let rb = gtk::Builder::from_resource(&format!("{RESOURCES}/work-row.ui"));
        let row = Self {
            id: l.id,
            root: object(&rb, "row"),
            name: object(&rb, "name"),
            count: object(&rb, "count"),
            detail: object(&rb, "detail"),
            cancel: object(&rb, "cancel"),
            bar: object(&rb, "bar"),
        };
        let (a, id) = (app.work.app.get().cloned(), l.id);
        row.cancel.connect_clicked(move |_| {
            if let Some(app) = a.as_ref().and_then(Weak::upgrade) {
                app.work.works.borrow().cancel(id);
                show(&app);
            }
        });
        app.work.list.append(&row.root);
        row
    }

    fn show(&self, l: &Line) {
        // The next folder of an import can have another name.
        if self.name.text() != l.name {
            self.name.set_text(&l.name);
            let name = format!("Cancel: {}", l.name);
            self.cancel
                .update_property(&[gtk::accessible::Property::Label(&name)]);
        }
        self.count.set_text(&l.count);
        self.detail.set_text(&l.detail);
        self.detail.set_visible(!l.detail.is_empty());
        self.cancel.set_visible(l.cancel.is_some());
        self.cancel.set_sensitive(l.cancel == Some(true));
        match l.fraction {
            Some(f) => self.bar.set_fraction(f),
            None => self.bar.pulse(),
        }
    }
}
