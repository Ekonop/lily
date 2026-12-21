//! Encodes a lyric card video as silent 30 fps BT.709 H.264 MP4 through
//! FFmpeg, which is the encoder a Linux desktop has.

use std::{
    io::Write,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};

use slint::Rgba8Pixel;
use tokio::sync::oneshot;

use crate::app::now_playing::lyric_card::Picture;
use crate::settings;

/// Typed export failure so `lyric_card` formats and translates user messages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // kept so every desktop shares one error type; FFmpeg reports Encode.
pub(in crate::app::now_playing) enum VideoError {
    MissingMediaFoundation,
    Cancelled,
    Render,
    Encode(String),
}

pub(in crate::app::now_playing) const FPS: u32 = 30;
#[allow(dead_code)] // the Windows encoder's rate; FFmpeg is asked for CRF instead.
const BITRATE: u32 = 8_000_000;
#[allow(dead_code)] // Media Foundation's time unit, kept with the shared maths.
const TICKS_PER_SEC: i64 = 10_000_000;

// BT.709 limited-range (Y 16..235, Cb/Cr 16..240) fixed-point coefficients, scaled by 65536.
const CY_R: i32 = 11_966;
const CY_G: i32 = 40_254;
const CY_B: i32 = 4_064;
const CU_R: i32 = -6_596;
const CU_G: i32 = -22_189;
const CU_B: i32 = 28_785;
const CV_R: i32 = 28_785;
const CV_G: i32 = -26_146;
const CV_B: i32 = -2_639;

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

/// Spawns a dedicated encoder thread writing `still` + incoming `Lines`
/// layers atomically to `path`, through FFmpeg.
pub(in crate::app::now_playing) fn start(path: PathBuf, still: Picture, expected_frames: u32) -> Export {
    let (tx, rx) = sync_channel(4);
    let (done_tx, mut done_rx) = oneshot::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let spawned = std::thread::Builder::new()
        .name("lyric-video".into())
        .spawn(move || {
            let result = encode_to_path(&path, still, expected_frames, rx, &cancel_worker);
            let _ = done_tx.send(result);
        });
    if let Err(e) = spawned {
        let (err_tx, err_rx) = oneshot::channel();
        let _ = err_tx.send(Err(VideoError::Encode(e.to_string())));
        done_rx = err_rx;
    }
    Export {
        frames: tx,
        cancel,
        done: done_rx,
    }
}

/// Precomputed BT.709 NV12 background so transparent 2×2 blocks skip all math.
struct StillNv12 {
    width: usize,
    height: usize,
    still: Picture,
    nv12: Vec<u8>,
    /// Active 2×2 block spans `(by, min_bx..=max_bx)` recorded on the first non-empty frame.
    dirty_spans: Option<Vec<(usize, RangeInclusive<usize>)>>,
}

impl StillNv12 {
    fn new(still: Picture) -> std::result::Result<Self, VideoError> {
        let (w, h) = (still.width() as usize, still.height() as usize);
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
            return Err(VideoError::Encode(
                "video dimensions must be positive and even".into(),
            ));
        }
        let mut nv12 = vec![0u8; w * h * 3 / 2];
        let (y_plane, uv_plane) = nv12.split_at_mut(w * h);
        let src = still.as_slice();
        for by in 0..h / 2 {
            let row0 = (by * 2) * w;
            let row1 = row0 + w;
            let uv_row = by * w;
            for bx in 0..w / 2 {
                let x0 = bx * 2;
                let x1 = x0 + 1;
                let p00 = src[row0 + x0];
                let p01 = src[row0 + x1];
                let p10 = src[row1 + x0];
                let p11 = src[row1 + x1];
                y_plane[row0 + x0] = y_bt709(p00.r, p00.g, p00.b);
                y_plane[row0 + x1] = y_bt709(p01.r, p01.g, p01.b);
                y_plane[row1 + x0] = y_bt709(p10.r, p10.g, p10.b);
                y_plane[row1 + x1] = y_bt709(p11.r, p11.g, p11.b);
                let (u, v) = uv_bt709_quad(
                    [p00.r, p01.r, p10.r, p11.r],
                    [p00.g, p01.g, p10.g, p11.g],
                    [p00.b, p01.b, p10.b, p11.b],
                );
                uv_plane[uv_row + x0] = u;
                uv_plane[uv_row + x1] = v;
            }
        }
        Ok(Self {
            width: w,
            height: h,
            still,
            nv12,
            dirty_spans: None,
        })
    }

