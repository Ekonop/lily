//! Decodes a looping clip, an album's motion cover or a song's Canvas, into
//! frames for the full player, through Media Foundation's source reader.
//! Media Foundation is loaded at run time: Windows N comes without it, and
//! linking it would stop Lily starting there rather than just going without.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

use slint::{Rgba8Pixel, SharedPixelBuffer};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVDecNumWorkerThreads, IMF2DBuffer2, IMFMediaType, IMFSample, IMFSourceReader,
    IMFSourceReaderEx, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF2DBuffer_LockFlags_Read, MFMediaType_Video, MFNominalRange_0_255,
    MFT_CATEGORY_VIDEO_DECODER, MFVideoFormat_NV12, MFVideoTransferMatrix_BT601,
    MFVideoTransferMatrix_BT2020_10, MFVideoTransferMatrix_BT2020_12,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_I8;
use windows::core::{Error, GUID, HRESULT, HSTRING, Interface, PCWSTR, Result, w};

use crate::platform::media_foundation::{self, MfCore};

/// Past any clip Apple or Spotify sends, so only an absurd size is refused.
const MAX_EDGE: u32 = 4096;
// Two return slots keep steady-state 30 fps playback free of large buffer churn.
const RECYCLE_SLOTS: usize = 2;

pub struct Frame {
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
    pub at: Duration,
}

// Decoded frame feed paired with a small buffer return channel for in-place reuse.
pub struct Stream {
    pub frames: Receiver<Frame>,
    recycle: SyncSender<SharedPixelBuffer<Rgba8Pixel>>,
}

impl Stream {
    // Sends a finished buffer back to the decoder thread without ever blocking the UI.
    pub fn recycle(&self, pixels: SharedPixelBuffer<Rgba8Pixel>) {
        let _ = self.recycle.try_send(pixels);
    }
}

/// Loops the clip at `path` on its own thread, at its own size, handing each
/// frame over only as the receiver takes it, so a receiver not pulling pauses
/// it at no CPU. `at` counts across loops, so it only grows. The thread ends
/// once the receiver is dropped, or on an error, logged without the path's
/// user folder.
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
        log::warn!("Couldn't start a motion clip's thread: {e}");
    }
    Stream {
        frames: receiver,
        recycle: recycle_tx,
    }
}

fn run(
    path: &Path,
    frames: &SyncSender<Frame>,
    recycle: &Receiver<SharedPixelBuffer<Rgba8Pixel>>,
) -> std::result::Result<(), String> {
    let mf = Mf::load().map_err(|sym| format!("Media Foundation's {sym} isn't available"))?;
    // Dropped in reverse: the reader, then Media Foundation, then COM.
    let _com = media_foundation::init_com(windows::Win32::System::Com::COINIT_MULTITHREADED)
        .map_err(|e| format!("COM didn't start: {e}"))?;
    let _started = mf
        .core
        .start()
        .map_err(|e| format!("Media Foundation didn't start: {e}"))?;
    decode(mf, path, frames, recycle).map_err(|e| e.to_string())
}

// Software only: the GPU decoder cuts the CPU by about two thirds but
// leaves its driver holding a hundred MB or so for the rest of the run.
fn decode(
    mf: &Mf,
    path: &Path,
    frames: &SyncSender<Frame>,
    recycle: &Receiver<SharedPixelBuffer<Rgba8Pixel>>,
) -> Result<()> {
    let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // SAFETY: Media Foundation is started on this thread and all pointers are live locals.
    let reader = unsafe {
        let reader = mf.reader(path)?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video, true)?;
        let output = mf.core.media_type()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(video, None, &output)?;
        if let Err(e) = one_thread(&reader, video) {
            log::debug!("A motion clip decodes on every core: {e}");
        }
        reader
    };
    // SAFETY: as above.
    let mut layout = self::layout(&unsafe { reader.GetCurrentMediaType(video) }?)?;

    // Each loop counts from its own first frame, as a seek needn't land on 0.
    let mut base = Duration::ZERO;
    let mut first = None;
    let mut last = None;
    let mut end = 0;
    loop {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        // SAFETY: the out pointers are to live locals.
        unsafe {
            reader.ReadSample(
                video,
                0,
                None,
                Some(&mut flags),
                Some(&mut time),
                Some(&mut sample),
            )
        }?;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(failed("the reader failed"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            // SAFETY: as above.
            layout = self::layout(&unsafe { reader.GetCurrentMediaType(video) }?)?;
        }
        // The plain converter now and then repeats a frame's time.
        if let Some(sample) = sample.filter(|_| last.is_none_or(|last| time > last)) {
            last = Some(time);
            let since = time.saturating_sub(*first.get_or_insert(time));
            // SAFETY: the sample is live.
            let length = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
            end = end.max(since.saturating_add(length));
            let frame = Frame {
                pixels: pixels(&sample, &layout, recycle)?,
                at: base + ticks(since),
            };
            if frames.send(frame).is_err() {
                return Ok(());
            }
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            if first.take().is_none() {
                return Err(failed("the clip has no frames"));
            }
            last = None;
            base += ticks(end);
            end = 0;
            let mut start = PROPVARIANT::default();
            // SAFETY: a zeroed PROPVARIANT is a valid empty one, made an 8-byte
            // integer of 0 here, which needs no clearing; `GUID_NULL` asks for
            // 100 ns units.
            unsafe {
                (*start.Anonymous.Anonymous).vt = VT_I8;
                reader.SetCurrentPosition(&GUID::zeroed(), &start)?;
            }
        }
    }
}

/// One decoding thread rather than one per core, as each holds its own frames:
/// a Canvas took 300 MB on many cores and 120 on one, at the same CPU. Set on
/// the attributes, as `ICodecAPI` refuses it once the types are set.
fn one_thread(reader: &IMFSourceReader, stream: u32) -> Result<()> {
    let reader: IMFSourceReaderEx = reader.cast()?;
    let (mut category, mut decoder) = (GUID::zeroed(), None);
    // SAFETY: the out pointers are to live locals.
    unsafe { reader.GetTransformForStream(stream, 0, Some(&mut category), &mut decoder) }?;
    match decoder {
        // SAFETY: the decoder is live.
        Some(decoder) if category == MFT_CATEGORY_VIDEO_DECODER => unsafe {
            decoder
                .GetAttributes()?
                .SetUINT32(&CODECAPI_AVDecNumWorkerThreads, 1)
        },
        _ => Err(failed("no decoder")),
    }
}

fn failed(message: &str) -> Error {
    Error::new(E_FAIL, message)
}

/// Media Foundation's 100 ns units, negatives (before a clip's start) as 0.
fn ticks(time: i64) -> Duration {
    Duration::from_nanos((time.max(0) as u64).saturating_mul(100))
}

