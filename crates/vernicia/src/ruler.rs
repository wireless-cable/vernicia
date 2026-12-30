//! The date ruler at the start side of the library grid (VIEW-004): one widget that draws its lines and labels itself.
//! The view model gives the dates (`vernicia_viewmodel::ruler`). A [`Look`] describes each of the four styles. The rest
//! of the drawing is the same for all of them.
//!
//! At rest, the dates are next to their rows. While the ruler is pressed, it shows the axis of the library
//! (VIEW-007). `area.rs` has the gesture and moves the grid. It also draws the lines through the grid (VIEW-009).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, pango};
use gtk4 as gtk;
use libadwaita::{self as adw, prelude::*};
use vernicia_core::settings::RulerStyle;
use vernicia_viewmodel::grid::GridModel;
use vernicia_viewmodel::ruler::{Axis, Date, Kind, Mark, Ruler as Dates, spaced};

use crate::thumb::em;

/// The space at each side of a year, in em. The ruler has room for two of them.
const PAD: f32 = 0.35;
/// The places in a [`Look`] are parts of this width.
const WIDTH: f32 = 80.0;
/// The time of the change between the rest and the axis, in milliseconds.
const CHANGE_MS: u32 = 150;
/// The axis starts this many times longer than it is, so that it shrinks into its place.
const SPREAD: f64 = 3.0;
/// The mark for the part of the library that is out of the axis.
const MORE: &str = "⋮";
/// The shaped texts that the ruler keeps: more than the days, the months and the years of a normal library.
const TEXTS: usize = 256;

/// A color of the theme. High contrast makes the weak ones strong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    /// The text color, weak for a line.
    Line,
    /// The text color, weaker for a second text.
    Dim,
    Text,
    Accent,
}

/// The line of a date.
#[derive(Debug, Clone, Copy)]
struct Stroke {
    ink: Ink,
    width: f32,
    /// The pixels of a dash and of the space after it. No space is a full line.
    dash: (f32, f32),
}

/// What a style adds to the lines and the dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extra {
    /// Small ticks below the line of a date.
    Ticks,
    /// A month and a year have a block of the accent color.
    Blocks,
    /// A line from the top to the bottom with a dot for each date.
    Rail,
    /// A colored band for each month.
    Bands,
}

/// The description of a style. An array has the values of a day, a month and a year.
#[derive(Debug)]
struct Look {
    strokes: [Stroke; 3],
    /// The place where a line starts.
    from: [f32; 3],
    /// The place of a label, and `true` when it is the end of the text.
    label: (f32, bool),
    extra: Extra,
}

const fn stroke(ink: Ink, width: f32, on: f32, off: f32) -> Stroke {
    let dash = (on, off);
    Stroke { ink, width, dash }
}

/// The styles in the order of `settings::RULER_STYLES`.
static LOOKS: [Look; 4] = [
    Look {
        strokes: [
            stroke(Ink::Line, 1.0, 3.0, 4.0),
            stroke(Ink::Dim, 1.0, 1.0, 0.0),
            stroke(Ink::Text, 2.0, 1.0, 0.0),
        ],
        from: [52.0, 30.0, 0.0],
        label: (66.0, true),
        extra: Extra::Ticks,
    },
    Look {
        strokes: [
            stroke(Ink::Line, 2.0, 2.0, 5.0),
            stroke(Ink::Accent, 2.0, 8.0, 4.0),
            stroke(Ink::Accent, 2.0, 1.0, 0.0),
        ],
        from: [0.0; 3],
        label: (8.0, false),
        extra: Extra::Blocks,
    },
    Look {
        strokes: [
            stroke(Ink::Line, 1.0, 2.0, 5.0),
            stroke(Ink::Dim, 2.0, 10.0, 4.0),
            stroke(Ink::Text, 2.0, 1.0, 0.0),
        ],
        from: [22.0; 3],
        label: (27.0, false),
        extra: Extra::Rail,
    },
    Look {
        strokes: [
            stroke(Ink::Line, 1.0, 4.0, 4.0),
            stroke(Ink::Accent, 2.0, 1.0, 0.0),
            stroke(Ink::Accent, 3.0, 1.0, 0.0),
        ],
        from: [0.0; 3],
        label: (30.0, false),
        extra: Extra::Bands,
    },
];

