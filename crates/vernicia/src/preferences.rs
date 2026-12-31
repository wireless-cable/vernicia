//! The settings dialog (SET-001), the settings of the view below the main bar (SET-007) and the save of the settings. A
//! change applies at once and goes into the settings file.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::log::{Level, log};
use vernicia_core::settings::{
    self, GRID_VIEWS, GridView, OBJECT_DESIGNS, RULER_STYLES, SLIDESHOW_SECONDS, Settings,
    TRANSITION_MS, TRANSITIONS,
};
use vernicia_viewmodel as vm;
use vernicia_viewmodel::library as lib;
use vernicia_viewmodel::ruler::Kind;

use crate::close::Work;
use crate::{
    App, RESOURCES, focus_photos, library_row, object, report_view_soon, set_actions, show,
};

/// The state of the worker thread that saves the settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Saving {
    #[default]
    Idle,
    Runs,
    /// The settings changed during the save, so one more save follows.
    Again,
}

thread_local! {
    /// The window whose settings save now, or a newer one that has the same settings ([`take_over`]). It can have gone.
    static SAVES: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// The window whose settings save now. The file can still have the old values, so a new window takes the settings and
/// the state of the save from it.
pub fn saves() -> Option<Rc<App>> {
    SAVES.with_borrow(Clone::clone)
}

/// The new window `app` has the settings of a save that still runs: the message of the save goes to it.
pub fn take_over(app: &Rc<App>) {
    SAVES.with_borrow_mut(|s| {
        if s.is_some() {
            *s = Some(app.clone());
        }
    });
}

/// Saves the settings on a worker thread. One save runs at a time, so the last values are the ones in the file.
pub fn save(app: &Rc<App>) {
    if app.saving.get() != Saving::Idle {
        app.saving.set(Saving::Again);
        return;
    }
    app.saving.set(Saving::Runs);
    SAVES.set(Some(app.clone()));
    let app = app.clone();
    // The program ends after the last save.
    let work = Work::new();
    glib::spawn_future_local(async move {
        let _work = work;
        loop {
            let s = app.settings.borrow().clone();
            let lost = app.lost_settings.get();
            let save = move || lib::save_settings(settings::path(), &s, lost);
            let saved = gio::spawn_blocking(save).await;
            if matches!(saved, Ok(Ok(_))) {
                app.lost_settings.set(false);
            }
            if let Some(e) = lib::save_message(saved) {
                // The window can have gone, and the name of the old file is only in this message.
                log(Level::Warn, "settings", &e.what);
                let app = saves().unwrap_or_else(|| app.clone());
                app.main.borrow_mut().push_error(e);
                show(&app);
            }
            if app.saving.get() == Saving::Runs {
                app.saving.set(Saving::Idle);
                SAVES.set(None);
                return;
            }
            app.saving.set(Saving::Runs);
        }
    });
}

/// Shows the settings that have a part in the look of the window.
pub fn apply(app: &Rc<App>) {
    let (style, view, indicators) = {
        let s = app.settings.borrow();
        (s.ruler_style, s.grid_view, s.indicators)
    };
    for m in [
        app.open.borrow().clone(),
        app.events.model(),
        app.trash.model(),
    ]
    .into_iter()
    .flatten()
    {
        m.set_indicators(indicators);
    }
    for area in [&app.ui.pane.area, &app.events.pane.area] {
        area.ruler().set_style(style);
        area.set_split(match view {
            GridView::Continuous => None,
            GridView::ByMonth => Some(Kind::Month),
            GridView::ByDate => Some(Kind::Day),
        });
        area.queue_draw();
    }
    crate::events::show_design(app);
    // The new view can have the same scroll position.
    report_view_soon(app);
}

/// `b` is the builder of `window.blp`.
pub fn bind(app: &Rc<App>, b: &gtk::Builder) {
    let a = Rc::downgrade(app);
    let open = gio::ActionEntry::builder(vm::PREFERENCES)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            if let Some(app) = a.upgrade() {
                show_dialog(&app);
            }
        })
        .build();
    let a = Rc::downgrade(app);
    let about = gio::ActionEntry::builder(vm::ABOUT)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            if let Some(app) = a.upgrade() {
                show_about(&app);
            }
        })
        .build();
    let a = Rc::downgrade(app);
    let view = gio::ActionEntry::builder(vm::VIEW_SETTINGS)
        .state(false.to_variant())
        .activate(|_: &adw::ApplicationWindow, action, _| {
            let on = action.state().and_then(|s| s.get()) == Some(true);
            action.change_state(&(!on).to_variant());
        })
        // The session bus can set the state too, also while the action is off.
        .change_state(move |_, action, state| {
            let (app, on) = (a.upgrade(), state.and_then(|s| s.get::<bool>()));
            if let (Some(app), Some(on)) = (app, on)
                && (action.is_enabled() || !on)
            {
                // SET-007: an open photo stays, also on another page.
                if on && !crate::has_photo(&app) {
                    app.ui.stack.set_visible_child_name(vm::PAGES[0]);
                }
                let left = !on && view_has_focus(&app);
                action.set_state(&on.to_variant());
                set_actions(&app);
                // Without this, GTK gives the focus to the row of the library, which comes in their place.
                let page = app.ui.stack.visible_child_name();
                if left && (crate::has_photo(&app) || page.is_some_and(|p| p == vm::PAGES[0])) {
                    focus_photos(&app);
                }
            }
        })
        .build();
    app.ui.window.add_action_entries([open, about, view]);
    bind_view(app, b.clone());
}

