//! The row of small pictures over the lower edge of the viewer (VIEW-032): the pictures of the series or the versions of the
//! shown photo. It has a fixed count of cells, and only the pictures around the shown one are in them. Thus a series of 1000
//! pictures costs as much as one of 15. The wheel, a click, a tap and the keys Up and Down go through all pictures.
//!
//! On the full screen it is one of the controls that hide (`fullscreen`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::{gdk, gio, glib, graphene, prelude::*};
use gtk4 as gtk;
use vernicia_core::item::Pic;
use vernicia_viewmodel::grid::{self as vgrid, GridModel, Marks, OPEN_LOCATION};
use vernicia_viewmodel::viewer::Action;

use crate::context::{menu_on, on_menu};
use crate::thumb::Thumb;
use crate::{App, act_in_viewer, events, open_location, trash, viewing};

/// The most pictures in the row.
const CELLS: usize = 15;
/// The command for another main picture of the series.
pub const SET_COVER: &str = "Set as Main Picture";
/// On the full screen, a row with less room than this goes above the slider of the zoom.
const FEW: i32 = 5;

pub struct Strip {
    pub root: gtk::Box,
    place: gtk::Label,
    cells: Vec<gtk::ToggleButton>,
    /// The accessible name of the row.
    title: RefCell<String>,
    /// The picture and the accessible name of each cell in use.
    shown: RefCell<Vec<(Pic, String)>>,
    /// The picture of the open menu.
    menu: Cell<Option<Pic>>,
}

impl Strip {
    pub fn new() -> Self {
        let root = gtk::Box::builder()
            .accessible_role(gtk::AccessibleRole::Group)
            .css_classes(["viewer-strip"])
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .visible(false)
            .build();
        let place = gtk::Label::new(None);
        place.add_css_class("numeric");
        root.append(&place);
        let cell = |_| {
            let marked = gtk::Overlay::builder().child(&Thumb::small()).build();
            // The mark of the main picture. Its button has the text.
            let mark = gtk::Image::builder()
                .icon_name("starred-symbolic")
                .css_classes(["main-mark"])
                .accessible_role(gtk::AccessibleRole::Presentation)
                .halign(gtk::Align::End)
                .valign(gtk::Align::Start)
                .can_target(false)
                .visible(false)
                .build();
            marked.add_overlay(&mark);
            let cell = gtk::ToggleButton::builder()
                .child(&marked)
                .focus_on_click(false)
                .css_classes(["flat"])
                .build();
            root.append(&cell);
            cell
        };
        let cells = (0..CELLS).map(cell).collect();
        Self {
            root,
            place,
            cells,
            title: RefCell::default(),
            shown: RefCell::default(),
            menu: Cell::default(),
        }
    }

    /// The cell with the keyboard focus. The menu of the row has its own focus.
    fn has_focus(&self) -> bool {
        self.cells.iter().any(|c| c.has_focus())
    }

    /// Takes each picture and text of the pictures away: the ones of a locked picture must not stay in a hidden widget.
    fn clear(&self) {
        self.shown.take();
        self.title.take();
        self.menu.take();
        self.root.reset_property(gtk::AccessibleProperty::Label);
        self.cells.iter().for_each(empty);
    }

    fn pic(&self, cell: usize) -> Option<Pic> {
        self.shown.borrow().get(cell).map(|c| c.0)
    }
}

pub fn bind(app: &Rc<App>) {
    let strip = &app.full.strip;
    app.ui.viewer_overlay.add_overlay(&strip.root);
    for (i, cell) in strip.cells.iter().enumerate() {
        let a = Rc::downgrade(app);
        cell.connect_clicked(move |_| {
            if let Some(app) = a.upgrade() {
                go(&app, app.full.strip.pic(i));
                // GTK changed the state of the button.
                show(&app);
            }
        });
    }
    let flags =
        gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::DISCRETE;
    let wheel = gtk::EventControllerScroll::new(flags);
    let a = Rc::downgrade(app);
    wheel.connect_scroll(move |_, dx, dy| {
        if let Some(app) = a.upgrade() {
            step(&app, (dx + dy) as isize);
        }
        glib::Propagation::Stop
    });
    strip.root.add_controller(wheel);
    let a = Rc::downgrade(app);
    app.ui.viewer_cover.connect_clicked(move |_| {
        if let Some(app) = a.upgrade() {
            set_cover(&app, None);
        }
    });
    let a = Rc::downgrade(app);
    app.ui.viewer_others.connect_clicked(move |_| {
        if let Some(app) = a.upgrade() {
            trash_others(&app);
        }
    });
    bind_menu(app);
}

