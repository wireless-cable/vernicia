//! The viewer on the full screen (VIEW-027) and the slideshow (VIEW-028). The widgets of the viewer stay the same: the bars
//! of the window and the metadata panel go, and the controls of `fullscreen.blp` are over the picture. They hide with the
//! pointer when nothing happens. A slideshow is always on the full screen.
//!
//! The state is here and not in the state of the window, because a desktop can refuse or end the full screen. Each way out
//! goes through [`leave`]: the viewer closed, another page, the close of the locked view (VLT-022), the end of the window.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_viewmodel::grid::GridModel;
use vernicia_viewmodel::slideshow::{AWAKE, PAUSE, SLIDESHOW, Slideshow};
use vernicia_viewmodel::viewer::{Action, FULLSCREEN, FULLSCREEN_KEYS, Round};

use crate::slider::Slider;
use crate::strip::Strip;
use crate::{
    App, Pane, RESOURCES, act_in_viewer, library_row, object, panes, selected_in, set_actions,
    shown_pane, trash, viewing, zoom,
};

/// The controls hide this time after the last move of the pointer.
const HIDE: Duration = Duration::from_secs(3);
/// The slider of the zoom stays this time after a zoom while the other controls are hidden.
const PEEK: Duration = Duration::from_millis(1500);
/// A swipe with a finger is at least this fast, in pixels each second.
const SWIPE: f64 = 300.0;
/// The interfaces of the screen savers. Each one has the signal `ActiveChanged(b)`.
pub const SAVERS: [&str; 5] = [
    "org.freedesktop.ScreenSaver",
    "org.gnome.ScreenSaver",
    "org.cinnamon.ScreenSaver",
    "org.mate.ScreenSaver",
    "org.xfce.ScreenSaver",
];

/// The place of a timer that can stop.
pub type Timer = RefCell<Option<glib::SourceId>>;

pub struct Full {
    app: RefCell<Weak<App>>,
    /// What goes from the window: the bars above and below the page.
    pub bars: [gtk::Widget; 2],
    pub place: gtk::Label,
    pub pause: gtk::Button,
    pub pause_content: adw::ButtonContent,
    /// *Cast to Device*. It shows only with the program.
    pub cast: gtk::Button,
    slideshow: gtk::Button,
    slideshow_content: adw::ButtonContent,
    /// The part of the time that the picture had.
    pub line: gtk::DrawingArea,
    /// Everything over the picture without `line` and `locked`.
    pub controls: [gtk::Widget; 4],
    /// *Lock Again* and the warning of the locked view. To let it stay on the screen, take it out of [`Full::hiding`].
    pub locked: gtk::Widget,
    warning: gtk::Label,
    /// The scale of the picture (VIEW-030).
    pub slider: Slider,
    /// The pictures of a series or the versions. It is over the picture in the window too.
    pub strip: Strip,
    /// The slider shows alone while it runs: the zoom changed.
    pub peek: Timer,
    on: Cell<bool>,
    /// The grid opened the photo directly on the full screen, so [`toggle`] goes back to the grid.
    from_grid: Cell<bool>,
    /// The desktop had the window on the full screen before.
    before: Cell<bool>,
    pub hidden: Cell<bool>,
    /// The last place of the pointer: GTK also reports a move when the widget below the pointer changes.
    pointer: Cell<(f64, f64)>,
    pub hide: Timer,
    pub show: Cell<Option<Slideshow>>,
    /// The model of the slideshow. A reference would keep the pictures of a closed locked view.
    model: glib::WeakRef<GridModel>,
    /// The next event of the slideshow.
    pub timer: Timer,
    pub animation: RefCell<Option<adw::TimedAnimation>>,
    /// The number of the inhibit while the computer must stay awake. 0: the desktop has none.
    pub awake: Cell<Option<u32>>,
    savers: RefCell<Vec<gio::SignalSubscription>>,
}