/// The middle of the rail, and the end of a band.
const RAIL: f32 = 14.0;
const BAND: f32 = 24.0;
/// The end of a block.
const BLOCK: f32 = 74.0;

/// The look of a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Font {
    Normal,
    Bold,
    Small,
    Large,
}

impl Font {
    fn attributes(self) -> Option<pango::AttrList> {
        let list = pango::AttrList::new();
        match self {
            Self::Normal => return None,
            Self::Small => list.insert(pango::AttrFloat::new_scale(0.86)),
            Self::Bold | Self::Large => {
                list.insert(pango::AttrInt::new_weight(pango::Weight::Bold));
            }
        }
        if self == Self::Large {
            list.insert(pango::AttrFloat::new_scale(1.4));
        }
        Some(list)
    }
}

/// The order of the parts of a date in `text`: the date 2033-11-22 in the format of the language. A calendar or
/// digits that give no known number give year, month, day.
fn order_in(text: &str) -> [Kind; 3] {
    let mut at = [
        (text.find("33"), Kind::Year),
        (text.find("11"), Kind::Month),
        (text.find("22"), Kind::Day),
    ];
    if at.iter().any(|(p, _)| p.is_none()) {
        return [Kind::Year, Kind::Month, Kind::Day];
    }
    at.sort_by_key(|&(p, _)| p);
    at.map(|(_, k)| k)
}

/// `d` in `format` of GLib, in the language of the system.
fn formatted(d: &Date, format: &str) -> String {
    let [month, day, hour, minute] = [d.month, d.day, d.hour, d.minute].map(|n| n as i32);
    glib::DateTime::from_utc(d.year as i32, month, day, hour, minute, 0.0)
        .and_then(|t| t.format(format))
        .map(Into::into)
        .unwrap_or_default()
}

fn text_of(d: &Date, kind: Kind) -> String {
    match kind {
        Kind::Year => d.year.to_string(),
        Kind::Month => formatted(d, "%b"),
        Kind::Day => d.day.to_string(),
    }
}

fn time_of(d: &Date) -> String {
    formatted(d, "%H:%M")
}

mod imp {
    use super::*;

    type Drawn = Option<(gdk::RGBA, gsk::RenderNode)>;

    #[derive(Default)]
    pub struct Ruler {
        pub model: RefCell<Option<GridModel>>,
        /// The index of the style in [`LOOKS`].
        pub style: Cell<usize>,
        /// Children that only have a color of the theme: the accent color, and the background and the text of a block.
        inks: [gtk::Box; 3],
        order: OnceCell<[Kind; 3]>,
        /// The shaped texts, each with the render node of its last color.
        texts: RefCell<HashMap<(String, Font), (pango::Layout, Drawn)>>,
        /// The state of the font for `texts`. A new font or text size gives another number.
        font: Cell<u32>,
        /// The axis and its labels from the press until the ruler is at rest again.
        pub axis: RefCell<Option<(Axis, Vec<Mark>)>>,
        /// 0 at rest, 1 with the full axis.
        open: Cell<f64>,
        change: OnceCell<adw::TimedAnimation>,
        /// The pixels at the top that the row of the library covers, and the full height of this row.
        pub cover: Cell<f64>,
        pub inset: Cell<f64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Ruler {
        const NAME: &'static str = "VerniciaRuler";
        type Type = super::Ruler;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            // The name of each photo has its date, so a screen reader needs no ruler.
            class.set_accessible_role(gtk::AccessibleRole::Presentation);
        }
    }