/// Fixed-point 16-bit fractional YUV-to-RGB coefficients for NV12 conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColorMatrix {
    y_offset: i32,
    y_scale: i32,
    cr_r: i32,
    cb_g: i32,
    cr_g: i32,
    cb_b: i32,
}

impl ColorMatrix {
    const BT709_LIMITED: Self = Self {
        y_offset: 16,
        y_scale: 76_309,
        cr_r: 117_489,
        cb_g: -13_975,
        cr_g: -34_925,
        cb_b: 138_438,
    };
    const BT709_FULL: Self = Self {
        y_offset: 0,
        y_scale: 65_536,
        cr_r: 103_206,
        cb_g: -12_276,
        cr_g: -30_679,
        cb_b: 121_609,
    };
    const BT601_LIMITED: Self = Self {
        y_offset: 16,
        y_scale: 76_309,
        cr_r: 104_597,
        cb_g: -25_675,
        cr_g: -53_279,
        cb_b: 132_201,
    };
    const BT601_FULL: Self = Self {
        y_offset: 0,
        y_scale: 65_536,
        cr_r: 91_881,
        cb_g: -22_553,
        cr_g: -46_802,
        cb_b: 116_130,
    };
    const BT2020_LIMITED: Self = Self {
        y_offset: 16,
        y_scale: 76_309,
        cr_r: 110_013,
        cb_g: -12_277,
        cr_g: -42_627,
        cb_b: 140_363,
    };
    const BT2020_FULL: Self = Self {
        y_offset: 0,
        y_scale: 65_536,
        cr_r: 96_639,
        cb_g: -10_784,
        cr_g: -37_444,
        cb_b: 123_299,
    };

    fn from_mf(matrix: Option<u32>, range: Option<u32>) -> Self {
        let full = range == Some(MFNominalRange_0_255.0 as u32);
        let bt601 = Some(MFVideoTransferMatrix_BT601.0 as u32);
        let bt2020_10 = Some(MFVideoTransferMatrix_BT2020_10.0 as u32);
        let bt2020_12 = Some(MFVideoTransferMatrix_BT2020_12.0 as u32);
        match (matrix, full) {
            (m, false) if m == bt601 => Self::BT601_LIMITED,
            (m, true) if m == bt601 => Self::BT601_FULL,
            (m, false) if m == bt2020_10 || m == bt2020_12 => Self::BT2020_LIMITED,
            (m, true) if m == bt2020_10 || m == bt2020_12 => Self::BT2020_FULL,
            (_, true) => Self::BT709_FULL,
            (_, false) => Self::BT709_LIMITED,
        }
    }
}

/// Where the picture sits in each NV12 frame buffer.
#[derive(Clone, Copy)]
struct Layout {
    coded_height: u32,
    stride: usize,
    crop_x: u32,
    crop_y: u32,
    width: u32,
    height: u32,
    color: ColorMatrix,
}

fn layout(media: &IMFMediaType) -> Result<Layout> {
    // SAFETY: the media type is live.
    let packed = unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE) }?;
    let (coded_width, coded_height) = ((packed >> 32) as u32, packed as u32);
    if coded_width == 0 || coded_height == 0 || coded_width.max(coded_height) > MAX_EDGE {
        return Err(failed("the clip is too large"));
    }
    // SAFETY: media is live and MF stores the signed stride bits inside a u32.
    let stride = match unsafe { media.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
        Ok(raw) => usize::try_from(raw as i32).map_err(|_| failed("invalid NV12 stride"))?,
        Err(_) => coded_width as usize,
    };
    if stride < coded_width as usize {
        return Err(failed("invalid NV12 stride"));
    }
    // The decoder pads frames to whole macroblocks; the aperture is the picture.
    let (crop_x, crop_y, width, height) = aperture(media)
        .filter(|&(x, y, w, h)| {
            w > 0
                && h > 0
                && x.checked_add(w).is_some_and(|end| end <= coded_width)
                && y.checked_add(h).is_some_and(|end| end <= coded_height)
        })
        .unwrap_or((0, 0, coded_width, coded_height));
    // SAFETY: media is live so querying optional colour space attributes is safe.
    let (matrix, range) = unsafe {
        (
            media.GetUINT32(&MF_MT_YUV_MATRIX).ok(),
            media.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok(),
        )
    };
    Ok(Layout {
        coded_height,
        stride,
        crop_x,
        crop_y,
        width,
        height,
        color: ColorMatrix::from_mf(matrix, range),
    })
}

/// The minimum display aperture's offset and size, in whole pixels.
fn aperture(media: &IMFMediaType) -> Option<(u32, u32, u32, u32)> {
    // An `MFVideoArea`: two `MFOffset`s (a fraction, then a whole i16) and a `SIZE`.
    let mut area = [0; 16];
    let mut length = 0;
    // SAFETY: the media type is live and the pointers are to live locals.
    unsafe {
        media.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            &mut area,
            Some(&mut length),
        )
    }
    .ok()?;
    if length != 16 {
        return None;
    }
    let whole = |at: usize| u32::try_from(i16::from_le_bytes([area[at], area[at + 1]])).ok();
    let size =
        |at: usize| u32::try_from(i32::from_le_bytes(area[at..at + 4].try_into().ok()?)).ok();
    Some((whole(2)?, whole(6)?, size(8)?, size(12)?))
}

fn pixels(
    sample: &IMFSample,
    layout: &Layout,
    recycle: &Receiver<SharedPixelBuffer<Rgba8Pixel>>,
) -> Result<SharedPixelBuffer<Rgba8Pixel>> {
    // SAFETY: sample is live, we stay inside locked bounds, and we always unlock before returning.
    unsafe {
        let buffer = if sample.GetBufferCount() == Ok(1) {
            sample.GetBufferByIndex(0)?
        } else {
            sample.ConvertToContiguousBuffer()?
        };
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer2>() {
            let (mut scanline0, mut pitch, mut start, mut length) =
                (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
            if buf2d
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut scanline0,
                    &mut pitch,
                    &mut start,
                    &mut length,
                )
                .is_ok()
            {
                let rgba = if pitch > 0
                    && !scanline0.is_null()
                    && !start.is_null()
                    && (scanline0 as usize) >= (start as usize)
                {
                    let offset = scanline0 as usize - start as usize;
                    let avail = (length as usize).saturating_sub(offset);
                    let bytes = if avail == 0 {
                        &[]
                    } else {
                        std::slice::from_raw_parts(scanline0, avail)
                    };
                    nv12_to_rgba(bytes, pitch as usize, layout, Some(recycle))
                } else {
                    None
                };
                buf2d.Unlock2D()?;
                return rgba.ok_or_else(|| failed("a frame doesn't fit its buffer"));
            }
        }
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut start, None, Some(&mut length))?;
        let bytes = if length == 0 || start.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(start, length as usize)
        };
        let rgba = nv12_to_rgba(bytes, layout.stride, layout, Some(recycle));
        buffer.Unlock()?;
        rgba.ok_or_else(|| failed("a frame doesn't fit its buffer"))
    }
}

