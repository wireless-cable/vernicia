//! Library, metadata, analysis and runtime services of vernicia, with no GTK and no Linux-only API.

// Without the store, some functions and names of the other modules have no user. The normal build finds real dead code.
#![cfg_attr(not(feature = "vault"), allow(dead_code, unused_imports))]

/// This build has the store of the locked pictures.
pub const HAS_VAULT: bool = cfg!(feature = "vault");

pub mod changed;
pub mod db;
pub mod desktop_trash;
pub mod error;
pub mod grid;
pub mod import;
pub mod item;
pub mod log;
pub mod pinned;
pub mod pool;
pub mod previews;
pub mod series;
pub mod settings;
pub mod thumbs;
pub mod trash;
#[cfg(feature = "vault")]
pub mod vault;
pub mod work;
