//! The area of the library grid in its scrolled window: the date ruler, the grid view and the free borders.
//!
//! GtkGridView shares its full width between its columns, so a wider window makes the gaps between the pictures wider.
//! This widget gives it exactly the width of the columns that fit. The rest goes to the two borders. It does this in
//! the layout itself, so no frame shows other gaps. The scrolled window keeps the full width, so its scrollbar is at
//! the edge and a wheel over a border scrolls. The area passes the scroll of the scrolled window to the grid view.
//!
//! A drag of the ruler scrolls the grid (VIEW-007). A small label next to the ruler then shows the full date.
//!
//! The views with sections (VIEW-008) are by month and by date, and GtkGridView has only full rows. There, it has
//! its own scroll position, so that it keeps the cells around the view, and this widget moves its cells to the
//! places of `vernicia_viewmodel::layout`. The position of the scrolled window then belongs to this widget. The
//! keys, the rubber band and the scroll to the focus use the places of GtkGridView, so this widget has its own ones.
//!
//! The library does this in the continuous view too ([`GridArea::set_own`]): GtkGridView starts its scroll position at 0,
//! and the row over the top of the library (VIEW-017) needs a start above it.

use std::cell::{Cell, OnceCell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, prelude::*};
use gtk4 as gtk;
use vernicia_viewmodel::grid::{GridModel, columns};
use vernicia_viewmodel::layout::{Hold, Layout, Move};
use vernicia_viewmodel::ruler::Kind;

use crate::ruler::{Ink, Ruler};
use crate::thumb::{self, GAP, Thumb};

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

/// GtkGridView makes at most this many rows of `max-columns` cells for its view.
const ROWS: u32 = 30;

/// The `max-columns` for `n` columns of cells of `cell` pixels: more than `n` when more than [`ROWS`] rows are in a view of
/// `height` pixels. The grid view then has more cells, and as many columns as fit. A view with sections has two more rows
/// (`place_sections`), and a row can be in view in part.
fn max_columns(n: u32, height: i32, cell: i32) -> u32 {
    let rows = height / cell.max(1) + 4;
    n.max((n * rows as u32).div_ceil(ROWS))
}

/// VIEW-018: what stays in its place at a new size of the pictures.
#[derive(Debug, Clone, Copy)]
pub struct Held {
    hold: Hold,
    /// The pointer, `None` for the picture with the focus or the middle of the view.
    at: Option<(f64, f64)>,
    /// The first frame that has the new size, and the scroll position in it. A row of sizes keeps one picture until the next
    /// scroll.
    set: Option<(i64, f64)>,
}

/// This near to an edge of the view, a rubber band scrolls it. GTK has the same number.
const EDGE: f64 = 30.0;

/// This near to an edge of the view, a finger that selects scrolls it. A finger does not go past the edge of a screen.
const TOUCH_EDGE: f64 = 72.0;

/// The speed of this scroll, in pixels each second for each pixel into the edge.
const TOUCH_SPEED: f64 = 20.0;

/// A tap this soon after a step of a scroll, in microseconds, only stops the scroll.
const STOPS: i64 = 100_000;

/// How far `y` is into the edge of `edge` pixels of a view from `top` to `end`. Less than 0 at the top.
fn into_edge(y: f64, top: f64, end: f64, edge: f64) -> f64 {
    (y - (end - edge)).max(0.0) - (top + edge - y).max(0.0)
}

/// VIEW-015: the selection of a finger from a long press to the release.
struct Sweep {
    /// The selection at the long press, with its item.
    base: gtk::Bitset,
    /// The item of the long press, and the one under the finger.
    start: u32,
    end: u32,
    /// The finger in the grid view, after its first move.
    finger: Option<(f64, f64)>,
    /// The time of the last frame.
    time: Option<i64>,
}

/// Gives the content of a drag that starts on a selected item, and the count of its items. `None`: a rubber band starts.
type Content = Box<dyn Fn() -> Option<(gdk::ContentProvider, u64)>>;

/// The rubber band when the area places the cells. `x` counts from the left side of the grid view.
#[derive(Debug, Clone, Copy)]
struct Band {
    /// The start: `x`, and `y` from the top of the first row.
    start: (f64, f64),
    /// The pointer: `x`, and `y` in the view.
    pointer: (f64, f64),
}