fn take_recycled(
    recycle: &Receiver<SharedPixelBuffer<Rgba8Pixel>>,
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    while let Ok(buf) = recycle.try_recv() {
        if buf.width() == width && buf.height() == height {
            return buf;
        }
    }
    SharedPixelBuffer::new(width, height)
}

#[inline(always)]
fn chroma_terms(u: u8, v: u8, c: ColorMatrix) -> (i32, i32, i32) {
    let du = i32::from(u) - 128;
    let dv = i32::from(v) - 128;
    (
        c.cr_r * dv + 32_768,
        c.cb_g * du + c.cr_g * dv + 32_768,
        c.cb_b * du + 32_768,
    )
}

#[inline(always)]
fn yuv_rgba(y: u8, r_uv: i32, g_uv: i32, b_uv: i32, c: ColorMatrix) -> [u8; 4] {
    let yy = c.y_scale * (i32::from(y) - c.y_offset);
    [
        ((yy + r_uv) >> 16).clamp(0, 255) as u8,
        ((yy + g_uv) >> 16).clamp(0, 255) as u8,
        ((yy + b_uv) >> 16).clamp(0, 255) as u8,
        255,
    ]
}

fn convert_row(y_row: &[u8], uv_row: &[u8], crop_x: usize, out_row: &mut [u8], color: ColorMatrix) {
    for (dx, dst) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let sx = crop_x + dx;
        let uv_i = (sx >> 1) * 2;
        let (r_uv, g_uv, b_uv) = chroma_terms(uv_row[uv_i], uv_row[uv_i + 1], color);
        *dst = yuv_rgba(y_row[sx], r_uv, g_uv, b_uv, color);
    }
}

/// Scalar conversion for a 2-row NV12 pair starting at even column `start_x`.
fn convert_pair_scalar(
    y0: &[u8],
    y1: &[u8],
    uv: &[u8],
    o0: &mut [u8],
    o1: &mut [u8],
    start_x: usize,
    color: ColorMatrix,
) {
    let y0 = &y0[start_x..];
    let y1 = &y1[start_x..];
    let uv = &uv[start_x..];
    let o0 = &mut o0[start_x * 4..];
    let o1 = &mut o1[start_x * 4..];
    let w = y0.len();
    for ((((yp0, yp1), &[u, v]), d0), d1) in y0
        .as_chunks::<2>()
        .0
        .iter()
        .zip(y1.as_chunks::<2>().0)
        .zip(uv.as_chunks::<2>().0)
        .zip(o0.as_chunks_mut::<8>().0)
        .zip(o1.as_chunks_mut::<8>().0)
    {
        let (r_uv, g_uv, b_uv) = chroma_terms(u, v, color);
        d0[..4].copy_from_slice(&yuv_rgba(yp0[0], r_uv, g_uv, b_uv, color));
        d0[4..].copy_from_slice(&yuv_rgba(yp0[1], r_uv, g_uv, b_uv, color));
        d1[..4].copy_from_slice(&yuv_rgba(yp1[0], r_uv, g_uv, b_uv, color));
        d1[4..].copy_from_slice(&yuv_rgba(yp1[1], r_uv, g_uv, b_uv, color));
    }
    if !w.is_multiple_of(2) {
        let last = w - 1;
        let (r_uv, g_uv, b_uv) = chroma_terms(uv[last], uv[last + 1], color);
        o0[last * 4..last * 4 + 4].copy_from_slice(&yuv_rgba(y0[last], r_uv, g_uv, b_uv, color));
        o1[last * 4..last * 4 + 4].copy_from_slice(&yuv_rgba(y1[last], r_uv, g_uv, b_uv, color));
    }
}

#[cfg(target_arch = "x86_64")]
mod simd {
    use std::arch::x86_64::*;

    use super::ColorMatrix;

    #[derive(Clone, Copy)]
    pub(super) enum Level {
        Avx2,
        Ssse3,
        Scalar,
    }

    pub(super) fn detect() -> Level {
        if std::arch::is_x86_feature_detected!("avx2") {
            Level::Avx2
        } else if std::arch::is_x86_feature_detected!("ssse3") {
            Level::Ssse3
        } else {
            Level::Scalar
        }
    }

    /// 16-bit fixed-point YUV coefficients for Q5 `mulhrs_epi16` arithmetic
    /// (zero 16-bit overflow across all Y,U,V in 0..=255 and <= +-1 vs Q16 scalar).
    #[derive(Clone, Copy)]
    struct Coeffs {
        y_offset: i16,
        y_scale: i16, // Q14
        cr_r: i16,    // Q13
        cb_g: i16,    // Q13
        cr_g: i16,    // Q13
        cb_b: i16,    // Q13
    }

    impl Coeffs {
        const fn from_matrix(c: ColorMatrix) -> Self {
            const fn round_shift(v: i32, shift: u32) -> i16 {
                let half = 1 << (shift - 1);
                let rounded = if v >= 0 {
                    (v + half) >> shift
                } else {
                    -(((-v) + half) >> shift)
                };
                rounded as i16
            }
            Self {
                y_offset: c.y_offset as i16,
                y_scale: round_shift(c.y_scale, 2),
                cr_r: round_shift(c.cr_r, 3),
                cb_g: round_shift(c.cb_g, 3),
                cr_g: round_shift(c.cr_g, 3),
                cb_b: round_shift(c.cb_b, 3),
            }
        }
    }

