//! The row below the main bar while *Library* is selected (VIEW-017): the filter *All* or *New* and the order of the grid. The
//! settings of the view (SET-007) take its place while they are open.
//!
//! The row is over the top of the grid. When the user scrolls down, it slides out, and it comes back with a scroll up. The
//! grid keeps its size and its pictures keep their places. [`crate::area::GridArea`] lets the user scroll the first pictures to
//! a place below the row. Each other child of the page starts below the row. While a photo is
//! open, the row does not show.
//!
//! The grid model has the filter, and the toggles follow it. The order is a setting.

use std::cell::{Cell, OnceCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::grid::Entry;
use vernicia_core::settings::{GRID_ORDERS, GridOrder};
use vernicia_viewmodel as vm;
use vernicia_viewmodel::grid::GridModel;

use crate::preferences::{keep_focus, place, save, view_is_open};
use crate::{App, current, glide, object, report_view};

/// A scroll of the user moves the row after this many pixels in one direction: a finger that trembles does not.
const TRAVEL: f64 = 12.0;

pub struct Row {
    root: gtk::CenterBox,
    /// It has the row over the pages.
    over: gtk::Overlay,
    /// The choices *All* and *New*.
    filter: adw::ToggleGroup,
    order: adw::ToggleGroup,
    /// The button *Clear Filter*. It shows with an active filter.
    clear: gtk::Button,
    /// The page of the library has the row now.
    own: Cell<bool>,
    /// The height of the row.
    height: Cell<i32>,
    /// The row shows over the grid, or it comes.
    shown: Cell<bool>,
    /// The part of the row that is in the window: 0 is a hidden row, and 1 is the full row.
    part: Cell<f64>,
    slide: OnceCell<adw::TimedAnimation>,
    /// The scroll position of the grid, and the way of the user in one direction.
    last: Cell<f64>,
    travel: Cell<f64>,
}

impl Row {
    /// `b` is the builder of `window.blp`.
    pub fn new(b: &gtk::Builder) -> Self {
        let (root, over): (gtk::CenterBox, gtk::Overlay) =
            (object(b, "library_row"), object(b, "window_overlay"));
        root.set_visible(false);
        over.add_overlay(&root);
        Self {
            root,
            over,
            filter: object(b, "library_filter"),
            order: object(b, "library_order"),
            clear: object(b, "library_clear"),
            own: Cell::default(),
            height: Cell::default(),
            shown: Cell::new(true),
            part: Cell::new(1.0),
            slide: OnceCell::new(),
            last: Cell::default(),
            travel: Cell::default(),
        }
    }
}

/// The filter is on. It stays on while the locked view shows.
pub fn has_filter(app: &App) -> bool {
    app.ui.row.filter.active() == 1
}

/// The model of the library that shows. The locked view has no filter and its own order.
fn model(app: &App) -> Option<GridModel> {
    app.open.borrow().clone().filter(|_| !app.vault.in_view())
}

pub fn bind(app: &Rc<App>) {
    let row = &app.ui.row;
    let order = app.settings.borrow().grid_order;
    row.order
        .set_active(place(GRID_ORDERS.map(|o| o.1), &order));
    let a = Rc::downgrade(app);
    row.order.connect_active_notify(move |group| {
        let new = GRID_ORDERS.get(group.active() as usize);
        if let (Some(app), Some(&(_, new))) = (a.upgrade(), new) {
            app.settings.borrow_mut().grid_order = new;
            show_name(&app);
            reveal(&app);
            if let Some(m) = model(&app) {
                m.set_oldest_first(new == GridOrder::Oldest);
            }
            save(&app);
        }
    });
    let a = Rc::downgrade(app);
    row.filter.connect_active_notify(move |_| {
        if let Some(app) = a.upgrade() {
            reveal(&app);
            if let Some(m) = model(&app) {
                m.set_new_only(has_filter(&app));
            }
            crate::show(&app);
        }
    });
    for group in [&row.filter, &row.order] {
        keep_focus(group);
    }
    let a = Rc::downgrade(app);
    let clear = gio::ActionEntry::builder(vm::CLEAR_FILTER)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            let Some(app) = a.upgrade() else { return };
            let row = &app.ui.row;
            let focus = gtk::prelude::RootExt::focus(&app.ui.window);
            let in_row = row.clear.has_focus();
            let in_page = focus.is_some_and(|f| f.is_ancestor(&app.ui.library));
            row.filter.set_active(0);
            // The button went.
            if in_row {
                row.filter.child_focus(gtk::DirectionType::TabForward);
            } else if in_page {
                app.ui.pane.view.grab_focus();
            }
        })
        .build();
    app.ui.window.add_action_entries([clear]);
}

