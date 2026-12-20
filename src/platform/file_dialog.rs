//! file_dialog: the same public items on every desktop; the bodies live in
//! `file_dialog_windows.rs` and `file_dialog_linux.rs`.

#[cfg(windows)]
#[path = "file_dialog_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "file_dialog_linux.rs"]
mod imp;

pub use imp::*;