    /// Packs 16 signed i16 R/G/B lanes + alpha 255 into 64 RGBA bytes at `dst`.
    ///
    /// # Safety
    /// Caller must ensure AVX2 is supported and `dst` has at least 64 writable bytes.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn pack_store_16_rgba_avx2(
        r16: __m256i,
        g16: __m256i,
        b16: __m256i,
        a255: __m256i,
        interleave: __m256i,
        dst: *mut u8,
    ) {
        // SAFETY: caller guarantees AVX2 and 64 writable bytes at `dst`.
        unsafe {
            let rg_pack = _mm256_packus_epi16(r16, g16);
            let ba_pack = _mm256_packus_epi16(b16, a255);
            let rg = _mm256_shuffle_epi8(rg_pack, interleave);
            let ba = _mm256_shuffle_epi8(ba_pack, interleave);
            let lo_lanes = _mm256_unpacklo_epi16(rg, ba);
            let hi_lanes = _mm256_unpackhi_epi16(rg, ba);
            let out0 = _mm256_permute2x128_si256(lo_lanes, hi_lanes, 0x20);
            let out1 = _mm256_permute2x128_si256(lo_lanes, hi_lanes, 0x31);
            _mm256_storeu_si256(dst.cast::<__m256i>(), out0);
            _mm256_storeu_si256(dst.add(32).cast::<__m256i>(), out1);
        }
    }

    /// Packs 8 signed i16 R/G/B lanes + alpha 255 into 32 RGBA bytes at `dst`.
    ///
    /// # Safety
    /// Caller must ensure SSSE3 is supported and `dst` has at least 32 writable bytes.
    #[inline]
    #[target_feature(enable = "ssse3")]
    unsafe fn pack_store_8_rgba_ssse3(
        r16: __m128i,
        g16: __m128i,
        b16: __m128i,
        a255: __m128i,
        interleave: __m128i,
        dst: *mut u8,
    ) {
        // SAFETY: caller guarantees SSSE3 and 32 writable bytes at `dst`.
        unsafe {
            let rg_pack = _mm_packus_epi16(r16, g16);
            let ba_pack = _mm_packus_epi16(b16, a255);
            let rg = _mm_shuffle_epi8(rg_pack, interleave);
            let ba = _mm_shuffle_epi8(ba_pack, interleave);
            _mm_storeu_si128(dst.cast::<__m128i>(), _mm_unpacklo_epi16(rg, ba));
            _mm_storeu_si128(dst.add(16).cast::<__m128i>(), _mm_unpackhi_epi16(rg, ba));
        }
    }

    /// Converts a 2-row NV12 pair (16 px/row AVX2 + 8 px/row VEX tail), returning pixels converted.
    ///
    /// # Safety
    /// Caller must ensure AVX2 is supported on the current CPU.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn convert_pair_avx2(
        y0: &[u8],
        y1: &[u8],
        uv: &[u8],
        o0: &mut [u8],
        o1: &mut [u8],
        color: ColorMatrix,
    ) -> usize {
        let w = y0
            .len()
            .min(y1.len())
            .min(uv.len())
            .min(o0.len() / 4)
            .min(o1.len() / 4);
        let c = Coeffs::from_matrix(color);
        let y0_ptr = y0.as_ptr();
        let y1_ptr = y1.as_ptr();
        let uv_ptr = uv.as_ptr();
        let o0_ptr = o0.as_mut_ptr();
        let o1_ptr = o1.as_mut_ptr();
        let mut x = 0usize;

        // SAFETY: AVX2 is guaranteed by the caller, and each iteration checks `x + 16 <= w`
        // or `x + 8 <= w`, keeping every luma, chroma, and RGBA read/write strictly in bounds.
        unsafe {
            let u8_mask_128 = _mm_set1_epi16(0x00FF);
            let bias128_128 = _mm_set1_epi16(128);
            let round16_128 = _mm_set1_epi16(16);
            let k_cr_r_128 = _mm_set1_epi16(c.cr_r);
            let k_cb_g_128 = _mm_set1_epi16(c.cb_g);
            let k_cr_g_128 = _mm_set1_epi16(c.cr_g);
            let k_cb_b_128 = _mm_set1_epi16(c.cb_b);

            let y_off_256 = _mm256_set1_epi16(c.y_offset);
            let k_y_256 = _mm256_set1_epi16(c.y_scale);
            let a255_256 = _mm256_set1_epi16(255);
            let interleave_256 = _mm256_setr_epi8(
                0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15, 0, 8, 1, 9, 2, 10, 3, 11, 4,
                12, 5, 13, 6, 14, 7, 15,
            );

            while x + 16 <= w {
                let uv_v = _mm_loadu_si128(uv_ptr.add(x).cast::<__m128i>());
                let u_16 = _mm_and_si128(uv_v, u8_mask_128);
                let v_16 = _mm_srli_epi16(uv_v, 8);
                let du = _mm_slli_epi16(_mm_sub_epi16(u_16, bias128_128), 7);
                let dv = _mm_slli_epi16(_mm_sub_epi16(v_16, bias128_128), 7);

                let r_uv8 = _mm_add_epi16(_mm_mulhrs_epi16(dv, k_cr_r_128), round16_128);
                let g_uv8 = _mm_add_epi16(
                    _mm_add_epi16(
                        _mm_mulhrs_epi16(du, k_cb_g_128),
                        _mm_mulhrs_epi16(dv, k_cr_g_128),
                    ),
                    round16_128,
                );
                let b_uv8 = _mm_add_epi16(_mm_mulhrs_epi16(du, k_cb_b_128), round16_128);

                let r_uv16 = _mm256_set_m128i(
                    _mm_unpackhi_epi16(r_uv8, r_uv8),
                    _mm_unpacklo_epi16(r_uv8, r_uv8),
                );
                let g_uv16 = _mm256_set_m128i(
                    _mm_unpackhi_epi16(g_uv8, g_uv8),
                    _mm_unpacklo_epi16(g_uv8, g_uv8),
                );
                let b_uv16 = _mm256_set_m128i(
                    _mm_unpackhi_epi16(b_uv8, b_uv8),
                    _mm_unpacklo_epi16(b_uv8, b_uv8),
                );

                // Row 0 (16 pixels)
                let y0_16 = _mm256_cvtepu8_epi16(_mm_loadu_si128(y0_ptr.add(x).cast::<__m128i>()));
                let y0_q5 = _mm256_mulhrs_epi16(
                    _mm256_slli_epi16(_mm256_sub_epi16(y0_16, y_off_256), 6),
                    k_y_256,
                );
                let r0 = _mm256_srai_epi16(_mm256_add_epi16(y0_q5, r_uv16), 5);
                let g0 = _mm256_srai_epi16(_mm256_add_epi16(y0_q5, g_uv16), 5);
                let b0 = _mm256_srai_epi16(_mm256_add_epi16(y0_q5, b_uv16), 5);
                pack_store_16_rgba_avx2(r0, g0, b0, a255_256, interleave_256, o0_ptr.add(x * 4));

                // Row 1 (16 pixels)
                let y1_16 = _mm256_cvtepu8_epi16(_mm_loadu_si128(y1_ptr.add(x).cast::<__m128i>()));
                let y1_q5 = _mm256_mulhrs_epi16(
                    _mm256_slli_epi16(_mm256_sub_epi16(y1_16, y_off_256), 6),
                    k_y_256,
                );
                let r1 = _mm256_srai_epi16(_mm256_add_epi16(y1_q5, r_uv16), 5);
                let g1 = _mm256_srai_epi16(_mm256_add_epi16(y1_q5, g_uv16), 5);
                let b1 = _mm256_srai_epi16(_mm256_add_epi16(y1_q5, b_uv16), 5);
                pack_store_16_rgba_avx2(r1, g1, b1, a255_256, interleave_256, o1_ptr.add(x * 4));

                x += 16;
            }

            if x + 8 <= w {
                let zero = _mm_setzero_si128();
                let y_off_128 = _mm_set1_epi16(c.y_offset);
                let k_y_128 = _mm_set1_epi16(c.y_scale);
                let a255_128 = _mm_set1_epi16(255);
                let interleave_128 =
                    _mm_setr_epi8(0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15);

                let uv_v = _mm_loadl_epi64(uv_ptr.add(x).cast::<__m128i>());
                let u_16 = _mm_and_si128(uv_v, u8_mask_128);
                let v_16 = _mm_srli_epi16(uv_v, 8);
                let du = _mm_slli_epi16(_mm_sub_epi16(u_16, bias128_128), 7);
                let dv = _mm_slli_epi16(_mm_sub_epi16(v_16, bias128_128), 7);

                let r_uv4 = _mm_add_epi16(_mm_mulhrs_epi16(dv, k_cr_r_128), round16_128);
                let g_uv4 = _mm_add_epi16(
                    _mm_add_epi16(
                        _mm_mulhrs_epi16(du, k_cb_g_128),
                        _mm_mulhrs_epi16(dv, k_cr_g_128),
                    ),
                    round16_128,
                );
                let b_uv4 = _mm_add_epi16(_mm_mulhrs_epi16(du, k_cb_b_128), round16_128);

                let r_uv8 = _mm_unpacklo_epi16(r_uv4, r_uv4);
                let g_uv8 = _mm_unpacklo_epi16(g_uv4, g_uv4);
                let b_uv8 = _mm_unpacklo_epi16(b_uv4, b_uv4);

                for (y_ptr, out_ptr) in [(y0_ptr, o0_ptr), (y1_ptr, o1_ptr)] {
                    let y_16 =
                        _mm_unpacklo_epi8(_mm_loadl_epi64(y_ptr.add(x).cast::<__m128i>()), zero);
                    let y_q5 = _mm_mulhrs_epi16(
                        _mm_slli_epi16(_mm_sub_epi16(y_16, y_off_128), 6),
                        k_y_128,
                    );
                    let r = _mm_srai_epi16(_mm_add_epi16(y_q5, r_uv8), 5);
                    let g = _mm_srai_epi16(_mm_add_epi16(y_q5, g_uv8), 5);
                    let b = _mm_srai_epi16(_mm_add_epi16(y_q5, b_uv8), 5);
                    let rg = _mm_shuffle_epi8(_mm_packus_epi16(r, g), interleave_128);
                    let ba = _mm_shuffle_epi8(_mm_packus_epi16(b, a255_128), interleave_128);
                    _mm_storeu_si128(
                        out_ptr.add(x * 4).cast::<__m128i>(),
                        _mm_unpacklo_epi16(rg, ba),
                    );
                    _mm_storeu_si128(
                        out_ptr.add(x * 4 + 16).cast::<__m128i>(),
                        _mm_unpackhi_epi16(rg, ba),
                    );
                }
                x += 8;
            }
        }
        x
    }

    /// Converts a 2-row NV12 pair (8 px/row SSSE3), returning pixels converted.
    ///
    /// # Safety
    /// Caller must ensure SSSE3 is supported on the current CPU.
    #[target_feature(enable = "ssse3")]
    pub(super) unsafe fn convert_pair_ssse3(
        y0: &[u8],
        y1: &[u8],
        uv: &[u8],
        o0: &mut [u8],
        o1: &mut [u8],
        color: ColorMatrix,
    ) -> usize {
        let w = y0
            .len()
            .min(y1.len())
            .min(uv.len())
            .min(o0.len() / 4)
            .min(o1.len() / 4);
        let c = Coeffs::from_matrix(color);
        let y0_ptr = y0.as_ptr();
        let y1_ptr = y1.as_ptr();
        let uv_ptr = uv.as_ptr();
        let o0_ptr = o0.as_mut_ptr();
        let o1_ptr = o1.as_mut_ptr();
        let mut x = 0usize;

        // SAFETY: SSSE3 is guaranteed by the caller, and `x + 8 <= w` keeps all reads and writes in bounds.
        unsafe {
            let zero = _mm_setzero_si128();
            let u8_mask = _mm_set1_epi16(0x00FF);
            let bias128 = _mm_set1_epi16(128);
            let round16 = _mm_set1_epi16(16);
            let y_off = _mm_set1_epi16(c.y_offset);
            let k_y = _mm_set1_epi16(c.y_scale);
            let k_cr_r = _mm_set1_epi16(c.cr_r);
            let k_cb_g = _mm_set1_epi16(c.cb_g);
            let k_cr_g = _mm_set1_epi16(c.cr_g);
            let k_cb_b = _mm_set1_epi16(c.cb_b);
            let a255 = _mm_set1_epi16(255);
            let interleave = _mm_setr_epi8(0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15);

            while x + 8 <= w {
                let uv_v = _mm_loadl_epi64(uv_ptr.add(x).cast::<__m128i>());
                let u_16 = _mm_and_si128(uv_v, u8_mask);
                let v_16 = _mm_srli_epi16(uv_v, 8);
                let du = _mm_slli_epi16(_mm_sub_epi16(u_16, bias128), 7);
                let dv = _mm_slli_epi16(_mm_sub_epi16(v_16, bias128), 7);

                let r_uv4 = _mm_add_epi16(_mm_mulhrs_epi16(dv, k_cr_r), round16);
                let g_uv4 = _mm_add_epi16(
                    _mm_add_epi16(_mm_mulhrs_epi16(du, k_cb_g), _mm_mulhrs_epi16(dv, k_cr_g)),
                    round16,
                );
                let b_uv4 = _mm_add_epi16(_mm_mulhrs_epi16(du, k_cb_b), round16);

                let r_uv8 = _mm_unpacklo_epi16(r_uv4, r_uv4);
                let g_uv8 = _mm_unpacklo_epi16(g_uv4, g_uv4);
                let b_uv8 = _mm_unpacklo_epi16(b_uv4, b_uv4);

                for (y_ptr, out_ptr) in [(y0_ptr, o0_ptr), (y1_ptr, o1_ptr)] {
                    let y_16 =
                        _mm_unpacklo_epi8(_mm_loadl_epi64(y_ptr.add(x).cast::<__m128i>()), zero);
                    let y_q5 = _mm_mulhrs_epi16(_mm_slli_epi16(_mm_sub_epi16(y_16, y_off), 6), k_y);
                    let r = _mm_srai_epi16(_mm_add_epi16(y_q5, r_uv8), 5);
                    let g = _mm_srai_epi16(_mm_add_epi16(y_q5, g_uv8), 5);
                    let b = _mm_srai_epi16(_mm_add_epi16(y_q5, b_uv8), 5);
                    pack_store_8_rgba_ssse3(r, g, b, a255, interleave, out_ptr.add(x * 4));
                }
                x += 8;
            }
        }
        x
    }
}