    impl ObjectImpl for Ruler {
        fn constructed(&self) {
            self.parent_constructed();
            let names = ["accent", "block", "block-text"];
            for (ink, name) in self.inks.iter().zip(names) {
                ink.add_css_class(&format!("grid-ruler-{name}"));
                ink.set_child_visible(false);
                ink.set_parent(&*self.obj());
            }
        }

        fn dispose(&self) {
            self.inks.iter().for_each(gtk::prelude::WidgetExt::unparent);
        }
    }

    impl WidgetImpl for Ruler {
        /// The width of two bold years and the space around them.
        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Vertical {
                return (0, 0, -1, -1);
            }
            let (year, _) = self.text("0000", Font::Bold).pixel_size();
            let width = 2 * (year as f32 + 2.0 * PAD * em(&*self.obj())).ceil() as i32;
            (width, width, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let ruler = self.model.borrow().as_ref().and_then(GridModel::ruler);
            let Some(ruler) = ruler else { return };
            let w = self.obj();
            let (width, height) = (w.width() as f32, w.height() as f32);
            let open = self.open.get();
            snapshot.push_clip(&graphene::Rect::new(0.0, 0.0, width, height));
            if open < 1.0 {
                let cover = self.cover.get() as f32;
                snapshot.push_opacity(1.0 - open);
                snapshot.push_clip(&graphene::Rect::new(0.0, cover, width, height - cover));
                snapshot.save();
                snapshot.translate(&graphene::Point::new(0.0, cover));
                self.draw_rest(snapshot, &ruler);
                snapshot.restore();
                snapshot.pop();
                snapshot.pop();
            }
            if let Some((axis, marks)) = self.axis.borrow().as_ref() {
                snapshot.push_opacity(open);
                self.draw_axis(snapshot, &ruler, axis, marks, open);
                snapshot.pop();
            }
            snapshot.pop();
        }
    }

    impl Ruler {
        pub fn order(&self) -> [Kind; 3] {
            *self.order.get_or_init(|| {
                let [year, month, day, hour, minute] = [2033, 11, 22, 0, 0];
                let date = Date {
                    year: i64::from(year),
                    month,
                    day,
                    hour,
                    minute,
                };
                order_in(&formatted(&date, "%x"))
            })
        }

        /// The height of a line of text.
        pub fn line(&self) -> f32 {
            self.text("0", Font::Bold).pixel_size().1 as f32
        }

        fn look(&self) -> &'static Look {
            &LOOKS[self.style.get()]
        }

        pub fn color(&self, ink: Ink) -> gdk::RGBA {
            let strong = adw::StyleManager::default().is_high_contrast();
            let strength = match ink {
                Ink::Accent => return self.inks[0].color(),
                Ink::Text => 1.0,
                Ink::Dim if strong => 1.0,
                Ink::Line if strong => 0.7,
                Ink::Dim => 0.65,
                Ink::Line => 0.4,
            };
            self.weak(strength)
        }

        /// The text color with the strength `strength`.
        fn weak(&self, strength: f32) -> gdk::RGBA {
            let color = self.obj().color();
            color.with_alpha(color.alpha() * strength)
        }

        /// The size of a place of a [`Look`] in pixels.
        fn unit(&self) -> f32 {
            self.obj().width() as f32 / WIDTH
        }

        /// The rectangle of a box from `x` in the direction of the text.
        fn area(&self, x: f32, y: f32, width: f32, height: f32) -> graphene::Rect {
            let x = match self.obj().direction() {
                gtk::TextDirection::Rtl => self.obj().width() as f32 - x - width,
                _ => x,
            };
            graphene::Rect::new(x, y, width, height)
        }

