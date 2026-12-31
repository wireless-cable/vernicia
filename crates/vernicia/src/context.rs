//! The menus on the pictures in the grid and in the viewer (VIEW-015): a right click, a long press on a touch screen, the
//! menu key and Shift+F10. A long press on a picture of the grid that is not selected only selects it ([`crate::area`]).
//! The commands of the menus are window actions with their own rules. *Open* and *Mark as Seen* are actions of
//! the grid area, so they are not on the session bus. The menu of the locked view comes from `vault`. The page of the trash
//! has its own menus.

use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use vernicia_core::item::Part;
use vernicia_viewmodel::grid::{GridModel, Series, TRASH};
use vernicia_viewmodel::viewer::{SetKind, version_items};

use crate::strip::{self, SET_COVER};
use crate::{App, Pane, PaneOf, current, filter_waits, name_menu_items, selected, viewing};

/// Connects the menu `library` to the grid of `pane`.
pub fn bind(app: &Rc<App>, pane: PaneOf, library: gio::MenuModel) {
    let (area, grid) = (&pane(app).area, &pane(app).view);
    let popover = menu_on(area.upcast_ref(), &library);
    // GTK leaves the window without a focus after the menu. An item of the menu can give it to another widget.
    let a = Rc::downgrade(app);
    popover.connect_closed(move |menu| {
        let Some(app) = a.upgrade() else { return };
        let Pane { area, view, .. } = pane(&app);
        let focus = gtk::prelude::RootExt::focus(&app.ui.window);
        let free = focus.is_none_or(|f| f.is_ancestor(menu)) && area.is_mapped();
        let items = view.model().map_or(0, |m| m.n_items());
        let before = area.focus_before();
        if let Some((pos, _)) = before.filter(|(pos, _)| free && *pos < items) {
            area.focus_here(pos);
        }
    });
    // The menu belongs to a picture of the library before.
    let p = popover.downgrade();
    grid.connect_model_notify(move |_| {
        if let Some(p) = p.upgrade() {
            p.popdown();
        }
    });

    let actions = gio::SimpleActionGroup::new();
    let a = Rc::downgrade(app);
    let open = gio::ActionEntry::<gio::SimpleActionGroup>::builder("open")
        .activate(move |_, _, _| {
            // The item of the menu has the focus of the grid.
            if let Some(app) = a.upgrade()
                && let Some((pos, _)) = pane(&app).area.focus_before()
            {
                let _ = (pane(&app).view)
                    .activate_action("list.activate-item", Some(&pos.to_variant()));
            }
        })
        .build();
    let a = Rc::downgrade(app);
    let set = show_set(move |kind, index| {
        if let Some(app) = a.upgrade()
            && let Some((pos, _)) = pane(&app).area.focus_before()
        {
            let _ =
                (pane(&app).view).activate_action("list.activate-item", Some(&pos.to_variant()));
            if let Some(m) = current(&app).filter(GridModel::viewer_open) {
                m.show_set(kind, index);
            }
        }
    });
    actions.add_action_entries([open, set]);
    let seen = gio::SimpleAction::new("mark-seen", None);
    let a = Rc::downgrade(app);
    seen.connect_activate(move |_, _| {
        if let Some(app) = a.upgrade().filter(|a| !filter_waits(a))
            && let Some(m) = current(&app)
        {
            m.mark_seen(&selected(&app));
        }
    });
    actions.add_action(&seen);
    type Command = fn(Vec<i64>) -> Series;
    let series = [
        ("split-series", Series::Split as Command),
        ("make-series", Series::Make),
    ]
    .map(|(name, what)| {
        let action = gio::SimpleAction::new(name, None);
        let a = Rc::downgrade(app);
        action.connect_activate(move |_, _| {
            let Some(app) = a.upgrade() else { return };
            let ids = current(&app).map(|m| m.ids(&selected(&app)));
            // The model of the library has the Undo, also for the pictures of an import.
            if let (Some(m), Some(ids)) = (app.open.borrow().clone(), ids) {
                m.series(what(ids));
                crate::set_actions(&app);
            }
        });
        actions.add_action(&action);
        action
    });
    area.insert_action_group("grid", Some(&actions));

    let a = Rc::downgrade(app);
    let show = move |pos: u32, at: gdk::Rectangle| {
        let Some(app) = a.upgrade() else { return };
        let ui = pane(&app);
        // The menu works on the selection. A picture outside it becomes the only selected one.
        if !ui.view.model().is_some_and(|m| m.is_selected(pos)) {
            ui.area.select_only(pos);
        }
        // The answer can need the database, so the command can come a moment after the menu.
        seen.set_enabled(false);
        let s = seen.clone();
        if let Some(m) = current(&app).filter(|_| !filter_waits(&app)) {
            m.has_dot(&selected(&app), Box::new(move |dot| s.set_enabled(dot)));
        }
        // The two commands change the library as the trash does, so they work at the same times.
        let ready = app.ui.window.lookup_action(TRASH);
        let ready = ready.is_some_and(|a| a.is_enabled()) && !app.vault.in_view();
        let chosen = selected(&app);
        let has = current(&app).is_some_and(|m| m.has_series(&chosen));
        for (action, on) in series.iter().zip([has, chosen.len() > 1]) {
            action.set_enabled(ready && on && !crate::trash::is_shown(&app));
        }
        let menu = app.vault.grid_menu();
        let menu = menu.as_ref().unwrap_or(&library);
        // The trash shows single files.
        let model = current(&app).filter(|_| !crate::trash::is_shown(&app));
        let sets = model.as_ref().map(|m| m.sets_at(pos)).unwrap_or_default();
        let names = gio::Menu::new();
        popover.set_menu_model(Some(&with_sets(menu, "grid", sets, false, &names)));
        if let Some(m) = model.filter(|_| sets.1) {
            let p = popover.downgrade();
            let reply = move |all: Vec<Part>| {
                // A closed menu gets no name of a picture.
                if !p.upgrade().is_some_and(|p| p.is_visible()) {
                    return;
                }
                add_versions(&names, "grid", &all);
                // The items get their widgets first.
                glib::idle_add_local_once(move || {
                    if let Some(p) = p.upgrade() {
                        name_menu_items(p.upcast_ref());
                    }
                });
            };
            m.versions(pos, Box::new(reply));
        }
        crate::give::look(&app);
        popover.set_pointing_to(Some(&at));
        popover.popup();
    };

    let a = area.downgrade();
    let s = show.clone();
    let press = move |gesture: &gtk::Gesture, x: f64, y: f64| {
        let Some(area) = a.upgrade() else { return };
        let Some(pos) = area.item_at(x, y) else {
            return;
        };
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let grid = gesture.widget();
        let Some(at) = grid.and_then(|g| g.compute_point(&area, &point)) else {
            return;
        };
        if gesture.is::<gtk::GestureLongPress>() && area.start_sweep(pos) {
            return;
        }
        // The selection of GTK and the scroll with a finger get no more events of this press.
        gesture.set_state(gtk::EventSequenceState::Claimed);
        area.focus_here(pos);
        s(pos, gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1));
    };
    let a = area.downgrade();
    let key = move || {
        let Some((pos, at)) = a.upgrade().and_then(|area| area.show_focused()) else {
            return glib::Propagation::Proceed;
        };
        show(pos, at);
        glib::Propagation::Stop
    };
    on_menu(grid.upcast_ref(), press, key);
}

