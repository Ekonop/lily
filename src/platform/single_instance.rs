//! single_instance: the same public items on every desktop; the bodies live in
//! `single_instance_windows.rs` and `single_instance_linux.rs`.

#[cfg(windows)]
#[path = "single_instance_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "single_instance_linux.rs"]
mod imp;

pub use imp::*;