        /// The current date, the dates of the rows below it and the months.
        fn draw_rest(&self, snapshot: &gtk::Snapshot, ruler: &Dates) {
            let (line, pad) = (self.line(), PAD * em(&*self.obj()));
            let [day, year] = [self.day_and_month(&ruler.now), ruler.now.year.to_string()];
            let mut lines = [day, year];
            if self.order()[0] == Kind::Year {
                lines.reverse();
            }
            let mut y = pad;
            for text in lines {
                self.draw(snapshot, &text, Font::Bold, None, y, self.color(Ink::Text));
                y += line;
            }
            let time = formatted(&ruler.now, "%a %H:%M");
            self.draw(snapshot, &time, Font::Small, None, y, self.color(Ink::Dim));
            let top = y + line + pad;
            let bands = ruler.bands.iter().map(|b| {
                let name = Some(text_of(&b.date, Kind::Month));
                (b.top as f32, b.bottom as f32, b.odd, name)
            });
            self.draw_ground(snapshot, top, bands);
            for (mark, near) in ruler.labels(f64::from(top), f64::from(line)) {
                snapshot.push_opacity(near);
                self.draw_mark(snapshot, &mark, mark.y as f32, ruler.row as f32, false);
                snapshot.pop();
            }
        }

        /// The axis with its labels, and a band for the part of the library that the grid shows.
        fn draw_axis(
            &self,
            snapshot: &gtk::Snapshot,
            ruler: &Dates,
            axis: &Axis,
            marks: &[Mark],
            open: f64,
        ) {
            let (start, spread) = (axis.start(), 1.0 + (SPREAD - 1.0) * (1.0 - open));
            let place = |y: f64| (start + (y - start) * spread) as f32;
            let (width, height) = (self.obj().width() as f32, self.obj().height() as f32);
            // A band for each year. A library of one year has a band for each month.
            let count = |kind| marks.iter().filter(|m| m.kind >= kind).count();
            let kind = if count(Kind::Year) > 1 {
                Kind::Year
            } else {
                Kind::Month
            };
            let tops: Vec<f32> = marks
                .iter()
                .filter(|m| m.kind >= kind)
                .map(|m| place(m.y))
                .collect();
            let bands = tops.iter().enumerate().map(|(i, &y)| {
                let end = tops.get(i + 1).copied().unwrap_or(height);
                (y, end, i % 2 == 1, None)
            });
            self.draw_ground(snapshot, 0.0, bands);
            // Its first and its last line are at the lines of the dates there.
            let (top, bottom) = axis.shown(ruler.value, ruler.page);
            let (y, view) = (place(top).round(), ((bottom - top) as f32 + 1.0).max(3.0));
            let line = |y, height| graphene::Rect::new(0.0, y, width, height);
            snapshot.append_color(&self.weak(0.35), &line(y, view));
            // The fill alone has little contrast.
            for y in [y, y + view - 1.0] {
                snapshot.append_color(&self.color(Ink::Text), &line(y, 1.0));
            }
            for m in marks {
                self.draw_mark(snapshot, m, place(m.y), 0.0, true);
            }
            let ((up, down), color) = (axis.more(), self.color(Ink::Text));
            if up {
                let y = self.inset.get() as f32;
                self.draw(snapshot, MORE, Font::Bold, None, y, color);
            }
            if down {
                let y = height - self.line();
                self.draw(snapshot, MORE, Font::Bold, None, y, color);
            }
        }

        /// The rail or the bands, below `top`. A band has its two ends, its look and its name.
        fn draw_ground(
            &self,
            snapshot: &gtk::Snapshot,
            top: f32,
            bands: impl Iterator<Item = (f32, f32, bool, Option<String>)>,
        ) {
            let (u, height) = (self.unit(), self.obj().height() as f32);
            match self.look().extra {
                Extra::Rail => {
                    let rail = self.area(RAIL * u - 1.0, top, 2.0, height - top);
                    snapshot.append_color(&self.color(Ink::Line), &rail);
                }
                Extra::Bands => {
                    for (from, to, odd, name) in bands {
                        let from = from.max(top);
                        let to = to.min(height);
                        if to <= from {
                            continue;
                        }
                        let color = match odd {
                            true => self.weak(0.08),
                            false => self.color(Ink::Accent).with_alpha(0.38),
                        };
                        let band = self.area(0.0, from, BAND * u, to - from);
                        snapshot.append_color(&color, &band);
                        if let Some(name) = name {
                            self.draw_up(snapshot, &name, &band);
                        }
                    }
                }
                Extra::Ticks | Extra::Blocks => {}
            }
        }

