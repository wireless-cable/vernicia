//! The settings file `$XDG_CONFIG_HOME/vernicia/settings.toml`: read, check and atomic write.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::OFlags;

use serde::Serialize;

use crate::log::escape;

/// `custom_flags` takes the `c_int` value of the flag.
const O_NONBLOCK: i32 = OFlags::NONBLOCK.bits() as i32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Io,
    /// [`save_beside`] cannot give the old file a second name.
    Keep,
    Encode,
}

pub type Error = crate::error::Error<Kind>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Copy,
    Move,
}

/// The owner's answer to the model download offer. The offer shows only for `NotAsked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelConsent {
    NotAsked,
    Declined,
    Accepted,
}

/// The look of the date ruler (VIEW-004).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RulerStyle {
    Ruler,
    Calendar,
    Timeline,
    MonthBands,
}

/// The rows of the grid (VIEW-008): all full, or a new row for each month or for each date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GridView {
    Continuous,
    ByMonth,
    ByDate,
}

/// The order of the grid of the library (VIEW-017).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GridOrder {
    Oldest,
    Newest,
}

/// The transition to the next or the previous picture (VIEW-025).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    Slide,
    Fade,
}

/// The look of an object that stands for many pictures (EVT-031).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectDesign {
    Tiles,
    OneLarge,
    Stack,
    Fan,
    Strip,
    Folder,
}

/// The names of the values in the settings file, in the order A to F.
pub const OBJECT_DESIGNS: [(&str, ObjectDesign); 6] = [
    ("tiles", ObjectDesign::Tiles),
    ("one_large", ObjectDesign::OneLarge),
    ("stack", ObjectDesign::Stack),
    ("fan", ObjectDesign::Fan),
    ("strip", ObjectDesign::Strip),
    ("folder", ObjectDesign::Folder),
];
/// The names of the values in the settings file, in the order of the settings of the view.
pub const RULER_STYLES: [(&str, RulerStyle); 4] = [
    ("ruler", RulerStyle::Ruler),
    ("calendar", RulerStyle::Calendar),
    ("timeline", RulerStyle::Timeline),
    ("month_bands", RulerStyle::MonthBands),
];
pub const GRID_VIEWS: [(&str, GridView); 3] = [
    ("continuous", GridView::Continuous),
    ("by_month", GridView::ByMonth),
    ("by_date", GridView::ByDate),
];
pub const GRID_ORDERS: [(&str, GridOrder); 2] =
    [("oldest", GridOrder::Oldest), ("newest", GridOrder::Newest)];
pub const TRANSITIONS: [(&str, Transition); 2] =
    [("slide", Transition::Slide), ("fade", Transition::Fade)];
/// The times of a transition in milliseconds, in the order of the settings of the view. 0 is no transition.
pub const TRANSITION_MS: [u32; 4] = [120, 180, 250, 0];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settings {
    /// `None` until the owner chooses the library folder at the first start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_folder: Option<PathBuf>,
    pub import_mode: ImportMode,
    pub map_tiles: bool,
    /// A URL template that `tile_url` accepts.
    pub tile_server: String,
    pub model_consent: ModelConsent,
    pub faces: bool,
    pub gpu: bool,
    /// Raises the cap of the preload budget from 4 GiB to 8 GiB (SET-006).
    pub use_more_memory: bool,
    /// The limit of the thumbnail and preview caches together.
    pub cache_limit_mib: u32,
    /// `None` uses the language of the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub ruler_style: RulerStyle,
    pub grid_view: GridView,
    pub grid_order: GridOrder,
    pub transition: Transition,
    /// One of [`TRANSITION_MS`].
    pub transition_ms: u32,
    /// The viewer shows its metadata panel (VIEW-022).
    pub viewer_details: bool,
    /// The pictures of the grid show their indicators (VIEW-016).
    pub indicators: bool,
    /// The time of each picture in a slideshow (SET-008).
    pub slideshow_seconds: u32,
    /// The look of the objects with many pictures (SET-008).
    pub object_design: ObjectDesign,
    /// The size of the pictures of each grid in percent (VIEW-018).
    pub picture_size: u32,
}