/// Shows the pictures of `model` when they come.
pub fn bind_model(app: &Rc<App>, model: &GridModel) {
    let a = Rc::downgrade(app);
    model.connect_part_results_notify(move |m| {
        if let Some(app) = a.upgrade().filter(|a| viewing(a).as_ref() == Some(m)) {
            show(&app);
        }
    });
}

/// The menu on a small picture: *Open*, and *Open File Location* of its file.
fn bind_menu(app: &Rc<App>) {
    let strip = &app.full.strip;
    let popover = menu_on(strip.root.upcast_ref(), gio::Menu::new().upcast_ref());
    let a = Rc::downgrade(app);
    popover.connect_closed(move |menu| {
        let Some(app) = a.upgrade() else { return };
        let focus = gtk::prelude::RootExt::focus(&app.ui.window);
        if focus.is_none_or(|f| f.is_ancestor(menu)) && app.ui.viewer_picture.is_mapped() {
            app.ui.viewer_picture.grab_focus();
        }
    });
    let actions = gio::SimpleActionGroup::new();
    let a = Rc::downgrade(app);
    let open = gio::ActionEntry::builder("open")
        .activate(move |_: &gio::SimpleActionGroup, _, _| {
            if let Some(app) = a.upgrade() {
                go(&app, app.full.strip.menu.get());
            }
        })
        .build();
    let a = Rc::downgrade(app);
    let location = gio::ActionEntry::builder("location")
        .activate(move |_: &gio::SimpleActionGroup, _, _| {
            if let Some(app) = a.upgrade()
                && let Some(pic) = app.full.strip.menu.get()
            {
                open_location(&app, Some(pic));
            }
        })
        .build();
    let a = Rc::downgrade(app);
    let cover = gio::ActionEntry::builder("set-cover")
        .activate(move |_: &gio::SimpleActionGroup, _, _| {
            if let Some(app) = a.upgrade() {
                set_cover(&app, app.full.strip.menu.get());
            }
        })
        .build();
    actions.add_action_entries([open, location, cover]);
    strip.root.insert_action_group("strip", Some(&actions));

    let a = Rc::downgrade(app);
    let open = move |cell: usize| {
        let Some(app) = a.upgrade() else { return false };
        let strip = &app.full.strip;
        let Some(pic) = strip.pic(cell) else {
            return false;
        };
        let Some(at) = strip.cells[cell].compute_bounds(&strip.root) else {
            return false;
        };
        strip.menu.set(Some(pic));
        let items = gio::Menu::new();
        items.append(Some("Open"), Some("strip.open"));
        // The path of a locked file goes to no other program.
        if !app.vault.in_view() {
            items.append(Some("Open File Location"), Some("strip.location"));
        }
        if new_cover(&app, Some(pic)).is_some() {
            items.append(Some(SET_COVER), Some("strip.set-cover"));
        }
        let on = app.ui.window.lookup_action(OPEN_LOCATION);
        let location = actions.lookup_action("location");
        if let Some(l) = location.and_downcast::<gio::SimpleAction>() {
            l.set_enabled(on.is_some_and(|a| a.is_enabled()));
        }
        popover.set_menu_model(Some(&items));
        let (x, y) = (at.x() + at.width() / 2.0, at.y());
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.popup();
        true
    };
    let (a, o) = (Rc::downgrade(app), open.clone());
    let press = move |gesture: &gtk::Gesture, x: f64, y: f64| {
        let Some(app) = a.upgrade() else { return };
        let strip = &app.full.strip;
        let point = graphene::Point::new(x as f32, y as f32);
        let inside = |c: &gtk::ToggleButton| {
            let at = c.compute_bounds(&strip.root);
            c.is_visible() && at.is_some_and(|b| b.contains_point(&point))
        };
        // Also between two cells: the menu of the picture behind the row must not come.
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(cell) = strip.cells.iter().position(inside) {
            o(cell);
        }
    };
    let a = Rc::downgrade(app);
    let key = move || {
        let app = a.upgrade();
        let cell = app.and_then(|a| a.full.strip.cells.iter().position(|c| c.has_focus()));
        match cell.is_some_and(&open) {
            true => glib::Propagation::Stop,
            false => glib::Propagation::Proceed,
        }
    };
    on_menu(strip.root.upcast_ref(), press, key);
}

/// The model of the viewer when a command can change its series. Such a command writes to the library, so a work on locked
/// pictures or on the trash stops it.
fn writable(app: &App) -> Option<GridModel> {
    let ready = app.ui.window.lookup_action(OPEN_LOCATION);
    let ready = ready.is_some_and(|a| a.is_enabled());
    let library = !app.vault.in_view() && !trash::is_shown(app) && !app.trash.busy();
    let runs = app.open.borrow().as_ref().is_none_or(|m| m.trash_runs());
    // The page of the events reads its new order after a change.
    let fresh = !events::has_grid(app) || app.events.is_fresh();
    viewing(app).filter(|_| ready && library && !runs && fresh)
}