        /// The name of a month from the bottom to the top at the top of `band`, when it has room there.
        fn draw_up(&self, snapshot: &gtk::Snapshot, name: &str, band: &graphene::Rect) {
            let text = self.text(name, Font::Bold);
            let (length, height) = text.pixel_size();
            let (length, pad) = (length as f32, PAD * em(&*self.obj()));
            if length + 2.0 * pad > band.height() {
                return;
            }
            snapshot.save();
            let x = band.x() + (band.width() - height as f32) / 2.0;
            let start = graphene::Point::new(x.round(), (band.y() + pad + length).round());
            snapshot.translate(&start);
            snapshot.rotate(-90.0);
            self.show(snapshot, name, Font::Bold, self.color(Ink::Text));
            snapshot.restore();
        }

        /// The line of the date `m` at `y` and its label. The axis has only the part of the date that changes, and at
        /// rest, `row` is the height of a row.
        fn draw_mark(&self, snapshot: &gtk::Snapshot, m: &Mark, y: f32, row: f32, axis: bool) {
            let (look, u, line) = (self.look(), self.unit(), self.line());
            let k = m.kind as usize;
            let width = self.obj().width() as f32;
            let from = look.from[k] * u;
            if m.y > 0.0 {
                let part = self.area(from, 0.0, width - from, 0.0);
                self.stroke(
                    snapshot,
                    m.kind,
                    true,
                    y,
                    (part.x(), part.x() + part.width()),
                );
            }
            let text = self.color(if m.kind == Kind::Day {
                Ink::Dim
            } else {
                Ink::Text
            });
            // On the axis, only a year is strong.
            let font = if m.kind == Kind::Day || (axis && m.kind == Kind::Month) {
                Font::Normal
            } else {
                Font::Bold
            };
            let mut y = y + if axis { 1.0 } else { 0.35 * line };
            match look.extra {
                Extra::Ticks if !axis => {
                    for i in 1..5 {
                        let y = (m.y as f32 + row * i as f32 / 5.0).round();
                        let tick = self.area(70.0 * u, y, width - 70.0 * u, 1.0);
                        snapshot.append_color(&self.color(Ink::Line), &tick);
                    }
                }
                Extra::Rail => {
                    let r = [3.5, 5.5, 7.0][k];
                    let dot = self.area(RAIL * u - r, m.y as f32 - r, 2.0 * r, 2.0 * r);
                    // On the axis, the place of the line is not the one of the mark.
                    let shift = if axis { y - 1.0 - m.y as f32 } else { 0.0 };
                    let dot = gsk::RoundedRect::from_rect(dot.offset_r(0.0, shift), r);
                    let color = self.color(Ink::Text);
                    snapshot.append_border(&dot, &[if k == 0 { 1.5 } else { r }; 4], &[color; 4]);
                }
                Extra::Blocks if m.kind == Kind::Year || (m.kind == Kind::Month && !axis) => {
                    let block = self.area(0.0, y.round(), BLOCK * u, line + 2.0);
                    snapshot.append_color(&self.inks[1].color(), &block);
                    let month = text_of(&m.date, Kind::Month);
                    let name = match (axis, m.kind) {
                        (true, _) => m.date.year.to_string(),
                        (_, Kind::Year) if self.order()[0] == Kind::Year => {
                            format!("{} {month}", m.date.year)
                        }
                        (_, Kind::Year) => format!("{month} {}", m.date.year),
                        _ => month,
                    };
                    let color = self.inks[2].color();
                    self.draw(
                        snapshot,
                        &name,
                        Font::Bold,
                        Some(look.label),
                        y + 1.0,
                        color,
                    );
                    if axis {
                        return;
                    }
                    y += line + 4.0;
                }
                _ => {}
            }
            let mut put = |text: &str, font, color| {
                self.draw(snapshot, text, font, Some(look.label), y, color);
                y += line;
            };
            if axis {
                put(&text_of(&m.date, m.kind), font, text);
                return;
            }
            let day = m.date.day.to_string();
            let weekday = formatted(&m.date, "%a");
            let date = match m.kind {
                Kind::Day => day.clone(),
                _ => self.day_and_month(&m.date),
            };
            let year = (m.kind == Kind::Year).then(|| m.date.year.to_string());
            match look.extra {
                Extra::Ticks => {
                    if let Some(year) = year {
                        put(&year, font, text);
                    }
                    put(&date, font, text);
                }
                Extra::Rail => {
                    put(&date, font, text);
                    if let Some(year) = year {
                        put(&year, font, text);
                    }
                }
                Extra::Bands => {
                    put(&day, font, text);
                    put(&weekday, Font::Small, self.color(Ink::Dim));
                }
                Extra::Blocks => {
                    let large = self.text(&day, Font::Large);
                    let (x, _) = look.label;
                    let after = x + (large.pixel_size().0 as f32 + 0.3 * line) / u;
                    // The two texts have one base line.
                    let base = |t: &pango::Layout| t.baseline() as f32 / pango::SCALE as f32;
                    let down = base(&large) - base(&self.text(&weekday, Font::Normal));
                    put(&day, Font::Large, self.color(Ink::Text));
                    let (y, color) = (y - line + down, self.color(Ink::Dim));
                    self.draw(
                        snapshot,
                        &weekday,
                        Font::Normal,
                        Some((after, false)),
                        y,
                        color,
                    );
                }
            }
        }