pub const DEFAULT_TILE_SERVER: &str = "https://tile.openstreetmap.org/{z}/{x}/{y}.png";
/// A larger file is not read.
pub const FILE_MAX: u64 = 64 * 1024;
/// 64 MiB to 16 TiB.
pub const CACHE_LIMIT_MIB: std::ops::RangeInclusive<u32> = 64..=16 * 1024 * 1024;
pub const SLIDESHOW_SECONDS: std::ops::RangeInclusive<u32> = 2..=60;
pub const PICTURE_SIZE: std::ops::RangeInclusive<u32> = 50..=400;
/// More messages become one `Message::More`.
pub const MESSAGES_MAX: usize = 20;
/// The maximum length of a key from the file in a message, escaped.
pub const KEY_MAX: usize = 64;
pub const TILE_URL_MAX: usize = 2048;

impl Default for Settings {
    fn default() -> Self {
        Self {
            library_folder: None,
            import_mode: ImportMode::Copy,
            map_tiles: true,
            tile_server: DEFAULT_TILE_SERVER.to_owned(),
            model_consent: ModelConsent::NotAsked,
            faces: true,
            gpu: true,
            use_more_memory: false,
            cache_limit_mib: 50 * 1024,
            language: None,
            ruler_style: RulerStyle::MonthBands,
            grid_view: GridView::Continuous,
            grid_order: GridOrder::Newest,
            transition: Transition::Slide,
            transition_ms: 180,
            viewer_details: true,
            indicators: true,
            slideshow_seconds: 7,
            object_design: ObjectDesign::OneLarge,
            picture_size: 100,
        }
    }
}

/// Why a value got its default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    WrongType,
    NotAllowed,
    Url(UrlError),
}

/// A problem of the settings file. `Display` gives the English text. The UI shows a translated text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// `key` is escaped and at most `KEY_MAX` bytes long.
    BadValue {
        key: String,
        reason: Reason,
    },
    UnknownKey {
        key: String,
    },
    NotToml,
    TooLarge,
    NotAFile,
    Unreadable {
        error: io::ErrorKind,
    },
    More {
        count: usize,
    },
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const ALL: &str = "all settings use the default";
        match self {
            Self::BadValue { key, reason } => {
                write!(
                    f,
                    "the setting {key} has a bad value ({reason:?}), the default is used"
                )
            }
            Self::UnknownKey { key } => write!(f, "the setting {key} is unknown and is ignored"),
            Self::NotToml => write!(f, "the settings file is not valid TOML, {ALL}"),
            Self::TooLarge => write!(
                f,
                "the settings file is larger than {FILE_MAX} bytes, {ALL}"
            ),
            Self::NotAFile => write!(f, "the settings path is not a regular file, {ALL}"),
            Self::Unreadable { error } => {
                write!(f, "cannot read the settings file ({error}), {ALL}")
            }
            Self::More { count } => write!(f, "{count} more problems in the settings file"),
        }
    }
}

/// The result of a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub settings: Settings,
    /// At most `MESSAGES_MAX` messages, then one `Message::More`.
    pub messages: Vec<Message>,
}

impl Loaded {
    /// A file is there, but none of its values came. A save then needs [`save_beside`].
    pub fn lost(&self) -> bool {
        use Message as M;
        let lost = |m: &M| {
            matches!(
                m,
                M::NotToml | M::TooLarge | M::NotAFile | M::Unreadable { .. }
            )
        };
        self.messages.iter().any(lost)
    }
}

/// `$XDG_CONFIG_HOME/vernicia/settings.toml`, else `$HOME/.config/vernicia/settings.toml`. Empty and
/// relative values are ignored, as the XDG base directory specification says.
pub fn path_from(xdg_config_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let config = absolute(xdg_config_home).or_else(|| absolute(home).map(|h| h.join(".config")))?;
    Some(config.join("vernicia").join("settings.toml"))
}

