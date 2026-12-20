//! thumbbar: the same public items on every desktop; the bodies live in
//! `thumbbar_windows.rs` and `thumbbar_linux.rs`.

#[cfg(windows)]
#[path = "thumbbar_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "thumbbar_linux.rs"]
mod imp;

pub use imp::*;