        /// The day and the month of `d` in the order of the language.
        fn day_and_month(&self, d: &Date) -> String {
            let parts = self.order().into_iter().filter(|&k| k != Kind::Year);
            parts.map(|k| text_of(d, k)).collect::<Vec<_>>().join(" ")
        }

        /// Draws a part of the line of a date of `kind` with its middle at `at`: from left to right or from the top to the
        /// bottom. A dash starts at the end side of the ruler or at the start of a step, so the parts of a line fit.
        pub fn stroke(
            &self,
            snapshot: &gtk::Snapshot,
            kind: Kind,
            across: bool,
            at: f32,
            (from, to): (f32, f32),
        ) {
            let s = self.look().strokes[kind as usize];
            let (at, length) = (at.round() - (s.width / 2.0).floor(), to - from);
            let rect = match across {
                true => graphene::Rect::new(from, at, length, s.width),
                false => graphene::Rect::new(at, from, s.width, length),
            };
            let (color, (on, off)) = (self.color(s.ink), s.dash);
            if off == 0.0 {
                snapshot.append_color(&color, &rect);
                return;
            }
            let origin = if across {
                self.obj().width() as f32
            } else {
                from
            };
            let point = |d: f32| match across {
                true => graphene::Point::new(origin + d, 0.0),
                false => graphene::Point::new(0.0, origin + d),
            };
            let (none, edge) = (color.with_alpha(0.0), on / (on + off));
            snapshot.append_repeating_linear_gradient(
                &rect,
                &point(0.0),
                &point(on + off),
                &[
                    gsk::ColorStop::new(0.0, color),
                    gsk::ColorStop::new(edge, color),
                    gsk::ColorStop::new(edge, none),
                    gsk::ColorStop::new(1.0, none),
                ],
            );
        }