/// The settings path of this process environment.
pub fn path() -> Option<PathBuf> {
    path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

fn defaults_with(message: Message) -> Loaded {
    Loaded {
        settings: Settings::default(),
        messages: vec![message],
    }
}

/// Reads and checks TOML text. Never fails: each bad value gets its default and a message.
pub fn parse(text: &str) -> Loaded {
    let Ok(table) = text.parse::<toml::Table>() else {
        return defaults_with(Message::NotToml);
    };
    let mut s = Settings::default();
    let mut messages = Vec::new();
    for (key, value) in &table {
        let checked = match key.as_str() {
            "library_folder" => value.as_str().ok_or(Reason::WrongType).and_then(|v| {
                let p = PathBuf::from(v);
                if p.is_absolute() && !v.contains('\0') {
                    s.library_folder = Some(p);
                    Ok(())
                } else {
                    Err(Reason::NotAllowed)
                }
            }),
            "import_mode" => value.as_str().ok_or(Reason::WrongType).and_then(|v| {
                s.import_mode = match v {
                    "copy" => ImportMode::Copy,
                    "move" => ImportMode::Move,
                    _ => return Err(Reason::NotAllowed),
                };
                Ok(())
            }),
            "map_tiles" => boolean(value, &mut s.map_tiles),
            "tile_server" => value.as_str().ok_or(Reason::WrongType).and_then(|v| {
                tile_url(v).map_err(Reason::Url)?;
                s.tile_server = v.to_owned();
                Ok(())
            }),
            "model_consent" => value.as_str().ok_or(Reason::WrongType).and_then(|v| {
                s.model_consent = match v {
                    "not_asked" => ModelConsent::NotAsked,
                    "declined" => ModelConsent::Declined,
                    "accepted" => ModelConsent::Accepted,
                    _ => return Err(Reason::NotAllowed),
                };
                Ok(())
            }),
            "faces" => boolean(value, &mut s.faces),
            "gpu" => boolean(value, &mut s.gpu),
            "use_more_memory" => boolean(value, &mut s.use_more_memory),
            "cache_limit_mib" => number(value, CACHE_LIMIT_MIB, &mut s.cache_limit_mib),
            "language" => value.as_str().ok_or(Reason::WrongType).and_then(|v| {
                if !language_ok(v) {
                    return Err(Reason::NotAllowed);
                }
                s.language = Some(v.to_owned());
                Ok(())
            }),
            "ruler_style" => choice(value, &RULER_STYLES, &mut s.ruler_style),
            "grid_view" => choice(value, &GRID_VIEWS, &mut s.grid_view),
            "grid_order" => choice(value, &GRID_ORDERS, &mut s.grid_order),
            "transition" => choice(value, &TRANSITIONS, &mut s.transition),
            "transition_ms" => value.as_integer().ok_or(Reason::WrongType).and_then(|v| {
                let known = TRANSITION_MS.into_iter().find(|&ms| i64::from(ms) == v);
                s.transition_ms = known.ok_or(Reason::NotAllowed)?;
                Ok(())
            }),
            "viewer_details" => boolean(value, &mut s.viewer_details),
            "indicators" => boolean(value, &mut s.indicators),
            "slideshow_seconds" => number(value, SLIDESHOW_SECONDS, &mut s.slideshow_seconds),
            "object_design" => choice(value, &OBJECT_DESIGNS, &mut s.object_design),
            "picture_size" => number(value, PICTURE_SIZE, &mut s.picture_size),
            _ => {
                messages.push(Message::UnknownKey {
                    key: escape(key.as_bytes(), KEY_MAX),
                });
                continue;
            }
        };
        if let Err(reason) = checked {
            messages.push(Message::BadValue {
                key: escape(key.as_bytes(), KEY_MAX),
                reason,
            });
        }
    }
    if messages.len() > MESSAGES_MAX {
        let count = messages.len() - MESSAGES_MAX;
        messages.truncate(MESSAGES_MAX);
        messages.push(Message::More { count });
    }
    Loaded {
        settings: s,
        messages,
    }
}

fn boolean(value: &toml::Value, store: &mut bool) -> Result<(), Reason> {
    *store = value.as_bool().ok_or(Reason::WrongType)?;
    Ok(())
}

fn number(
    value: &toml::Value,
    range: std::ops::RangeInclusive<u32>,
    store: &mut u32,
) -> Result<(), Reason> {
    let v = value.as_integer().ok_or(Reason::WrongType)?;
    let known = u32::try_from(v).ok().filter(|v| range.contains(v));
    *store = known.ok_or(Reason::NotAllowed)?;
    Ok(())
}

/// Stores the value that `names` gives for the text `value`.
fn choice<T: Copy>(value: &toml::Value, names: &[(&str, T)], store: &mut T) -> Result<(), Reason> {
    let name = value.as_str().ok_or(Reason::WrongType)?;
    let known = names.iter().find(|(n, _)| *n == name);
    *store = known.ok_or(Reason::NotAllowed)?.1;
    Ok(())
}

/// A locale name such as `zh_TW`, `zh_TW.UTF-8` or `sr@latin`. No path separator.
fn language_ok(v: &str) -> bool {
    (1..=35).contains(&v.len())
        && !v.starts_with('.')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@'))
}

/// Why `tile_url` refused a tile server URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    TooLong,
    /// A character that is not printable ASCII, a space or a `#`.
    Character,
    Scheme,
    Userinfo,
    Host,
    Port,
    /// A placeholder outside the path and the query, a missing or repeated `{z}`, `{x}` or `{y}`, or another
    /// brace.
    Placeholder,
    /// `http` is allowed only for a loopback host.
    HttpNotLoopback,
}

