//! Decodes a looping clip, an album's motion cover or a song's Canvas, into
//! frames for the full player, through FFmpeg's own decoder.
//!
//! FFmpeg is what a Linux desktop has for video: it reads every codec Apple
//! and Spotify serve, and it is a process, so a clip that fails cannot take
//! the player down with it. Without it, motion artwork is simply not shown.

use std::{
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    time::Duration,
};

use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Past any clip Apple or Spotify sends, so only an absurd size is refused.
const MAX_EDGE: u32 = 4096;
// Two return slots keep steady-state playback free of large buffer churn.
const RECYCLE_SLOTS: usize = 2;

pub struct Frame {
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
    pub at: Duration,
}

// Decoded frame feed paired with a small buffer return channel for in-place reuse.
pub struct Stream {
    pub frames: Receiver<Frame>,
    recycle: SyncSender<SharedPixelBuffer<Rgba8Pixel>>,
    /// Held so the decoder ends when the stream is dropped.
    child: Vec<Child>,
}

impl Stream {
    // Sends a finished buffer back to the decoder thread without ever blocking the UI.
    pub fn recycle(&self, pixels: SharedPixelBuffer<Rgba8Pixel>) {
        let _ = self.recycle.try_send(pixels);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        for child in &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Loops the clip at `path` on its own thread, at its own size, handing each
/// frame over only as the receiver takes it, so a receiver not pulling pauses
/// it at no CPU. `at` counts across loops, so it only grows.
pub fn play(path: PathBuf) -> Stream {
    // No buffer, as the receiver keeps the next frame itself.
    let (frames, receiver) = sync_channel(0);
    let (recycle_tx, recycle_rx) = sync_channel(RECYCLE_SLOTS);
    let spawned = std::thread::Builder::new()
        .name("motion video".into())
        .spawn(move || {
            if let Err(e) = run(&path, &frames, &recycle_rx) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                log::warn!("Motion clip {name} stopped: {e}");
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start motion video: {e}");
    }
    Stream {
        frames: receiver,
        recycle: recycle_tx,
        // The decoder ends with the thread that reads it; nothing to kill here.
        child: Vec::new(),
    }
}

/// The clip's size and frame rate, as FFprobe reports them.
fn probe(path: &PathBuf) -> Result<(u32, u32, f64), String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("ffprobe is missing: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields = text.trim().split(',');
    let width: u32 = fields
        .next()
        .and_then(|f| f.trim().parse().ok())
        .ok_or("the clip has no video stream")?;
    let height: u32 = fields
        .next()
        .and_then(|f| f.trim().parse().ok())
        .ok_or("the clip has no size")?;
    // `30000/1001` for the 29.97 clips Apple sends.
    let fps = fields
        .next()
        .and_then(|f| {
            let (num, den) = f.trim().split_once('/')?;
            let num: f64 = num.parse().ok()?;
            let den: f64 = den.parse().ok()?;
            (den > 0.0).then_some(num / den)
        })
        .filter(|fps| *fps > 0.0 && *fps < 240.0)
        .unwrap_or(30.0);
    if width == 0 || height == 0 || width > MAX_EDGE || height > MAX_EDGE {
        return Err(format!("the clip is {width}x{height}"));
    }
    // FFmpeg pads odd widths for RGBA, so the row length is what is read.
    Ok((width, height, fps))
}

type Pixel = SharedPixelBuffer<Rgba8Pixel>;

#[allow(dead_code)] // read from the frame buffer's own size below.
fn run(
    path: &PathBuf,
    frames: &SyncSender<Frame>,
    recycle: &Receiver<Pixel>,
) -> Result<(), String> {
    let (width, height, fps) = probe(path)?;
    // Guard against a size whose bytes overflow a `usize`.
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("the clip is too large")?;
    let step = Duration::from_secs_f64(1.0 / fps);
    let mut at = Duration::ZERO;
    // Looped until the receiver goes away: a dropped one closes the channel,
    // which is what ends the clip.
    loop {
        let mut child = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-i",
            ])
            .arg(path)
            .args([
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-an",
                "-sn",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg is missing: {e}"))?;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.wait();
            return Err("FFmpeg gave no output".to_owned());
        };
        let mut reused = recycle.try_recv().ok();
        loop {
            let mut pixels = match reused.take() {
                Some(pixels) => pixels,
                None => Pixel::new(width, height),
            };
            let slice = pixels.make_mut_slice();
            let bytes = unsafe {
                // SAFETY: each pixel is four bytes of RGBA8, so the buffer covers
                // exactly `frame_len` bytes while `pixels` lives.
                std::slice::from_raw_parts_mut(slice.as_mut_ptr().cast::<u8>(), slice.len() * 4)
            };
            match read_exactly(&mut stdout, bytes) {
                Ok(true) => {}
                // The clip ended: start it again, from a fresh decoder.
                Ok(false) => break,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("reading the clip failed: {e}"));
                }
            }
            if frames.send(Frame { pixels, at }).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
            at += step;
            // A finished buffer comes back for the next frame.
            reused = recycle.try_recv().ok();
        }
        let _ = child.wait();
    }
}

/// Fills `buf` from `reader`; `false` when the stream ended first.
fn read_exactly(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_read_is_a_clip_end_not_a_frame() {
        let mut short = std::io::Cursor::new(vec![1u8; 10]);
        let mut buf = [0u8; 16];
        assert!(!read_exactly(&mut short, &mut buf).unwrap());
        let mut whole = std::io::Cursor::new(vec![7u8; 16]);
        assert!(read_exactly(&mut whole, &mut buf).unwrap());
        assert_eq!(buf, [7u8; 16]);
    }
}