/// The picture that *Set as Main Picture* takes, and the main picture now: `pic` of the row, or the one that shows. `None`: the
/// command is off.
pub fn new_cover(app: &App, pic: Option<Pic>) -> Option<(i64, i64)> {
    writable(app)?.new_cover(pic)
}

/// The main picture that stays when the others go to the trash. `None`: the command is off.
fn main_picture(app: &App) -> Option<i64> {
    writable(app)?.main_picture()
}

/// Each button in the file details shows only when its command is on.
pub fn show_buttons(app: &App) {
    let ui = &app.ui;
    for (button, on) in [
        (&ui.viewer_cover, new_cover(app, None).is_some()),
        (&ui.viewer_others, main_picture(app).is_some()),
    ] {
        if !on && button.has_focus() {
            ui.viewer_picture.grab_focus();
        }
        button.set_visible(on);
    }
}

/// Moves the pictures of the series to the trash, without the main picture. The model of the library has the Undo.
fn trash_others(app: &App) {
    if let (Some(main), Some(library)) = (main_picture(app), app.open.borrow().clone()) {
        library.trash_others(main);
        crate::set_actions(app);
    }
}

/// Makes `pic` of the row, or the picture that shows, the main picture of its series.
pub fn set_cover(app: &Rc<App>, pic: Option<Pic>) {
    let (Some((item, cover)), Some(library)) = (new_cover(app, pic), app.open.borrow().clone())
    else {
        return;
    };
    let a = Rc::downgrade(app);
    let failed = move |why: String| {
        if let Some(app) = a.upgrade() {
            app.main.borrow_mut().push_error(vgrid::cover_error(&why));
            crate::show(&app);
        }
    };
    // The model of the library has the order of all items, also when the viewer is on the page of the events.
    library.set_cover(item, cover, Box::new(failed));
    crate::set_actions(app);
}

/// Shows the picture `pic` of the set in the viewer.
fn go(app: &App, pic: Option<Pic>) {
    let Some(model) = viewing(app) else { return };
    let to = model
        .viewer_set()
        .and_then(|s| s.parts.iter().position(|p| Some(p.pic) == pic));
    if let Some(to) = to {
        act_in_viewer(app, &model, Action::FlipTo(to));
    }
}

/// Goes `by` pictures on in the set.
fn step(app: &App, by: isize) {
    let Some(model) = viewing(app) else { return };
    let to = model.viewer_set().and_then(|s| s.next(by));
    if let Some(to) = to {
        act_in_viewer(app, &model, Action::FlipTo(to));
    }
}

/// Up and Down go through the set while the focus is on the picture or on what is over it. A menu, a slider, the panel and a
/// dialog keep these keys. For a photo with no set, the keys do nothing there: GTK would move the focus away from the picture.
pub fn key(app: &App, key: gdk::Key) -> bool {
    let by = match key {
        gdk::Key::Down | gdk::Key::KP_Down => 1,
        gdk::Key::Up | gdk::Key::KP_Up => -1,
        _ => return false,
    };
    let Some(focus) = gtk::prelude::RootExt::focus(&app.ui.window) else {
        return false;
    };
    let over = &app.ui.viewer_overlay;
    let inside = focus.is_ancestor(over) || app.full.controls.iter().any(|c| focus.is_ancestor(c));
    let menu = focus.ancestor(gtk::Popover::static_type()).is_some();
    if !inside || menu || !viewing(app).is_some_and(|m| m.viewer_open()) {
        return false;
    }
    step(app, by);
    true
}

/// The count of the cells for `room` pixels.
fn cells_in(room: i32, cell: i32) -> usize {
    (room / cell.max(1)).clamp(1, CELLS as i32) as usize
}