/// The picture of `cell` at the pointer of a drag, with the count of the items when there are more.
fn drag_icon(cell: &gtk::Widget, count: u64) -> gtk::Overlay {
    let picture =
        gtk::Picture::for_paintable(&gtk::WidgetPaintable::new(Some(cell)).current_image());
    let icon = gtk::Overlay::builder().child(&picture).build();
    if count > 1 {
        let label = gtk::Label::builder()
            .label(count.to_string())
            .css_classes(["osd", "drag-count"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .build();
        icon.add_overlay(&label);
    }
    icon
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
        /// The `max-columns` for the last layout.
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
        /// The scroll position of the grid view when this widget places the cells.
        inner: gtk::Adjustment,
        /// The places of the items in the last layout.
        pub last: RefCell<Option<Layout>>,
        /// The item that a new layout keeps in its place: the scroll position, the item and its distance from the top. A
        /// row of changes keeps one item until the next scroll.
        pub kept: Cell<Option<(f64, usize, f64)>>,
        pub held: Cell<Option<Held>>,
        /// The width of a cell in the last layout. A change of it can change no scroll position.
        #[property(get)]
        side: Cell<i32>,
        /// The width for the cells in the last layout.
        #[property(get)]
        room: Cell<i32>,
        /// The size of the pictures ([`thumb::size`]) that the cells have.
        pub sized: Cell<f64>,
        /// The next layout shows the full cell at this position.
        pub shows: Cell<Option<u32>>,
        pub rubber: OnceCell<gtk::GestureDrag>,
        /// Makes the content of a drag to another program. Without it, no drag starts.
        pub content: OnceCell<Content>,
        /// The pointer has a drag to another program since the last press.
        pub dragging: Cell<bool>,
        /// The drags that did not end. The target of a drop tells its end, and a bad one never does.
        pub drags: RefCell<Vec<gdk::Drag>>,
        /// Keeps a finger from the selection. It gets each event before the gestures of a rubber band.
        pub touch: OnceCell<gtk::GestureDrag>,
        /// The item that has the focus in the grid view, also when another widget has the one of the window.
        pub focus_pos: Cell<Option<u32>>,
        /// The window had a widget with the focus before the last change of it.
        pub had_focus: Cell<bool>,
        /// The left side of the first column in the last layout.
        pub left: Cell<i32>,
        pub(super) band: Cell<Option<Band>>,
        pub(super) sweep: RefCell<Option<Sweep>>,
        /// The selection comes from a long press ([`GridArea::start_sweep`](super::GridArea::start_sweep)) and has an item. A
        /// tap then adds an item or takes it out.
        #[property(get, set)]
        by_touch: Cell<bool>,
        /// The time of the last step of a scroll.
        pub scrolled: Cell<i64>,
        /// The scroll position of the scrolled window, with its handler for when this widget places the cells.
        moved_by: RefCell<Option<(gtk::Adjustment, glib::SignalHandlerId)>>,
        /// This widget places the cells now.
        pub placing: Cell<bool>,
        /// This widget places the cells in each view, and not only in a view with sections.
        pub own: Cell<bool>,
        /// The height of the row that can be over the top of the view. The scroll position goes from `-inset`: there, the
        /// first pictures are below the row.
        pub inset: Cell<f64>,
        /// The part of the row that is over the view now.
        pub cover: Cell<f64>,
        /// The row shows, or it comes.
        pub row_shows: Cell<bool>,
        /// A key moves the view in the next layout.
        pub by_key: Cell<bool>,
        /// `cover` at the press of the ruler: the axis keeps its places.
        press_cover: Cell<f64>,
        #[cfg(all(test, feature = "uitest"))]
        pub layouts: Cell<u32>,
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
                held: Cell::default(),
                side: Cell::default(),
                room: Cell::default(),
                sized: Cell::new(1.0),
                shows: Cell::default(),
                rubber: OnceCell::new(),
                content: OnceCell::new(),
                dragging: Cell::default(),
                drags: RefCell::default(),
                touch: OnceCell::new(),
                focus_pos: Cell::default(),
                had_focus: Cell::default(),
                left: Cell::default(),
                band: Cell::default(),
                sweep: RefCell::default(),
                by_touch: Cell::default(),
                scrolled: Cell::default(),
                moved_by: RefCell::default(),
                placing: Cell::default(),
                own: Cell::default(),
                inset: Cell::default(),
                cover: Cell::default(),
                row_shows: Cell::default(),
                by_key: Cell::default(),
                press_cover: Cell::default(),
                #[cfg(all(test, feature = "uitest"))]
                layouts: Cell::default(),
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
                    // The layout itself sets the position too.
                    if let Some(a) = area.upgrade().filter(|a| !a.imp().placing.get()) {
                        a.imp().scrolled.set(glib::monotonic_time());
                        if a.imp().owns() {
                            a.queue_allocate();
                        }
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
            let last = self.last.borrow().clone();
            // The layout can be of the items before, for example on a page that did not show since then.
            let items = self.grid().model().map_or(0, |m| m.n_items() as usize);
            if let (None, Some(l)) = (self.focus_pos.get(), last)
                && !l.is_empty()
                && l.len() == items
            {
                self.focus_still(l.first_full(value + self.cover.get()) as u32);
            }
            self.parent_focus(direction)
        }

        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            // The grid view scrolls, so its height for a width does not matter.
            let (min, nat, _, _) = self.grid().measure(orientation, -1);
            if orientation != gtk::Orientation::Horizontal {
                return (min, nat, -1, -1);
            }
            let ruler = self.ruler_width();
            // A large picture does not stop a narrower window: then it gets smaller (`GridArea::next_size`).
            let least = thumb::cell_size(thumb::em(self.grid()));
            (min.min(least) + ruler, nat + ruler, -1, -1)
        }

        /// The size of the pictures changed while the grid did not show.
        fn map(&self) {
            self.parent_map();
            if self.sized.get() != thumb::size() {
                self.obj().resized(None);
            }
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            #[cfg(all(test, feature = "uitest"))]
            self.layouts.set(self.layouts.get() + 1);
            let (obj, grid, ruler) = (self.obj(), self.grid(), self.ruler_width());
            // GTK requires this of each widget with a popover and no layout manager.
            let children = std::iter::successors(obj.first_child(), |c| c.next_sibling());
            for popover in children.filter_map(|c| c.downcast::<gtk::Popover>().ok()) {
                popover.present();
            }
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
            if let Some(l) = layout.clone().filter(|_| self.owns()) {
                self.place_sections(l, across, height, x);
            } else {
                let adj = grid.vadjustment().filter(|_| cell > 0);
                let page = f64::from(height);
                let place = adj.as_ref().zip(layout.as_ref());
                let place = place.and_then(|(a, l)| {
                    let place = self.place_of_way(a.value(), l, page);
                    let place = self.place_held(l, page).or(place)?;
                    let place = self.with_shown(place, l, page);
                    self.keep_held(place);
                    Some(place)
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
                let y = (y as i32 - h / 2).min(height - h);
                let y = y.max(self.cover.get() as i32);
                let x = if at == 0 { ruler } else { room - w };
                let place = graphene::Point::new(x as f32, y as f32);
                let place = gsk::Transform::new().translate(&place);
                self.date.allocate(w, h, -1, Some(place));
            }
            self.fit(room, cell, height);
            if self.side.replace(cell) != cell {
                obj.notify_side();
            }
            if self.room.replace(room) != room {
                obj.notify_room();
            }
        }

        /// The lines of the dates are under the cells, in the gaps of the pictures. The rubber band is on top.
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.damage_all(snapshot);
            // A grid with no ruler is not in the order of the dates.
            if self.ruler.is_visible() {
                self.draw_lines(snapshot);
            }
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

        /// This widget places the cells, and the grid view has its own scroll position.
        pub fn owns(&self) -> bool {
            self.own.get() || self.split.get().is_some()
        }

        /// The part of the view below the row starts here.
        pub fn cover(&self) -> f64 {
            match self.pressed.get() {
                Some(_) => self.press_cover.get(),
                None => self.cover.get(),
            }
        }

        /// The scroll position for the position `value` of the model, which counts from the lower edge of the row.
        pub fn raw(&self, value: f64) -> f64 {
            match value <= 0.0 && self.row_shows.get() {
                true => -self.inset.get(),
                false => value - self.cover(),
            }
        }

        /// The scrolled window and the grid view have two scroll positions when this widget places the cells, else one.
        pub fn give_position(&self) {
            let own = self.owns().then(|| self.inner.clone());
            let adj = own.or_else(|| self.obj().vadjustment());
            self.grid().set_vadjustment(adj.as_ref());
        }

        /// The layout of the grid view when this widget places the cells: `width` pixels wide at `x`, in a view of `height` pixels.
        fn place_sections(&self, layout: Layout, width: i32, height: i32, x: i32) {
            let (grid, Some(adj)) = (self.grid(), self.obj().vadjustment()) else {
                return;
            };
            let (page, row) = (f64::from(height), layout.row);
            let mut value = adj.value();
            let way = self.place_of_way(value, &layout, page);
            if let Some(place) = self.place_held(&layout, page).or(way) {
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
            let low = -self.inset.get();
            let upper = layout.height().max(page + low);
            value = value.clamp(low, upper - page);
            self.keep_held(value);
            // GTK keeps the cells around its own view. This view starts at the first row in view, and it has the height of
            // two more rows: the first row can be in view in part, and a row here can start in the middle of a row of GTK.
            // It moves only by full rows. Else GTK gives all its cells a place in each frame of a scroll, and the cells in
            // view get another one below.
            let first = layout.row_at(value);
            let own = (first / layout.columns) as f64 * row;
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
            adj.configure(value, low, upper, page * 0.1, page * 0.9, page);
            self.placing.set(false);
            self.by_key.set(false);
        }

        /// The scroll position for a new size of the pictures, in each layout of its first frame.
        fn place_held(&self, layout: &Layout, page: f64) -> Option<f64> {
            let held = self.held.get()?;
            let first = held.set.is_none_or(|(frame, _)| frame == self.frame());
            (first && held.hold.pos < layout.len())
                .then(|| layout.held(&held.hold, -self.inset.get(), page))
        }

        /// The layout with a new size has the scroll position `value`.
        fn keep_held(&self, value: f64) {
            let frame = self.frame();
            let held = self.held.get();
            if let Some(h) = held.filter(|h| h.set.is_none_or(|s| s.0 == frame)) {
                let set = Some((frame, value));
                self.held.set(Some(Held { set, ..h }));
            }
        }

        fn frame(&self) -> i64 {
            self.obj().frame_clock().map_or(0, |c| c.frame_counter())
        }

        /// VIEW-018: what the next size keeps in its place. With the pointer `at`, it is the point below it. Else it is the
        /// picture with the focus, or the middle of the view when this picture is not in view.
        pub fn hold(&self, at: Option<(f64, f64)>) {
            let (last, Some(adj)) = (self.last.borrow(), self.obj().vadjustment()) else {
                return;
            };
            let items = self.grid().model().map_or(0, |m| m.n_items() as usize);
            // After new items, the places are not right before the next layout.
            let Some(l) = last.as_ref().filter(|l| {
                !l.is_empty()
                    && l.len() == items
                    && self.way.get().is_none()
                    && adj.page_size() > 0.0
            }) else {
                self.held.set(None);
                return;
            };
            let (value, page) = (adj.value(), adj.page_size());
            let focus = self.focus_pos.get().filter(|_| at.is_none());
            let focus = focus.map(|p| p as usize).filter(|&p| p < l.len());
            let focus = focus.and_then(|p| l.hold_item(p, value, page));
            // GtkGridView can move its position by up to 2 pixels.
            let still = |h: &Held| h.set.is_none_or(|(_, v)| (v - value).abs() <= 2.0);
            let same = |h: &Held| h.at == at && focus.is_none_or(|f| f.pos == h.hold.pos);
            let old = self.held.get().filter(|h| still(h) && same(h));
            let hold = old.map(|h| h.hold).or(focus).unwrap_or_else(|| match at {
                Some((x, y)) => {
                    let x = x - f64::from(self.left.get());
                    l.hold(value, y, self.across(l, x))
                }
                None => l.hold(value, page / 2.0, l.columns as f64 / 2.0),
            });
            self.held.set(Some(Held {
                hold,
                at,
                set: None,
            }));
            if focus.is_some() {
                self.shows.set(Some(hold.pos as u32));
            }
        }

        /// The scroll position nearest to `value` with the full cell that must show, when there is one.
        fn with_shown(&self, value: f64, layout: &Layout, page: f64) -> f64 {
            let shows = self.shows.take().map(|pos| pos as usize);
            match shows.filter(|&pos| pos < layout.len()) {
                Some(pos) => {
                    let y = layout.place(pos).0;
                    let value = value.max(y + layout.row - page);
                    let top = if self.row_shows.get() {
                        y - self.inset.get()
                    } else {
                        y
                    };
                    // The top of a cell that is taller than the view. A move up brings the row, so the cell is below it.
                    if value > top {
                        y - self.inset.get()
                    } else {
                        value
                    }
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

        /// The keys that move the focus when this widget places the cells. They select as the keys of GtkGridView: a plain key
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
                if !area.imp().owns() {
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
                let Some(area) = area.upgrade() else { return };
                // Only an event of a finger has a sequence.
                if g.current_sequence().is_none() {
                    area.set_by_touch(false);
                }
                if !shift {
                    return;
                }
                if let Some(pos) = area.imp().at(x, y) {
                    area.imp().range_from(pos);
                }
            });
            self.grid().add_controller(click);
        }

        /// The item at a point of the grid view.
        pub fn at(&self, x: f64, y: f64) -> Option<u32> {
            let at = self.grid().pick(x, y, gtk::PickFlags::DEFAULT);
            let grid: &gtk::Widget = self.grid().upcast_ref();
            let cell = std::iter::successors(at, |w| w.parent())
                .find(|w| w.parent().as_ref() == Some(grid))?;
            Thumb::of_cell(&cell)?.position()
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
                self.toggle(pos);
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
            let page = f64::from(self.obj().height()) - self.inset.get();
            let next = match (first, &*self.last.borrow()) {
                (false, Some(l)) if l.len() > from as usize => l.go(from as usize, to, page),
                _ => from as usize,
            };
            // At an end, an arrow key and a page key keep the selection. Home and End select their item.
            let next = next as u32;
            if next == from && !first && !matches!(to, Move::First | Move::Last) {
                return;
            }
            self.by_key.set(true);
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

        /// Starts a drag to another program when the selected item at `(x, y)` has a content for it.
        fn start_drag(
            &self,
            g: &gtk::GestureDrag,
            (x, y): (f64, f64),
            (dx, dy): (f64, f64),
        ) -> bool {
            // The pointer can move once more before GTK takes it from the gesture.
            if self.dragging.get() {
                return true;
            }
            let grid = self.grid();
            let selected = |pos: &u32| grid.model().is_some_and(|m| m.is_selected(*pos));
            let Some((content, count)) = self
                .at(x, y)
                .filter(selected)
                .and_then(|_| self.content.get()?())
            else {
                return false;
            };
            let surface = grid.native().and_then(|n| n.surface());
            let Some((surface, device)) = surface.zip(g.device()) else {
                return false;
            };
            // GtkDragSource waits 150 ms after the press. The rubber band would start before it.
            g.set_state(gtk::EventSequenceState::Claimed);
            // Only a copy: a file manager must not move a file out of the library.
            let copy = gdk::DragAction::COPY;
            let Some(drag) = gdk::Drag::begin(&surface, &device, &content, copy, dx, dy) else {
                return true;
            };
            let cell = grid
                .pick(x, y, gtk::PickFlags::DEFAULT)
                .and_then(|w| w.ancestor(Thumb::static_type()));
            if let Some(cell) = cell {
                gtk::DragIcon::for_drag(&drag).set_child(Some(&drag_icon(&cell, count)));
                drag.set_hotspot(cell.width() / 2, cell.height() / 2);
            }
            for (end, success) in [("dnd-finished", true), ("cancel", false)] {
                let area = self.obj().downgrade();
                drag.connect_local(end, false, move |v| {
                    let drag = v[0].get::<gdk::Drag>().ok()?;
                    drag.drop_done(success);
                    if let Some(area) = area.upgrade() {
                        area.imp().drags.borrow_mut().retain(|d| *d != drag);
                    }
                    None
                });
            }
            self.dragging.set(true);
            self.drags.borrow_mut().push(drag);
            true
        }

        /// The rubber band when this widget places the cells, as the one of GtkGridView. Else it only finds
        /// the start of the one of GtkGridView, which then cancels this gesture.
        fn bind_band(&self) {
            let drag = gtk::GestureDrag::new();
            let area = self.obj().downgrade();
            drag.connect_drag_begin(move |_, _, _| {
                if let Some(area) = area.upgrade() {
                    area.imp().dragging.set(false);
                }
            });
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
                    None if imp.start_drag(g, (x, y), (dx, dy)) => return,
                    None => {
                        imp.start_band(x, y + adj.value());
                        if !imp.owns() {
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
            let over = into_edge(b.pointer.1, 0.0, f64::from(self.obj().height()), EDGE);
            if over != 0.0 {
                adj.set_value((adj.value() + over / 3.0).round());
            }
            glib::ControlFlow::Continue
        }

        /// Each frame of a selection with a finger that moved: near an edge, the view scrolls, also under a finger that is
        /// still. The speed comes from the place of the finger.
        pub(super) fn scroll_sweep(&self, now: i64) -> glib::ControlFlow {
            let state = self.sweep.borrow_mut().as_mut().and_then(|s| {
                let last = s.time.replace(now).unwrap_or(now);
                Some((s.finger?.1, (now - last).min(50_000) as f64 / 1e6))
            });
            let (Some((y, seconds)), Some(adj)) = (state, self.obj().vadjustment()) else {
                return glib::ControlFlow::Break;
            };
            let over = into_edge(y, self.cover(), f64::from(self.obj().height()), TOUCH_EDGE);
            if over != 0.0 {
                // At least one pixel: the grid view drops the parts of a pixel.
                let by = (over.abs() * TOUCH_SPEED * seconds).max(1.0);
                adj.set_value((adj.value() + by.copysign(over)).round());
                self.select_sweep();
            }
            glib::ControlFlow::Continue
        }

        /// Selects the items from the long press to the finger, and gives the ones that it left their state of before.
        pub(super) fn select_sweep(&self) {
            let (Some(model), Some(adj)) = (self.grid().model(), self.obj().vadjustment()) else {
                return;
            };
            let (selected, mask) = {
                let (last, mut sweep) = (self.last.borrow(), self.sweep.borrow_mut());
                // After a new order, the places are not right before the next layout.
                let last = last.as_ref();
                let last = last.filter(|l| !l.is_empty() && l.len() == model.n_items() as usize);
                let Some((l, s)) = last.zip(sweep.as_mut()) else {
                    return;
                };
                let Some((x, y)) = s.finger else { return };
                let pos = l.near(y + adj.value(), self.across(l, x)) as u32;
                let old = std::mem::replace(&mut s.end, pos);
                if old == pos {
                    return;
                }
                let selected = s.base.copy();
                selected.add_range_closed(s.start.min(pos), s.start.max(pos));
                let mask = gtk::Bitset::new_empty();
                mask.add_range_closed(s.start.min(pos).min(old), s.start.max(pos).max(old));
                (selected, mask)
            };
            model.set_selection(&selected, &mask);
        }

        /// Adds the item at `pos` to the selection or takes it out. The next range with Shift goes from it.
        pub fn toggle(&self, pos: u32) {
            let select = (pos, true, false).to_variant();
            let _ = self
                .grid()
                .activate_action("list.select-item", Some(&select));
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
            self.press_cover.set(self.cover.get());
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
                // At the start of the axis, also when the row was hidden at the press.
                let at_top = v.round() <= 0.0;
                let to = if at_top {
                    adj.lower()
                } else {
                    v - self.cover()
                };
                adj.set_value(to.round());
                self.show_date();
            }
        }

        fn release(&self) {
            if self.pressed.take().is_some() {
                self.date.set_visible(false);
                self.ruler.release();
                // The row can have another place than at the press.
                self.give_cover();
                if let Some(adj) = self.obj().vadjustment() {
                    adj.emit_by_name::<()>("value-changed", &[]);
                }
            }
        }

        /// The ruler shows the part of the view below the row.
        pub fn give_cover(&self) {
            self.ruler.set_cover(self.cover(), self.inset.get());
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
        fn fit(&self, room: i32, cell: i32, height: i32) {
            let n = columns(room, cell).map(|n| max_columns(n as u32, height, cell));
            let Some(n) = n else {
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

    /// VIEW-018: the pictures have a new size ([`thumb::set_size`]). The picture below the pointer `at` stays in its place, or
    /// without a pointer the one with the focus or the one in the middle of the view.
    pub fn resized(&self, at: Option<(f64, f64)>) {
        let imp = self.imp();
        imp.sized.set(thumb::size());
        imp.end_band();
        imp.stop_swipe();
        imp.hold(at);
        // Before the next layout: else it shows the old count of columns for one frame.
        let cell = thumb::grid_cell(thumb::em(imp.grid()));
        if let Some(n) = columns(self.width() - imp.ruler_width(), cell) {
            let n = max_columns(n as u32, self.height(), cell);
            imp.grid().set_max_columns(n);
        }
        Thumb::resize(imp.grid());
        self.queue_resize();
    }

    /// The next size of the pictures on the way to `to`, for one frame. A cell is not wider than the grid. Smaller pictures need
    /// more cells, and GTK makes [`ROWS`] of them for each new column in one step. Thus one frame gets at most two new columns:
    /// one more `max-columns`, and one more that the room gives.
    pub fn next_size(&self, to: f64) -> f64 {
        let imp = self.imp();
        let (em, room) = (thumb::em(imp.grid()), self.width() - imp.ruler_width());
        if room < thumb::GAP * 2 {
            return to;
        }
        // A scrollbar that takes room counts also while it does not show. Else a smaller picture can need no scrollbar, a
        // larger one needs it again, and the size has no end.
        let scroll = self.parent().and_downcast::<gtk::ScrolledWindow>();
        let widest = scroll.filter(|_| !self.settings().is_gtk_overlay_scrolling());
        let widest = widest.map_or(room, |s| {
            let bar = s.vscrollbar().measure(gtk::Orientation::Horizontal, -1).0;
            s.width() - bar - imp.ruler_width()
        });
        let to = to.min(thumb::size_of(widest / 4 * 4, em));
        let (now, end) = (self.side(), thumb::cell_size(em * to as f32));
        let most = imp.grid().max_columns() + 1;
        let fits = |cell: i32| {
            let n = columns(room, cell).unwrap_or(1) as u32;
            max_columns(n, self.height(), cell) <= most
        };
        // At least 4 pixels, so each frame comes nearer.
        match (end..now - 4).step_by(4).find(|&c| fits(c)) {
            Some(c) if c == end => to,
            _ if end >= now - 4 => to,
            c => thumb::size_of(c.unwrap_or(now - 4), em),
        }
    }

    /// Shows the items of `model`.
    pub fn set_model(&self, model: &GridModel) {
        model.set_split(self.imp().split.get());
        self.imp().last.take();
        self.imp().held.set(None);
        self.imp().focus_pos.set(None);
        self.end_sweep();
        self.set_by_touch(false);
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
        imp.grid().set_enable_rubberband(!imp.owns());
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
        let own = imp.owns();
        if let (Some(adj), Some(_), false) = (self.vadjustment(), place, own) {
            adj.configure(0.0, 0.0, page, 0.0, 0.0, page);
        }
    }

    /// VIEW-015: a long press selects the item at `pos`, and the same finger can select more. Returns `false` for a selected
    /// item: there it opens the menu.
    pub fn start_sweep(&self, pos: u32) -> bool {
        let imp = self.imp();
        let model = imp.grid().model();
        let Some(model) = model.filter(|m| !m.is_selected(pos)) else {
            return false;
        };
        imp.toggle(pos);
        self.set_by_touch(true);
        imp.sweep.replace(Some(Sweep {
            base: model.selection().copy(),
            start: pos,
            end: pos,
            finger: None,
            time: None,
        }));
        // This gesture gets the moves. The cell and the scroll with a finger get no more events of this press.
        if let Some(g) = imp.touch.get() {
            g.set_state(gtk::EventSequenceState::Claimed);
        }
        true
    }

    /// The finger of a long press is at `(x, y)` of the grid view. `far`: it is not at the place of the press any more.
    pub fn sweep_to(&self, x: f64, y: f64, far: bool) {
        let imp = self.imp();
        let first = match imp.sweep.borrow_mut().as_mut() {
            Some(s) if far || s.finger.is_some() => s.finger.replace((x, y)).is_none(),
            _ => return,
        };
        if first {
            self.add_tick_callback(|a, clock| a.imp().scroll_sweep(clock.frame_time()));
        }
        imp.select_sweep();
    }

    /// Ends the selection of the finger that is down. The items stay selected.
    pub fn end_sweep(&self) {
        self.imp().sweep.take();
    }

    /// A finger is down after a long press, and it selects.
    pub fn sweeps(&self) -> bool {
        self.imp().sweep.borrow().is_some()
    }

    /// Takes the selection away. Returns `false` when there is none.
    pub fn clear_selection(&self) -> bool {
        let model = self.imp().grid().model();
        let Some(model) = model.filter(|m| !m.selection().is_empty()) else {
            return false;
        };
        self.end_sweep();
        model.unselect_all();
        true
    }

    /// VIEW-015: the taps that change a selection. GTK itself selects only the item of a tap, and opens it at a double tap.
    pub fn bind_taps(&self) {
        // At the press: the only selected item, if the grid still moved, and the time.
        let press = std::rc::Rc::new(Cell::new((None, false, 0)));
        // Before the gesture of the cell, which selects only its own item.
        let before = gtk::GestureClick::new();
        before.set_touch_only(true);
        before.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (p, area) = (press.clone(), self.downgrade());
        before.connect_pressed(move |_, _, _, _| {
            let Some(area) = area.upgrade() else { return };
            let model = area.imp().grid().model();
            let all = model.map(|m| m.selection()).filter(|s| s.size() == 1);
            let now = glib::monotonic_time();
            let moves = now - area.imp().scrolled.get() < STOPS;
            p.set((all.map(|s| s.nth(0)), moves, now));
        });
        let (p, area) = (press.clone(), self.downgrade());
        before.connect_released(move |g, _, x, y| {
            let Some(area) = area.upgrade().filter(|a| a.by_touch()) else {
                return;
            };
            let Some(pos) = area.tapped(x, y) else { return };
            g.set_state(gtk::EventSequenceState::Claimed);
            if !p.get().1 {
                area.imp().toggle(pos);
            }
        });
        self.add_controller(before);
        // After the cell: it counts the taps of a double tap, so it needs each one.
        let after = gtk::GestureClick::new();
        after.set_touch_only(true);
        let area = self.downgrade();
        after.connect_released(move |_, n, x, y| {
            let Some(area) = area.upgrade().filter(|_| !press.get().1) else {
                return;
            };
            // On a free place, nothing else claims a finger that rests.
            let long: u32 = area.settings().property("gtk-long-press-time");
            if glib::monotonic_time() - press.get().2 >= i64::from(long) * 1000 {
                return;
            }
            let pos = area.tapped(x, y);
            if pos.is_none() || n == 1 && pos == press.get().0 {
                area.clear_selection();
            }
        });
        self.add_controller(after);
    }

    /// The item at a point of this widget, `None` for a free place.
    fn tapped(&self, x: f64, y: f64) -> Option<u32> {
        self.item_at(x - f64::from(self.imp().left.get()), y)
    }

    /// Adds the gesture `touch` to the grid view, for each view of the grid the last one.
    pub fn add_touch(&self, touch: gtk::GestureDrag) {
        // Also after a cancel.
        let area = self.downgrade();
        touch.connect_end(move |_, _| {
            if let Some(area) = area.upgrade() {
                area.end_sweep();
            }
        });
        self.imp().grid().add_controller(touch.clone());
        let _ = self.imp().touch.set(touch);
    }

    /// A drag from a selected item gives `content` to another program.
    pub fn set_drag(&self, content: impl Fn() -> Option<(gdk::ContentProvider, u64)> + 'static) {
        let _ = self.imp().content.set(Box::new(content));
    }

    /// Ends each drag to another program, also one whose target did not tell its end. No picture stays at the pointer.
    #[cfg(feature = "vault")]
    pub fn end_drags(&self) {
        for drag in self.imp().drags.take() {
            gtk::DragIcon::for_drag(&drag).set_child(None::<&gtk::Widget>);
            // GDK has no function for it. The handler of its class gives the pointer back.
            drag.emit_by_name::<()>("cancel", &[&gdk::DragCancelReason::Error]);
        }
    }

    /// The position of the item with the focus.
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

    /// The item at a point of the grid view.
    pub fn item_at(&self, x: f64, y: f64) -> Option<u32> {
        self.imp().at(x, y)
    }

    /// Gives the focus to the item at `pos`, which is in view. The view stays.
    pub fn focus_here(&self, pos: u32) {
        let imp = self.imp();
        imp.focus_still(pos);
        imp.grid().grab_focus();
        imp.shows.set(None);
    }

    /// Scrolls to the item with the focus. Gives its position and the place of its picture after the scroll.
    pub fn show_focused(&self) -> Option<(u32, gdk::Rectangle)> {
        let pos = self.imp().focused()?;
        let place = self.picture_at(pos)?;
        self.focus_item(pos);
        let (size, edge) = (place.height() as i32, GAP / 2);
        let imp = self.imp();
        let (y, inset) = (place.y() as i32, imp.inset.get() as i32);
        let top = if imp.row_shows.get() { inset } else { 0 };
        // The next layout moves a cell out of view only to the nearest edge. A move up brings the row.
        let y = match y < top + edge {
            true => inset + edge,
            false => y.min(self.height() - size - edge).max(top + edge),
        };
        let place = gdk::Rectangle::new(place.x() as i32, y, size, size);
        Some((pos, place))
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
        self.set_by_touch(false);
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

    /// The part of the grid below the row after the next layout: its start and its height.
    pub fn next_view(&self, adj: &gtk::Adjustment) -> (f64, f64) {
        let cover = self.imp().cover();
        let value = adj.value() + self.imp().way.get().map_or(0.0, |(way, _)| way);
        ((value + cover).max(0.0), adj.page_size() - cover)
    }

    /// This widget places the cells in each view, so a row can be over the top of the view ([`GridArea::set_inset`]).
    pub fn set_own(&self) {
        let imp = self.imp();
        imp.own.set(true);
        imp.grid().set_enable_rubberband(false);
        imp.give_position();
    }

    /// The row over the top of the view has the height `inset`, 0 for no row. A view at the top stays there.
    pub fn set_inset(&self, inset: f64) {
        let imp = self.imp();
        let old = imp.inset.replace(inset);
        let Some(adj) = self.vadjustment().filter(|_| old != inset) else {
            return;
        };
        let value = if adj.value() <= -old {
            -inset
        } else {
            adj.value().max(-inset)
        };
        let page = adj.page_size();
        let upper = adj.upper().max(page - inset);
        imp.placing.set(true);
        adj.configure(value, -inset, upper, page * 0.1, page * 0.9, page);
        imp.placing.set(false);
        imp.give_cover();
        self.queue_allocate();
    }

    /// The row shows, or it comes. It can still be on its way.
    pub fn set_row_shows(&self, on: bool) {
        self.imp().row_shows.set(on);
    }

    /// `cover` pixels of the row are over the view. The cells stay at their places, with no new layout.
    pub fn set_cover(&self, cover: f64) {
        self.imp().cover.set(cover);
        self.imp().give_cover();
    }

    /// The program changes the scroll position now, and not the user.
    pub fn places(&self) -> bool {
        self.imp().placing.get() && !self.imp().by_key.get()
    }

    #[cfg(all(test, feature = "uitest"))]
    pub fn layouts(&self) -> u32 {
        self.imp().layouts.get()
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
        imp.held.set(None);
        // The way of an order before this one can still be open: the model already counts it.
        let place = place.map(|(v, n)| (imp.raw(v), n));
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

    /// The `max-columns` when this widget is `width` pixels wide: the columns that fit, or more for many rows. `None` with no
    /// cell or no width.
    pub fn columns_in(&self, width: i32) -> Option<u32> {
        let (imp, cell) = (self.imp(), self.imp().cell());
        let n = columns(width - imp.ruler_width(), cell)?;
        Some(max_columns(n as u32, self.height(), cell))
    }
}

#[cfg(test)]
mod tests {
    use super::{ROWS, TOUCH_EDGE, into_edge, max_columns, placed};
    use crate::thumb::{GAP, cell_size};

    /// VIEW-015: nearer to the edge, a finger scrolls faster. In the middle it does not. The top is below the row of the library.
    #[test]
    fn the_edges_scroll_by_the_place_of_the_finger() {
        let at = |y: f64| into_edge(y, 40.0, 800.0, TOUCH_EDGE);
        assert_eq!([at(112.0), at(400.0), at(728.0)], [0.0; 3]);
        assert_eq!([at(111.0), at(40.0), at(0.0)], [-1.0, -72.0, -112.0]);
        assert_eq!([at(729.0), at(800.0), at(850.0)], [1.0, 72.0, 122.0]);
    }

    /// VIEW-018: the grid view has cells for each row in view, also with small pictures on a high monitor.
    #[test]
    fn many_rows_have_cells() {
        assert_eq!(max_columns(10, 1440, 136), 10);
        assert_eq!(max_columns(35, 1440, 72), 35);
        assert_eq!(max_columns(7, 0, 0), 7);
        for (height, cell) in [(1440, 72), (2160, 72), (3840, 72), (5120, 40), (3840, 136)] {
            let rows = max_columns(9, height, cell) * ROWS / 9;
            assert!(rows as i32 >= height / cell + 3, "{height} {cell}: {rows}");
        }
    }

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
