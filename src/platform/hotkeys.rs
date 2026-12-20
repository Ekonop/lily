//! hotkeys: the same public items on every desktop; the bodies live in
//! `hotkeys_windows.rs` and `hotkeys_linux.rs`.

#[cfg(windows)]
#[path = "hotkeys_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "hotkeys_linux.rs"]
mod imp;

pub use imp::*;