/// Copies the set of the viewer into the row.
pub fn show(app: &App) {
    let (strip, message) = (&app.full.strip, &app.ui.viewer_message);
    let model = viewing(app).filter(|m| m.viewer_set().is_some());
    let Some(model) = model else {
        if strip.root.is_visible() {
            if strip.has_focus() {
                app.ui.viewer_picture.grab_focus();
            }
            strip.root.set_visible(false);
            message.set_margin_bottom(0);
            strip.clear();
        }
        return;
    };
    let width = |w: &gtk::Widget| w.measure(gtk::Orientation::Horizontal, -1).1;
    let height = |w: &gtk::Widget| w.measure(gtk::Orientation::Vertical, -1).1;
    let cell = width(strip.cells[0].upcast_ref());
    let slider = app.full.slider.root.upcast_ref::<gtk::Widget>();
    // The place, the paddings and the margins of the row.
    let around = width(strip.place.upcast_ref()) + cell;
    let all = app.ui.viewer_overlay.width() - around;
    let beside = match app.full.is_on() && slider.is_visible() {
        true => all - 2 * width(slider),
        false => all,
    };
    let above = beside < FEW * cell && beside < all;
    let room = cells_in(if above { all } else { beside }, cell);
    let (range, at, place, title, main, now) = {
        let Some(set) = model.viewer_set() else {
            return;
        };
        let range = set.window(room);
        let now: Vec<_> = range
            .clone()
            .map(|i| (set.parts[i].pic, set.label(i)))
            .collect();
        (
            range.clone(),
            set.at - range.start,
            set.place(),
            set.title(),
            set.main,
            now,
        )
    };
    let first = range.start;
    let side = picture(&strip.cells[0])
        .measure(gtk::Orientation::Horizontal, -1)
        .1;
    model.show_parts(range, (side * strip.root.scale_factor()) as u32);

    strip
        .root
        .set_margin_bottom(if above { height(slider) } else { 0 });
    if strip.place.text() != place {
        strip.place.set_text(&place);
    }
    if strip.title.replace(title.clone()) != title {
        let title = gtk::accessible::Property::Label(&title);
        strip.root.update_property(&[title]);
    }
    let focus = strip.has_focus();
    let old = strip.shown.replace(now.clone());
    for (i, cell) in strip.cells.iter().enumerate() {
        let Some((pic, label)) = now.get(i) else {
            cell.set_visible(false);
            empty(cell);
            continue;
        };
        if old.get(i) != now.get(i) {
            cell.update_property(&[gtk::accessible::Property::Label(label)]);
            cell.set_tooltip_text(Some(label));
        }
        let pixels = model.part_thumb(*pic);
        picture(cell).show(pixels.as_ref(), None, Marks::default());
        cell.set_active(i == at);
        if let Some(mark) = picture(cell).next_sibling() {
            mark.set_visible(main == Some(first + i));
        }
        // One stop of the Tab key.
        cell.set_focusable(i == at);
        cell.set_visible(true);
    }
    strip.root.set_visible(true);
    if focus && !strip.cells[at].has_focus() {
        strip.cells[at].grab_focus();
    }
    message.set_margin_bottom(height(strip.root.upcast_ref()));
}

/// Takes the picture and its name out of `cell`.
fn empty(cell: &gtk::ToggleButton) {
    picture(cell).show(None, None, Marks::default());
    cell.set_tooltip_text(None);
    cell.reset_property(gtk::AccessibleProperty::Label);
}

fn picture(cell: &gtk::ToggleButton) -> Thumb {
    let marked = cell.child().and_downcast::<gtk::Overlay>();
    let picture = marked.and_then(|m| m.child()).and_downcast();
    picture.expect("the picture of a cell")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// VLT-021: a closed row and a closed menu keep no name of a picture. Control: they have it before.
    #[cfg(feature = "uitest")]
    pub fn a_closed_row_and_a_closed_menu_keep_no_name() {
        use crate::tests::wait;
        let strip = Strip::new();
        let has = |w: &gtk::Widget| {
            let label = gtk::AccessibleProperty::Label;
            gtk::test_accessible_has_property(w, label) || w.tooltip_text().is_some()
        };
        let label = || gtk::accessible::Property::Label("secret.jpg");
        let cell = strip.cells.last().unwrap();
        cell.set_tooltip_text(Some("secret.jpg"));
        for w in [cell.upcast_ref::<gtk::Widget>(), strip.root.upcast_ref()] {
            w.update_property(&[label()]);
            assert!(has(w), "control");
        }
        strip.clear();
        assert!(!has(cell.upcast_ref()) && !has(strip.root.upcast_ref()));

        let window = gtk::Window::builder().child(&strip.root).build();
        strip.root.set_visible(true);
        window.present();
        let menu = menu_on(strip.root.upcast_ref(), gio::Menu::new().upcast_ref());
        let names = gio::Menu::new();
        names.append(Some("secret.jpg"), None);
        menu.set_menu_model(Some(&names));
        let items = || menu.menu_model().map_or(0, |m| m.n_items());
        wait("the window", &|| strip.root.is_mapped());
        menu.popup();
        assert_eq!(items(), 1, "control");
        menu.popdown();
        wait("the empty menu", &|| items() == 0);
        menu.unparent();
        window.destroy();
    }

    #[test]
    fn the_row_fits_its_room() {
        assert_eq!((cells_in(-9, 60), cells_in(300, 60)), (1, 5));
        assert_eq!((cells_in(9999, 60), cells_in(100, 0)), (CELLS, CELLS));
    }
}
