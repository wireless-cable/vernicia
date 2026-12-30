//! Takes the place of `vault.rs` in a build without the feature `vault`: the program has no locked pictures. The open of a
//! library refuses a lock or an unlock that did not end (`db::Kind::NoVault`), so nothing here needs a recovery.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::atomic::AtomicBool;

use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::db::Db;
use vernicia_core::thumbs::Thumbs;
use vernicia_viewmodel::ErrorMessage;

use crate::App;
use crate::grid::Library;

// Without this check, a core with the store opens a library with an unfinished lock, and this app never ends the work.
const _: () = assert!(
    !vernicia_core::HAS_VAULT,
    "vernicia-core has the store and vernicia does not: another package of this command turned the store on. \
     Use `-p vernicia -p vernicia-viewmodel -p vernicia-core --no-default-features` in place of `--workspace`"
);

pub struct Vault {
    /// The open library.
    library: RefCell<Weak<Library>>,
}

impl Vault {
    pub fn new(_: gtk::Builder, _: &adw::ApplicationWindow) -> Self {
        Self {
            library: RefCell::default(),
        }
    }

    pub fn dialog_open(&self) -> bool {
        false
    }

    pub fn in_view(&self) -> bool {
        false
    }

    pub fn bytes(&self, px: Vec<u8>) -> glib::Bytes {
        glib::Bytes::from_owned(px)
    }

    pub fn grid_menu(&self) -> Option<gio::MenuModel> {
        None
    }

    pub fn closing(&self) -> bool {
        false
    }

    pub fn busy(&self) -> bool {
        false
    }

    pub fn import_refused(&self) -> Option<ErrorMessage> {
        None
    }
}

pub struct Recovered;

pub fn recover(_: &Db, _: &Thumbs, _: &AtomicBool) -> Recovered {
    Recovered
}

pub fn bind(_: &Rc<App>) {}

pub fn update_actions(_: &App, _: bool) {}

pub fn opened(app: &Rc<App>, library: &Rc<Library>, _: Option<Recovered>) {
    app.vault.library.replace(Rc::downgrade(library));
    scan(app);
}

/// VIEW-016: looks for the files of the library that another program changed.
pub fn scan(app: &Rc<App>) {
    let (library, model) = (
        app.vault.library.borrow().upgrade(),
        app.open.borrow().clone(),
    );
    if let (Some(l), Some(m)) = (library, model) {
        crate::scan_later(app, l.scan(&m));
    }
}

pub fn leave(_: &Rc<App>) {}