impl Full {
    /// `b` is the builder of `window.blp`.
    pub fn new(b: &gtk::Builder) -> Self {
        let fb = gtk::Builder::from_resource(&format!("{RESOURCES}/fullscreen.ui"));
        let f = Self {
            app: RefCell::default(),
            bars: [object(b, "bars"), object(b, "status_bar")],
            place: object(&fb, "place"),
            pause: object(&fb, "pause"),
            pause_content: object(&fb, "pause_content"),
            cast: object(&fb, "cast"),
            slideshow: object(&fb, "slideshow"),
            slideshow_content: object(&fb, "slideshow_content"),
            line: object(&fb, "line"),
            controls: ["place", "buttons", "previous", "next"].map(|id| object(&fb, id)),
            locked: object(&fb, "locked"),
            warning: object(&fb, "locked_text"),
            slider: zoom::slider(),
            strip: Strip::new(),
            peek: RefCell::default(),
            on: Cell::default(),
            from_grid: Cell::default(),
            before: Cell::default(),
            hidden: Cell::default(),
            pointer: Cell::default(),
            hide: RefCell::default(),
            show: Cell::default(),
            model: glib::WeakRef::new(),
            timer: RefCell::default(),
            animation: RefCell::default(),
            awake: Cell::default(),
            savers: RefCell::default(),
        };
        let root = &f.slider.root;
        root.set_halign(gtk::Align::End);
        root.set_valign(gtk::Align::End);
        root.add_css_class("fullscreen-control");
        let warning: gtk::Label = object(b, "locked_warning");
        for name in ["label", "visible"] {
            warning
                .bind_property(name, &f.warning, name)
                .sync_create()
                .build();
        }
        let over: gtk::Overlay = object(b, "window_overlay");
        let own = [&f.locked, f.slider.root.upcast_ref(), f.line.upcast_ref()];
        for w in f.controls.iter().chain(own) {
            w.set_visible(false);
            over.add_overlay(w);
        }
        f
    }

    /// What hides when nothing happens.
    fn hiding(&self) -> impl Iterator<Item = &gtk::Widget> {
        let own = [self.slider.root.upcast_ref(), self.strip.root.upcast_ref()];
        self.controls.iter().chain([&self.locked]).chain(own)
    }

    pub fn app(&self) -> Weak<App> {
        self.app.borrow().clone()
    }

    pub fn is_on(&self) -> bool {
        self.on.get()
    }

    /// True while the pictures change with no action of the user.
    pub fn moves(&self) -> bool {
        self.show.get().is_some_and(|s| !s.is_paused())
    }
}

fn now() -> Duration {
    Duration::from_micros(glib::monotonic_time().max(0) as u64)
}

/// The time of a picture in the settings.
fn time(app: &App) -> Duration {
    Duration::from_secs(app.settings.borrow().slideshow_seconds.into())
}

/// Removes the timer. A timer that fires takes itself out of its place first.
fn stop_timer(slot: &Timer) {
    let old = slot.take();
    if let Some(old) = old {
        old.remove();
    }
}

/// Runs `f` after `time`, in place of the timer before.
fn start_timer(app: &App, slot: fn(&Full) -> &Timer, time: Duration, f: fn(&App)) {
    stop_timer(slot(&app.full));
    let a = app.full.app();
    let id = glib::timeout_add_local_once(time, move || {
        if let Some(app) = a.upgrade() {
            slot(&app.full).take();
            f(&app);
        }
    });
    slot(&app.full).replace(Some(id));
}