/// The parts of a tile server URL that the network allowlist needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileUrl {
    pub https: bool,
    /// Lower case. An IPv6 address has no brackets.
    pub host: String,
    pub port: Option<u16>,
}

/// Checks a tile server URL template: `https://host[:port]/path[?query]` with `{z}`, `{x}` and `{y}` in
/// the path or the query. `http` is allowed for 127.0.0.0/8, `::1` and `localhost`.
///
/// The check is on the raw string. The map code must put z, x and y into this raw string, never into a string
/// after percent-decoding: a decoded `%7B` would be a `{` that this check did not see.
pub fn tile_url(v: &str) -> Result<TileUrl, UrlError> {
    if v.len() > TILE_URL_MAX {
        return Err(UrlError::TooLong);
    }
    if !v.bytes().all(|b| b.is_ascii_graphic()) || v.contains('#') {
        return Err(UrlError::Character);
    }
    let (https, rest) = if let Some(r) = v.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = v.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(UrlError::Scheme);
    };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split);
    if authority.contains('@') {
        return Err(UrlError::Userinfo);
    }
    if authority.contains(['{', '}']) {
        return Err(UrlError::Placeholder);
    }
    let (host, port) = if let Some(r) = authority.strip_prefix('[') {
        let (h, after) = r.split_once(']').ok_or(UrlError::Host)?;
        h.parse::<Ipv6Addr>().map_err(|_| UrlError::Host)?;
        (h, after)
    } else {
        let at = authority.find(':').unwrap_or(authority.len());
        let (h, after) = authority.split_at(at);
        let name_ok = !h.is_empty()
            && h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
        if !name_ok {
            return Err(UrlError::Host);
        }
        (h, after)
    };
    let port = match port {
        "" => None,
        p => Some(
            p.strip_prefix(':')
                .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|d| d.parse::<u16>().ok())
                .filter(|&d| d != 0)
                .ok_or(UrlError::Port)?,
        ),
    };
    // A parse, not a removal: removing `{z}` from `{{z}x}` leaves a new `{x}`.
    const PLACEHOLDERS: [&str; 3] = ["{z}", "{x}", "{y}"];
    let mut seen = [false; 3];
    let mut rest = tail;
    while let Some(i) = rest.find(['{', '}']) {
        rest = &rest[i..];
        let k = PLACEHOLDERS
            .iter()
            .position(|p| rest.starts_with(p))
            .ok_or(UrlError::Placeholder)?;
        if std::mem::replace(&mut seen[k], true) {
            return Err(UrlError::Placeholder);
        }
        rest = &rest[PLACEHOLDERS[k].len()..];
    }
    if seen.contains(&false) {
        return Err(UrlError::Placeholder);
    }
    let host = host.to_ascii_lowercase();
    let loopback = host == "localhost"
        || host.parse::<Ipv4Addr>().is_ok_and(|a| a.is_loopback())
        || host.parse::<Ipv6Addr>().is_ok_and(|a| a.is_loopback());
    if !https && !loopback {
        return Err(UrlError::HttpNotLoopback);
    }
    Ok(TileUrl { https, host, port })
}