/// The accessible name of the grid tells its order.
fn show_name(app: &App) {
    let order = match app.vault.in_view() {
        true => GridOrder::Newest,
        false => app.settings.borrow().grid_order,
    };
    let name = match order {
        GridOrder::Newest => "Photos and videos by date, newest first",
        GridOrder::Oldest => "Photos and videos by date, oldest first",
    };
    let name = gtk::accessible::Property::Label(name);
    app.ui.pane.view.update_property(&[name]);
}

/// Gives the order and the filter to a new model of the library, before it shows. `unseen`: the items for the filter. Without
/// them, the filter goes off.
pub fn prepare(app: &Rc<App>, model: &GridModel, unseen: Option<Vec<Entry>>) {
    let oldest = app.settings.borrow().grid_order == GridOrder::Oldest;
    model.set_oldest_first(oldest);
    if let Some(unseen) = unseen {
        model.show_new_only(unseen);
    }
    let a = Rc::downgrade(app);
    let follow = move |m: &GridModel| {
        if let Some(app) = a.upgrade() {
            app.ui.row.filter.set_active(m.new_only().into());
            crate::show(&app);
        }
    };
    model.connect_new_only_notify(follow);
    app.ui.row.filter.set_active(model.new_only().into());
}

/// Connects the place of the row and the scroll of the grid.
/// `run` is the glide of the grid.
pub fn bind_scroll(app: &Rc<App>, run: &glide::Running) {
    let (row, pane) = (&app.ui.row, &app.ui.pane);
    pane.area.set_own();
    glide::pass(&row.root, &pane.scroll, run);
    let a = Rc::downgrade(app);
    row.over.connect_get_child_position(move |over, w| {
        let app = a.upgrade()?;
        let row = &app.ui.row;
        if w != row.root.upcast_ref::<gtk::Widget>() {
            return None;
        }
        // The choices can need two lines in a narrow window. A layout runs now, and it loses a new size.
        if natural(row) != row.height.get() {
            let a = a.clone();
            glib::idle_add_local_once(move || {
                if let Some(app) = a.upgrade() {
                    put(&app);
                }
            });
        }
        let height = row.height.get();
        let y = match over_grid(&app) {
            true => ((row.part.get() - 1.0) * f64::from(height)).round() as i32,
            false => 0,
        };
        Some(gdk::Rectangle::new(0, y, over.width(), height))
    });
    let a = Rc::downgrade(app);
    let adj = pane.scroll.vadjustment();
    adj.connect_value_changed(move |adj| {
        if let Some(app) = a.upgrade() {
            scrolled(&app, adj);
        }
    });
    let a = Rc::downgrade(app);
    app.ui.window.connect_focus_widget_notify(move |_| {
        if let Some(app) = a.upgrade().filter(|a| has_focus(a) && over_grid(a)) {
            reveal(&app);
        }
    });
}

/// The row has the keyboard focus.
pub fn has_focus(app: &App) -> bool {
    let focus = gtk::prelude::RootExt::focus(&app.ui.window);
    focus.is_some_and(|f| f.is_ancestor(&app.ui.row.root))
}

/// The page shows the grid, and not the viewer or a page with a text.
fn over_grid(app: &App) -> bool {
    let child = app.ui.library.visible_child_name();
    child.is_some_and(|c| c == "grid")
}

fn natural(row: &Row) -> i32 {
    let width = match row.over.width() {
        0 => -1,
        w => w,
    };
    row.root.measure(gtk::Orientation::Vertical, width).1
}

/// The grid is at a new position. The program scrolls too, for example after a delete: then the row stays as it is.
fn scrolled(app: &Rc<App>, adj: &gtk::Adjustment) {
    let row = &app.ui.row;
    let way = adj.value() - row.last.replace(adj.value());
    if !row.own.get() || !over_grid(app) {
        return;
    }
    // Above this position, the first pictures are below the row, and their page is empty behind it.
    let on = if adj.value() < 0.0 {
        true
    } else if app.ui.pane.area.places() {
        row.travel.set(0.0);
        return;
    } else {
        let before = row.travel.get();
        let travel = if before * way < 0.0 {
            way
        } else {
            before + way
        };
        row.travel.set(travel);
        if travel.abs() < TRAVEL {
            return;
        }
        travel < 0.0
    };
    if on == row.shown.get() || (!on && has_focus(app)) {
        return;
    }
    aim(app, on);
    // A key scrolls in a layout, which loses a new place of the row.
    let a = Rc::downgrade(app);
    glib::idle_add_local_once(move || {
        if let Some(app) = a.upgrade() {
            slide(&app);
        }
    });
}