/// The action `show-set` of a menu. Its value is the kind of the set (0: the series, 1: the versions) and the index of a
/// picture in it, or -1.
fn show_set(
    run: impl Fn(SetKind, Option<usize>) + 'static,
) -> gio::ActionEntry<gio::SimpleActionGroup> {
    gio::ActionEntry::builder("show-set")
        .parameter_type(Some(&<(i32, i32)>::static_variant_type()))
        .activate(move |_, _, value: Option<&glib::Variant>| {
            let value = value.and_then(|v| v.get::<(i32, i32)>());
            let Some((kind, index)) = value else { return };
            let kind = match kind {
                0 => SetKind::Series,
                _ => SetKind::Versions,
            };
            run(kind, usize::try_from(index).ok());
        })
        .build()
}

fn set_item(text: &str, group: &str, kind: i32, index: i32) -> gio::MenuItem {
    let item = gio::MenuItem::new(Some(text), None);
    let action = format!("{group}.show-set");
    item.set_action_and_target_value(Some(&action), Some(&(kind, index).to_variant()));
    item
}

/// VIEW-032: the menu `items` of a photo that has a series and versions as `sets` tells. The commands come after its first
/// section, with *Set as Main Picture* for `cover`, and `names` after them ([`add_versions`]). Their action is in the group `group`.
fn with_sets(
    items: &gio::MenuModel,
    group: &str,
    sets: (bool, bool),
    cover: bool,
    names: &gio::Menu,
) -> gio::Menu {
    let commands = gio::Menu::new();
    for (has, text, kind) in [(sets.0, "Show Series", 0), (sets.1, "Show Versions", 1)] {
        if has {
            commands.append_item(&set_item(text, group, kind, -1));
        }
    }
    if cover {
        commands.append(Some(SET_COVER), Some(&format!("{group}.set-cover")));
    }
    let all = gio::Menu::new();
    for i in 0..items.n_items() {
        all.append_item(&gio::MenuItem::from_model(items, i));
    }
    if sets.1 {
        all.insert_section(items.n_items().min(1), None, names);
    }
    if commands.n_items() > 0 {
        all.insert_section(items.n_items().min(1), None, &commands);
    }
    all
}

/// Adds the versions `all` by name to the section `names` of a menu.
fn add_versions(names: &gio::Menu, group: &str, all: &[Part]) {
    for (name, i) in version_items(all) {
        names.append_item(&set_item(&name, group, 1, i as i32));
    }
}

