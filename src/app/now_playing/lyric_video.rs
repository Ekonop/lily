//! Exports the lyric card as a video, which Windows encodes through Media
//! Foundation.

#[cfg(windows)]
#[path = "lyric_video_windows.rs"]
mod imp;

#[cfg(not(windows))]
#[path = "lyric_video_linux.rs"]
mod imp;

pub(super) use imp::*;