/// Closes the settings of the view.
pub fn close_view(app: &App) {
    if view_is_open(app) {
        let window = &app.ui.window;
        window.change_action_state(vm::VIEW_SETTINGS, &false.to_variant());
    }
}

/// True while the settings of the view are open.
pub fn view_is_open(app: &App) -> bool {
    let state = app.ui.window.action_state(vm::VIEW_SETTINGS);
    state.and_then(|s| s.get()) == Some(true)
}

/// The settings of the view or the row of the library has the keyboard focus: the keys belong to it and not to the photos.
pub fn view_has_focus(app: &App) -> bool {
    let focus = gtk::prelude::RootExt::focus(&app.ui.window);
    focus.is_some_and(|f| f.is_ancestor(&app.ui.view_revealer)) || library_row::has_focus(app)
}

/// The choices of *Indicators*.
const INDICATORS: [bool; 2] = [true, false];

/// The place of the value `v` in a list of choices.
pub fn place<T: PartialEq>(all: impl IntoIterator<Item = T>, v: &T) -> u32 {
    let at = all.into_iter().position(|x| x == *v);
    at.unwrap_or_default() as u32
}

/// After a click on a choice of `group`, the keys stay with the photos.
pub fn keep_focus(group: &adw::ToggleGroup) {
    for w in std::iter::successors(group.first_child(), |w| w.next_sibling()) {
        w.set_focus_on_click(false);
    }
}

/// Shows the settings of the view and connects each choice.
fn bind_view(app: &Rc<App>, b: gtk::Builder) {
    let s = app.settings.borrow().clone();
    type Set = fn(&mut Settings, usize);
    let groups: [(adw::ToggleGroup, u32, Set); 5] = [
        (
            object(&b, "grid_view"),
            place(GRID_VIEWS.map(|c| c.1), &s.grid_view),
            |s, i| s.grid_view = GRID_VIEWS[i].1,
        ),
        (
            object(&b, "ruler_style"),
            place(RULER_STYLES.map(|c| c.1), &s.ruler_style),
            |s, i| s.ruler_style = RULER_STYLES[i].1,
        ),
        (
            object(&b, "transition"),
            place(TRANSITIONS.map(|c| c.1), &s.transition),
            |s, i| s.transition = TRANSITIONS[i].1,
        ),
        (
            object(&b, "transition_ms"),
            place(TRANSITION_MS, &s.transition_ms),
            |s, i| s.transition_ms = TRANSITION_MS[i],
        ),
        (
            object(&b, "indicators"),
            place(INDICATORS, &s.indicators),
            |s, i| s.indicators = INDICATORS[i],
        ),
    ];
    for (group, active, set) in groups {
        group.set_active(active);
        keep_focus(&group);
        let app = Rc::downgrade(app);
        group.connect_active_notify(move |group| {
            let Some(app) = app.upgrade() else { return };
            let i = group.active();
            // With no choice, libadwaita gives a number that is not in the list.
            if i < group.n_toggles() {
                set(&mut app.settings.borrow_mut(), i as usize);
                apply(&app);
                save(&app);
            }
        });
    }
    let (a, before) = (Rc::downgrade(app), Cell::new(false));
    app.ui.window.connect_focus_widget_notify(move |_| {
        if let Some(app) = a.upgrade() {
            let now = view_has_focus(&app);
            if before.replace(now) != now {
                set_actions(&app);
            }
        }
    });
}

/// True while the settings dialog or the dialog *About* is over the main window.
pub fn is_open(app: &App) -> bool {
    app.preferences.upgrade().is_some()
}

/// Closes the dialog of [`is_open`].
pub fn close(app: &App) {
    if let Some(d) = app.preferences.upgrade() {
        d.close();
    }
}

/// Shows the open library in the settings dialog. A library can open while the dialog is there.
pub fn show_folder(app: &App) {
    if let Some(row) = app.library_folder.upgrade() {
        row.set_subtitle(&app.library.borrow().folder_text());
    }
}

