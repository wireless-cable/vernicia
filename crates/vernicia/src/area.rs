//! The area of the library grid in its scrolled window: the date ruler, the grid view and the free borders.
//!
//! GtkGridView shares its full width between its columns, so a wider window makes the gaps between the pictures wider.
//! This widget gives it exactly the width of the columns that fit. The rest goes to the two borders. It does this in
//! the layout itself, so no frame shows other gaps. The scrolled window keeps the full width, so its scrollbar is at
//! the edge and a wheel over a border scrolls. The area passes the scroll of the scrolled window to the grid view.
//!
//! A drag of the ruler scrolls the grid (VIEW-007). A small label next to the ruler then shows the full date.
//!
//! The views with sections (VIEW-008): by month and by date. GtkGridView has only full rows. In these views, it has
//! its own scroll position, so that it keeps the cells around the view, and this widget moves its cells to the
//! places of `vernicia_viewmodel::layout`. The position of the scrolled window then belongs to this widget. The
//! keys, the rubber band and the scroll to the focus use the places of GtkGridView, so this widget has its own ones.

use std::cell::{Cell, OnceCell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, prelude::*};
use gtk4 as gtk;
use vernicia_viewmodel::grid::{GridModel, columns};
use vernicia_viewmodel::layout::{Layout, Move};
use vernicia_viewmodel::ruler::Kind;

use crate::ruler::{Ink, Ruler};
use crate::thumb::{GAP, Thumb};

/// A drag of the ruler starts after this many pixels: a click or a tap never moves the grid.
const STILL: f64 = 2.0;

/// The columns and the position of the grid view in `room` pixels: the columns of `cell` pixels that fit, at most
/// `max`, with the same border at each side. `scale` is the scale of the monitor. At 125, 150, 175 and 200 % the position
/// is at a full pixel of the monitor, so all gaps are equal. Another scale can have no such position.
fn placed(room: i32, cell: i32, max: u32, scale: f64) -> (i32, i32) {
    let n = columns(room, cell).map_or(1, |n| n.min(max.max(1) as usize)) as i32;
    let border = ((room - n * cell) / 2).max(0);
    let full = |x: &i32| (f64::from(*x) * scale).fract().abs() < 1e-6;
    let x = (0..4).map(|d| border - d).find(|x| *x >= 0 && full(x));
    (n, x.unwrap_or(border))
}

/// The move of the focus for a key. The arrows follow the direction of the text.
fn move_for(key: gdk::Key, rtl: bool) -> Option<Move> {
    use gdk::Key as K;
    let side = |back: bool| {
        if back == rtl {
            Move::Forward
        } else {
            Move::Back
        }
    };
    Some(match key {
        K::Left | K::KP_Left => side(true),
        K::Right | K::KP_Right => side(false),
        K::Up | K::KP_Up => Move::Up,
        K::Down | K::KP_Down => Move::Down,
        K::Page_Up | K::KP_Page_Up => Move::PageUp,
        K::Page_Down | K::KP_Page_Down => Move::PageDown,
        K::Home | K::KP_Home => Move::First,
        K::End | K::KP_End => Move::Last,
        _ => return None,
    })
}

/// This near to an edge of the view, a rubber band scrolls it. GTK has the same number.
const EDGE: f64 = 30.0;

/// The rubber band of a view with sections. `x` counts from the left side of the grid view.
#[derive(Debug, Clone, Copy)]
struct Band {
    /// The start: `x`, and `y` from the top of the first row.
    start: (f64, f64),
    /// The pointer: `x`, and `y` in the view.
    pointer: (f64, f64),
}

mod imp {
    use super::*;

