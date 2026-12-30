//! The metadata panel of the viewer (VIEW-022): cards with a caption and a value in each row, and the action that hides and
//! shows the panel. The view model gives the texts.

use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_viewmodel::viewer::{self, Card};

use crate::{App, preferences};

/// Copies `cards` into the lists of `panel`, by place. The rows stay from picture to picture, so a step changes only the
/// texts that differ. A row with no value and a list with no row do not show, and they keep no old text. `copy`: the user
/// can select the values.
pub fn show(panel: &gtk::Box, cards: &[Card], copy: bool) {
    let lists = std::iter::successors(panel.first_child(), |w| w.next_sibling());
    for (i, list) in lists
        .filter_map(|w| w.downcast::<gtk::ListBox>().ok())
        .enumerate()
    {
        let lines = cards.get(i).map_or(&[][..], Vec::as_slice);
        let mut shows = false;
        for at in 0.. {
            let old = list.row_at_index(at).and_downcast::<adw::ActionRow>();
            let line = lines.get(at as usize);
            let row = match old {
                Some(row) => row,
                None if line.is_some() => {
                    let row = adw::ActionRow::builder().css_classes(["property"]).build();
                    list.append(&row);
                    row
                }
                None => break,
            };
            let (caption, value) = line.map_or(("", ""), |(c, v)| (*c, v.as_str()));
            // A file name can have `<` or `&`.
            row.set_use_markup(false);
            row.set_subtitle_selectable(copy);
            row.set_title(caption);
            row.set_subtitle(value);
            row.set_visible(!value.is_empty());
            shows |= !value.is_empty();
        }
        list.set_visible(shows);
    }
}

/// Makes the action that hides and shows the panel. The settings file keeps its state.
pub fn bind(app: &Rc<App>) {
    let on = app.settings.borrow().viewer_details;
    app.ui.viewer_panel_scroll.set_visible(on);
    let a = Rc::downgrade(app);
    let action = gio::ActionEntry::builder(viewer::DETAILS)
        .state(on.to_variant())
        .change_state(move |_: &adw::ApplicationWindow, action, state| {
            let (app, on) = (a.upgrade(), state.and_then(|s| s.get::<bool>()));
            if let (Some(app), Some(on)) = (app, on) {
                action.set_state(&on.to_variant());
                set(&app, on);
            }
        })
        .build();
    app.ui.window.add_action_entries([action]);
}

fn set(app: &Rc<App>, on: bool) {
    let ui = &app.ui;
    let panel = &ui.viewer_panel_scroll;
    if app.settings.borrow().viewer_details == on {
        return;
    }
    ui.motion.end();
    let focus = gtk::prelude::RootExt::focus(&ui.window);
    // GTK gives the focus of a hidden widget to any other one, for example to a button.
    if !on && focus.is_some_and(|f| f.is_ancestor(panel)) {
        ui.viewer_picture.grab_focus();
    }
    // The session bus can set the state too, also on the full screen, which has no panel.
    panel.set_visible(on && !app.full.is_on());
    app.settings.borrow_mut().viewer_details = on;
    preferences::save(app);
}