/// Adds the actions and connects the pointer, the fingers and the state of the window.
pub fn bind(app: &Rc<App>) {
    let (f, ui) = (&app.full, &app.ui);
    f.app.replace(Rc::downgrade(app));
    let action = |name: &str, run: fn(&App)| {
        let a = Rc::downgrade(app);
        gio::ActionEntry::builder(name)
            .activate(move |_: &adw::ApplicationWindow, _, _| {
                if let Some(app) = a.upgrade() {
                    run(&app);
                }
            })
            .build()
    };
    ui.window.add_action_entries([
        action(FULLSCREEN, toggle),
        action(SLIDESHOW, |app| match app.full.show.get() {
            Some(_) => stop(app),
            None => start(app),
        }),
        action(PAUSE, |app| match app.full.moves() {
            true => pause(app),
            false => resume(app),
        }),
    ]);

    for pane in panes(app) {
        let keys = gtk::ShortcutController::new();
        for key in FULLSCREEN_KEYS {
            let a = Rc::downgrade(app);
            let open = gtk::CallbackAction::new(move |_, _| {
                match a.upgrade().is_some_and(|app| open_focused(&app)) {
                    true => glib::Propagation::Stop,
                    false => glib::Propagation::Proceed,
                }
            });
            let key = gtk::ShortcutTrigger::parse_string(key);
            keys.add_shortcut(gtk::Shortcut::new(key, Some(open)));
        }
        pane.area.add_controller(keys);
    }

    let a = Rc::downgrade(app);
    f.line.set_draw_func(move |line, cr, w, h| {
        let Some(show) = a.upgrade().and_then(|a| a.full.show.get()) else {
            return;
        };
        cr.set_source_color(&line.color());
        cr.rectangle(0.0, 0.0, f64::from(w) * show.part(now()), h.into());
        let _ = cr.fill();
    });

    let pointer = gtk::EventControllerMotion::new();
    pointer.set_propagation_phase(gtk::PropagationPhase::Capture);
    let a = Rc::downgrade(app);
    pointer.connect_motion(move |_, x, y| {
        if let Some(app) = a.upgrade()
            && app.full.pointer.replace((x, y)) != (x, y)
        {
            reveal(&app);
        }
    });
    ui.window.add_controller(pointer);
    let a = Rc::downgrade(app);
    ui.window.connect_focus_widget_notify(move |_| {
        if let Some(app) = a.upgrade() {
            reveal(&app);
        }
    });

    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    let a = Rc::downgrade(app);
    // GTK starts to count again when the pointer moves, so a fast second pan is no double click.
    click.connect_pressed(move |_, n, _, _| {
        let Some(app) = a.upgrade() else { return };
        reveal(&app);
        if n % 2 == 0 {
            let window = &app.ui.window;
            gio::prelude::ActionGroupExt::activate_action(window, FULLSCREEN, None);
        }
    });
    ui.viewer_scroll.add_controller(click);

    let swipe = gtk::GestureSwipe::new();
    swipe.set_touch_only(true);
    let a = Rc::downgrade(app);
    swipe.connect_swipe(move |_, x, y| {
        let Some((app, m)) = a.upgrade().and_then(|a| viewing(&a).map(|m| (a, m))) else {
            return;
        };
        // In a zoomed picture, the finger pans. GTK gives this signal also when a pinch takes the finger.
        if !app.zoom.pinch.get()
            && m.viewer_open()
            && !m.viewer_pans()
            && x.abs() > SWIPE.max(2.0 * y.abs())
        {
            let to = match x < 0.0 {
                true => Action::Next,
                false => Action::Previous,
            };
            act_in_viewer(&app, &m, to);
        }
    });
    ui.viewer_scroll.add_controller(swipe);

    // The warning can come at any time.
    let a = Rc::downgrade(app);
    f.warning.connect_visible_notify(move |_| {
        if let Some(app) = a.upgrade() {
            reveal(&app);
        }
    });

    // The desktop can end the full screen too.
    let a = Rc::downgrade(app);
    ui.window.connect_fullscreened_notify(move |w| {
        if let Some(app) = a.upgrade().filter(|_| !w.is_fullscreen()) {
            leave(&app);
        }
    });
    // Nobody sees the window, for example while the screen is locked.
    let a = Rc::downgrade(app);
    ui.window.connect_suspended_notify(move |w| {
        if let Some(app) = a.upgrade().filter(|_| w.is_suspended()) {
            pause(&app);
        }
    });
}

/// The command *Fullscreen* of the open viewer.
fn toggle(app: &App) {
    let back = app.full.from_grid.get();
    if !leave(app) {
        enter(app);
    } else if let Some(m) = viewing(app).filter(|_| back) {
        act_in_viewer(app, &m, Action::Close);
    }
}

/// Opens the photo with the focus in the grid on the full screen. `false` when no photo has the focus, for example while
/// a menu shows. Also `false` while the trash works: its actions are off, and with them each way out of the full screen.
fn open_focused(app: &App) -> bool {
    if trash::is_shown(app) && app.trash.busy() {
        return false;
    }
    let pane = shown_pane(app);
    let Some(pos) = pane.area.focused() else {
        return false;
    };
    open(pane, pos);
    enter(app);
    app.full.from_grid.set(app.full.is_on());
    true
}

fn open(pane: &Pane, pos: u32) {
    let open = "list.activate-item";
    let _ = pane.view.activate_action(open, Some(&pos.to_variant()));
}