    #[derive(glib::Properties)]
    #[properties(wrapper_type = super::GridArea)]
    pub struct GridArea {
        #[property(get, construct_only)]
        pub grid: OnceCell<gtk::GridView>,
        #[property(get, set, nullable, override_interface = gtk::Scrollable)]
        hadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(get, set, nullable, override_interface = gtk::Scrollable)]
        vadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(get, set, override_interface = gtk::Scrollable)]
        hscroll_policy: Cell<gtk::ScrollablePolicy>,
        #[property(get, set, override_interface = gtk::Scrollable)]
        vscroll_policy: Cell<gtk::ScrollablePolicy>,
        pub ruler: Ruler,
        /// The columns that fit in the last layout.
        fits: Cell<u32>,
        /// The full date, only during a drag of the ruler.
        pub date: gtk::Label,
        /// The height of all rows at the press of the ruler, `None` when it is not pressed.
        pressed: Cell<Option<f64>>,
        moved: Cell<bool>,
        /// The way of the grid in the next layout, for this count of columns, because the items changed.
        pub way: Cell<Option<(f64, usize)>>,
        /// The view: [`Layout::split`].
        pub split: Cell<Option<Kind>>,
        /// The scroll position of the grid view in a view with sections.
        inner: gtk::Adjustment,
        /// The places of the items in the last layout.
        pub last: RefCell<Option<Layout>>,
        /// The item that a new layout keeps in its place: the scroll position, the item and its distance from the top. A
        /// row of changes keeps one item until the next scroll.
        pub kept: Cell<Option<(f64, usize, f64)>>,
        /// The next layout shows the full cell at this position.
        pub shows: Cell<Option<u32>>,
        pub rubber: OnceCell<gtk::GestureDrag>,
        /// Keeps a finger from the selection. It gets each event before the gestures of a rubber band.
        pub touch: OnceCell<gtk::GestureDrag>,
        /// The item that has the focus in the grid view, also when another widget has the one of the window.
        pub focus_pos: Cell<Option<u32>>,
        /// The window had a widget with the focus before the last change of it.
        pub had_focus: Cell<bool>,
        /// The left side of the first column in the last layout.
        pub left: Cell<i32>,
        pub(super) band: Cell<Option<Band>>,
        /// The scroll position of the scrolled window with the handler for the views with sections.
        moved_by: RefCell<Option<(gtk::Adjustment, glib::SignalHandlerId)>>,
        /// The layout of a view with sections runs.
        placing: Cell<bool>,
    }

    impl Default for GridArea {
        fn default() -> Self {
            Self {
                grid: OnceCell::new(),
                hadjustment: RefCell::default(),
                vadjustment: RefCell::default(),
                hscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                vscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                ruler: Ruler::new(),
                fits: Cell::default(),
                date: gtk::Label::builder()
                    .css_classes(["osd", "grid-ruler-date"])
                    .visible(false)
                    .build(),
                pressed: Cell::default(),
                moved: Cell::default(),
                way: Cell::default(),
                split: Cell::default(),
                inner: gtk::Adjustment::default(),
                last: RefCell::default(),
                kept: Cell::default(),
                shows: Cell::default(),
                rubber: OnceCell::new(),
                touch: OnceCell::new(),
                focus_pos: Cell::default(),
                had_focus: Cell::default(),
                left: Cell::default(),
                band: Cell::default(),
                moved_by: RefCell::default(),
                placing: Cell::default(),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GridArea {
        const NAME: &'static str = "VerniciaGridArea";
        type Type = super::GridArea;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);
    }

    #[glib::derived_properties]
    impl ObjectImpl for GridArea {
        fn constructed(&self) {
            self.parent_constructed();
            let (obj, grid) = (self.obj(), self.grid());
            self.ruler.set_parent(&*obj);
            grid.set_parent(&*obj);
            // The last child is on top.
            self.date.set_parent(&*obj);
            self.bind_ruler();
            self.bind_keys();
            self.bind_band();
            for p in ["hadjustment", "hscroll-policy", "vscroll-policy"] {
                obj.bind_property(p, grid, p).build();
            }
            obj.connect_vadjustment_notify(|a| {
                a.imp().give_position();
                let Some(adj) = a.vadjustment() else { return };
                let area = a.downgrade();
                let moved = adj.connect_value_changed(move |_| {
                    let area = area.upgrade().filter(|a| a.imp().split.get().is_some());
                    // The layout itself sets the position too.
                    if let Some(a) = area.filter(|a| !a.imp().placing.get()) {
                        a.queue_allocate();
                    }
                });
                if let Some((old, id)) = a.imp().moved_by.replace(Some((adj, moved))) {
                    old.disconnect(id);
                }
            });
        }

        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for GridArea {
        /// The focus goes to the item that had it. When there is none, it goes to the first full row in view, because
        /// GTK would go to the first item.
        fn focus(&self, direction: gtk::DirectionType) -> bool {
            let value = self.obj().vadjustment().map_or(0.0, |a| a.value());
            if let (None, Some(l)) = (self.focus_pos.get(), &*self.last.borrow())
                && !l.is_empty()
            {
                self.focus_still(l.first_full(value) as u32);
            }
            self.parent_focus(direction)
        }

        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            // The grid view scrolls, so its height for a width does not matter.
            let (min, nat, _, _) = self.grid().measure(orientation, -1);
            let ruler = match orientation {
                gtk::Orientation::Horizontal => self.ruler_width(),
                _ => 0,
            };
            (min + ruler, nat + ruler, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            let (obj, grid, ruler) = (self.obj(), self.grid(), self.ruler_width());
            let (room, cell) = (width - ruler, self.cell());
            let surface = obj.native().and_then(|n| n.surface());
            let scale = surface.map_or(1.0, |s| s.scale());
            let (n, border) = placed(room, cell, grid.max_columns(), scale);
            let (at, x) = match obj.direction() {
                gtk::TextDirection::Rtl => (room, border),
                _ => (0, ruler + border),
            };
            let moved = |x: i32| {
                Some(gsk::Transform::new().translate(&graphene::Point::new(x as f32, 0.0)))
            };
            self.left.set(x);
            self.ruler.allocate(ruler, height, -1, moved(at));
            let least = grid.measure(gtk::Orientation::Horizontal, -1).0;
            let across = (n * cell).max(least);
            let model = self.ruler.model().filter(|_| cell > 0);
            let layout = model.map(|m| m.layout(n as usize, f64::from(cell)));
            if let Some(l) = layout.clone().filter(|l| l.split.is_some()) {
                self.place_sections(l, across, height, x);
            } else {
                let adj = grid.vadjustment().filter(|_| cell > 0);
                let page = f64::from(height);
                let place = adj.as_ref().zip(layout.as_ref());
                let place = place.and_then(|(a, l)| {
                    let place = self.place_of_way(a.value(), l, page)?;
                    Some(self.with_shown(place, l, page))
                });
                // Without a new place, GTK itself shows the cell.
                self.shows.set(None);
                grid.allocate(across, height, -1, moved(x));
                // GTK keeps the place of an item somewhere in the view, and only its layout knows the new rows. So the
                // position comes now, and the second layout is in the same frame.
                if let (Some(place), Some(adj)) = (place, adj)
                    && adj.value() != place
                {
                    adj.set_value(place);
                    grid.allocate(across, height, -1, moved(x));
                }
            }
            self.last.replace(layout);
            if self.date.is_visible() {
                let size = self.date.preferred_size().1;
                let (w, h) = (size.width(), size.height());
                let y = self.ruler.current().map_or(0.0, |(y, _)| y);
                let y = (y as i32 - h / 2).min(height - h).max(0);
                let x = if at == 0 { ruler } else { room - w };
                let place = graphene::Point::new(x as f32, y as f32);
                let place = gsk::Transform::new().translate(&place);
                self.date.allocate(w, h, -1, Some(place));
            }
            self.fit(room, cell);
        }

        /// The lines of the dates are under the cells, in the gaps of the pictures. The rubber band is on top.
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.damage_all(snapshot);
            self.draw_lines(snapshot);
            self.parent_snapshot(snapshot);
            let (Some(b), Some(adj)) = (self.band.get(), self.obj().vadjustment()) else {
                return;
            };
            let left = f64::from(self.left.get());
            let (x, y) = (b.start.0.min(b.pointer.0), b.start.1 - adj.value());
            let (w, h) = (b.pointer.0 - b.start.0, b.pointer.1 - y);
            let place = |v: f64| v as f32;
            let rect = graphene::Rect::new(
                place(left + x),
                place(y.min(b.pointer.1)),
                place(w.abs()),
                place(h.abs()),
            );
            let color = self.ruler.imp().color(Ink::Accent);
            snapshot.append_color(&color.with_alpha(0.25), &rect);
            let edge = gsk::RoundedRect::from_rect(rect, 0.0);
            snapshot.append_border(&edge, &[1.0; 4], &[color; 4]);
        }
    }

    impl ScrollableImpl for GridArea {}

    impl GridArea {
        /// Makes the area one changed rectangle in a step of a scroll. The renderer goes through all cells once for each
        /// changed rectangle, and without this each text of the ruler is one. It compares only the opacity and the bounds of
        /// this node, and the node shows nothing.
        fn damage_all(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let Some(adj) = obj.vadjustment() else { return };
            snapshot.push_opacity(0.25 + (adj.value() / 4096.0).fract() / 2.0);
            let corner = |x: i32, y: i32| graphene::Rect::new(x as f32, y as f32, 1.0, 1.0);
            for r in [corner(0, 0), corner(obj.width() - 1, obj.height() - 1)] {
                snapshot.append_color(&gdk::RGBA::TRANSPARENT, &r);
            }
            snapshot.pop();
        }

        pub fn grid(&self) -> &gtk::GridView {
            self.grid.get().expect("the template sets the grid")
        }

        /// The scrolled window and the grid view have one scroll position in the continuous view, and two in a view
        /// with sections.
        pub fn give_position(&self) {
            let own = self.split.get().map(|_| self.inner.clone());
            let adj = own.or_else(|| self.obj().vadjustment());
            self.grid().set_vadjustment(adj.as_ref());
        }

        /// The layout of the grid view in a view with sections: `width` pixels wide at `x`, in a view of `height` pixels.
        fn place_sections(&self, layout: Layout, width: i32, height: i32, x: i32) {
            let (grid, Some(adj)) = (self.grid(), self.obj().vadjustment()) else {
                return;
            };
            let (page, row) = (f64::from(height), layout.row);
            let mut value = adj.value();
            if let Some(place) = self.place_of_way(value, &layout, page) {
                value = place;
                self.kept.set(None);
            } else if let Some(old) = self.last.borrow().as_ref()
                && (old.columns, old.row) != (layout.columns, row)
                && value > 0.0
                && layout.height() > 0.0
            {
                let kept = self.kept.get().filter(|k| k.0 == value);
                let (_, pos, below) = kept.unwrap_or_else(|| {
                    let pos = old.first_full(value);
                    (value, pos, old.place(pos).0 - value)
                });
                value = layout.keep(pos, below, page).round();
                self.kept.set(Some((value, pos, below)));
            }
            value = self.with_shown(value, &layout, page);
            let upper = layout.height().max(page);
            value = value.clamp(0.0, upper - page);
            // GTK keeps the cells around its own view. This view starts at the first row in view, and it has the height of
            // two more rows: a row here can start in the middle of a row of GTK.
            let first = layout.row_at(value);
            let inside = match layout.height() > 0.0 {
                true => (value - layout.place(first).0).clamp(0.0, row),
                false => 0.0,
            };
            let own = (first / layout.columns) as f64 * row + inside;
            let tall = height + 2 * row as i32;
            let to = |x: f64, y: f64| {
                let point = graphene::Point::new(x as f32, y as f32);
                Some(gsk::Transform::new().translate(&point))
            };
            // The first layout can still have the rows of the old items, or go to the item with the focus.
            for _ in 0..3 {
                self.inner.set_value(own);
                grid.allocate(width, tall, -1, to(f64::from(x), 0.0));
                let end = self.inner.upper() - self.inner.page_size();
                if (self.inner.value() - own.min(end.max(0.0))).abs() < 1.0 {
                    break;
                }
            }
            let rtl = self.obj().direction() == gtk::TextDirection::Rtl;
            let cells = std::iter::successors(grid.first_child(), |c| c.next_sibling());
            for cell in cells.filter(|c| c.is_child_visible()) {
                let position = Thumb::of_cell(&cell).and_then(|t| t.position());
                let Some(pos) = position.filter(|&p| (p as usize) < layout.len()) else {
                    continue;
                };
                let (y, column) = layout.place(pos as usize);
                let column = if rtl {
                    layout.columns - 1 - column
                } else {
                    column
                };
                // At a full pixel, as GtkGridView has it.
                let place = to(column as f64 * row, y - value.trunc());
                cell.allocate(row as i32, row as i32, -1, place);
            }
            self.placing.set(true);
            adj.configure(value, 0.0, upper, page * 0.1, page * 0.9, page);
            self.placing.set(false);
        }

        /// The scroll position nearest to `value` with the full cell that must show, when there is one.
        fn with_shown(&self, value: f64, layout: &Layout, page: f64) -> f64 {
            let shows = self.shows.take().map(|pos| pos as usize);
            match shows.filter(|&pos| pos < layout.len()) {
                Some(pos) => {
                    let y = layout.place(pos).0;
                    // The top of a cell that is taller than the view.
                    value.max(y + layout.row - page).min(y)
                }
                None => value,
            }
        }

        /// The scroll position `value` after a change of the items or of the view, when this is the first layout
        /// after it. The way is for the columns of before. With other columns now, the first full row of there stays
        /// at its place.
        fn place_of_way(&self, value: f64, layout: &Layout, page: f64) -> Option<f64> {
            let (way, columns) = self.way.take()?;
            let value = value + way;
            if columns == layout.columns || value <= 0.0 || layout.is_empty() {
                return Some(value);
            }
            let old = self.ruler.model()?.layout(columns, layout.row);
            let pos = old.first_full(value);
            Some(layout.keep(pos, old.place(pos).0 - value, page).round())
        }

        /// The lines of the dates through the grid (VIEW-009).
        fn draw_lines(&self, snapshot: &gtk::Snapshot) {
            let (last, Some(adj)) = (self.last.borrow(), self.obj().vadjustment()) else {
                return;
            };
            let Some(l) = last.as_ref() else { return };
            // GtkGridView draws its rows at full pixels.
            let value = adj.value().trunc();
            let (lines, steps) = l.lines(value, adj.page_size());
            let (width, left) = (self.obj().width() as f32, self.left.get() as f32);
            let (row, all) = (l.row as f32, l.columns as f32 * l.row as f32);
            let rtl = self.obj().direction() == gtk::TextDirection::Rtl;
            let x = |column: usize| match rtl {
                true => left + all - column as f32 * row,
                false => left + column as f32 * row,
            };
            // From the ruler.
            let edge = self.ruler_width() as f32;
            let edge = if rtl { width - edge } else { edge };
            let ruler = self.ruler.imp();
            let zero = graphene::Rect::new(0.0, 0.0, width, self.obj().height() as f32);
            snapshot.push_clip(&zero);
            for s in steps {
                let (y, end) = ((s.y - value) as f32, (s.end - value) as f32);
                ruler.stroke(snapshot, s.kind, false, x(s.at), (y - 1.0, end + 1.0));
            }
            for l in lines {
                let from = if l.from == 0 { edge } else { x(l.from) };
                let (a, b) = (from.min(x(l.to)), from.max(x(l.to)));
                ruler.stroke(snapshot, l.kind, true, (l.y - value) as f32, (a, b));
            }
            snapshot.pop();
        }

        /// The position of the item with the focus.
        pub fn focused(&self) -> Option<u32> {
            let focus = self.obj().root()?.focus()?;
            let cell = focus.parent()? == *self.grid().upcast_ref::<gtk::Widget>();
            cell.then(|| Thumb::of_cell(&focus)?.position())?
        }

        /// The keys that move the focus in a view with sections. They select as the keys of GtkGridView: a plain key
        /// selects one item, Shift all items from the last plain key on, and Ctrl moves only the focus.
        fn bind_keys(&self) {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let area = self.obj().downgrade();
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(area) = area.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if state.contains(gdk::ModifierType::SHIFT_MASK)
                    && let Some(pos) = area.imp().focused()
                {
                    area.imp().range_from(pos);
                }
                if area.imp().split.get().is_none() {
                    return glib::Propagation::Proceed;
                }
                let rtl = area.direction() == gtk::TextDirection::Rtl;
                let alt = state.contains(gdk::ModifierType::ALT_MASK);
                let to = move_for(key, rtl).filter(|_| !alt);
                let (Some(to), Some(from)) = (to, area.imp().focused()) else {
                    return glib::Propagation::Proceed;
                };
                let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
                area.imp().go(from, to, ctrl, shift);
                glib::Propagation::Stop
            });
            self.grid().add_controller(keys);

            // Before the click gesture of the cell.
            let click = gtk::GestureClick::new();
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let area = self.obj().downgrade();
            click.connect_pressed(move |g, _, x, y| {
                let shift = g
                    .current_event_state()
                    .contains(gdk::ModifierType::SHIFT_MASK);
                let Some(area) = area.upgrade().filter(|_| shift) else {
                    return;
                };
                let grid = area.imp().grid();
                let at = grid.pick(x, y, gtk::PickFlags::DEFAULT);
                let grid: &gtk::Widget = grid.upcast_ref();
                let cell = std::iter::successors(at, |w| w.parent())
                    .find(|w| w.parent().as_ref() == Some(grid));
                if let Some(pos) = cell.and_then(|c| Thumb::of_cell(&c)?.position()) {
                    area.imp().range_from(pos);
                }
            });
            self.grid().add_controller(click);
        }

        /// With no selection, the next range with Shift goes from `pos`. GTK keeps the start of a range when the selection
        /// goes, for example at a trash or at a new order. The range then takes items that the user did not choose. Only
        /// the key or the click knows the right start: the view can scroll between the end of the selection and this event.
        fn range_from(&self, pos: u32) {
            let model = self.grid().model();
            if model.is_some_and(|m| m.selection().is_empty()) {
                self.set_start(pos);
            }
        }

        /// The next range with Shift goes from `pos`. The selection stays.
        fn set_start(&self, pos: u32) {
            // Only this action sets the start. The second call takes back the change of the selection.
            for _ in 0..2 {
                let _ = self
                    .grid()
                    .activate_action("list.select-item", Some(&(pos, true, false).to_variant()));
            }
        }

        /// A rubber band starts at `x` in the grid view and at `y` from the top of the first row. GTK keeps the start of a
        /// range then, and a press between the cells also keeps the focus. Both can be far out of view, so both go to the
        /// item at this place. The view stays.
        fn start_band(&self, x: f64, y: f64) {
            let last = self.last.borrow().clone();
            // After a new order, the places are not right before the next layout.
            let items = self.grid().model().map_or(0, |m| m.n_items() as usize);
            if let Some(l) = last.filter(|l| !l.is_empty() && l.len() == items) {
                let pos = l.near(y, self.across(&l, x)) as u32;
                self.set_start(pos);
                self.focus_still(pos);
                self.grid().grab_focus();
                self.shows.set(None);
            }
        }

        /// Gives the focus in the grid view to the item at `pos`. The view stays.
        pub fn focus_still(&self, pos: u32) {
            self.focus_pos.set(Some(pos));
            let still = gtk::ScrollInfo::new();
            still.set_enable_vertical(false);
            self.grid()
                .scroll_to(pos, gtk::ListScrollFlags::FOCUS, Some(still));
        }

        /// The place `x` of the grid view in cells from the first column.
        fn across(&self, l: &Layout, x: f64) -> f64 {
            match self.obj().direction() {
                gtk::TextDirection::Rtl => l.columns as f64 - x / l.row,
                _ => x / l.row,
            }
        }

        fn go(&self, from: u32, to: Move, ctrl: bool, shift: bool) {
            let grid = self.grid();
            let model = grid.model();
            let arrow = matches!(to, Move::Back | Move::Forward | Move::Up | Move::Down);
            // As in GTK, an arrow key first selects an item that has only the focus. The other keys always go.
            let first = arrow && !ctrl && model.is_some_and(|m| !m.is_selected(from));
            let page = f64::from(self.obj().height());
            let next = match (first, &*self.last.borrow()) {
                (false, Some(l)) if l.len() > from as usize => l.go(from as usize, to, page),
                _ => from as usize,
            };
            // At an end, an arrow key and a page key keep the selection. Home and End select their item.
            let next = next as u32;
            if next == from && !first && !matches!(to, Move::First | Move::Last) {
                return;
            }
            self.focus(next);
            if shift || !ctrl {
                let select = (next, ctrl, shift).to_variant();
                let _ = grid.activate_action("list.select-item", Some(&select));
            }
        }

        /// Gives the focus to the cell of the item at `pos` and shows it.
        pub fn focus(&self, pos: u32) {
            self.focus_pos.set(Some(pos));
            self.grid()
                .scroll_to(pos, gtk::ListScrollFlags::FOCUS, None);
            self.show(pos);
        }

        /// Scrolls so that the full cell at `pos` is in view. The next layout does it, because the columns and the
        /// view can change before it.
        pub fn show(&self, pos: u32) {
            self.shows.set(Some(pos));
            // GTK moved its own view to the cell.
            self.obj().queue_allocate();
        }

        /// The rubber band of a view with sections, as the one of GtkGridView. In the continuous view, it only finds
        /// the start of the one of GtkGridView, which then cancels this gesture.
        fn bind_band(&self) {
            let drag = gtk::GestureDrag::new();
            let area = self.obj().downgrade();
            drag.connect_drag_update(move |g, dx, dy| {
                let (Some(area), Some((x, y))) = (area.upgrade(), g.start_point()) else {
                    return;
                };
                // A finger scrolls.
                let touch = g.current_sequence().is_some();
                let imp = area.imp();
                let Some(adj) = area.vadjustment().filter(|_| !touch) else {
                    return;
                };
                let pointer = (x + dx, y + dy);
                let start = match imp.band.get() {
                    Some(b) => b.start,
                    None if !area.drag_check_threshold(0, 0, dx as i32, dy as i32) => return,
                    None => {
                        imp.start_band(x, y + adj.value());
                        if imp.split.get().is_none() {
                            return;
                        }
                        g.set_state(gtk::EventSequenceState::Claimed);
                        area.add_tick_callback(|a, _| a.imp().scroll_band());
                        (x, y + adj.value())
                    }
                };
                imp.band.set(Some(Band { start, pointer }));
                area.queue_draw();
            });
            let area = self.obj().downgrade();
            drag.connect_drag_end(move |g, _, _| {
                if let Some(area) = area.upgrade() {
                    area.imp().select_band(g.current_event_state());
                }
            });
            let area = self.obj().downgrade();
            drag.connect_cancel(move |_, _| {
                if let Some(area) = area.upgrade() {
                    area.imp().drop_band();
                }
            });
            self.grid().add_controller(drag.clone());
            let _ = self.rubber.set(drag);
        }

        /// Ends the rubber band and its gesture: the places are not the ones of its start.
        pub fn end_band(&self) {
            if let Some(g) = self.rubber.get().filter(|_| self.band.get().is_some()) {
                g.reset();
            }
            self.drop_band();
        }

        pub fn drop_band(&self) {
            if self.band.take().is_some() {
                self.obj().queue_draw();
            }
        }

        /// Each frame of a rubber band: near an edge, the view scrolls.
        fn scroll_band(&self) -> glib::ControlFlow {
            let (Some(b), Some(adj)) = (self.band.get(), self.obj().vadjustment()) else {
                return glib::ControlFlow::Break;
            };
            let (y, end) = (b.pointer.1, f64::from(self.obj().height()));
            let over = (y - (end - EDGE)).max(0.0) - (EDGE - y).max(0.0);
            if over != 0.0 {
                adj.set_value((adj.value() + over / 3.0).round());
            }
            glib::ControlFlow::Continue
        }

        /// The end of a rubber band selects its items. Ctrl adds them, Shift takes them away, and both change each one.
        fn select_band(&self, state: gdk::ModifierType) {
            let (last, band) = (self.last.borrow().clone(), self.band.get());
            self.drop_band();
            let (Some(l), Some(b), Some(adj)) = (last, band, self.obj().vadjustment()) else {
                return;
            };
            let Some(model) = self.grid().model() else {
                return;
            };
            let sorted = |a: f64, b: f64| (a.min(b), a.max(b));
            let rows = sorted(b.start.1, b.pointer.1 + adj.value());
            let across = |x: f64| self.across(&l, x);
            let hit = gtk::Bitset::new_empty();
            for r in l.inside(rows, sorted(across(b.start.0), across(b.pointer.0))) {
                hit.add_range(r.start as u32, r.len() as u32);
            }
            let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
            let (selected, mask) = match (ctrl, shift) {
                (false, false) => {
                    let all = gtk::Bitset::new_range(0, model.n_items());
                    (hit, all)
                }
                (true, false) => (hit.copy(), hit),
                (false, true) => (gtk::Bitset::new_empty(), hit),
                (true, true) => {
                    let other = hit.copy();
                    other.subtract(&model.selection());
                    (other, hit)
                }
            };
            model.set_selection(&selected, &mask);
        }

        /// Connects the drag of the ruler with a button or a finger.
        fn bind_ruler(&self) {
            let drag = gtk::GestureDrag::new();
            let area = self.obj().downgrade();
            drag.connect_drag_begin(move |g, _, y| {
                // The claim keeps the finger from the scrolled window.
                // A second finger has no point here: after the first one goes, its place would move the grid.
                let first = g.point(g.current_sequence().as_ref()).is_some();
                let ours = first && area.upgrade().is_some_and(|a| a.imp().press(y));
                g.set_state(match ours {
                    true => gtk::EventSequenceState::Claimed,
                    false => gtk::EventSequenceState::Denied,
                });
            });
            let area = self.obj().downgrade();
            drag.connect_drag_update(move |g, _, dy| {
                if let (Some(a), Some((_, y))) = (area.upgrade(), g.start_point()) {
                    a.imp().drag(y + dy, dy);
                }
            });
            let area = self.obj().downgrade();
            drag.connect_end(move |_, _| {
                if let Some(a) = area.upgrade() {
                    a.imp().release();
                }
            });
            self.ruler.add_controller(drag);
        }

        fn press(&self, y: f64) -> bool {
            let Some(adj) = self.obj().vadjustment() else {
                return false;
            };
            if !self.ruler.press(y) {
                return false;
            }
            self.stop_swipe();
            self.pressed.set(Some(adj.upper()));
            self.moved.set(false);
            self.date.set_visible(true);
            self.show_date();
            true
        }

        /// Stops the motion after a swipe, as GTK does it.
        pub fn stop_swipe(&self) {
            if let Some(s) = self.obj().parent().and_downcast::<gtk::ScrolledWindow>() {
                s.set_kinetic_scrolling(false);
                s.set_kinetic_scrolling(true);
            }
        }

        /// Moves the grid to the pointer at `y`, `dy` from the press. The layout of the next frame uses only the last
        /// position, so a fast drag queues no old one.
        fn drag(&self, y: f64, dy: f64) {
            let (Some(upper), Some(adj)) = (self.pressed.get(), self.obj().vadjustment()) else {
                return;
            };
            if adj.upper() != upper {
                // Other items or other columns: the axis is not for them.
                self.release();
                return;
            }
            if !self.moved.get() && dy.abs() <= STILL {
                return;
            }
            self.moved.set(true);
            if let Some(v) = self.ruler.value_at(y) {
                adj.set_value(v.round());
                self.show_date();
            }
        }

        fn release(&self) {
            if self.pressed.take().is_some() {
                self.date.set_visible(false);
                self.ruler.release();
            }
        }

        fn show_date(&self) {
            if let Some((_, text)) = self.ruler.current() {
                self.date.set_text(&text);
                // The same text can have another place.
                self.obj().queue_allocate();
            }
        }

        pub fn ruler_width(&self) -> i32 {
            self.ruler.measure(gtk::Orientation::Horizontal, -1).0
        }

        /// The width of a cell, 0 when the grid view has none.
        pub fn cell(&self) -> i32 {
            let cell = self.grid().first_child();
            cell.map_or(0, |c| c.measure(gtk::Orientation::Horizontal, -1).0)
        }

        /// Sets `max-columns` to the columns that fit: GtkGridView keeps 30 rows of `max-columns` live cells, not of
        /// the real columns. Until then, a wider window shows the old columns with wider borders. One layout of the
        /// scrolled window can give two widths: with the scrollbar and then without it. Only the last one counts. Else
        /// each layout changes `max-columns` two times, and each change asks for a new layout, with no end.
        fn fit(&self, room: i32, cell: i32) {
            let Some(n) = columns(room, cell).map(|n| n as u32) else {
                return;
            };
            self.fits.set(n);
            if n != self.grid().max_columns() {
                // Not now: in the layout, GTK loses the request for a new layout.
                let area = self.obj().downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(a) = area.upgrade() {
                        a.imp().grid().set_max_columns(a.imp().fits.get());
                    }
                });
            }
        }
    }
}

