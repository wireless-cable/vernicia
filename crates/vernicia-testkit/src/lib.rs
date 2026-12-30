//! Test support: fakes, fixtures and failpoints. Development use only.

pub mod fixtures;
pub mod http;
pub mod library;
pub mod net;
pub mod raw;
pub mod reflib;

pub use vernicia_failpoint::{arg as failpoint_arg, failpoint};
