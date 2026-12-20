//! autostart: the same public items on every desktop; the bodies live in
//! `autostart_windows.rs` and `autostart_linux.rs`.

#[cfg(windows)]
#[path = "autostart_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "autostart_linux.rs"]
mod imp;

pub use imp::*;