/// Connects the menu `items` to the picture of the viewer, and the menu `trash` while the page of the trash shows. The import
/// report has no menu there. The menu of the locked view has only the commands for the series and the versions.
pub fn bind_viewer(app: &Rc<App>, items: gio::MenuModel, trash: gio::MenuModel) {
    let over = &app.ui.viewer_overlay;
    let popover = menu_on(over.upcast_ref(), &items);
    let a = Rc::downgrade(app);
    popover.connect_closed(move |menu| {
        let Some(app) = a.upgrade() else { return };
        let (picture, focus) = (
            &app.ui.viewer_picture,
            gtk::prelude::RootExt::focus(&app.ui.window),
        );
        if focus.is_none_or(|f| f.is_ancestor(menu)) && picture.is_mapped() {
            picture.grab_focus();
        }
    });
    let a = Rc::downgrade(app);
    let set = show_set(move |kind, index| {
        if let Some(m) = a.upgrade().and_then(|app| viewing(&app)) {
            m.show_set(kind, index);
        }
    });
    let actions = gio::SimpleActionGroup::new();
    let a = Rc::downgrade(app);
    let cover = gio::ActionEntry::<gio::SimpleActionGroup>::builder("set-cover")
        .activate(move |_, _, _| {
            if let Some(app) = a.upgrade() {
                strip::set_cover(&app, None);
            }
        })
        .build();
    actions.add_action_entries([set, cover]);
    over.insert_action_group("viewer", Some(&actions));
    let a = Rc::downgrade(app);
    let show = move |x: f64, y: f64| {
        let Some(app) = a.upgrade().filter(|a| a.import_ui.viewed().is_none()) else {
            return false;
        };
        let Some(m) = viewing(&app) else { return false };
        let none = gio::Menu::new().upcast();
        let menu = match (crate::trash::is_shown(&app), app.vault.in_view()) {
            (true, _) => &trash,
            (_, true) => &none,
            _ => &items,
        };
        let sets = [SetKind::Series, SetKind::Versions].map(|k| m.viewer_has_set(k));
        let names = gio::Menu::new();
        add_versions(&names, "viewer", &m.viewer_versions());
        let cover = strip::new_cover(&app, None).is_some();
        let menu = with_sets(menu, "viewer", sets.into(), cover, &names);
        if menu.n_items() == 0 {
            return false;
        }
        popover.set_menu_model(Some(&menu));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.popup();
        true
    };
    let s = show.clone();
    let press = move |gesture: &gtk::Gesture, x: f64, y: f64| {
        if s(x, y) {
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    };
    let o = over.downgrade();
    let key = move || {
        let middle = o.upgrade().map(|o| (o.width() / 2, o.height() / 2));
        match middle.is_some_and(|(x, y)| show(x.into(), y.into())) {
            true => glib::Propagation::Stop,
            false => glib::Propagation::Proceed,
        }
    };
    on_menu(over.upcast_ref(), press, key);
}

/// A menu with `items` as a child of `parent`. The caller sets the items before each time that it shows: a closed menu has none, so
/// no name of a locked picture stays in it.
pub(crate) fn menu_on(parent: &gtk::Widget, items: &gio::MenuModel) -> gtk::PopoverMenu {
    let popover = gtk::PopoverMenu::from_model(Some(items));
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    popover.set_parent(parent);
    popover.connect_closed(|menu| {
        let m = menu.downgrade();
        // The item that closes the menu still needs its action.
        glib::idle_add_local_once(move || {
            if let Some(m) = m.upgrade().filter(|m| !m.is_visible()) {
                m.set_menu_model(Some(&gio::Menu::new()));
            }
        });
    });
    popover.connect_map(|m| name_menu_items(m.upcast_ref()));
    // The parent goes, for example when the locked view closes. Without this, the menu comes back with the parent.
    let p = popover.downgrade();
    parent.connect_unmap(move |_| {
        if let Some(p) = p.upgrade() {
            p.popdown();
        }
    });
    popover
}

/// Calls `press` at a right click and at a long press on `widget`, and `key` at the menu key and Shift+F10.
pub(crate) fn on_menu(
    widget: &gtk::Widget,
    press: impl Fn(&gtk::Gesture, f64, f64) + Clone + 'static,
    key: impl Fn() -> glib::Propagation + 'static,
) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    let p = press.clone();
    click.connect_pressed(move |g, _, x, y| p(g.upcast_ref(), x, y));
    widget.add_controller(click);
    let long = gtk::GestureLongPress::new();
    long.set_touch_only(true);
    long.connect_pressed(move |g, x, y| press(g.upcast_ref(), x, y));
    widget.add_controller(long);

    let key = gtk::CallbackAction::new(move |_, _| key());
    let keys = gtk::ShortcutTrigger::parse_string("Menu|<Shift>F10");
    let keys = gtk::Shortcut::new(keys, Some(key));
    let controller = gtk::ShortcutController::new();
    controller.add_shortcut(keys);
    widget.add_controller(controller);
}
