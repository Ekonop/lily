//! network: the same public items on every desktop; the bodies live in
//! `network_windows.rs` and `network_linux.rs`.

#[cfg(windows)]
#[path = "network_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "network_linux.rs"]
mod imp;

pub use imp::*;
