//! romanise: the same public items on every desktop; the bodies live in
//! `romanise_windows.rs` and `romanise_linux.rs`.

#[cfg(windows)]
#[path = "romanise_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "romanise_linux.rs"]
mod imp;

pub use imp::*;