/// Puts the open viewer on the full screen.
fn enter(app: &App) {
    let f = &app.full;
    if f.is_on() || !viewing(app).is_some_and(|m| m.viewer_open()) {
        return;
    }
    let window = &app.ui.window;
    app.ui.motion.end();
    f.on.set(true);
    f.before.set(window.is_fullscreen());
    // The focus can be in a part that goes.
    app.ui.viewer_picture.grab_focus();
    set_layout(app);
    set_actions(app);
    window.fullscreen();
    reveal(app);
}

/// Brings the window back, and ends the slideshow. `false` when the viewer was not on the full screen.
pub fn leave(app: &App) -> bool {
    let f = &app.full;
    if !f.on.replace(false) {
        return false;
    }
    f.from_grid.set(false);
    stop(app);
    app.ui.motion.end();
    if has_focus(app) {
        app.ui.viewer_picture.grab_focus();
    }
    stop_timer(&f.hide);
    stop_timer(&f.peek);
    set_hidden(app, false);
    set_layout(app);
    set_actions(app);
    if !f.before.get() {
        app.ui.window.unfullscreen();
    }
    true
}

/// Shows the parts of the window, or only the picture with its controls.
fn set_layout(app: &App) {
    let (f, ui) = (&app.full, &app.ui);
    let on = f.is_on();
    let bars = f.bars.iter().chain(&ui.viewer_buttons);
    for w in bars.chain([app.trash.bar()]) {
        w.set_visible(!on);
    }
    library_row::put(app);
    let details = app.settings.borrow().viewer_details;
    ui.viewer_panel_scroll.set_visible(details && !on);
    for w in &f.controls {
        w.set_visible(on);
    }
    f.locked.set_visible(on && app.vault.in_view());
    match on {
        true => ui.viewer_box.add_css_class("viewer-full"),
        false => ui.viewer_box.remove_css_class("viewer-full"),
    }
    show_controls(app);
}

/// One of the controls has the keyboard focus.
pub fn has_focus(app: &App) -> bool {
    let focus = gtk::prelude::RootExt::focus(&app.ui.window);
    let inside = |f: gtk::Widget| {
        let mut all = app.full.hiding();
        all.any(|c| f == *c || f.is_ancestor(c))
    };
    focus.is_some_and(inside)
}

/// Shows the controls and the pointer for [`HIDE`].
fn reveal(app: &App) {
    if app.full.is_on() {
        set_hidden(app, false);
        start_timer(app, |f| &f.hide, HIDE, hide);
    }
}

/// Hides them. While the pointer or the focus is on a control, nothing hides: the next move starts the time again.
fn hide(app: &App) {
    let below = |w: &gtk::Widget| w.state_flags().contains(gtk::StateFlags::PRELIGHT);
    if !has_focus(app) && !app.full.hiding().any(below) {
        set_hidden(app, true);
    }
}

/// A hidden control takes no click, but it can get the focus: this shows it again.
fn set_hidden(app: &App, hidden: bool) {
    let f = &app.full;
    if f.hidden.replace(hidden) == hidden {
        return;
    }
    for w in f.hiding() {
        let peeks = w == f.slider.root.upcast_ref::<gtk::Widget>() && f.peek.borrow().is_some();
        set_away(w, hidden && !peeks);
    }
    let cursor = hidden.then_some("none");
    app.ui.viewer_overlay.set_cursor_from_name(cursor);
    show_line(app);
}

fn set_away(w: &gtk::Widget, away: bool) {
    w.set_can_target(!away);
    match away {
        true => w.add_css_class("fullscreen-hidden"),
        false => w.remove_css_class("fullscreen-hidden"),
    }
}

/// The zoom changed: the slider shows for [`PEEK`], also while the other controls are hidden.
pub fn zoomed(app: &App) {
    let root = &app.full.slider.root;
    if app.full.is_on() {
        set_away(root.upcast_ref(), false);
        start_timer(
            app,
            |f| &f.peek,
            PEEK,
            |app| {
                set_away(app.full.slider.root.upcast_ref(), app.full.hidden.get());
            },
        );
    }
}

