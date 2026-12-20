//! Decodes a looping clip, an album's motion cover or a song's Canvas, into
//! frames for the full player.

#[cfg(windows)]
#[path = "video_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "video_linux.rs"]
mod imp;

pub use imp::*;
