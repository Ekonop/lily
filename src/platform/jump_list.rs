//! jump_list: the same public items on every desktop; the bodies live in
//! `jump_list_windows.rs` and `jump_list_linux.rs`.

#[cfg(windows)]
#[path = "jump_list_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "jump_list_linux.rs"]
mod imp;

pub use imp::*;