glib::wrapper! {
    pub struct GridArea(ObjectSubclass<imp::GridArea>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl GridArea {
    pub fn ruler(&self) -> &Ruler {
        &self.imp().ruler
    }

    /// Shows the items of `model`.
    pub fn set_model(&self, model: &GridModel) {
        model.set_split(self.imp().split.get());
        self.imp().last.take();
        self.imp().focus_pos.set(None);
        self.ruler().set_model(model);
        self.queue_allocate();
    }

    /// VIEW-008: shows the view with this [`Layout::split`]. The first full row in view stays in view.
    pub fn set_split(&self, split: Option<Kind>) {
        let imp = self.imp();
        if let Some(m) = self.ruler().model() {
            m.set_split(split);
        }
        if imp.split.replace(split) == split {
            return;
        }
        imp.grid().set_enable_rubberband(split.is_none());
        imp.kept.set(None);
        imp.end_band();
        // GTK made its own gesture for a rubber band again. The last gesture gets each event first, so ours come after it.
        for g in [imp.rubber.get(), imp.touch.get()].into_iter().flatten() {
            imp.grid().remove_controller(g);
            imp.grid().add_controller(g.clone());
        }
        // The model has the place in the new view, also when the grid did not yet go to its place in a new order. GTK
        // sets a position to 0 when it gets it, so the place comes after that.
        imp.give_position();
        let place = self.ruler().model().and_then(|m| m.place());
        self.move_to(place);
        // In the continuous view, GTK also set the size of the page to 0. A key before the next layout then makes GTK
        // divide by it, and GTK follows no scroll until the one after the next.
        let page = f64::from(self.height());
        if let (Some(adj), Some(_), None) = (self.vadjustment(), place, split) {
            adj.configure(0.0, 0.0, page, 0.0, 0.0, page);
        }
    }

    /// Adds the gesture `touch` to the grid view, for each view of the grid the last one.
    pub fn add_touch(&self, touch: gtk::GestureDrag) {
        self.imp().grid().add_controller(touch.clone());
        let _ = self.imp().touch.set(touch);
    }

    /// The position of the item with the focus.
    #[cfg(all(test, feature = "uitest"))]
    pub fn focused(&self) -> Option<u32> {
        self.imp().focused()
    }

    #[cfg(all(test, feature = "uitest"))]
    pub fn has_band(&self) -> bool {
        self.imp().band.get().is_some()
    }

    #[cfg(all(test, feature = "uitest"))]
    pub fn cell_size(&self) -> i32 {
        self.imp().cell()
    }

    /// Gives the focus of the grid to the item at `pos` and shows it.
    pub fn focus_item(&self, pos: u32) {
        self.imp().focus(pos);
    }

    /// The place of the picture of the item at `pos` in the last layout. It can be out of view.
    pub fn picture_at(&self, pos: u32) -> Option<graphene::Rect> {
        let last = self.imp().last.borrow();
        let l = last.as_ref().filter(|l| (pos as usize) < l.len())?;
        let (y, column) = l.place(pos as usize);
        let column = match self.direction() {
            gtk::TextDirection::Rtl => l.columns - 1 - column,
            _ => column,
        };
        let x = f64::from(self.imp().left.get()) + column as f64 * l.row;
        let y = y - self.vadjustment()?.value().trunc();
        let (size, edge) = ((l.row - f64::from(GAP)) as f32, (GAP / 2) as f32);
        Some(graphene::Rect::new(
            x as f32 + edge,
            y as f32 + edge,
            size,
            size,
        ))
    }

    /// Selects only the item at `pos`. A range with Shift then goes from it: GTK keeps its own start of a range, and a
    /// change of the selection model alone does not move it.
    pub fn select_only(&self, pos: u32) {
        let select = (pos, false, false).to_variant();
        let grid = self.imp().grid();
        let _ = grid.activate_action("list.select-item", Some(&select));
    }

    /// The window has another widget with the focus. GTK shows a cell that gets the focus with its own places. When the
    /// widget with the focus goes, for example the cell of a photo in the trash, GTK gives the focus to another cell.
    /// The user did not move it then, so the view stays.
    pub fn focus_moved(&self) {
        let imp = self.imp();
        let focus = self.root().and_then(|r| r.focus());
        let moved = imp.had_focus.replace(focus.is_some());
        if let Some(pos) = imp.focused() {
            imp.focus_pos.set(Some(pos));
            if moved {
                imp.show(pos);
            }
        }
    }

    /// Before a new order: the item with the focus in the grid view, and if it has the focus of the window.
    pub fn focus_before(&self) -> Option<(u32, bool)> {
        let imp = self.imp();
        Some((imp.focus_pos.get()?, imp.focused().is_some()))
    }

    /// After a new order: the item with the focus is now at `pos`, or it `went` and the item at `pos` gets the focus.
    /// Else GTK gives it to the first item. When this item has no cell, GTK also selects it, and the next Delete
    /// would take it.
    pub fn keep_focus(&self, pos: Option<u32>, inside: bool, went: bool) {
        let imp = self.imp();
        imp.focus_pos.set(pos);
        if let Some(pos) = pos.filter(|_| went) {
            let shows = imp.shows.get();
            imp.focus_still(pos);
            if inside {
                imp.grid().grab_focus();
            }
            imp.shows.set(shows);
        }
    }

    /// The scroll position after the next layout.
    pub fn next_value(&self, adj: &gtk::Adjustment) -> f64 {
        adj.value() + self.imp().way.get().map_or(0.0, |(way, _)| way)
    }

    /// The next layout moves the grid to `place` (`GridModel::place`): the items or the view changed. A scroll before
    /// this layout adds to it. A motion after a swipe would go back to the old position, so it stops.
    pub fn move_to(&self, place: Option<(f64, usize)>) {
        let imp = self.imp();
        let Some(adj) = self.vadjustment() else {
            return;
        };
        imp.end_band();
        imp.shows.set(None);
        // The way of an order before this one can still be open: the model already counts it.
        imp.way.set(place.map(|(v, n)| (v - adj.value(), n)));
        if place.is_some_and(|(v, _)| v != adj.value()) {
            imp.stop_swipe();
        }
        self.queue_allocate();
    }

    /// The full date next to the pressed ruler.
    #[cfg(all(test, feature = "uitest"))]
    pub fn date_shown(&self) -> Option<String> {
        let date = &self.imp().date;
        date.is_visible().then(|| date.text().into())
    }

    /// The columns that fit when this widget is `width` pixels wide. `None` with no cell or no width.
    pub fn columns_in(&self, width: i32) -> Option<u32> {
        let imp = self.imp();
        columns(width - imp.ruler_width(), imp.cell()).map(|n| n as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::placed;
    use crate::thumb::{GAP, cell_size};

    /// At each width, the columns that fit show, and the rest is in two equal borders. A wider window makes only the
    /// borders wider until one more column fits.
    #[test]
    fn the_borders_share_the_rest() {
        let cell = 152;
        let mut last = 1;
        for room in cell..4000 {
            let (n, left) = placed(room, cell, 1000, 1.0);
            let right = room - left - n * cell;
            assert!(
                n * cell <= room && (n + 1) * cell > room,
                "{room}: {n} columns"
            );
            assert!(
                (0..=1).contains(&(right - left)),
                "{room}: {left} and {right}"
            );
            assert!(
                n == last || (n == last + 1 && left == 0),
                "{room}: {last} to {n}"
            );
            last = n;
        }
        assert_eq!(last, 26);
    }

    #[test]
    fn few_columns_stay_in_the_middle() {
        assert_eq!(placed(1000, 100, 4, 1.0), (4, 300));
        // No cell yet, and a window with less width than one cell.
        assert_eq!(placed(1000, 0, 4, 1.0).0, 1);
        assert_eq!(placed(90, 100, 4, 1.0), (1, 0));
    }

    /// Each picture has the same size and each gap has the same size in pixels of the display, at each text size and
    /// at each usual scale: the cells start at full pixels.
    #[test]
    fn a_scale_gives_equal_gaps() {
        for tenth in 80..400 {
            let cell = cell_size(tenth as f32 / 10.0);
            assert!((cell - tenth - GAP).abs() <= 2, "{cell} for {tenth}");
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0] {
                for room in [cell, 777, 1001, 1280, 1919, 3840] {
                    let (n, x) = placed(room.max(cell), cell, 1000, scale);
                    for c in 0..n {
                        let edge = f64::from(x + c * cell) * scale;
                        assert_eq!(edge.fract(), 0.0, "{scale} {room} {c}");
                    }
                }
            }
        }
    }
}