        /// Starts the change to the axis (`open`) or back to the rest. With no animations in the settings of the desktop,
        /// it comes at once.
        pub fn change(&self, open: bool) {
            let change = self.change.get_or_init(|| {
                let weak = self.obj().downgrade();
                let target = adw::CallbackAnimationTarget::new(move |v| {
                    let Some(ruler) = weak.upgrade() else { return };
                    ruler.imp().open.set(v);
                    ruler.queue_draw();
                });
                let change = adw::TimedAnimation::new(&*self.obj(), 0.0, 1.0, CHANGE_MS, target);
                let weak = self.obj().downgrade();
                change.connect_done(move |c| {
                    // The first value of a press is also 0, so the value alone does not show the end of a release.
                    if let Some(ruler) = weak.upgrade().filter(|_| c.value_to() == 0.0) {
                        ruler.imp().axis.take();
                    }
                });
                change
            });
            change.pause();
            change.set_value_from(self.open.get());
            change.set_value_to(if open { 1.0 } else { 0.0 });
            change.play();
        }

        /// The shaped `text`. A scroll shows the same few texts in each frame, so each is shaped one time.
        pub(super) fn text(&self, text: &str, font: Font) -> pango::Layout {
            let state = self.obj().pango_context().serial();
            if self.font.replace(state) != state {
                self.texts.borrow_mut().clear();
            }
            let key = (text.to_owned(), font);
            if let Some((l, _)) = self.texts.borrow().get(&key) {
                return l.clone();
            }
            let layout = self.obj().create_pango_layout(Some(text));
            layout.set_attributes(font.attributes().as_ref());
            let mut texts = self.texts.borrow_mut();
            if texts.len() >= TEXTS {
                texts.clear();
            }
            texts.insert(key, (layout.clone(), None));
            layout
        }

        /// Draws the full `text` at the origin. A new render node for each frame costs more than the move of a kept one.
        fn show(&self, snapshot: &gtk::Snapshot, text: &str, font: Font, color: gdk::RGBA) {
            let layout = self.text(text, font);
            let mut texts = self.texts.borrow_mut();
            let Some((_, drawn)) = texts.get_mut(&(text.to_owned(), font)) else {
                return;
            };
            if drawn.as_ref().is_none_or(|(c, _)| *c != color) {
                let s = gtk::Snapshot::new();
                s.append_layout(&layout, &color);
                *drawn = s.to_node().map(|n| (color, n));
            }
            if let Some((_, node)) = drawn {
                snapshot.append_node(&*node);
            }
        }

        /// Draws `text` at `y`, from the place `at` of a [`Look`] or up to it. With no place, it is in the middle of the
        /// ruler. A text that is wider than its room is cut at its end.
        pub(super) fn draw(
            &self,
            snapshot: &gtk::Snapshot,
            text: &str,
            font: Font,
            at: Option<(f32, bool)>,
            y: f32,
            color: gdk::RGBA,
        ) {
            let mut layout = self.text(text, font);
            let (u, width) = (self.unit(), self.obj().width() as f32);
            let room = match at {
                Some((x, true)) => x * u,
                Some((x, false)) => width - x * u,
                None => width,
            };
            let cut = layout.pixel_size().0 as f32 > room;
            if cut {
                // The cache keeps the full text for a wider room.
                layout = layout.copy();
                layout.set_ellipsize(pango::EllipsizeMode::End);
                layout.set_width(room as i32 * pango::SCALE);
            }
            let size = layout.pixel_size().0 as f32;
            let x = match at {
                Some((_, true)) => room - size,
                Some((x, false)) => x * u,
                None => (room - size) / 2.0,
            };
            snapshot.save();
            let x = self.area(x, 0.0, size, 0.0).x();
            snapshot.translate(&graphene::Point::new(x.round(), y.round()));
            if cut {
                snapshot.append_layout(&layout, &color);
            } else {
                self.show(snapshot, text, font, color);
            }
            snapshot.restore();
        }
    }
}

