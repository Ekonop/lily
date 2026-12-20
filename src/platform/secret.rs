//! secret: the same public items on every desktop; the bodies live in
//! `secret_windows.rs` and `secret_linux.rs`.

#[cfg(windows)]
#[path = "secret_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "secret_linux.rs"]
mod imp;

pub use imp::*;