// Converts top-down NV12 bytes into cropped RGBA, reusing a recycled buffer when available.
fn nv12_to_rgba(
    bytes: &[u8],
    stride: usize,
    layout: &Layout,
    recycle: Option<&Receiver<SharedPixelBuffer<Rgba8Pixel>>>,
) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let w = layout.width as usize;
    let h = layout.height as usize;
    let cx = layout.crop_x as usize;
    let cy = layout.crop_y as usize;
    let coded_h = layout.coded_height as usize;
    if w == 0 || h == 0 || cy.checked_add(h)? > coded_h {
        return None;
    }
    let y_row_end = cx.checked_add(w)?;
    let last_uv_col_end = (((y_row_end - 1) >> 1) + 1).checked_mul(2)?;
    if y_row_end > stride || last_uv_col_end > stride {
        return None;
    }
    let uv_offset = stride.checked_mul(coded_h)?;
    let last_uv_row = (cy + h - 1) >> 1;
    let uv_need = last_uv_row
        .checked_mul(stride)?
        .checked_add(last_uv_col_end)?;
    if uv_offset.checked_add(uv_need)? > bytes.len() {
        return None;
    }
    let (y_plane, uv_plane) = bytes.split_at(uv_offset);
    let color = layout.color;
    #[cfg(target_arch = "x86_64")]
    let simd_level = simd::detect();

    let mut out = recycle
        .map(|rx| take_recycled(rx, layout.width, layout.height))
        .unwrap_or_else(|| SharedPixelBuffer::new(layout.width, layout.height));
    let out_bytes = out.make_mut_bytes();
    let row_bytes = w * 4;
    let mut dy = 0;
    while dy < h {
        let sy = cy + dy;
        let uv_start = (sy >> 1) * stride;
        if cx.is_multiple_of(2) && sy.is_multiple_of(2) && dy + 1 < h {
            let y0_start = sy * stride;
            let y1_start = y0_start + stride;
            let uv_bytes = w.div_ceil(2) * 2;
            let y0 = &y_plane[y0_start + cx..y0_start + cx + w];
            let y1 = &y_plane[y1_start + cx..y1_start + cx + w];
            let uv = &uv_plane[uv_start + cx..uv_start + cx + uv_bytes];
            let (o0, o1) = out_bytes[dy * row_bytes..(dy + 2) * row_bytes].split_at_mut(row_bytes);
            #[cfg(target_arch = "x86_64")]
            let done = match simd_level {
                simd::Level::Avx2 => {
                    // SAFETY: `simd::detect()` verified AVX2 support.
                    unsafe { simd::convert_pair_avx2(y0, y1, uv, o0, o1, color) }
                }
                simd::Level::Ssse3 => {
                    // SAFETY: `simd::detect()` verified SSSE3 support.
                    unsafe { simd::convert_pair_ssse3(y0, y1, uv, o0, o1, color) }
                }
                simd::Level::Scalar => 0,
            };
            #[cfg(not(target_arch = "x86_64"))]
            let done = 0;
            if done < w {
                convert_pair_scalar(y0, y1, uv, o0, o1, done, color);
            }
            dy += 2;
        } else {
            let y_row = &y_plane[sy * stride..sy * stride + y_row_end];
            let uv_row = &uv_plane[uv_start..uv_start + last_uv_col_end];
            let dst = &mut out_bytes[dy * row_bytes..(dy + 1) * row_bytes];
            convert_row(y_row, uv_row, cx, dst, color);
            dy += 1;
        }
    }
    Some(out)
}