glib::wrapper! {
    pub struct Ruler(ObjectSubclass<imp::Ruler>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

#[cfg(all(test, feature = "uitest"))]
impl Ruler {
    /// Draws `text` in a room that is too small for it and gives the text of the cache for a wider room. True: it is cut.
    pub fn a_cut_text_stays_cut(&self, text: &str) -> bool {
        let (imp, at) = (self.imp(), Some((WIDTH - 1.0, false)));
        let color = imp.color(Ink::Text);
        imp.draw(&gtk::Snapshot::new(), text, Font::Bold, at, 0.0, color);
        imp.text(text, Font::Bold).is_ellipsized()
    }
}

impl Ruler {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Shows the dates of `model`. Call `queue_draw` after each new view of the model.
    pub fn set_model(&self, model: &GridModel) {
        self.imp().model.replace(Some(model.clone()));
        self.queue_draw();
    }

    pub fn model(&self) -> Option<GridModel> {
        self.imp().model.borrow().clone()
    }

    pub fn set_style(&self, style: RulerStyle) {
        let all = vernicia_core::settings::RULER_STYLES;
        let i = all.iter().position(|(_, s)| *s == style);
        self.imp().style.set(i.unwrap_or_default());
        self.queue_draw();
    }

    /// Changes the ruler to the axis for a press at `y`. Returns `false` when there is nothing to scroll.
    pub fn press(&self, y: f64) -> bool {
        let (imp, line) = (self.imp(), f64::from(self.imp().line()));
        // The first and the last line are for the marks of the parts out of the axis, and a label needs a line.
        let first = line + imp.inset.get();
        let ends = (first.min(y), (f64::from(self.height()) - 2.0 * line).max(y));
        let axis = imp.model.borrow().as_ref().and_then(|m| m.axis(y, ends));
        let Some((axis, marks)) = axis else {
            return false;
        };
        let marks = spaced(&marks, y, line + 2.0);
        imp.axis.replace(Some((axis, marks)));
        imp.change(true);
        true
    }

    /// The row of the library covers `cover` pixels at the top, and it has the height `inset`.
    pub fn set_cover(&self, cover: f64, inset: f64) {
        self.imp().cover.set(cover);
        self.imp().inset.set(inset);
        self.queue_draw();
    }

    /// Changes back to the dates of the rows.
    pub fn release(&self) {
        self.imp().change(false);
    }

    /// The scroll position for the pointer at `y`, from the press to the release.
    pub fn value_at(&self, y: f64) -> Option<f64> {
        let axis = self.imp().axis.borrow();
        axis.as_ref().map(|(a, _)| a.value_at(y))
    }

    /// The labels of the axis, none at rest.
    #[cfg(all(test, feature = "uitest"))]
    pub fn marks(&self) -> Vec<Mark> {
        let axis = self.imp().axis.borrow();
        axis.as_ref().map_or(Vec::new(), |(_, m)| m.clone())
    }

    /// The place of the scroll position on the axis, and its full date and time.
    pub fn current(&self) -> Option<(f64, String)> {
        let imp = self.imp();
        let dates = imp.model.borrow().as_ref().and_then(GridModel::ruler)?;
        let y = imp.axis.borrow().as_ref()?.0.y_at(dates.value);
        let [a, b, c] = imp.order().map(|k| text_of(&dates.now, k));
        Some((y, format!("{a} {b} {c} {}", time_of(&dates.now))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_follows_the_language() {
        use Kind::{Day as D, Month as M, Year as Y};
        assert_eq!(order_in("11/22/2033"), [M, D, Y]);
        assert_eq!(order_in("22.11.33"), [D, M, Y]);
        assert_eq!(order_in("西元2033年11月22日"), [Y, M, D]);
        assert_eq!(order_in("۱۴۱۲/۰۹/۰۱"), [Y, M, D]);
    }
}