/// The row will show or hide over the grid. The next layout of the grid already knows it.
fn aim(app: &App, on: bool) {
    app.ui.row.shown.set(on);
    app.ui.row.travel.set(0.0);
    app.ui.pane.area.set_row_shows(on);
}

/// Moves the row to its place, in the time of the transitions.
fn slide(app: &App) {
    let row = &app.ui.row;
    let to = f64::from(u8::from(row.shown.get()));
    let slide = row.slide.get_or_init(|| {
        let a = app.full.app();
        let target = adw::CallbackAnimationTarget::new(move |part| {
            if let Some(app) = a.upgrade() {
                move_to(&app, part);
            }
        });
        adw::TimedAnimation::new(&row.root, 0.0, 1.0, 0, target)
    });
    let runs = slide.state() == adw::AnimationState::Playing;
    if (runs && slide.value_to() == to) || (!runs && row.part.get() == to) {
        return;
    }
    slide.pause();
    let ms = app.settings.borrow().transition_ms;
    if ms == 0 {
        move_to(app, to);
        return;
    }
    slide.set_value_from(row.part.get());
    slide.set_value_to(to);
    slide.set_duration(ms);
    slide.play();
}

/// Shows the row over the grid.
fn reveal(app: &App) {
    aim(app, true);
    slide(app);
}

/// Shows the row over the grid with no motion.
fn reveal_now(app: &App) {
    let row = &app.ui.row;
    aim(app, true);
    if let Some(s) = row.slide.get() {
        s.pause();
    }
    if row.part.get() < 1.0 {
        move_to(app, 1.0);
    }
}

/// Puts the part `part` of the row into the window. The grid gets no layout: only the ruler and the lines draw again.
fn move_to(app: &App, part: f64) {
    let row = &app.ui.row;
    row.part.set(part);
    row.over.queue_allocate();
    cover(app);
    report_view(app);
}

fn cover(app: &App) {
    let row = &app.ui.row;
    let height = f64::from(row.height.get()) * f64::from(u8::from(row.own.get()));
    app.ui
        .pane
        .area
        .set_cover((row.part.get() * height).round());
}

/// Gives the row its place over the page of the library, and the page its place below the row.
pub fn put(app: &App) {
    let row = &app.ui.row;
    let own = row.own.get();
    // An open photo has the full page. The grid keeps its place for the row.
    let photo = current(app).is_some_and(|m| m.viewer_open());
    row.root.set_visible(own && !photo && !app.full.is_on());
    // A hidden widget has no size, for example on the full screen.
    if row.root.get_visible() {
        row.height.set(natural(row));
    }
    let height = if own { row.height.get() } else { 0 };
    let below = row.root.is_visible() && !over_grid(app);
    app.ui
        .library
        .set_margin_top(if below { height } else { 0 });
    // Else the scrollbar at the top would be behind the row.
    app.ui.pane.scroll.vscrollbar().set_margin_top(height);
    app.ui.pane.area.set_inset(height.into());
    cover(app);
    row.over.queue_allocate();
}

/// Shows the row of the selected item of the main bar. `library`: the window shows the page *Library*.
pub fn show(app: &App, library: bool) {
    let row = &app.ui.row;
    let settings = view_is_open(app);
    let open = matches!(app.library.borrow().page(), vm::library::Page::Open(_));
    let own = library && open && !settings && !app.vault.in_view() && !app.vault.closing();
    row.clear.set_visible(has_filter(app));
    // With no transition, a closed revealer still takes its room.
    app.ui.view_revealer.set_visible(settings);
    app.ui.view_revealer.set_reveal_child(settings);
    let before = row.own.replace(own);
    let child = app.ui.library.visible_child_name();
    let text = child.is_some_and(|c| c != "grid" && c != "viewer");
    if own && !before || text {
        reveal_now(app);
    }
    // The grid stays as it is behind another page.
    if library {
        put(app);
    } else {
        row.root.set_visible(false);
    }
    show_name(app);
}

/// The lower edge of the row in the page in the last layout, 0 for a hidden row, and the height of the row.
#[cfg(all(test, feature = "uitest"))]
pub fn edge(app: &App) -> (f64, f64) {
    let row = &app.ui.row;
    let bounds = row.root.compute_bounds(&row.over);
    // The padding has parts of a pixel, and the place has not.
    let y = bounds.map_or(f32::NAN, |b| (b.y() + b.height()).floor());
    (y.into(), row.height.get().into())
}