type CreateReader =
    unsafe extern "system" fn(PCWSTR, *mut c_void, *mut Option<IMFSourceReader>) -> HRESULT;

// Shared Media Foundation core plus source-reader entry point, loaded once.
struct Mf {
    core: &'static MfCore,
    create_reader: CreateReader,
}

impl Mf {
    fn load() -> std::result::Result<&'static Self, &'static str> {
        static FOUND: OnceLock<std::result::Result<Mf, &'static str>> = OnceLock::new();
        FOUND
            .get_or_init(|| {
                let core = MfCore::load()?;
                // SAFETY: `CreateReader` matches `MFCreateSourceReaderFromURL`'s documented ABI.
                let create_reader = unsafe {
                    media_foundation::function(
                        w!("mfreadwrite.dll"),
                        c"MFCreateSourceReaderFromURL",
                    )
                }?;
                Ok(Self {
                    core,
                    create_reader,
                })
            })
            .as_ref()
            .map_err(|&e| e)
    }

    unsafe fn reader(&self, path: &Path) -> Result<IMFSourceReader> {
        let path = HSTRING::from(path);
        let mut reader = None;
        // SAFETY: path is null-terminated and lives across the call with null optional attributes.
        unsafe { (self.create_reader)(PCWSTR(path.as_ptr()), std::ptr::null_mut(), &mut reader) }
            .ok()?;
        reader.ok_or_else(|| failed("no reader"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;

    fn clip(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join("lily-motion-video")
            .join("clips")
            .join(name)
    }

    fn pixel(frame: &Frame, x: u32, y: u32) -> [u8; 3] {
        let p = frame.pixels.as_slice()[(y * frame.pixels.width() + x) as usize];
        [p.r, p.g, p.b]
    }

    fn paint_nv12_quad(
        buf: &mut [u8],
        stride: usize,
        coded_height: usize,
        (x, y): (usize, usize),
        [luma, u, v]: [u8; 3],
    ) {
        let uv_offset = stride * coded_height;
        for dy in 0..2 {
            let row = (y + dy) * stride;
            buf[row + x] = luma;
            buf[row + x + 1] = luma;
        }
        let uv_row = uv_offset + (y / 2) * stride;
        buf[uv_row + x] = u;
        buf[uv_row + x + 1] = v;
    }

    fn near_rgb(px: Rgba8Pixel, want: [u8; 3]) {
        assert_eq!(px.a, 255);
        assert!(
            px.r.abs_diff(want[0]) <= 2
                && px.g.abs_diff(want[1]) <= 2
                && px.b.abs_diff(want[2]) <= 2,
            "got [{}, {}, {}], expected {want:?}",
            px.r,
            px.g,
            px.b
        );
    }

    #[test]
    fn nv12_converts_bt709_limited_and_crops_aperture() {
        let (coded_h, stride) = (6usize, 8usize);
        let mut bytes = vec![200u8; stride * coded_h * 3 / 2];
        paint_nv12_quad(&mut bytes, stride, coded_h, (2, 2), [16, 128, 128]);
        paint_nv12_quad(&mut bytes, stride, coded_h, (4, 2), [235, 128, 128]);
        paint_nv12_quad(&mut bytes, stride, coded_h, (2, 4), [63, 102, 240]);
        paint_nv12_quad(&mut bytes, stride, coded_h, (4, 4), [32, 240, 118]);

        let cropped = Layout {
            coded_height: coded_h as u32,
            stride,
            crop_x: 2,
            crop_y: 2,
            width: 4,
            height: 4,
            color: ColorMatrix::BT709_LIMITED,
        };
        let out = nv12_to_rgba(&bytes, stride, &cropped, None).unwrap();
        assert_eq!((out.width(), out.height()), (4, 4));
        let px = |x: u32, y: u32| out.as_slice()[(y * out.width() + x) as usize];
        near_rgb(px(0, 0), [0, 0, 0]);
        near_rgb(px(1, 1), [0, 0, 0]);
        near_rgb(px(2, 0), [255, 255, 255]);
        near_rgb(px(3, 1), [255, 255, 255]);
        near_rgb(px(0, 2), [255, 0, 0]);
        near_rgb(px(1, 3), [255, 0, 0]);
        near_rgb(px(2, 2), [0, 0, 255]);
        near_rgb(px(3, 3), [0, 0, 255]);

        // Odd aperture size on even origin exercises the trailing odd column and row.
        let odd_size = Layout {
            width: 3,
            height: 3,
            ..cropped
        };
        let out_odd = nv12_to_rgba(&bytes, stride, &odd_size, None).unwrap();
        assert_eq!((out_odd.width(), out_odd.height()), (3, 3));
        near_rgb(out_odd.as_slice()[0], [0, 0, 0]);
        near_rgb(out_odd.as_slice()[2], [255, 255, 255]);
        near_rgb(out_odd.as_slice()[6], [255, 0, 0]);
        near_rgb(out_odd.as_slice()[8], [0, 0, 255]);

        // Odd aperture origin exercises the general per-row fallback path.
        let odd_origin = Layout {
            crop_x: 3,
            crop_y: 3,
            width: 3,
            height: 3,
            ..cropped
        };
        let out_shift = nv12_to_rgba(&bytes, stride, &odd_origin, None).unwrap();
        near_rgb(out_shift.as_slice()[0], [0, 0, 0]);
        near_rgb(out_shift.as_slice()[1], [255, 255, 255]);
        near_rgb(out_shift.as_slice()[3], [255, 0, 0]);
        near_rgb(out_shift.as_slice()[4], [0, 0, 255]);

        // Bounds checks reject truncated buffers, bad strides, and zero or overflow crops.
        assert!(nv12_to_rgba(&bytes[..bytes.len() - 3], stride, &cropped, None).is_none());
        assert!(nv12_to_rgba(&bytes, 4, &cropped, None).is_none());
        assert!(
            nv12_to_rgba(
                &bytes,
                stride,
                &Layout {
                    width: 0,
                    ..cropped
                },
                None,
            )
            .is_none()
        );
        assert!(
            nv12_to_rgba(
                &bytes,
                stride,
                &Layout {
                    crop_y: 4,
                    height: 3,
                    ..cropped
                },
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn recycles_matching_pixel_buffers_in_place() {
        let mut buf = vec![0u8; 4 * 2 * 3 / 2];
        paint_nv12_quad(&mut buf, 4, 2, (0, 0), [235, 128, 128]);
        paint_nv12_quad(&mut buf, 4, 2, (2, 0), [16, 128, 128]);
        let layout = Layout {
            coded_height: 2,
            stride: 4,
            crop_x: 0,
            crop_y: 0,
            width: 4,
            height: 2,
            color: ColorMatrix::BT709_LIMITED,
        };
        let (tx, rx) = sync_channel(RECYCLE_SLOTS);
        let wrong_size = SharedPixelBuffer::new(2, 2);
        let reusable = SharedPixelBuffer::new(4, 2);
        let expected_ptr = reusable.as_slice().as_ptr();
        tx.send(wrong_size).unwrap();
        tx.send(reusable).unwrap();
        let out = nv12_to_rgba(&buf, 4, &layout, Some(&rx)).unwrap();
        assert_eq!(out.as_slice().as_ptr(), expected_ptr);
        near_rgb(out.as_slice()[0], [255, 255, 255]);
        near_rgb(out.as_slice()[2], [0, 0, 0]);
    }

    #[test]
    fn color_matrix_handles_bt601_and_full_range() {
        assert_eq!(ColorMatrix::from_mf(None, None), ColorMatrix::BT709_LIMITED);
        let full = ColorMatrix::from_mf(None, Some(MFNominalRange_0_255.0 as u32));
        assert_eq!(full, ColorMatrix::BT709_FULL);
        let bt601 = ColorMatrix::from_mf(Some(MFVideoTransferMatrix_BT601.0 as u32), None);
        assert_eq!(bt601, ColorMatrix::BT601_LIMITED);

        let mut buf = vec![0u8; 4 * 2 * 3 / 2];
        paint_nv12_quad(&mut buf, 4, 2, (0, 0), [0, 128, 128]);
        paint_nv12_quad(&mut buf, 4, 2, (2, 0), [255, 128, 128]);
        let layout = Layout {
            coded_height: 2,
            stride: 4,
            crop_x: 0,
            crop_y: 0,
            width: 4,
            height: 2,
            color: full,
        };
        let out = nv12_to_rgba(&buf, 4, &layout, None).unwrap();
        near_rgb(out.as_slice()[0], [0, 0, 0]);
        near_rgb(out.as_slice()[2], [255, 255, 255]);

        paint_nv12_quad(&mut buf, 4, 2, (0, 0), [81, 90, 240]);
        let out601 = nv12_to_rgba(
            &buf,
            4,
            &Layout {
                color: bt601,
                ..layout
            },
            None,
        )
        .unwrap();
        near_rgb(out601.as_slice()[0], [255, 0, 0]);
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn simd_kernels_match_scalar_within_one_across_all_matrices() {
        let matrices = [
            ColorMatrix::BT709_LIMITED,
            ColorMatrix::BT709_FULL,
            ColorMatrix::BT601_LIMITED,
            ColorMatrix::BT601_FULL,
            ColorMatrix::BT2020_LIMITED,
            ColorMatrix::BT2020_FULL,
        ];
        // Odd width exercising 16-px AVX2 loop, 8-px tail, and odd scalar remainder.
        let w = 51usize;
        let uv_len = w.div_ceil(2) * 2;
        let mut y0 = vec![0u8; w];
        let mut y1 = vec![0u8; w];
        let mut uv = vec![0u8; uv_len];
        for i in 0..w {
            y0[i] = match i {
                0 => 0,
                1 => 16,
                2 => 235,
                3 => 255,
                _ => ((i * 37 + 11) & 0xFF) as u8,
            };
            y1[i] = match i {
                0 => 255,
                1 => 235,
                2 => 16,
                3 => 0,
                _ => ((i * 53 + 29) & 0xFF) as u8,
            };
        }
        for i in 0..uv_len / 2 {
            uv[i * 2] = match i {
                0 => 0,
                1 => 128,
                2 => 255,
                3 => 90,
                _ => ((i * 41 + 17) & 0xFF) as u8,
            };
            uv[i * 2 + 1] = match i {
                0 => 255,
                1 => 128,
                2 => 0,
                3 => 240,
                _ => ((i * 67 + 101) & 0xFF) as u8,
            };
        }

        let assert_near_bytes = |got: &[u8], want: &[u8], tag: &str| {
            assert_eq!(got.len(), want.len());
            for (idx, (&a, &b)) in got.iter().zip(want).enumerate() {
                if idx % 4 == 3 {
                    assert_eq!(a, 255, "{tag} alpha at byte {idx}");
                } else {
                    assert!(a.abs_diff(b) <= 1, "{tag} byte {idx}: got {a}, scalar {b}");
                }
            }
        };

        for color in matrices {
            let mut ref0 = vec![0u8; w * 4];
            let mut ref1 = vec![0u8; w * 4];
            convert_pair_scalar(&y0, &y1, &uv, &mut ref0, &mut ref1, 0, color);

            if std::arch::is_x86_feature_detected!("avx2") {
                let mut o0 = vec![0u8; w * 4];
                let mut o1 = vec![0u8; w * 4];
                // SAFETY: AVX2 verified immediately above.
                let done =
                    unsafe { simd::convert_pair_avx2(&y0, &y1, &uv, &mut o0, &mut o1, color) };
                assert_eq!(done, 48);
                convert_pair_scalar(&y0, &y1, &uv, &mut o0, &mut o1, done, color);
                assert_near_bytes(&o0, &ref0, "avx2 row0");
                assert_near_bytes(&o1, &ref1, "avx2 row1");
            }

            if std::arch::is_x86_feature_detected!("ssse3") {
                let mut o0 = vec![0u8; w * 4];
                let mut o1 = vec![0u8; w * 4];
                // SAFETY: SSSE3 verified immediately above.
                let done =
                    unsafe { simd::convert_pair_ssse3(&y0, &y1, &uv, &mut o0, &mut o1, color) };
                assert_eq!(done, 48);
                convert_pair_scalar(&y0, &y1, &uv, &mut o0, &mut o1, done, color);
                assert_near_bytes(&o0, &ref0, "ssse3 row0");
                assert_near_bytes(&o1, &ref1, "ssse3 row1");
            }
        }
    }

    /// Checks the size, the bands ffmpeg drew (red, white, the picture,
    /// black, green) at both edges and down the middle, and that `at` grows
    /// by a frame at a time, three times round the clip.
    fn plays(name: &str, size: (u32, u32)) {
        let stream = play(clip(name));
        let (width, height) = size;
        let bands = [
            (0, [255, 0, 0]),
            (height / 8 + 4, [255, 255, 255]),
            (height * 13 / 16 + 4, [0, 0, 0]),
            (height - 1, [0, 255, 0]),
        ];
        let mut last: Option<Duration> = None;
        for _ in 0..450 {
            let frame = stream.frames.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                (frame.pixels.width(), frame.pixels.height()),
                size,
                "{name}"
            );
            for x in [0, width / 2, width - 1] {
                for (y, colour) in bands {
                    let found = pixel(&frame, x, y);
                    let near = found.iter().zip(colour).all(|(&a, b)| a.abs_diff(b) <= 10);
                    assert!(near, "{name}: {found:?} at {x},{y}");
                }
            }
            if let Some(last) = last {
                let step = frame.at.checked_sub(last).unwrap();
                let off = step.abs_diff(Duration::from_millis(33));
                assert!(off < Duration::from_millis(2), "{step:?}");
            }
            last = Some(frame.at);
            stream.recycle(frame.pixels);
        }
        let off = last.unwrap().abs_diff(Duration::from_secs(15));
        assert!(off < Duration::from_millis(50));
    }

    #[test]
    #[ignore = "needs the clips ffmpeg made"]
    fn plays_and_loops_plain_and_fragmented() {
        for name in ["plain_1080x1080.mp4", "frag_1080x1080.mp4"] {
            plays(name, (1080, 1080));
        }
        for name in [
            "plain_720x1280.mp4",
            "frag_720x1280.mp4",
            "odd dír #1 %20/clip #2.mp4",
        ] {
            plays(name, (720, 1280));
        }
    }

    #[test]
    #[ignore = "needs the clips ffmpeg made"]
    fn a_bad_file_just_disconnects() {
        for name in ["missing.mp4", "corrupt.mp4"] {
            let stream = play(clip(name));
            let ended = stream.frames.recv_timeout(Duration::from_secs(5));
            assert!(
                matches!(ended, Err(RecvTimeoutError::Disconnected)),
                "{name}"
            );
        }
    }

    /// Plays real Apple and Spotify clips should another check have saved
    /// them, printing their size.
    #[test]
    #[ignore = "needs clips saved from Apple Music or Spotify"]
    fn plays_real_clips() {
        let folder = std::env::temp_dir().join("lily-motion-sample");
        for name in ["apple.mp4", "canvas.mp4"] {
            let path = folder.join(name);
            if !path.exists() {
                println!("{name}: not saved");
                continue;
            }
            let stream = play(path);
            let mut count = 0;
            let mut last = Duration::ZERO;
            while let Ok(frame) = stream.frames.recv_timeout(Duration::from_secs(5)) {
                assert!(count == 0 || frame.at > last, "{name}");
                if count == 0 {
                    println!("{name}: {}x{}", frame.pixels.width(), frame.pixels.height());
                }
                last = frame.at;
                count += 1;
                stream.recycle(frame.pixels);
                if last > Duration::from_secs(40) {
                    break;
                }
            }
            println!("{name}: {count} frames over {last:?}");
            assert!(last > Duration::from_secs(40), "{name} stopped");
        }
    }
}
