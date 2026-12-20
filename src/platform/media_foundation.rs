//! media_foundation: the same public items on every desktop; the bodies live in
//! `media_foundation_windows.rs` and `media_foundation_linux.rs`.

#[cfg(windows)]
#[path = "media_foundation_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "media_foundation_linux.rs"]
mod imp;

pub use imp::*;