fn show_dialog(app: &Rc<App>) {
    if is_open(app) {
        return;
    }
    let pb = gtk::Builder::from_resource(&format!("{RESOURCES}/preferences.ui"));
    let dialog: adw::PreferencesDialog = object(&pb, "dialog");
    let folder: adw::ActionRow = object(&pb, "library_folder");
    let seconds: adw::SpinRow = object(&pb, "slideshow_seconds");
    let (least, most) = SLIDESHOW_SECONDS.into_inner();
    seconds.set_range(least.into(), most.into());
    seconds.adjustment().set_step_increment(1.0);
    seconds.adjustment().set_page_increment(5.0);
    seconds.set_value(app.settings.borrow().slideshow_seconds.into());
    let a = Rc::downgrade(app);
    seconds.connect_value_notify(move |row| {
        if let Some(app) = a.upgrade() {
            app.settings.borrow_mut().slideshow_seconds = row.value().round() as u32;
            save(&app);
        }
    });
    let design: adw::ComboRow = object(&pb, "object_design");
    let now = app.settings.borrow().object_design;
    design.set_selected(place(OBJECT_DESIGNS.map(|c| c.1), &now));
    let a = Rc::downgrade(app);
    design.connect_selected_notify(move |row| {
        let new = OBJECT_DESIGNS.get(row.selected() as usize);
        if let (Some(app), Some(&(_, new))) = (a.upgrade(), new) {
            app.settings.borrow_mut().object_design = new;
            crate::events::show_design(&app);
            save(&app);
        }
    });
    app.library_folder.set(Some(&folder));
    show_folder(app);
    present(app, dialog.upcast_ref());
}

/// Shows `dialog` over the main window. The commands of the window are off until it closes.
fn present(app: &Rc<App>, dialog: &adw::Dialog) {
    let a = Rc::downgrade(app);
    dialog.connect_closed(move |_| {
        if let Some(app) = a.upgrade() {
            app.preferences.set(None);
            set_actions(&app);
        }
    });
    app.preferences.set(Some(dialog));
    dialog.present(Some(&app.ui.window));
    set_actions(app);
}

/// UI-009: the name, the version, the license and the links. *Troubleshooting* tells if the build has the locked pictures.
fn show_about(app: &Rc<App>) {
    if is_open(app) {
        return;
    }
    let version = env!("CARGO_PKG_VERSION");
    let locked = if cfg!(feature = "locked-pictures") {
        "yes"
    } else {
        "no"
    };
    let dialog = adw::AboutDialog::builder()
        .application_name("vernicia")
        .application_icon(crate::APP_ID)
        .version(version)
        .developer_name("wireless-cable")
        .license_type(gtk::License::Gpl30)
        .website("https://github.com/wireless-cable/vernicia")
        .issue_url("https://github.com/wireless-cable/vernicia/issues")
        .debug_info(format!("vernicia {version}\nLocked pictures: {locked}"))
        .build();
    present(app, dialog.upcast_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SET-008: each name of a design is at the place of its value.
    #[test]
    fn the_settings_dialog_has_each_design() {
        use vernicia_core::settings::ObjectDesign as D;
        let blp = include_str!("ui/preferences.blp");
        let list = blp
            .split("strings [")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        let texts: Vec<_> = list
            .split("_(\"")
            .skip(1)
            .map(|t| t.split('"').next().unwrap())
            .collect();
        let want = OBJECT_DESIGNS.map(|c| match c.1 {
            D::Tiles => "Tiles",
            D::OneLarge => "One Large and Three Small",
            D::Stack => "Stack",
            D::Fan => "Fan",
            D::Strip => "Strip",
            D::Folder => "Folder",
        });
        assert_eq!(texts, want);
    }

    /// Each choice of the template is the value at the same place in the settings.
    #[test]
    fn the_view_settings_have_each_choice() {
        use vernicia_core::settings::{GRID_ORDERS, GridOrder, RulerStyle as R, Transition as T};
        let blp = include_str!("ui/window.blp");
        let lists: Vec<Vec<&str>> = blp
            .split("Adw.ToggleGroup ")
            .skip(1)
            .map(|l| {
                // The row of the library is after the settings, and it has another indentation.
                let end = l.find("\n          }\n").or_else(|| l.find("\n    }\n"));
                let l = &l[..end.unwrap()];
                let texts = l.split("label: _(\"").skip(1);
                texts.map(|t| &t[..t.find('"').unwrap()]).collect()
            })
            .collect();
        let views = GRID_VIEWS.map(|c| match c.1 {
            GridView::Continuous => "Continuous",
            GridView::ByMonth => "By Month",
            GridView::ByDate => "By Date",
        });
        let styles = RULER_STYLES.map(|c| match c.1 {
            R::Ruler => "Ruler",
            R::Calendar => "Calendar",
            R::Timeline => "Timeline",
            R::MonthBands => "Month Bands",
        });
        let transitions = TRANSITIONS.map(|c| match c.1 {
            T::Slide => "Slide",
            T::Fade => "Fade",
        });
        let times = TRANSITION_MS.map(|ms| match ms {
            0 => "Off",
            120 => "Fast",
            180 => "Normal",
            250 => "Slow",
            _ => "",
        });
        let indicators = INDICATORS.map(|on| if on { "On" } else { "Off" });
        // The row of the library has the name of each group in the group.
        let filter = ["Filter", "All", "New"];
        let orders = GRID_ORDERS.map(|o| match o.1 {
            GridOrder::Oldest => "Oldest",
            GridOrder::Newest => "Newest",
        });
        let orders = ["Order", orders[0], orders[1]];
        let all = [
            &views[..],
            &styles,
            &transitions,
            &times,
            &indicators,
            &filter,
            &orders,
        ];
        assert_eq!(lists, all);
    }
}
