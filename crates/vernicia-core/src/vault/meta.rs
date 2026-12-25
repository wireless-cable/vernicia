//! The metadata file `<id>.m` of one locked item: TOML with the rows of the item and a list of its files.
//!
//! After the decryption, the text is still input of a hostile library (boundary B9). [`Meta::parse`] checks each cap
//! and each path. [`Meta::to_toml`] does the same checks, so vernicia never writes a file that it cannot read.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{Digest, Error, Kind, StoreId, hex, unhex};
use crate::import::db_rel;

/// The most bytes of one metadata file. The parser of TOML needs up to about 300 bytes of memory for each byte.
/// The files of the item, also its sidecars, are other files of the store. An item with 100 faces needs about 0.8 MiB.
pub const META_MAX: usize = 1 << 20;
/// The most bytes of one value.
pub const VALUE_MAX: usize = 256 << 10;
/// The most files of one item.
pub const FILES_MAX: usize = 1000;
const VERSION: u32 = 1;
/// The most bytes of the name of a table or a column.
const NAME_MAX: usize = 64;

/// One value of a database row. A null value has no entry in its [`Row`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Hex),
}

/// Bytes as hex text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hex {
    hex: String,
}

impl Value {
    pub fn blob(b: &[u8]) -> Self {
        Self::Blob(Hex { hex: hex(b) })
    }

    /// Text when the bytes are UTF-8, so that a person can read the file.
    fn bytes(b: &[u8]) -> Self {
        match std::str::from_utf8(b) {
            Ok(s) => Self::Text(s.to_owned()),
            Err(_) => Self::blob(b),
        }
    }

    /// The bytes of a text or a blob.
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        match self {
            Self::Text(s) => Some(s.as_bytes().to_vec()),
            Self::Blob(h) => unhex(&h.hex),
            _ => None,
        }
    }

    fn is_good(&self) -> bool {
        match self {
            Self::Int(_) => true,
            // SQLite has no NaN: it stores a null value.
            Self::Real(r) => !r.is_nan(),
            Self::Text(s) => s.len() <= VALUE_MAX,
            Self::Blob(h) => h.hex.len() <= 2 * VALUE_MAX && unhex(&h.hex).is_some(),
        }
    }
}

/// The columns of one row by name.
pub type Row = BTreeMap<String, Value>;

/// One original, version or sidecar. The entry with the index `n` is the file `<id>.<n>` of the store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    path: Value,
    size: i64,
    /// The modification time in nanoseconds.
    pub mtime: i64,
    /// The permission bits.
    pub mode: u32,
    sha256: String,
}

impl FileEntry {
    pub fn new(path: &Path, digest: &Digest, mtime: i64, mode: u32) -> Self {
        Self {
            path: Value::bytes(path.as_os_str().as_bytes()),
            // A value above the range becomes negative, and the check refuses it.
            size: digest.size as i64,
            mtime,
            mode: mode & 0o777,
            sha256: hex(&digest.sha256),
        }
    }

    /// The path in the library folder. It is relative and has no name that starts with a dot.
    pub fn path(&self) -> Option<std::path::PathBuf> {
        db_rel(&self.path.to_bytes()?).map(Path::to_owned)
    }

    /// The length and the hash of the plain file.
    pub fn digest(&self) -> Option<Digest> {
        digest(self.size, &self.sha256)
    }
}

fn digest(size: i64, sha256: &str) -> Option<Digest> {
    Some(Digest {
        size: u64::try_from(size).ok()?,
        sha256: unhex(sha256)?.try_into().ok()?,
    })
}

/// The thumbnail `<id>.t`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThumbEntry {
    size: i64,
    sha256: String,
}

impl ThumbEntry {
    pub fn new(d: &Digest) -> Self {
        Self {
            size: d.size as i64,
            sha256: hex(&d.sha256),
        }
    }

