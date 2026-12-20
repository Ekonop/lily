//! Watches the music folders for files added, removed, renamed or written
//! to, on a thread of its own, so Local files is scanned again as they
//! change.

#[cfg(windows)]
#[path = "watcher_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "watcher_linux.rs"]
mod imp;

pub use imp::*;