/// Starts a slideshow: from the picture of the viewer through the list, or in the grid through the selected ones.
fn start(app: &App) {
    let Some(model) = viewing(app) else { return };
    let mut round = Round::All;
    if !model.viewer_open() {
        let pane = shown_pane(app);
        let selected = selected_in(pane);
        let [first, _, ..] = selected[..] else {
            return;
        };
        round = Round::Of(selected);
        open(pane, first);
    }
    enter(app);
    let f = &app.full;
    if !f.is_on() {
        return;
    }
    model.set_viewer_round(Some(round));
    f.model.set(Some(&model));
    f.show.set(Some(Slideshow::new(time(app), now())));
    // The button keeps the controls on the screen while it has the focus.
    app.ui.viewer_picture.grab_focus();
    set_actions(app);
    sync(app);
    glib::spawn_future_local(watch_lock(f.app()));
}

/// Ends the slideshow. Its picture stays.
fn stop(app: &App) {
    let f = &app.full;
    if f.show.take().is_none() {
        return;
    }
    if let Some(m) = f.model.upgrade() {
        m.set_viewer_round(None);
    }
    f.model.set(None);
    f.savers.take();
    set_actions(app);
    sync(app);
}

/// Changes the time of the slideshow, when one is there.
fn change(app: &App, f: impl FnOnce(&mut Slideshow)) {
    if let Some(mut show) = app.full.show.get() {
        f(&mut show);
        app.full.show.set(Some(show));
        sync(app);
    }
}

fn pause(app: &App) {
    if app.full.moves() {
        change(app, |s| s.pause(now()));
        set_actions(app);
    }
}

fn resume(app: &App) {
    change(app, |s| s.resume(now()));
    set_actions(app);
}

/// An action of the viewer ran, after the start of its transition: the picture that shows gets its full time.
pub fn acted(app: &App) {
    let time = time(app);
    change(app, |s| s.restart(time, now()));
}

/// The viewer shows something else: another place, or a better picture.
pub fn shown(app: &App) {
    let f = &app.full;
    if f.is_on() {
        show_controls(app);
    }
    if f.show.get().is_some_and(|s| !s.runs() && !s.is_paused()) {
        sync(app);
    }
}

/// The picture is on the screen, and no better one comes.
fn is_ready(app: &App) -> bool {
    let last = |m: GridModel| m.viewer_settled() && m.viewer_image_generation() == app.shown.get();
    !app.ui.motion.runs() && app.full.model.upgrade().is_some_and(last)
}

/// Makes the timer, the controls and the inhibit fit the state of the slideshow. In a pause, nothing runs.
fn sync(app: &App) {
    let f = &app.full;
    if is_ready(app)
        && let Some(mut show) = f.show.get()
    {
        show.on_screen(now());
        f.show.set(Some(show));
    }
    match f.show.get().and_then(|s| s.rest(now())) {
        Some(rest) => start_timer(app, |f| &f.timer, rest, tick),
        None => stop_timer(&f.timer),
    }
    keep_awake(app);
    show_controls(app);
    show_line(app);
}

fn tick(app: &App) {
    let Some(mut show) = app.full.show.get() else {
        return;
    };
    let next = show.tick(now());
    app.full.show.set(Some(show));
    match app.full.model.upgrade().filter(|_| next) {
        Some(m) => act_in_viewer(app, &m, Action::Next),
        None => sync(app),
    }
}

/// The computer stays awake with its screen on while the pictures change, also in the locked view.
fn keep_awake(app: &App) {
    let (f, on) = (&app.full, app.full.moves());
    if f.awake.get().is_some() == on {
        return;
    }
    // At the end of the window, the window has no application any more.
    let Some(gapp) = gio::Application::default().and_downcast::<gtk::Application>() else {
        return;
    };
    match f.awake.take() {
        Some(0) => {}
        Some(cookie) => gapp.uninhibit(cookie),
        None => {
            let flags = gtk::ApplicationInhibitFlags::IDLE;
            let cookie = gapp.inhibit(Some(&app.ui.window), flags, Some(AWAKE));
            f.awake.set(Some(cookie));
        }
    }
}

