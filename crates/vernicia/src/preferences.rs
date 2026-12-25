//! The settings dialog (SET-007) and the save of the settings. A change applies at once and goes into the settings file.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::log::{Level, log};
use vernicia_core::settings::{
    self, GRID_VIEWS, GridView, RULER_STYLES, Settings, TRANSITION_MS, TRANSITIONS,
};
use vernicia_viewmodel as vm;
use vernicia_viewmodel::library as lib;
use vernicia_viewmodel::ruler::Kind;

use crate::close::Work;
use crate::{App, RESOURCES, object, report_view_soon, set_actions, show};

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
    let (style, view) = {
        let s = app.settings.borrow();
        (s.ruler_style, s.grid_view)
    };
    let area = &app.ui.grid_area;
    area.ruler().set_style(style);
    area.set_split(match view {
        GridView::Continuous => None,
        GridView::ByMonth => Some(Kind::Month),
        GridView::ByDate => Some(Kind::Day),
    });
    area.queue_draw();
    // The new view can have the same scroll position.
    report_view_soon(app);
}

pub fn bind(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    let open = gio::ActionEntry::builder(vm::PREFERENCES)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            if let Some(app) = a.upgrade() {
                show_dialog(&app);
            }
        })
        .build();
    app.ui.window.add_action_entries([open]);
}

/// The place of the value `v` in a list of choices.
fn place<T: PartialEq>(all: impl IntoIterator<Item = T>, v: &T) -> u32 {
    let at = all.into_iter().position(|x| x == *v);
    at.unwrap_or_default() as u32
}

/// True while the settings dialog is over the main window.
pub fn is_open(app: &App) -> bool {
    app.preferences.upgrade().is_some_and(|d| d.is_visible())
}

fn show_dialog(app: &Rc<App>) {
    if is_open(app) {
        return;
    }
    let pb = gtk::Builder::from_resource(&format!("{RESOURCES}/preferences.ui"));
    let dialog: adw::PreferencesWindow = object(&pb, "dialog");
    dialog.set_transient_for(Some(&app.ui.window));
    let s = app.settings.borrow().clone();
    type Set = fn(&mut Settings, usize);
    let rows: [(adw::ComboRow, u32, Set); 4] = [
        (
            object(&pb, "ruler_style"),
            place(RULER_STYLES.map(|c| c.1), &s.ruler_style),
            |s, i| s.ruler_style = RULER_STYLES[i].1,
        ),
        (
            object(&pb, "grid_view"),
            place(GRID_VIEWS.map(|c| c.1), &s.grid_view),
            |s, i| s.grid_view = GRID_VIEWS[i].1,
        ),
        (
            object(&pb, "transition"),
            place(TRANSITIONS.map(|c| c.1), &s.transition),
            |s, i| s.transition = TRANSITIONS[i].1,
        ),
        (
            object(&pb, "transition_ms"),
            place(TRANSITION_MS, &s.transition_ms),
            |s, i| s.transition_ms = TRANSITION_MS[i],
        ),
    ];
    for (row, selected, set) in rows {
        row.set_selected(selected);
        let app = Rc::downgrade(app);
        row.connect_selected_notify(move |row| {
            let Some(app) = app.upgrade() else { return };
            let i = row.selected();
            // With no choice, GTK gives a number that is not in the list.
            if i < row.model().map_or(0, |m| m.n_items()) {
                set(&mut app.settings.borrow_mut(), i as usize);
                apply(&app);
                save(&app);
            }
        });
    }
    let a = Rc::downgrade(app);
    let changed = move |_: &adw::PreferencesWindow| {
        if let Some(app) = a.upgrade() {
            set_actions(&app);
        }
    };
    dialog.connect_map(changed.clone());
    // GTK destroys the window with no notify of `visible`.
    dialog.connect_unmap(changed);
    app.preferences.set(Some(&dialog));
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each choice of the template is the value at the same place in the settings.
    #[test]
    fn the_dialog_has_each_choice() {
        use vernicia_core::settings::{RulerStyle as R, Transition as T};
        let blp = include_str!("ui/preferences.blp");
        let lists: Vec<Vec<&str>> = blp
            .split("strings [")
            .skip(1)
            .map(|l| {
                let texts = l[..l.find(']').unwrap()].split("_(\"").skip(1);
                texts.map(|t| &t[..t.find('"').unwrap()]).collect()
            })
            .collect();
        let styles = RULER_STYLES.map(|c| match c.1 {
            R::Ruler => "Ruler",
            R::Calendar => "Calendar",
            R::Timeline => "Timeline",
            R::MonthBands => "Month Bands",
        });
        let views = GRID_VIEWS.map(|c| match c.1 {
            GridView::Continuous => "Continuous",
            GridView::ByMonth => "Separated by Month",
            GridView::ByDate => "Separated by Date",
        });
        let transitions = TRANSITIONS.map(|c| match c.1 {
            T::Slide => "Slide",
            T::Fade => "Fade",
        });
        let times = TRANSITION_MS.map(|ms| match ms {
            0 => "Off",
            120 => "Fast (120 ms)",
            180 => "Normal (180 ms)",
            250 => "Slow (250 ms)",
            _ => "",
        });
        assert_eq!(lists, [&styles[..], &views, &transitions, &times]);
    }
}
