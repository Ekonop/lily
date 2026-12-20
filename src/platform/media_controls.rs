//! media_controls: the same public items on every desktop; the bodies live in
//! `media_controls_windows.rs` and `media_controls_linux.rs`.

#[cfg(windows)]
#[path = "media_controls_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "media_controls_linux.rs"]
mod imp;

pub use imp::*;