/// Stops the time of the slideshow when the screen locks. The signals are on the session bus.
async fn watch_lock(app: Weak<App>) {
    let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
        return;
    };
    let runs = |a: &Rc<App>| a.full.show.get().is_some();
    let Some(a) = app.upgrade().filter(runs) else {
        return;
    };
    let all = SAVERS.map(|name| {
        let (app, flags) = (app.clone(), gio::DBusSignalFlags::NONE);
        let changed = Some("ActiveChanged");
        bus.subscribe_to_signal(None, Some(name), changed, None, None, flags, move |s| {
            let locks = s.parameters.get::<(bool,)>() == Some((true,));
            if let Some(app) = app.upgrade().filter(|_| locks) {
                pause(&app);
            }
        })
    });
    a.full.savers.replace(all.into());
}

/// Copies the state into the texts of the controls.
fn show_controls(app: &App) {
    let f = &app.full;
    let place = viewing(app).map(|m| m.viewer_place());
    f.place.set_text(&place.unwrap_or_default());
    let show = f.show.get();
    let slideshow = match show {
        Some(_) => ("media-playback-stop-symbolic", "Stop Slideshow"),
        None => ("media-playback-start-symbolic", "Slideshow"),
    };
    let pause = match show.is_some_and(|s| s.is_paused()) {
        true => ("media-playback-start-symbolic", "Continue"),
        false => ("media-playback-pause-symbolic", "Pause"),
    };
    f.pause.set_visible(show.is_some());
    for (button, content, (icon, text)) in [
        (&f.slideshow, &f.slideshow_content, slideshow),
        (&f.pause, &f.pause_content, pause),
    ] {
        if content.label() != text {
            content.set_icon_name(icon);
            content.set_label(text);
            button.update_property(&[gtk::accessible::Property::Label(text)]);
        }
    }
}

/// Draws the time line. It draws in each frame only while the time runs and the controls show.
fn show_line(app: &App) {
    let f = &app.full;
    let old = f.animation.take();
    if let Some(old) = old {
        old.pause();
    }
    let show = f.show.get().filter(|_| f.is_on() && !f.hidden.get());
    f.line.set_visible(show.is_some());
    f.line.queue_draw();
    let Some(rest) = show.filter(|s| s.runs()).and_then(|s| s.rest(now())) else {
        return;
    };
    let line = f.line.downgrade();
    let target = adw::CallbackAnimationTarget::new(move |_| {
        if let Some(line) = line.upgrade() {
            line.queue_draw();
        }
    });
    let animation = adw::TimedAnimation::new(&f.line, 0.0, 1.0, rest.as_millis() as u32, target);
    animation.set_easing(adw::Easing::Linear);
    // The line is a value and no decoration, so it also moves with no animations in the settings of the desktop.
    animation.set_follow_enable_animations_setting(false);
    animation.play();
    f.animation.replace(Some(animation));
}

/// Sets which actions work. `shown`: the window shows the grid or the viewer, with no dialog over it.
pub fn update_actions(app: &App, shown: bool) {
    let open = viewing(app).is_some_and(|m| m.viewer_open());
    let many = || {
        let model = shown_pane(app).view.model();
        model.is_some_and(|s| s.selection().size() > 1)
    };
    for (name, on) in [
        (FULLSCREEN, open),
        (SLIDESHOW, open || many()),
        (PAUSE, app.full.show.get().is_some()),
    ] {
        let action = app.ui.window.lookup_action(name);
        if let Some(a) = action.and_downcast::<gio::SimpleAction>() {
            a.set_enabled(shown && on);
        }
    }
}