#[allow(dead_code)] // kept beside the buffer it measures.
    fn byte_len(&self) -> usize {
        self.nv12.len()
    }

    /// Composites straight-alpha `lines` over `self.still` into BT.709 NV12 `out`.
    fn composite_into(
        &mut self,
        lines: &Picture,
        out: &mut [u8],
    ) -> std::result::Result<(), VideoError> {
        if lines.width() as usize != self.width || lines.height() as usize != self.height {
            return Err(VideoError::Encode(
                "frame size does not match still layer".into(),
            ));
        }
        let len = self.nv12.len();
        let out = out
            .get_mut(..len)
            .ok_or_else(|| VideoError::Encode("encoder buffer too small".into()))?;
        out.copy_from_slice(&self.nv12);
        let (y_plane, uv_plane) = out.split_at_mut(self.width * self.height);
        let bg = self.still.as_slice();
        let fg = lines.as_slice();
        let w = self.width;
        let bw = w / 2;
        if let Some(spans) = &self.dirty_spans {
            for (by, bx_range) in spans {
                let row0 = (*by * 2) * w;
                let row1 = row0 + w;
                let uv_row = *by * w;
                for bx in bx_range.clone() {
                    composite_block(row0, row1, uv_row, bx, fg, bg, y_plane, uv_plane);
                }
            }
        } else {
            let mut spans = Vec::new();
            for by in 0..self.height / 2 {
                let row0 = (by * 2) * w;
                let row1 = row0 + w;
                let uv_row = by * w;
                let mut min_bx = usize::MAX;
                let mut max_bx = 0usize;
                for bx in 0..bw {
                    if composite_block(row0, row1, uv_row, bx, fg, bg, y_plane, uv_plane) {
                        min_bx = min_bx.min(bx);
                        max_bx = bx;
                    }
                }
                if min_bx != usize::MAX {
                    // Pad each active row by 1 block horizontally for anti-aliasing headroom.
                    spans.push((by, min_bx.saturating_sub(1)..=(max_bx + 1).min(bw - 1)));
                }
            }
            if !spans.is_empty() {
                self.dirty_spans = Some(spans);
            }
        }
        Ok(())
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn composite_block(
    row0: usize,
    row1: usize,
    uv_row: usize,
    bx: usize,
    fg: &[Rgba8Pixel],
    bg: &[Rgba8Pixel],
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
) -> bool {
    let x0 = bx * 2;
    let x1 = x0 + 1;
    let f00 = fg[row0 + x0];
    let f01 = fg[row0 + x1];
    let f10 = fg[row1 + x0];
    let f11 = fg[row1 + x1];
    // Most of the card is untouched background, so skip empty 2×2 blocks outright.
    if (f00.a | f01.a | f10.a | f11.a) == 0 {
        return false;
    }
    let c00 = blend_over(f00, bg[row0 + x0]);
    let c01 = blend_over(f01, bg[row0 + x1]);
    let c10 = blend_over(f10, bg[row1 + x0]);
    let c11 = blend_over(f11, bg[row1 + x1]);
    y_plane[row0 + x0] = y_bt709(c00[0], c00[1], c00[2]);
    y_plane[row0 + x1] = y_bt709(c01[0], c01[1], c01[2]);
    y_plane[row1 + x0] = y_bt709(c10[0], c10[1], c10[2]);
    y_plane[row1 + x1] = y_bt709(c11[0], c11[1], c11[2]);
    let (u, v) = uv_bt709_quad(
        [c00[0], c01[0], c10[0], c11[0]],
        [c00[1], c01[1], c10[1], c11[1]],
        [c00[2], c01[2], c10[2], c11[2]],
    );
    uv_plane[uv_row + x0] = u;
    uv_plane[uv_row + x1] = v;
    true
}

/// Straight-alpha `fg` composited over opaque `bg`.
#[inline]
fn blend_over(fg: Rgba8Pixel, bg: Rgba8Pixel) -> [u8; 3] {
    match fg.a {
        0 => [bg.r, bg.g, bg.b],
        255 => [fg.r, fg.g, fg.b],
        alpha => {
            let a = u32::from(alpha);
            let inv = 255 - a;
            let mix = |f: u8, b: u8| {
                let x = u32::from(f) * a + u32::from(b) * inv + 128;
                ((x + (x >> 8)) >> 8) as u8
            };
            [mix(fg.r, bg.r), mix(fg.g, bg.g), mix(fg.b, bg.b)]
        }
    }
}

#[inline]
fn y_bt709(r: u8, g: u8, b: u8) -> u8 {
    let y = ((CY_R * i32::from(r) + CY_G * i32::from(g) + CY_B * i32::from(b) + 32_768) >> 16) + 16;
    y.clamp(16, 235) as u8
}

#[inline]
fn uv_bt709_quad(r: [u8; 4], g: [u8; 4], b: [u8; 4]) -> (u8, u8) {
    let sr = i32::from(r[0]) + i32::from(r[1]) + i32::from(r[2]) + i32::from(r[3]);
    let sg = i32::from(g[0]) + i32::from(g[1]) + i32::from(g[2]) + i32::from(g[3]);
    let sb = i32::from(b[0]) + i32::from(b[1]) + i32::from(b[2]) + i32::from(b[3]);
    let u = ((CU_R * sr + CU_G * sg + CU_B * sb + (1 << 17)) >> 18) + 128;
    let v = ((CV_R * sr + CV_G * sg + CV_B * sb + (1 << 17)) >> 18) + 128;
    (u.clamp(16, 240) as u8, v.clamp(16, 240) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_picture(width: u32, height: u32, pixel: Rgba8Pixel) -> Picture {
        let mut buf = Picture::new(width, height);
        buf.make_mut_slice().fill(pixel);
        buf
    }

    #[test]
    fn composites_lines_over_still_into_bt709_nv12() {
        let still = solid_picture(4, 4, Rgba8Pixel::new(0, 0, 0, 255));
        let mut base = StillNv12::new(still).unwrap();
        assert_eq!(base.byte_len(), 4 * 4 * 3 / 2);

        // Pure transparent lines layer leaves black background untouched (Y=16, U=128, V=128).
        let empty = solid_picture(4, 4, Rgba8Pixel::new(255, 255, 255, 0));
        let mut out = vec![0u8; base.byte_len()];
        base.composite_into(&empty, &mut out).unwrap();
        assert!(out[..16].iter().all(|&y| y == 16));
        assert!(out[16..].iter().all(|&c| c == 128));

        // Top-left 2×2 painted opaque white -> Y=235, U=128, V=128; top-right 50% white -> mid-grey.
        let mut lines = solid_picture(4, 4, Rgba8Pixel::new(0, 0, 0, 0));
        {
            let px = lines.make_mut_slice();
            for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                px[y * 4 + x] = Rgba8Pixel::new(255, 255, 255, 255);
            }
            for (x, y) in [(2, 0), (3, 0), (2, 1), (3, 1)] {
                px[y * 4 + x] = Rgba8Pixel::new(255, 255, 255, 128);
            }
            // Bottom-left 2×2 opaque pure red -> BT.709 Y≈63, U≈102, V=240.
            for (x, y) in [(0, 2), (1, 2), (0, 3), (1, 3)] {
                px[y * 4 + x] = Rgba8Pixel::new(255, 0, 0, 255);
            }
        }
        base.composite_into(&lines, &mut out).unwrap();
        assert_eq!(out[0], 235);
        assert_eq!(out[1], 235);
        assert_eq!(out[4], 235);
        assert_eq!(out[5], 235);
        // 50% white over black is ~128 sRGB -> Y ≈ 16 + 219*128/255 ≈ 126.
        assert!((124..=128).contains(&out[2]), "half-lit Y: {}", out[2]);
        // Pure red block in BT.709: Y ≈ 63, U ≈ 102, V = 240.
        assert!((62..=64).contains(&out[8]), "red Y: {}", out[8]);
        assert!((101..=103).contains(&out[16 + 4]), "red U: {}", out[20]);
        assert_eq!(out[16 + 5], 240, "red V");
        // Untouched bottom-right 2×2 stays black.
        assert_eq!(out[10], 16);
        assert_eq!(out[16 + 6], 128);
        assert_eq!(out[16 + 7], 128);
        // Dirty spans are now cached; re-compositing produces identical bytes.
        assert!(base.dirty_spans.is_some());
        let mut second = vec![0u8; base.byte_len()];
        base.composite_into(&lines, &mut second).unwrap();
        assert_eq!(second, out);
    }

    /// Whether this machine has the encoder the export needs.
    fn ffmpeg_here() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn encode_synthetic(tag: &str, width: u32, height: u32) {
        if !ffmpeg_here() {
            // A machine without FFmpeg exports no video, which the app says
            // in the export error; there is nothing here to hold it to.
            return;
        }
        let path =
            std::env::temp_dir().join(format!("lily-lyric-video-{tag}-{}.mp4", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let still = solid_picture(width, height, Rgba8Pixel::new(32, 48, 96, 255));
        let export = start(path.clone(), still, 6);
        for i in 0..5usize {
            let mut lines = solid_picture(width, height, Rgba8Pixel::new(0, 0, 0, 0));
            let px = lines.make_mut_slice();
            for y in 40..80 {
                for x in 20..(40 + i * 20) {
                    px[y * width as usize + x] = Rgba8Pixel::new(255, 255, 255, 255);
                }
            }
            // A send that fails means the encoder stopped early, which the
            // `done` result below reports with its reason.
            let _ = export.frames.send(VideoFrame {
                picture: lines,
                count: if i == 4 { 2 } else { 1 },
            });
        }
        drop(export.frames);
        let result = export.done.blocking_recv().unwrap();
        assert!(result.is_ok(), "{tag} H.264 encode failed: {result:?}");
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            bytes.len() > 256,
            "{tag} MP4 unexpectedly small: {}",
            bytes.len()
        );
        assert_eq!(&bytes[4..8], b"ftyp", "{tag} missing ISO BMFF ftyp box");
    }

    #[test]
    fn encodes_five_frames_to_a_valid_h264_mp4() {
        encode_synthetic("small", 160, 200);

        // Cancelling mid-export must leave no target file behind.
        let cancel_path = std::env::temp_dir().join(format!(
            "lily-lyric-video-cancel-{}.mp4",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cancel_path);
        let still = solid_picture(160, 200, Rgba8Pixel::new(16, 24, 48, 255));
        let export = start(cancel_path.clone(), still, 10);
        export
            .frames
            .send(VideoFrame {
                picture: solid_picture(160, 200, Rgba8Pixel::new(0, 0, 0, 0)),
                count: 10,
            })
            .unwrap();
        export.cancel.store(true, Ordering::Release);
        drop(export.frames);
        let result = export.done.blocking_recv().unwrap();
        assert_eq!(result, Err(VideoError::Cancelled));
        assert!(
            !cancel_path.exists(),
            "cancelled export must not create target file"
        );

        // Dropping frames short without cancelling reports a render failure.
        let short_path =
            std::env::temp_dir().join(format!("lily-lyric-video-short-{}.mp4", std::process::id()));
        let _ = std::fs::remove_file(&short_path);
        let still = solid_picture(160, 200, Rgba8Pixel::new(16, 24, 48, 255));
        let export = start(short_path.clone(), still, 10);
        export
            .frames
            .send(VideoFrame {
                picture: solid_picture(160, 200, Rgba8Pixel::new(0, 0, 0, 0)),
                count: 1,
            })
            .unwrap();
        drop(export.frames);
        let result = export.done.blocking_recv().unwrap();
        assert_eq!(result, Err(VideoError::Render));
        assert!(
            !short_path.exists(),
            "short export must not create target file"
        );
    }

    #[test]
    #[ignore = "encodes full HD 1080p Card and Story clips"]
    fn encodes_full_resolution_card_and_story_mp4s() {
        encode_synthetic("card", 1080, 1350);
        encode_synthetic("story", 1080, 1920);
    }

    #[test]
    fn counts_frames_at_30_fps_with_a_floor_of_one() {
        assert_eq!(frame_count(10.0, 10.0), 1);
        assert_eq!(frame_count(10.0, 11.0), 30);
        assert_eq!(frame_count(1.0, 2.01), 31);
    }
}

    /// Writes the frames to H.264 through FFmpeg, which every desktop that can
/// play video can also encode. A missing FFmpeg says so, and the card still
/// exports as a PNG.
fn encode_to_path(
    target: &Path,
    still: Picture,
    expected_frames: u32,
    frames: Receiver<VideoFrame>,
    cancel: &AtomicBool,
) -> std::result::Result<(), VideoError> {
    let mut base = StillNv12::new(still)?;
    let temp = settings::partial(target, "tmp.mp4");
    let encoded = write_mp4(&temp, &mut base, expected_frames, frames, cancel);
    match encoded {
        Ok(()) => std::fs::rename(&temp, target).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            VideoError::Encode(e.to_string())
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&temp);
            Err(e)
        }
    }
}

fn write_mp4(
    temp: &Path,
    base: &mut StillNv12,
    expected_frames: u32,
    frames: Receiver<VideoFrame>,
    cancel: &AtomicBool,
) -> std::result::Result<(), VideoError> {
    let (width, height) = (base.width as u32, base.height as u32);
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        // Raw 4:2:0 frames arrive on standard input, at the video's own size.
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(["-s", &format!("{width}x{height}")])
        .args(["-r", &FPS.to_string(), "-i", "pipe:0"])
        // BT.709, the colour space the card is composited in.
        .args(["-c:v", "libx264", "-preset", "medium", "-crf", "18"])
        .args(["-pix_fmt", "yuv420p", "-colorspace", "bt709"])
        .args(["-color_primaries", "bt709", "-color_trc", "bt709"])
        .arg("-movflags")
        .arg("+faststart")
        .arg(temp)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| VideoError::Encode(format!("FFmpeg is needed to export a video: {e}")))?;
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(VideoError::Encode("FFmpeg took no input".to_owned()));
    };
    let mut last_nv12 = base.nv12.clone();
    let mut written = 0u32;
    for frame in frames {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VideoError::Cancelled);
        }
        let VideoFrame { picture, count } = frame;
        if count == 0 {
            continue;
        }
        base.composite_into(&picture, &mut last_nv12)?;
        // Drop the RGBA layer before encoding a still stretch of repeated frames.
        drop(picture);
        for _ in 0..count {
            if cancel.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(VideoError::Cancelled);
            }
            stdin
                .write_all(&last_nv12)
                .map_err(|e| VideoError::Encode(e.to_string()))?;
            written += 1;
        }
    }
    if cancel.load(Ordering::Acquire) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(VideoError::Cancelled);
    }
    if written < expected_frames {
        let _ = child.kill();
        let _ = child.wait();
        return Err(VideoError::Render);
    }
    // Closing standard input is what tells FFmpeg the video is complete.
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|e| VideoError::Encode(e.to_string()))?;
    if !output.status.success() {
        // FFmpeg explains itself on standard error, which is worth keeping.
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim();
        return Err(VideoError::Encode(if said.is_empty() {
            format!("FFmpeg gave up on the video ({})", output.status)
        } else {
            format!("FFmpeg gave up on the video: {said}")
        }));
    }
    Ok(())
}
