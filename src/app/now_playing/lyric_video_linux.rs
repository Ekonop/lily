//! Exports the lyric card as a video.
//!
//! Windows encodes it through Media Foundation. Linux has no encoder in the
//! system that Lilu may assume, and a video export is the one place Lily
//! needs one, so this desktop says so plainly instead of writing a bad file.
//! The still card exports as a PNG either way, from `lyric_card`.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
};

use tokio::sync::oneshot;

use crate::app::now_playing::lyric_card::Picture;

/// Typed export failure so `lyric_card` formats and translates user messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app::now_playing) enum VideoError {
    MissingMediaFoundation,
    Cancelled,
    Render,
    Encode(String),
}

pub(in crate::app::now_playing) const FPS: u32 = 30;

/// Frames needed to cover `start..end` at 30 fps, always at least one.
pub(in crate::app::now_playing) fn frame_count(start: f64, end: f64) -> u32 {
    (((end - start).max(0.0) * f64::from(FPS)).ceil() as u32).max(1)
}

/// A freshly rendered `Lines` layer held for `count` consecutive video frames.
pub(in crate::app::now_playing) struct VideoFrame {
    pub(in crate::app::now_playing) picture: Picture,
    pub(in crate::app::now_playing) count: u32,
}

/// Running background video export; drop `frames` once all frames are sent.
pub(in crate::app::now_playing) struct Export {
    pub(in crate::app::now_playing) frames: SyncSender<VideoFrame>,
    pub(in crate::app::now_playing) cancel: Arc<AtomicBool>,
    pub(in crate::app::now_playing) done: oneshot::Receiver<std::result::Result<(), VideoError>>,
}

/// Reports that this desktop cannot encode a video, without starting anything.
pub(in crate::app::now_playing) fn start(_path: PathBuf, _still: Picture, _expected_frames: u32) -> Export {
    // A sender with no receiver, so a `send` fails at once and the caller's
    // per-frame loop ends on its first frame.
    let (frames, _receiver) = sync_channel(1);
    let (done_tx, done) = oneshot::channel();
    let _ = done_tx.send(Err(VideoError::Encode(
        "video export needs an encoder this desktop does not have".to_owned(),
    )));
    Export {
        frames,
        cancel: Arc::new(AtomicBool::new(true)),
        done,
    }
}

/// Nothing is being encoded, so nothing can be cancelled.
pub(in crate::app::now_playing) fn cancel_token() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(true))
}

impl VideoFrame {
    /// Unused off Windows, where a frame is handed to the encoder.
    #[allow(dead_code)]
    fn sent(self) -> bool {
        self.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_counts_cover_the_span_at_thirty_a_second() {
        assert_eq!(frame_count(0.0, 1.0), 30);
        assert_eq!(frame_count(1.0, 1.01), 1);
        assert_eq!(frame_count(2.0, 2.5), 15);
    }

    #[test]
    fn an_export_says_at_once_that_it_cannot_encode() {
        let export = start(
            PathBuf::from("/tmp/x.mp4"),
            Picture::new(2, 2),
            1,
        );
        assert!(export.cancel.load(Ordering::Relaxed));
        let result = export.done.blocking_recv();
        assert!(matches!(result, Ok(Err(VideoError::Encode(_)))));
    }
}