/// Measures the frames of the viewer in the window and on the full screen. The phases: 0 rest, 1 next in the window, 2 enter,
/// 3 leave, 4 next on the full screen, 5 slideshow, 6 controls show, 7 controls hide.
#[cfg(feature = "perf")]
pub async fn measure(app: Rc<App>, phase: crate::perf::Phase) {
    let wait = |ms| glib::timeout_future(Duration::from_millis(ms));
    let until = async |what: &str, f: &dyn Fn() -> bool| {
        let end = now() + Duration::from_secs(30);
        while !f() {
            assert!(now() < end, "not in time: {what}");
            wait(10).await;
        }
    };
    until("the thumbnails", &|| phase.ready()).await;
    // A dot that changes in each frame: each refresh of the monitor needs a new frame then.
    let dot = gtk::DrawingArea::new();
    dot.set_size_request(2, 2);
    dot.set_halign(gtk::Align::Start);
    dot.set_valign(gtk::Align::Start);
    dot.set_can_target(false);
    let n = Cell::new(0_u32);
    dot.set_draw_func(move |_, cr, _, _| {
        n.set(n.get() + 1);
        cr.set_source_rgb(f64::from(n.get() % 2), 0.5, 0.5);
        let _ = cr.paint();
    });
    dot.add_tick_callback(|d, _| {
        d.queue_draw();
        glib::ControlFlow::Continue
    });
    let over = app.full.line.parent().and_downcast::<gtk::Overlay>();
    over.expect("the overlay").add_overlay(&dot);
    app.settings.borrow_mut().slideshow_seconds = 2;

    let pane = &app.ui.pane;
    let _ = pane
        .view
        .activate_action("list.activate-item", Some(&5_u32.to_variant()));
    let model = viewing(&app).expect("a viewer");
    let settled = || model.viewer_settled() && model.viewer_image_generation() == app.shown.get();
    let size = |what: &str| {
        let (w, p) = (&app.ui.window, &app.ui.viewer_picture);
        let of = |w: &gtk::Widget| format!("{}x{}", w.width(), w.height());
        phase.note(&format!(
            "{what}: window {}, picture {}",
            of(w.upcast_ref()),
            of(p.upcast_ref())
        ));
    };
    let next = async |id: usize| {
        for _ in 0..10 {
            until("the picture", &settled).await;
            // The neighbours load.
            wait(1500).await;
            phase.set(id);
            wait(50).await;
            let from = model.viewer_pos();
            act_in_viewer(&app, &model, Action::Next);
            assert_ne!(model.viewer_pos(), from);
            let loaded = model.viewer_settled();
            phase.note(&format!(
                "next {id} loaded {loaded} slides {}",
                app.ui.motion.runs()
            ));
            wait(500).await;
            phase.set(0);
        }
    };
    until("the first picture", &settled).await;
    wait(2000).await;
    size("window");
    next(1).await;
    for _ in 0..5 {
        for (id, on) in [(2, true), (3, false)] {
            wait(1000).await;
            phase.set(id);
            wait(50).await;
            match on {
                true => enter(&app),
                false => _ = leave(&app),
            }
            wait(700).await;
            phase.set(0);
            assert_eq!(app.ui.window.is_fullscreen(), on, "the full screen");
        }
    }
    enter(&app);
    wait(1000).await;
    size("fullscreen");
    next(4).await;
    until("the picture", &settled).await;
    wait(1500).await;
    phase.set(5);
    start(&app);
    for i in 0..10 {
        let from = model.viewer_pos();
        until("the next picture", &|| model.viewer_pos() != from).await;
        phase.note(&format!("slideshow {i} loaded {}", model.viewer_settled()));
    }
    wait(500).await;
    phase.set(0);
    stop(&app);
    for _ in 0..5 {
        until("the controls hide", &|| app.full.hidden.get()).await;
        wait(700).await;
        phase.set(6);
        wait(50).await;
        reveal(&app);
        wait(500).await;
        phase.set(0);
        wait(2300).await;
        phase.set(7);
        until("the controls hide", &|| app.full.hidden.get()).await;
        wait(500).await;
        phase.set(0);
    }
    // The zoom, at a place that is not the center. The first round has the picture of the size of the view only.
    let view = crate::view_size(&app.ui);
    let at = (view.0 * 0.3, view.1 * 0.7);
    let fits = || model.viewer_zoom_size(view).is_none();
    for _ in 0..3 {
        until("the picture", &settled).await;
        wait(1500).await;
        phase.set(8);
        wait(50).await;
        for dy in [-1.0, 1.0] {
            for _ in 0..10 {
                crate::scrolled(&app, dy, false, false, Some(at));
                wait(60).await;
            }
        }
        wait(300).await;
        phase.set(0);
        assert!(fits(), "the wheel goes back to the fit");
        wait(500).await;
        phase.set(9);
        wait(50).await;
        // Two seconds out and two seconds in, one event for each 8 ms.
        for by in [1.008_f64, 1.0 / 1.008] {
            for _ in 0..250 {
                crate::pinched(&app, by, at, at);
                wait(8).await;
            }
        }
        wait(300).await;
        phase.set(0);
        act_in_viewer(&app, &model, Action::ZoomFit);
        act_in_viewer(&app, &model, Action::Next);
    }
    phase.set(crate::perf::END);
}