/// Reads and checks the file. A missing file gives the defaults and no message. A path that is not a
/// regular file, or a file that cannot be read, gives the defaults and a message. A symlink is followed.
pub fn load(path: &Path) -> Loaded {
    let file = match OpenOptions::new()
        .read(true)
        // An open of a FIFO does not wait for a writer.
        .custom_flags(O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return parse(""),
        Err(e) => return defaults_with(Message::Unreadable { error: e.kind() }),
    };
    match file.metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => return defaults_with(Message::NotAFile),
        Err(e) => return defaults_with(Message::Unreadable { error: e.kind() }),
    }
    let mut text = String::new();
    match file.take(FILE_MAX + 1).read_to_string(&mut text) {
        Ok(n) if n as u64 > FILE_MAX => defaults_with(Message::TooLarge),
        Ok(_) => parse(&text),
        Err(e) => defaults_with(Message::Unreadable { error: e.kind() }),
    }
}

/// Makes each temp name of this process unique, so that two saves never share a temp file.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// [`save`] after a load that lost the file ([`Loaded::lost`]): the old file first gets one more name, `<name>.old-<n>`,
/// and never the name of another file. With no such name, nothing changes and the save fails. Returns the name, or
/// `None` when no old file is there.
pub fn save_beside(path: &Path, settings: &Settings) -> Result<Option<PathBuf>, Error> {
    let mut old = None;
    for n in 1.. {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".old-{n}"));
        let name = PathBuf::from(name);
        // A link also keeps a file that this user cannot read. The save puts a new file at `path`, so the old one stays
        // as it is.
        match fs::hard_link(path, &name) {
            Ok(()) => old = Some(name),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                let what = format!("cannot keep the old file as {}: {e}", name.display());
                return Err(Error::new(Kind::Keep, what));
            }
        }
        break;
    }
    match save(path, settings) {
        Ok(()) => Ok(old),
        Err(e) => {
            // A save can fail after its rename, and then the second name is the only one of the old file.
            if let Some(old) = old.filter(|old| same_file(path, old)) {
                let _ = fs::remove_file(old);
            }
            Err(e)
        }
    }
}

/// True when the two names are of one file.
fn same_file(a: &Path, b: &Path) -> bool {
    let id = |p| fs::symlink_metadata(p).map(|m| (m.dev(), m.ino()));
    matches!((id(a), id(b)), (Ok(a), Ok(b)) if a == b)
}

