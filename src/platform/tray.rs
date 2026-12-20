//! tray: the same public items on every desktop; the bodies live in
//! `tray_windows.rs` and `tray_linux.rs`.

#[cfg(windows)]
#[path = "tray_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "tray_linux.rs"]
mod imp;

pub use imp::*;
