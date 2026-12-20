//! toast: the same public items on every desktop; the bodies live in
//! `toast_windows.rs` and `toast_linux.rs`.

#[cfg(windows)]
#[path = "toast_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "toast_linux.rs"]
mod imp;

pub use imp::*;