    pub fn digest(&self) -> Option<Digest> {
        digest(self.size, &self.sha256)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    version: u32,
    /// The own id. It must equal the file name.
    id: String,
    /// The version of the database schema of the rows.
    pub schema: u32,
    /// The frames of one burst have the same random value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    burst: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<ThumbEntry>,
    pub files: Vec<FileEntry>,
    /// The rows of the item and of the names that it uses, by table.
    #[serde(default)]
    pub rows: BTreeMap<String, Vec<Row>>,
}

impl Meta {
    pub fn new(
        id: StoreId,
        schema: u32,
        burst: Option<StoreId>,
        files: Vec<FileEntry>,
        thumb: Option<ThumbEntry>,
        rows: BTreeMap<String, Vec<Row>>,
    ) -> Self {
        Self {
            version: VERSION,
            id: id.to_string(),
            schema,
            burst: burst.map(|b| b.to_string()),
            thumb,
            files,
            rows,
        }
    }

    pub fn burst(&self) -> Option<StoreId> {
        StoreId::parse(self.burst.as_deref()?)
    }

    /// The item was the cover of its burst.
    pub(super) fn is_cover(&self) -> bool {
        let item = self.rows.get("item").and_then(|r| r.first());
        item.and_then(|r| r.get("burst_frame")) != Some(&Value::Int(1))
    }

    /// Why vernicia refuses the metadata of the item `id`. The text has no value of the file.
    fn refusal(&self, id: StoreId) -> Option<&'static str> {
        let name = |n: &String| {
            (1..=NAME_MAX).contains(&n.len())
                && n.bytes().all(|c| c == b'_' || c.is_ascii_alphanumeric())
        };
        let mut paths = std::collections::HashSet::new();
        if self.version != VERSION {
            Some("its version is unknown")
        } else if StoreId::parse(&self.id) != Some(id) {
            Some("it belongs to another item")
        } else if self.burst.is_some() && self.burst().is_none() {
            Some("its burst group is not valid")
        } else if self.files.is_empty() || self.files.len() > FILES_MAX {
            Some("its count of files is not valid")
        } else if self.thumb.as_ref().is_some_and(|t| t.digest().is_none())
            || self.files.iter().any(|f| f.digest().is_none())
        {
            Some("a size or a hash is not valid")
        } else if self.files.iter().any(|f| f.mode > 0o777) {
            Some("the permissions of a file are not valid")
        } else if !self
            .files
            .iter()
            .all(|f| f.path().is_some_and(|p| paths.insert(p)))
        {
            Some("a path is not valid")
        } else if !self.rows.keys().all(name)
            || !self.rows.values().flatten().flat_map(Row::keys).all(name)
        {
            Some("the name of a table or a column is not valid")
        } else if !self
            .rows
            .values()
            .flatten()
            .flat_map(Row::values)
            .all(Value::is_good)
        {
            Some("a value is not valid or too long")
        } else {
            None
        }
    }

    fn check(self, id: StoreId) -> Result<Self, Error> {
        match self.refusal(id) {
            None => Ok(self),
            Some(why) => Err(bad(why)),
        }
    }

    /// The checked TOML text of the file.
    pub fn to_toml(&self, id: StoreId) -> Result<Zeroizing<String>, Error> {
        let text = toml::to_string(self).map_err(|_| bad("it has no TOML form"))?;
        let text = Zeroizing::new(text);
        let long = |v: &Value| match v {
            Value::Text(s) => s.len() > VALUE_MAX,
            Value::Blob(h) => h.hex.len() > 2 * VALUE_MAX,
            _ => false,
        };
        if text.len() > META_MAX || self.rows.values().flatten().flat_map(Row::values).any(long) {
            return Err(Error::new(
                Kind::TooLarge,
                "The data of this picture is too large for a lock, for example its description or its history.",
            ));
        }
        // The read finds each difference, for example a number that TOML writes in another way.
        if Self::parse(text.as_bytes(), id)? != *self {
            return Err(bad("the read gives other values"));
        }
        Ok(text)
    }

    /// Reads the decrypted text of the metadata file of the item `id`.
    pub fn parse(text: &[u8], id: StoreId) -> Result<Self, Error> {
        if text.len() > META_MAX {
            return Err(bad("it is too long"));
        }
        // The error of the parser shows a line of the text, so it does not go into this error.
        std::str::from_utf8(text)
            .ok()
            .and_then(|t| toml::from_str::<Self>(t).ok())
            .ok_or_else(|| bad("it is not the TOML of an item"))?
            .check(id)
    }
}

fn bad(why: &str) -> Error {
    Error::new(
        Kind::BadMeta,
        format!("the metadata of a locked picture: {why}"),
    )
}