/// Writes the file atomically: a temp file in the same folder, fsync, rename, fsync of the folder.
/// A missing folder gets mode 0700. The file gets mode 0600.
pub fn save(path: &Path, settings: &Settings) -> Result<(), Error> {
    let io_err = |what: &str, p: &Path, e: io::Error| {
        Error::new(Kind::Io, format!("{what} {}: {e}", p.display()))
    };
    let text = toml::to_string(settings)
        .map_err(|e| Error::new(Kind::Encode, format!("cannot encode the settings: {e}")))?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::new(Kind::Io, format!("{} has no file name", path.display())))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| io_err("cannot create", dir, e))?;
    // A name that exists belongs to another writer or to a crashed run. It is never removed here.
    let (tmp, file) = loop {
        let mut tmp_name = name.to_os_string();
        tmp_name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = dir.join(tmp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            r => break (tmp, r),
        }
    };
    let result = file
        .and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()
        })
        .map_err(|e| io_err("cannot write", &tmp, e))
        .and_then(|()| fs::rename(&tmp, path).map_err(|e| io_err("cannot rename to", path, e)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| io_err("cannot sync", dir, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe() {
        let s = Settings::default();
        assert_eq!(s.import_mode, ImportMode::Copy);
        assert!(s.map_tiles);
        assert!(s.faces);
        assert!(s.gpu);
        assert!(!s.use_more_memory, "SET-006: the default is off");
        assert_eq!(
            s.model_consent,
            ModelConsent::NotAsked,
            "no download before the owner agrees"
        );
        assert_eq!(s.tile_server, DEFAULT_TILE_SERVER);
        assert_eq!(s.cache_limit_mib, 51200);
    }

    #[test]
    fn empty_text_gives_defaults_and_no_message() {
        assert_eq!(
            parse(""),
            Loaded {
                settings: Settings::default(),
                messages: vec![]
            }
        );
    }

    #[test]
    fn good_values_are_read() {
        let l = parse(
            r#"
library_folder = "/users/u/Pictures/vernicia"
import_mode = "move"
map_tiles = false
tile_server = "http://127.0.0.1:8080/{z}/{x}/{y}.png"
model_consent = "declined"
faces = false
gpu = false
use_more_memory = true
cache_limit_mib = 512
language = "zh_TW"
"#,
        );
        assert_eq!(l.messages, vec![]);
        let s = l.settings;
        assert_eq!(
            s.library_folder.as_deref(),
            Some(Path::new("/users/u/Pictures/vernicia"))
        );
        assert_eq!(s.import_mode, ImportMode::Move);
        assert!(!s.map_tiles && !s.faces && !s.gpu);
        assert!(s.use_more_memory);
        assert_eq!(s.model_consent, ModelConsent::Declined);
        assert_eq!(s.tile_server, "http://127.0.0.1:8080/{z}/{x}/{y}.png");
        assert_eq!(s.cache_limit_mib, 512);
        assert_eq!(s.language.as_deref(), Some("zh_TW"));
    }

    #[test]
    fn each_bad_value_gets_its_default_and_a_message() {
        let cases = [
            "library_folder = \"relative/path\"",
            "library_folder = 3",
            "import_mode = \"delete\"",
            "map_tiles = \"yes\"",
            "tile_server = \"ftp://x/{z}/{x}/{y}\"",
            "tile_server = \"https://x/tiles.png\"",
            "model_consent = true",
            "model_consent = \"yes\"",
            "faces = \"on\"",
            "gpu = []",
            "cache_limit_mib = -1",
            "cache_limit_mib = 99999999999",
            "cache_limit_mib = 1",
            "cache_limit_mib = 1.5",
            "language = \"../../etc\"",
            "language = \"\"",
            "ruler_style = \"D\"",
            "ruler_style = 4",
            "grid_view = \"\"",
            "grid_order = \"new\"",
            "transition = \"off\"",
            "transition_ms = 181",
            "transition_ms = -1",
            "transition_ms = \"180\"",
            "indicators = \"off\"",
            "slideshow_seconds = 1",
            "slideshow_seconds = 61",
            "slideshow_seconds = 7.5",
            "object_design = \"a\"",
            "object_design = 2",
            "picture_size = 49",
            "picture_size = 401",
            "picture_size = 99.5",
            "picture_size = \"200\"",
        ];
        for case in cases {
            let l = parse(case);
            assert_eq!(l.settings, Settings::default(), "{case}");
            assert_eq!(l.messages.len(), 1, "{case}: {:?}", l.messages);
            let key = case.split(' ').next().unwrap();
            assert!(
                matches!(&l.messages[0], Message::BadValue { key: k, .. } if k == key),
                "{case}: {:?}",
                l.messages
            );
        }
    }

    #[test]
    fn a_bad_value_keeps_the_other_values() {
        let l = parse("gpu = \"no\"\nfaces = false");
        assert!(l.settings.gpu);
        assert!(!l.settings.faces);
        assert_eq!(l.messages.len(), 1);
    }

    #[test]
    fn text_that_is_not_toml_gives_defaults_and_a_message() {
        let l = parse("gpu = = false\n\u{0}");
        assert_eq!(l.settings, Settings::default());
        assert_eq!(l.messages.len(), 1);
    }

    #[test]
    fn an_unknown_key_gives_a_message() {
        let l = parse("colour = \"red\"");
        assert_eq!(l.settings, Settings::default());
        assert_eq!(l.messages.len(), 1);
        assert_eq!(
            l.messages,
            [Message::UnknownKey {
                key: "colour".into()
            }]
        );
        assert_eq!(
            l.messages[0].to_string(),
            "the setting colour is unknown and is ignored"
        );
    }

    #[test]
    fn a_message_escapes_the_file_text() {
        let key = format!("\"a\\u001b[31m{}\" = 1", "k".repeat(100));
        let l = parse(&key);
        let text = l.messages[0].to_string();
        assert!(!text.chars().any(char::is_control), "{text}");
        let Message::UnknownKey { key } = &l.messages[0] else {
            panic!("{:?}", l.messages)
        };
        assert!(
            key.starts_with("a\\u{1b}[31m") && key.len() <= KEY_MAX,
            "{key}"
        );
    }

    #[test]
    fn messages_are_capped_at_20_then_one_more() {
        let text: String = (0..30).map(|i| format!("unknown_{i:02} = 1\n")).collect();
        let l = parse(&text);
        assert_eq!(l.messages.len(), 21);
        assert_eq!(l.messages[20], Message::More { count: 10 });
    }

    #[test]
    fn tile_server_good_urls() {
        for url in [
            "https://tile.openstreetmap.org/{z}/{x}/{y}.png",
            "https://a.example:8443/t/{z}/{x}/{y}?key=1",
            "https://tiles.example/x?z={z}&x={x}&y={y}",
            "http://127.0.0.1:8080/{z}/{x}/{y}.png",
            "http://127.9.9.9/{z}/{x}/{y}.png",
            "http://localhost:1/{z}/{x}/{y}",
            "http://[::1]:8080/{z}/{x}/{y}",
            "https://[2001:db8::1]/{z}/{x}/{y}",
        ] {
            let l = parse(&format!("tile_server = \"{url}\""));
            assert!(l.messages.is_empty(), "{url}: {:?}", l.messages);
            assert_eq!(l.settings.tile_server, url);
        }
    }

    #[test]
    fn tile_server_bad_urls() {
        for url in [
            "ftp://x/{z}/{x}/{y}",
            "https://x/tiles.png",
            "http://tile.example/{z}/{x}/{y}",
            "http://10.0.0.1/{z}/{x}/{y}",
            "https://user:pw@tile.example/{z}/{x}/{y}",
            "https://@tile.example/{z}/{x}/{y}",
            "https:///{z}/{x}/{y}",
            "https://:443/{z}/{x}/{y}",
            "https://tïle.example/{z}/{x}/{y}",
            "https://{z}.example/{z}/{x}/{y}",
            "https://t.example:{x}/{z}/{x}/{y}",
            "https://t.example/{z}/{x}/{y}#{x}",
            "https://t.example/{z}/{x}/{y}/{w}",
            "https://t.example:99999/{z}/{x}/{y}",
            "https://t.example/{z}/{x}/{y} x",
            "https://[::1/{z}/{x}/{y}",
        ] {
            let l = parse(&format!("tile_server = \"{url}\""));
            assert_eq!(l.settings.tile_server, DEFAULT_TILE_SERVER, "{url}");
            assert!(
                matches!(
                    &l.messages[..],
                    [Message::BadValue {
                        reason: Reason::Url(_),
                        ..
                    }]
                ),
                "{url}: {:?}",
                l.messages
            );
        }
    }

    /// Each `{` starts one of `{z}`, `{x}` and `{y}`, and each placeholder comes once. A removal of the
    /// placeholders must not leave a new placeholder or a brace that the check does not see.
    #[test]
    fn tile_url_placeholders_parse() {
        for url in [
            "https://a/{{z}x}/{y}",
            "https://a/{{z}}/{x}/{y}",
            "https://a/{x{z}}/{y}",
            "https://a/{z}/{x}/{y}/{z}",
            "https://a/{z}/{x}/{y}}",
            "https://a/{z}/{x}/{y}{",
            "https://a/}{z}/{x}/{y}",
            "https://a/{z}/{x}/{Y}",
            "https://a/{z}/{x}/{y",
        ] {
            assert_eq!(tile_url(url), Err(UrlError::Placeholder), "{url}");
        }
        // Control: the placeholders in another order, next to each other, and in the query.
        for url in [
            "https://a/{y}/{x}/{z}",
            "https://a/{z}{x}{y}",
            "https://a/t?{z}&{x}&{y}",
        ] {
            assert!(tile_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn tile_url_exposes_the_host() {
        let t = tile_url("https://Tile.Example:8443/{z}/{x}/{y}.png").unwrap();
        assert_eq!(
            t,
            TileUrl {
                https: true,
                host: "tile.example".into(),
                port: Some(8443)
            }
        );
        assert_eq!(tile_url("http://[::1]/{z}/{x}/{y}").unwrap().host, "::1");
        assert_eq!(tile_url("https://u@h/{z}/{x}/{y}"), Err(UrlError::Userinfo));
        assert_eq!(
            tile_url("http://h.example/{z}/{x}/{y}"),
            Err(UrlError::HttpNotLoopback)
        );
    }

    /// SET-007, VIEW-017 and VIEW-022: each choice of the look comes back from the text of the file, and the defaults are the ones of
    /// VIEW-004, VIEW-008 and VIEW-025.
    #[test]
    fn each_choice_of_the_look_reads_back() {
        let d = Settings::default();
        assert_eq!(d.ruler_style, RulerStyle::MonthBands);
        assert_eq!(d.grid_view, GridView::Continuous);
        assert_eq!(d.grid_order, GridOrder::Newest);
        assert_eq!((d.transition, d.transition_ms), (Transition::Slide, 180));
        assert!(d.viewer_details && d.indicators);
        assert_eq!(
            (d.slideshow_seconds, d.object_design, d.picture_size),
            (7, ObjectDesign::OneLarge, 100)
        );
        for i in 0..6 {
            let s = Settings {
                ruler_style: RULER_STYLES[i % 4].1,
                grid_view: GRID_VIEWS[i % 3].1,
                grid_order: GRID_ORDERS[i % 2].1,
                transition: TRANSITIONS[i % 2].1,
                transition_ms: TRANSITION_MS[i % 4],
                viewer_details: i % 2 == 0,
                indicators: i % 2 == 1,
                slideshow_seconds: [2, 7, 30, 60][i % 4],
                object_design: OBJECT_DESIGNS[i].1,
                picture_size: [50, 73, 100, 400][i % 4],
                ..Settings::default()
            };
            let text = toml::to_string(&s).unwrap();
            assert!(text.contains(&format!("ruler_style = \"{}\"", RULER_STYLES[i % 4].0)));
            assert!(text.contains(&format!("grid_view = \"{}\"", GRID_VIEWS[i % 3].0)));
            assert!(text.contains(&format!("grid_order = \"{}\"", GRID_ORDERS[i % 2].0)));
            assert!(text.contains(&format!("object_design = \"{}\"", OBJECT_DESIGNS[i].0)));
            let l = parse(&text);
            assert_eq!((l.settings, l.messages), (s, vec![]));
        }
    }

    #[test]
    fn path_uses_xdg_config_home() {
        assert_eq!(
            path_from(Some("/x/cfg".into()), Some("/users/u".into())),
            Some(PathBuf::from("/x/cfg/vernicia/settings.toml"))
        );
    }

    #[test]
    fn path_falls_back_to_home() {
        for xdg in [None, Some("".into()), Some("relative".into())] {
            assert_eq!(
                path_from(xdg, Some("/users/u".into())),
                Some(PathBuf::from("/users/u/.config/vernicia/settings.toml"))
            );
        }
        assert_eq!(path_from(None, None), None);
        assert_eq!(path_from(None, Some("rel".into())), None);
    }

    #[test]
    fn written_text_reads_back_equal() {
        let s = Settings {
            library_folder: Some("/p".into()),
            import_mode: ImportMode::Move,
            language: Some("en".into()),
            ..Settings::default()
        };
        let text = toml::to_string(&s).unwrap();
        assert_eq!(
            parse(&text),
            Loaded {
                settings: s,
                messages: vec![]
            }
        );
    }
}
