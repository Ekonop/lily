//! Decodes artwork at the size it is drawn, and picks the colours drawn
//! behind it and in it.

use std::{io::Cursor, sync::OnceLock};

use image::GenericImageView;
use slint::{Color, Rgba8Pixel, SharedPixelBuffer};

use super::{BANNER, HEADER, PLAYER};

pub(super) type Pixels = SharedPixelBuffer<Rgba8Pixel>;
type RgbaView<'a> = image::ImageBuffer<image::Rgba<u8>, &'a [u8]>;
/// The artwork, and its accent and backdrop where `edge` needs them.
pub(super) type Decoded = (Pixels, Option<Color>, Option<Pixels>);

#[derive(Clone, Copy)]
enum Source<'a> {
    Dynamic(&'a image::DynamicImage),
    Rgba(&'a RgbaView<'a>),
}

/// Past 16M pixels a crafted image would ask for huge amounts of RAM.
const MAX_IMAGE_PIXELS: u64 = 16_000_000;
/// Rejects needle-thin aspect-ratio bombs while keeping wide banners and 20:1 art.
const MAX_IMAGE_ASPECT: u64 = 32;

fn dimensions_ok((w, h): (u32, u32)) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let (w64, h64) = (u64::from(w), u64::from(h));
    if w64.saturating_mul(h64) > MAX_IMAGE_PIXELS {
        return None;
    }
    if w64.max(h64) > w64.min(h64).saturating_mul(MAX_IMAGE_ASPECT) {
        return None;
    }
    Some((w, h))
}

/// Checks whether raw image bytes begin with a WebP RIFF header.
pub(super) fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

// Rejects truncated JPEG, WebP and PNG streams before they reach the disk cache.
fn is_complete_image(bytes: &[u8]) -> bool {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        if bytes.len() < 4 {
            return false;
        }
        return bytes[bytes.len() - 2..] == [0xFF, 0xD9]
            || bytes[2..]
                .windows(2)
                .rposition(|w| w == [0xFF, 0xD9])
                .is_some();
    }
    if bytes.len() >= 4 && &bytes[..4] == b"RIFF" {
        if bytes.len() < 12 {
            return false;
        }
        if &bytes[8..12] == b"WEBP" {
            let riff_size = u64::from(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]));
            return riff_size >= 4 && (bytes.len() as u64) >= riff_size + 8;
        }
        return true;
    }
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        if bytes.len() < 20 {
            return false;
        }
        return &bytes[bytes.len() - 12..bytes.len() - 4] == b"\0\0\0\0IEND"
            || bytes[8..]
                .windows(8)
                .rposition(|w| w == b"\0\0\0\0IEND")
                .is_some_and(|pos| pos + 8 + 12 <= bytes.len());
    }
    true
}

/// Transcodes WebP artwork bytes into JPEG for Windows WIC consumers (SMTC and Toasts),
/// which fail on WebP when the optional Store WebP extension is absent.
pub(super) fn webp_to_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let rgb = decode_image(bytes)?.into_rgb8();
    let mut out = Vec::with_capacity(bytes.len().saturating_mul(2).max(4096));
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    image::DynamicImage::ImageRgb8(rgb)
        .write_with_encoder(encoder)
        .map_err(|e| log::debug!("could not re-encode WebP artwork as JPEG: {e}"))
        .ok()?;
    Some(out)
}

/// Checks image completeness and header dimensions without decoding pixels to block bombs.
pub(crate) fn valid_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !is_complete_image(bytes) {
        return None;
    }
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
        .and_then(dimensions_ok)
}

/// Decodes image bytes after verifying 16M-pixel and aspect-ratio bounds.
fn decode_image(bytes: &[u8]) -> Option<image::DynamicImage> {
    use image::ImageDecoder;
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| log::debug!("undecodable artwork: {e}"))
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_IMAGE_PIXELS * 8 + (4 << 20));
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|e| log::debug!("undecodable artwork: {e}"))
        .ok()?;
    dimensions_ok(decoder.dimensions())?;
    image::DynamicImage::from_decoder(decoder)
        .map_err(|e| log::debug!("undecodable artwork: {e}"))
        .ok()
}

fn scale_dims(w: u32, h: u32, pixels: u32, edge: u32) -> Option<(u32, u32)> {
    let max_ratio = if edge == BANNER { 8 } else { 4 };
    let short_scale = pixels as f32 / w.min(h).max(1) as f32;
    let long_scale = pixels.saturating_mul(max_ratio).max(1) as f32 / w.max(h).max(1) as f32;
    let scale = short_scale.min(long_scale);
    (scale < 1.0).then(|| {
        (
            ((w as f32 * scale).round() as u32).max(1),
            ((h as f32 * scale).round() as u32).max(1),
        )
    })
}

fn fit_dimensions(w: u32, h: u32, nw: u32, nh: u32) -> (u32, u32) {
    let ratio = (f64::from(nw) / f64::from(w)).min(f64::from(nh) / f64::from(h));
    (
        ((f64::from(w) * ratio).round() as u32).max(1),
        ((f64::from(h) * ratio).round() as u32).max(1),
    )
}

/// Fast 2x integer box filter on tightly packed RGB8 bytes; LLVM auto-vectorizes the slice loop.
fn box_halve_rgb(src: &[u8], w: u32, h: u32) -> image::RgbImage {
    let nw = (w / 2).max(1);
    let nh = (h / 2).max(1);
    let stride = w as usize * 3;
    let row_bytes = nw as usize * 6;
    let out_stride = nw as usize * 3;
    let mut dst = vec![0u8; out_stride * nh as usize];
    for y in 0..nh as usize {
        let r0 = &src[y * 2 * stride..y * 2 * stride + row_bytes];
        let r1 = &src[(y * 2 + 1) * stride..(y * 2 + 1) * stride + row_bytes];
        let out = &mut dst[y * out_stride..(y + 1) * out_stride];
        let (r0_pairs, _) = r0.as_chunks::<6>();
        let (r1_pairs, _) = r1.as_chunks::<6>();
        let (out_px, _) = out.as_chunks_mut::<3>();
        for ((p0, p1), dst_px) in r0_pairs.iter().zip(r1_pairs).zip(out_px) {
            for c in 0..3 {
                let sum = u16::from(p0[c])
                    + u16::from(p0[c + 3])
                    + u16::from(p1[c])
                    + u16::from(p1[c + 3])
                    + 2;
                dst_px[c] = (sum >> 2) as u8;
            }
        }
    }
    image::RgbImage::from_raw(nw, nh, dst).expect("exact RGB buffer size")
}

/// Fast 2x integer box filter on tightly packed RGBA8 bytes.
fn box_halve_rgba(src: &[u8], w: u32, h: u32) -> image::RgbaImage {
    let nw = (w / 2).max(1);
    let nh = (h / 2).max(1);
    let stride = w as usize * 4;
    let row_bytes = nw as usize * 8;
    let out_stride = nw as usize * 4;
    let mut dst = vec![0u8; out_stride * nh as usize];
    for y in 0..nh as usize {
        let r0 = &src[y * 2 * stride..y * 2 * stride + row_bytes];
        let r1 = &src[(y * 2 + 1) * stride..(y * 2 + 1) * stride + row_bytes];
        let out = &mut dst[y * out_stride..(y + 1) * out_stride];
        let (r0_pairs, _) = r0.as_chunks::<8>();
        let (r1_pairs, _) = r1.as_chunks::<8>();
        let (out_px, _) = out.as_chunks_mut::<4>();
        for ((p0, p1), dst_px) in r0_pairs.iter().zip(r1_pairs).zip(out_px) {
            for c in 0..4 {
                let sum = u16::from(p0[c])
                    + u16::from(p0[c + 4])
                    + u16::from(p1[c])
                    + u16::from(p1[c + 4])
                    + 2;
                dst_px[c] = (sum >> 2) as u8;
            }
        }
    }
    image::RgbaImage::from_raw(nw, nh, dst).expect("exact RGBA buffer size")
}

/// 2x box filter directly from an RGB8 sub-rectangle `(cx, cy, cw, ch)` into an `RgbImage`.
fn box_halve_crop_rgb(
    src: &[u8],
    src_w: u32,
    cx: u32,
    cy: u32,
    cw: u32,
    ch: u32,
) -> image::RgbImage {
    let nw = (cw / 2).max(1);
    let nh = (ch / 2).max(1);
    let stride = src_w as usize * 3;
    let x_off = cx as usize * 3;
    let row_bytes = nw as usize * 6;
    let out_stride = nw as usize * 3;
    let mut dst = vec![0u8; out_stride * nh as usize];
    for y in 0..nh as usize {
        let sy = cy as usize + y * 2;
        let r0 = &src[sy * stride + x_off..sy * stride + x_off + row_bytes];
        let r1 = &src[(sy + 1) * stride + x_off..(sy + 1) * stride + x_off + row_bytes];
        let out = &mut dst[y * out_stride..(y + 1) * out_stride];
        let (r0_pairs, _) = r0.as_chunks::<6>();
        let (r1_pairs, _) = r1.as_chunks::<6>();
        let (out_px, _) = out.as_chunks_mut::<3>();
        for ((p0, p1), dst_px) in r0_pairs.iter().zip(r1_pairs).zip(out_px) {
            for c in 0..3 {
                let sum = u16::from(p0[c])
                    + u16::from(p0[c + 3])
                    + u16::from(p1[c])
                    + u16::from(p1[c + 3])
                    + 2;
                dst_px[c] = (sum >> 2) as u8;
            }
        }
    }
    image::RgbImage::from_raw(nw, nh, dst).expect("exact RGB buffer size")
}

/// 2x box filter directly from an RGBA8 sub-rectangle `(cx, cy, cw, ch)` into an `RgbImage`.
fn box_halve_crop_rgba_to_rgb(
    src: &[u8],
    src_w: u32,
    cx: u32,
    cy: u32,
    cw: u32,
    ch: u32,
) -> image::RgbImage {
    let nw = (cw / 2).max(1);
    let nh = (ch / 2).max(1);
    let stride = src_w as usize * 4;
    let x_off = cx as usize * 4;
    let row_bytes = nw as usize * 8;
    let out_stride = nw as usize * 3;
    let mut dst = vec![0u8; out_stride * nh as usize];
    for y in 0..nh as usize {
        let sy = cy as usize + y * 2;
        let r0 = &src[sy * stride + x_off..sy * stride + x_off + row_bytes];
        let r1 = &src[(sy + 1) * stride + x_off..(sy + 1) * stride + x_off + row_bytes];
        let out = &mut dst[y * out_stride..(y + 1) * out_stride];
        let (r0_pairs, _) = r0.as_chunks::<8>();
        let (r1_pairs, _) = r1.as_chunks::<8>();
        let (out_px, _) = out.as_chunks_mut::<3>();
        for ((p0, p1), dst_px) in r0_pairs.iter().zip(r1_pairs).zip(out_px) {
            for c in 0..3 {
                let sum = u16::from(p0[c])
                    + u16::from(p0[c + 4])
                    + u16::from(p1[c])
                    + u16::from(p1[c + 4])
                    + 2;
                dst_px[c] = (sum >> 2) as u8;
            }
        }
    }
    image::RgbImage::from_raw(nw, nh, dst).expect("exact RGB buffer size")
}

fn resize_rgb(
    mut img: image::RgbImage,
    rw: u32,
    rh: u32,
    filter: image::imageops::FilterType,
) -> image::RgbImage {
    while img.width() >= rw.saturating_mul(2) && img.height() >= rh.saturating_mul(2) {
        img = box_halve_rgb(img.as_raw(), img.width(), img.height());
    }
    if img.width() == rw && img.height() == rh {
        img
    } else {
        image::imageops::resize(&img, rw, rh, filter)
    }
}

/// Box-halves while still at least twice the target, then resizes sharply with CatmullRom.
fn resize_rgba_raw(src: &[u8], w: u32, h: u32, rw: u32, rh: u32) -> image::RgbaImage {
    let filter = image::imageops::FilterType::CatmullRom;
    if w >= rw.saturating_mul(2) && h >= rh.saturating_mul(2) {
        let mut img = box_halve_rgba(src, w, h);
        while img.width() >= rw.saturating_mul(2) && img.height() >= rh.saturating_mul(2) {
            img = box_halve_rgba(img.as_raw(), img.width(), img.height());
        }
        if img.width() == rw && img.height() == rh {
            img
        } else {
            image::imageops::resize(&img, rw, rh, filter)
        }
    } else {
        let view = RgbaView::from_raw(w, h, src).expect("exact RGBA buffer size");
        image::imageops::resize(&view, rw, rh, filter)
    }
}

/// Scales `image` so its short side hits `pixels`, capping the long side at 8x for banners or 4x otherwise.
fn scale_image(image: image::DynamicImage, pixels: u32, edge: u32) -> image::DynamicImage {
    let (w, h) = image.dimensions();
    let Some((nw, nh)) = scale_dims(w, h, pixels, edge) else {
        return image;
    };
    let (rw, rh) = fit_dimensions(w, h, nw, nh);
    let filter = image::imageops::FilterType::CatmullRom;
    match image {
        image::DynamicImage::ImageRgb8(rgb) => {
            image::DynamicImage::ImageRgb8(resize_rgb(rgb, rw, rh, filter))
        }
        image::DynamicImage::ImageRgba8(rgba) => {
            let (w, h) = rgba.dimensions();
            image::DynamicImage::ImageRgba8(resize_rgba_raw(rgba.as_raw(), w, h, rw, rh))
        }
        other if !other.color().has_alpha() => {
            image::DynamicImage::ImageRgb8(resize_rgb(other.into_rgb8(), rw, rh, filter))
        }
        other => {
            let rgba = other.into_rgba8();
            let (w, h) = rgba.dimensions();
            image::DynamicImage::ImageRgba8(resize_rgba_raw(rgba.as_raw(), w, h, rw, rh))
        }
    }
}

/// Computes any accent and backdrop `edge` asks for.
fn look_for_image(source: Source<'_>, edge: u32) -> (Option<Color>, Option<Pixels>) {
    // Only artwork with something drawn behind it needs a colour picked.
    let small = matches!(edge, PLAYER | HEADER | BANNER).then(|| sample(source));
    let accent = small.as_ref().map(accent_of);
    let backdrop = match edge {
        PLAYER => small.as_ref().map(backdrop_of),
        HEADER => Some(blurred(source)),
        _ => None,
    };
    (accent, backdrop)
}

fn rgb_slice_to_pixels(raw: &[u8], w: u32, h: u32) -> Pixels {
    let mut buffer = Pixels::new(w, h);
    let (chunks, _) = raw.as_chunks::<3>();
    for (dst, &[r, g, b]) in buffer.make_mut_slice().iter_mut().zip(chunks) {
        *dst = Rgba8Pixel::new(r, g, b, 255);
    }
    buffer
}

fn rgb_to_pixels(rgb: &image::RgbImage) -> Pixels {
    rgb_slice_to_pixels(rgb.as_raw(), rgb.width(), rgb.height())
}

/// Converts a decoded image straight into premultiplied Slint RGBA pixels off the UI thread.
fn to_pixels_premultiplied(image: image::DynamicImage) -> Pixels {
    match image {
        image::DynamicImage::ImageRgb8(rgb) => rgb_to_pixels(&rgb),
        other => {
            let rgba = other.into_rgba8();
            let (w, h) = rgba.dimensions();
            let mut buffer = Pixels::new(w, h);
            let (chunks, _) = rgba.as_raw().as_chunks::<4>();
            for (dst, &[r, g, b, a]) in buffer.make_mut_slice().iter_mut().zip(chunks) {
                *dst = if a == 255 {
                    Rgba8Pixel::new(r, g, b, 255)
                } else if a == 0 {
                    Rgba8Pixel::new(0, 0, 0, 0)
                } else {
                    let pm = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
                    Rgba8Pixel::new(pm(r), pm(g), pm(b), a)
                };
            }
            buffer
        }
    }
}

fn finish(image: image::DynamicImage, edge: u32) -> Decoded {
    let (accent, backdrop) = look_for_image(Source::Dynamic(&image), edge);
    (to_pixels_premultiplied(image), accent, backdrop)
}

/// Decodes artwork at `pixels`, drawn at `edge` logical pixels.
pub(crate) fn decode(bytes: &[u8], pixels: u32, edge: u32) -> Option<Decoded> {
    let image = scale_image(decode_image(bytes)?, pixels, edge);
    Some(finish(image, edge))
}

/// Downscales an already-decoded (premultiplied) larger tier to `target` without cloning first.
pub(super) fn downscale(pixels: &Pixels, target: u32, edge: u32) -> Option<Decoded> {
    let view = rgba_view(pixels)?;
    let (w, h) = view.dimensions();
    if let Some((nw, nh)) = scale_dims(w, h, target, edge) {
        let (rw, rh) = fit_dimensions(w, h, nw, nh);
        let resized = resize_rgba_raw(pixels.as_bytes(), w, h, rw, rh);
        let resized_view = RgbaView::from_raw(rw, rh, resized.as_raw())?;
        let (accent, backdrop) = look_for_image(Source::Rgba(&resized_view), edge);
        let out = Pixels::clone_from_slice(resized.as_raw(), rw, rh);
        Some((out, accent, backdrop))
    } else {
        let (accent, backdrop) = look_for_image(Source::Rgba(&view), edge);
        Some((pixels.clone(), accent, backdrop))
    }
}

/// Derives accent and backdrop for `edge` from an already-decoded RGBA buffer.
pub(super) fn look_for_edge(pixels: &Pixels, edge: u32) -> Option<(Option<Color>, Option<Pixels>)> {
    let view = rgba_view(pixels)?;
    Some(look_for_image(Source::Rgba(&view), edge))
}

const SAMPLE: usize = 16;
type SampleGrid = [[u8; 3]; SAMPLE * SAMPLE];
const MESH: usize = 4;
/// Enough pixels that the GPU's bilinear stretch shows no creases.
const BACKDROP: usize = 24;

/// The 16x16 grid of `source`'s colours, each cell the exact mean of every pixel it covers.
fn sample(source: Source<'_>) -> SampleGrid {
    match source {
        Source::Rgba(view) => {
            area_means(view.dimensions(), packed::<4>(view.as_raw(), view.width()))
        }
        Source::Dynamic(image::DynamicImage::ImageRgb8(rgb)) => {
            area_means(rgb.dimensions(), packed::<3>(rgb.as_raw(), rgb.width()))
        }
        Source::Dynamic(image::DynamicImage::ImageRgba8(rgba)) => {
            area_means(rgba.dimensions(), packed::<4>(rgba.as_raw(), rgba.width()))
        }
        Source::Dynamic(other) => area_means(other.dimensions(), |y, xs| {
            xs.fold([0; 3], |sum, x| {
                let [r, g, b, _] = other.get_pixel(x as u32, y as u32).0;
                add_colour(sum, [r, g, b])
            })
        }),
    }
}

fn add_colour(sum: [u32; 3], [r, g, b]: [u8; 3]) -> [u32; 3] {
    [
        sum[0] + u32::from(r),
        sum[1] + u32::from(g),
        sum[2] + u32::from(b),
    ]
}

/// Sums a run of row `y` in tightly packed 8-bit rows; one slice a run keeps the loop check-free.
fn packed<const BPP: usize>(
    raw: &[u8],
    w: u32,
) -> impl Fn(usize, std::ops::Range<usize>) -> [u32; 3] + '_ {
    let stride = w as usize * BPP;
    move |y, xs| {
        raw[y * stride + xs.start * BPP..y * stride + xs.end * BPP]
            .as_chunks::<BPP>()
            .0
            .iter()
            .fold([0; 3], |sum, p| add_colour(sum, [p[0], p[1], p[2]]))
    }
}

/// Exact means over a `(w, h)` image, so the grid stays the same at any size of the same artwork.
fn area_means(
    (w, h): (u32, u32),
    run_sum: impl Fn(usize, std::ops::Range<usize>) -> [u32; 3],
) -> SampleGrid {
    // Cells split the image exactly; under 16 pixels a side, they share pixels so none is empty.
    let spans = |len: u32| -> [std::ops::Range<usize>; SAMPLE] {
        std::array::from_fn(|i| {
            let start = i * len as usize / SAMPLE;
            start..((i + 1) * len as usize / SAMPLE).max(start + 1)
        })
    };
    let (columns, rows) = (spans(w), spans(h));
    let mut grid = [[0u8; 3]; SAMPLE * SAMPLE];
    for (cy, ys) in rows.iter().enumerate() {
        // Images stop at 16M pixels, so a cell's sum stays far below `u32::MAX`.
        let mut sums = [[0u32; 3]; SAMPLE];
        for y in ys.clone() {
            for (sum, xs) in sums.iter_mut().zip(&columns) {
                for (s, c) in sum.iter_mut().zip(run_sum(y, xs.clone())) {
                    *s += c;
                }
            }
        }
        let cells = grid[cy * SAMPLE..(cy + 1) * SAMPLE]
            .iter_mut()
            .zip(sums)
            .zip(&columns);
        for ((out, sum), xs) in cells {
            let n = (ys.len() * xs.len()) as u32;
            *out = sum.map(|s| ((s + n / 2) / n) as u8);
        }
    }
    grid
}

/// Source crop rectangle matching `(nwidth, nheight)` aspect ratio, centred in `(w, h)`.
fn crop_rect(w: u32, h: u32, nwidth: u32, nheight: u32) -> (u32, u32, u32, u32) {
    let src_by_dst_h = u64::from(w) * u64::from(nheight);
    let dst_w_by_src_h = u64::from(nwidth) * u64::from(h);
    if src_by_dst_h > dst_w_by_src_h {
        let cw = ((u64::from(h) * u64::from(nwidth) + u64::from(nheight) / 2) / u64::from(nheight))
            .clamp(1, u64::from(w)) as u32;
        ((w - cw) / 2, 0, cw, h)
    } else if src_by_dst_h < dst_w_by_src_h {
        let ch = ((u64::from(w) * u64::from(nheight) + u64::from(nwidth) / 2) / u64::from(nwidth))
            .clamp(1, u64::from(h)) as u32;
        (0, (h - ch) / 2, w, ch)
    } else {
        (0, 0, w, h)
    }
}

/// Crops to the target aspect ratio before resizing so off-strip pixels are never resampled.
fn resize_to_fill_rgb(source: Source<'_>, nwidth: u32, nheight: u32) -> image::RgbImage {
    let (w, h) = match source {
        Source::Dynamic(image) => image.dimensions(),
        Source::Rgba(view) => view.dimensions(),
    };
    let (cx, cy, cw, ch) = crop_rect(w, h, nwidth, nheight);
    let can_halve = cw >= nwidth.saturating_mul(2) && ch >= nheight.saturating_mul(2);
    match source {
        Source::Dynamic(image::DynamicImage::ImageRgb8(rgb)) => {
            if can_halve {
                let half = box_halve_crop_rgb(rgb.as_raw(), w, cx, cy, cw, ch);
                resize_rgb(half, nwidth, nheight, image::imageops::FilterType::Triangle)
            } else {
                let cropped = image::imageops::crop_imm(rgb, cx, cy, cw, ch);
                if cw == nwidth && ch == nheight {
                    cropped.to_image()
                } else {
                    image::imageops::resize(
                        &*cropped,
                        nwidth,
                        nheight,
                        image::imageops::FilterType::Triangle,
                    )
                }
            }
        }
        Source::Dynamic(image::DynamicImage::ImageRgba8(rgba)) => {
            if can_halve {
                let half = box_halve_crop_rgba_to_rgb(rgba.as_raw(), w, cx, cy, cw, ch);
                resize_rgb(half, nwidth, nheight, image::imageops::FilterType::Triangle)
            } else {
                let cropped = image::imageops::crop_imm(rgba, cx, cy, cw, ch);
                let resized = if cw == nwidth && ch == nheight {
                    cropped.to_image()
                } else {
                    image::imageops::resize(
                        &*cropped,
                        nwidth,
                        nheight,
                        image::imageops::FilterType::Triangle,
                    )
                };
                image::DynamicImage::ImageRgba8(resized).into_rgb8()
            }
        }
        Source::Rgba(view) => {
            if can_halve {
                let half = box_halve_crop_rgba_to_rgb(view.as_raw(), w, cx, cy, cw, ch);
                resize_rgb(half, nwidth, nheight, image::imageops::FilterType::Triangle)
            } else if cw == nwidth && ch == nheight {
                let raw = view.as_raw();
                let mut out = Vec::with_capacity((cw * ch * 3) as usize);
                for y in cy..cy + ch {
                    let row = &raw[((y * w + cx) * 4) as usize..((y * w + cx + cw) * 4) as usize];
                    for px in row.as_chunks::<4>().0 {
                        out.extend_from_slice(&px[..3]);
                    }
                }
                image::RgbImage::from_raw(cw, ch, out).expect("cropped rgb buffer size")
            } else {
                let cropped = image::imageops::crop_imm(view, cx, cy, cw, ch);
                let resized = image::imageops::resize(
                    &*cropped,
                    nwidth,
                    nheight,
                    image::imageops::FilterType::Triangle,
                );
                image::DynamicImage::ImageRgba8(resized).into_rgb8()
            }
        }
        Source::Dynamic(other) => {
            let cropped = image::imageops::crop_imm(other, cx, cy, cw, ch);
            if can_halve {
                let rgb = image::DynamicImage::ImageRgba8(cropped.to_image()).into_rgb8();
                resize_rgb(rgb, nwidth, nheight, image::imageops::FilterType::Triangle)
            } else {
                let resized = image::imageops::resize(
                    &*cropped,
                    nwidth,
                    nheight,
                    image::imageops::FilterType::Triangle,
                );
                image::DynamicImage::ImageRgba8(resized).into_rgb8()
            }
        }
    }
}

/// Fast 3-pass O(1)-per-pixel sliding-window box blur on tightly packed RGB bytes.
fn box_blur_rgb(buf: &mut [u8], w: usize, h: usize, radii: [usize; 3]) {
    if w == 0 || h == 0 {
        return;
    }
    let row_len = w * 3;
    let mut tmp = vec![0u8; row_len * h];
    let mut sums = vec![0u32; row_len];
    for r in radii {
        if r == 0 {
            continue;
        }
        let d = (2 * r + 1) as u32;
        let recip = (1u32 << 16) / d;

        // Horizontal pass: buf -> tmp.
        for y in 0..h {
            let src = &buf[y * row_len..(y + 1) * row_len];
            let dst = &mut tmp[y * row_len..(y + 1) * row_len];
            let mut acc = [
                u32::from(src[0]) * (r as u32 + 1),
                u32::from(src[1]) * (r as u32 + 1),
                u32::from(src[2]) * (r as u32 + 1),
            ];
            for k in 1..=r {
                let ix = k.min(w - 1) * 3;
                acc[0] += u32::from(src[ix]);
                acc[1] += u32::from(src[ix + 1]);
                acc[2] += u32::from(src[ix + 2]);
            }
            dst[0] = ((acc[0] * recip + 32_768) >> 16) as u8;
            dst[1] = ((acc[1] * recip + 32_768) >> 16) as u8;
            dst[2] = ((acc[2] * recip + 32_768) >> 16) as u8;
            for x in 1..w {
                let add = (x + r).min(w - 1) * 3;
                let rem = (x - 1).saturating_sub(r) * 3;
                acc[0] = acc[0] + u32::from(src[add]) - u32::from(src[rem]);
                acc[1] = acc[1] + u32::from(src[add + 1]) - u32::from(src[rem + 1]);
                acc[2] = acc[2] + u32::from(src[add + 2]) - u32::from(src[rem + 2]);
                let ox = x * 3;
                dst[ox] = ((acc[0] * recip + 32_768) >> 16) as u8;
                dst[ox + 1] = ((acc[1] * recip + 32_768) >> 16) as u8;
                dst[ox + 2] = ((acc[2] * recip + 32_768) >> 16) as u8;
            }
        }

        // Vertical pass: tmp -> buf (row-major for L1 locality & auto-vectorization).
        let first = &tmp[..row_len];
        for (s, &v) in sums.iter_mut().zip(first) {
            *s = u32::from(v) * (r as u32 + 1);
        }
        for k in 1..=r {
            let ky = k.min(h - 1);
            let row = &tmp[ky * row_len..(ky + 1) * row_len];
            for (s, &v) in sums.iter_mut().zip(row) {
                *s += u32::from(v);
            }
        }
        for y in 0..h {
            let dst = &mut buf[y * row_len..(y + 1) * row_len];
            for (out, &s) in dst.iter_mut().zip(&sums) {
                *out = ((s * recip + 32_768) >> 16) as u8;
            }
            if y + 1 < h {
                let add_y = (y + 1 + r).min(h - 1);
                let rem_y = y.saturating_sub(r);
                let add_row = &tmp[add_y * row_len..(add_y + 1) * row_len];
                let rem_row = &tmp[rem_y * row_len..(rem_y + 1) * row_len];
                for ((s, &a), &m) in sums.iter_mut().zip(add_row).zip(rem_row) {
                    *s = *s + u32::from(a) - u32::from(m);
                }
            }
        }
    }
}

/// The artwork's strongest colour, darkened enough for white text, as
/// Spotify tints its page headers.
fn accent_of(small: &SampleGrid) -> Color {
    // Pixels are pooled by hue, so artwork of several colours gives its
    // strongest one rather than their average, which tends to grey.
    const HUES: usize = 12;
    let mut pools = [[0.0f32; 5]; HUES];
    for p in small {
        let [pr, pg, pb] = p.map(|c| c as f32 / 255.0);
        let (h, s, l) = rgb_to_hsl(pr, pg, pb);
        // Saturated mid-tones count; greys, black and white hardly do.
        let chroma = s * (1.0 - (2.0 * l - 1.0).abs());
        // Cubed, so a vivid area outweighs a larger dull one: a sky over
        // beige buildings is blue, not beige.
        let weight = chroma.powi(3);
        // Offset half a pool, so red, which sits at 0° and 360°, and the
        // other primaries fall in the middle of one rather than across two.
        let pool = &mut pools[((h / 360.0 * HUES as f32) + 0.5) as usize % HUES];
        for (sum, c) in pool
            .iter_mut()
            .zip([pr * weight, pg * weight, pb * weight, weight, chroma])
        {
            *sum += c;
        }
    }
    let [r, g, b, total, colour] = pools
        .into_iter()
        .max_by(|a, b| a[3].total_cmp(&b[3]))
        .unwrap_or_default();
    let (r, g, b) = if total > 0.0 {
        (r / total, g / total, b / total)
    } else {
        (0.0, 0.0, 0.0)
    };
    let (h, s, _) = rgb_to_hsl(r, g, b);
    // Muted artwork of one hue, as a bluish photo, stays clear of greyish
    // artwork's floor, so `vivid` tells them apart; chroma, unlike
    // saturation, stays low for near-black with a cast.
    let chroma = r.max(g).max(b) - r.min(g).min(b);
    let s = if chroma >= 0.05 && colour >= COLOURFUL_WEIGHT {
        s.clamp(MIN_ACCENT_SATURATION + 0.1, 0.7)
    } else {
        MIN_ACCENT_SATURATION
    };
    // Bright hues such as yellow darken further, keeping white text at 4.5:1.
    readable(from_hsl(h, s, 0.32), true)
}

/// Cached cubic B-spline axis weights for `backdrop_of` (non-negative, sum to 1).
fn backdrop_axis() -> &'static [[f32; MESH]; BACKDROP] {
    static AXIS: OnceLock<[[f32; MESH]; BACKDROP]> = OnceLock::new();
    AXIS.get_or_init(|| {
        std::array::from_fn(|v| {
            let u = v as f32 / (BACKDROP - 1) as f32 * (MESH - 1) as f32;
            let mut weights = [0.0; MESH];
            for k in -1..=MESH as i32 {
                let x = (u - k as f32).abs();
                let weight = if x < 1.0 {
                    (4.0 - 6.0 * x * x + 3.0 * x * x * x) / 6.0
                } else {
                    (2.0 - x).max(0.0).powi(3) / 6.0
                };
                weights[k.clamp(0, MESH as i32 - 1) as usize] += weight;
            }
            weights
        })
    })
}

/// The artwork's colours where they sit in it, as a blurred copy would show
/// them without the cost of blurring: a grid of them, each readable behind
/// white text and each row darker, blended smoothly via separable B-spline passes.
fn backdrop_of(small: &SampleGrid) -> Pixels {
    let block = SAMPLE / MESH;
    let mesh: [[f32; 3]; MESH * MESH] = std::array::from_fn(|cell| {
        let (row, column) = (cell / MESH, cell % MESH);
        let mut sum = [0.0f32; 3];
        for y in row * block..(row + 1) * block {
            for x in column * block..(column + 1) * block {
                let pixel = small[y * SAMPLE + x];
                for (total, c) in sum.iter_mut().zip(pixel) {
                    *total += f32::from(c) / 255.0;
                }
            }
        }
        let [r, g, b] = sum.map(|c| c / (block * block) as f32);
        let (h, _, l) = rgb_to_hsl(r, g, b);
        // Chroma, as saturation runs high for near-black with a cast.
        let chroma = r.max(g).max(b) - r.min(g).min(b);
        let (r, g, b) = channels(readable(
            from_hsl(h, (chroma * 1.5).min(0.8), 0.25 + l * 0.1),
            true,
        ));
        let dim = 1.0 + row as f32 / (2 * (MESH - 1)) as f32;
        [r, g, b].map(|c| c / dim)
    });
    let axis = backdrop_axis();
    // Pass 1 (horizontal): blend 4 mesh columns into 24 columns per mesh row.
    let mut horiz = [[[0.0f32; 3]; BACKDROP]; MESH];
    for (mr, row_out) in horiz.iter_mut().enumerate() {
        let mrow = &mesh[mr * MESH..(mr + 1) * MESH];
        for (x, out) in row_out.iter_mut().enumerate() {
            let w = axis[x];
            *out = [
                w[0] * mrow[0][0] + w[1] * mrow[1][0] + w[2] * mrow[2][0] + w[3] * mrow[3][0],
                w[0] * mrow[0][1] + w[1] * mrow[1][1] + w[2] * mrow[2][1] + w[3] * mrow[3][1],
                w[0] * mrow[0][2] + w[1] * mrow[1][2] + w[2] * mrow[2][2] + w[3] * mrow[3][2],
            ];
        }
    }
    // Pass 2 (vertical): blend the 4 horizontally-filtered rows into 24x24 pixels.
    let mut pixels = Pixels::new(BACKDROP as u32, BACKDROP as u32);
    let slice = pixels.make_mut_slice();
    let byte = |c: f32| (c * 255.0).round() as u8;
    for y in 0..BACKDROP {
        let w = axis[y];
        let row_dst = &mut slice[y * BACKDROP..(y + 1) * BACKDROP];
        for (x, pixel) in row_dst.iter_mut().enumerate() {
            let r = w[0] * horiz[0][x][0]
                + w[1] * horiz[1][x][0]
                + w[2] * horiz[2][x][0]
                + w[3] * horiz[3][x][0];
            let g = w[0] * horiz[0][x][1]
                + w[1] * horiz[1][x][1]
                + w[2] * horiz[2][x][1]
                + w[3] * horiz[3][x][1];
            let b = w[0] * horiz[0][x][2]
                + w[1] * horiz[1][x][2]
                + w[2] * horiz[2][x][2]
                + w[3] * horiz[3][x][2];
            *pixel = Rgba8Pixel::new(byte(r), byte(g), byte(b), 255);
        }
    }
    pixels
}

/// Shrinks and blurs header artwork while small so the GPU stretch smooths it out.
fn blurred(source: Source<'_>) -> Pixels {
    let mut raw = resize_to_fill_rgb(source, BLURRED.0, BLURRED.1).into_raw();
    box_blur_rgb(&mut raw, BLURRED.0 as usize, BLURRED.1 as usize, BLUR_RADII);
    rgb_slice_to_pixels(&raw, BLURRED.0, BLURRED.1)
}

/// Square 64×64 frosted artwork and its mean WCAG luminance for adaptive scrims.
#[cfg(test)]
pub fn frost_of(bytes: &[u8]) -> Option<(Pixels, f32)> {
    let image = decode_image(bytes)?;
    Some(frost(Source::Dynamic(&image)))
}

/// Square 64×64 frosted artwork and its mean WCAG luminance from decoded RGBA pixels.
pub fn frost_from_rgba(pixels: &Pixels) -> Option<(Pixels, f32)> {
    let view = rgba_view(pixels)?;
    Some(frost(Source::Rgba(&view)))
}

/// Accent, glow backdrop, frosted cover and its luminance from decoded RGBA pixels.
pub fn look_from_rgba(pixels: &Pixels) -> Option<(Color, Pixels, Pixels, f32)> {
    let view = rgba_view(pixels)?;
    let small = sample(Source::Rgba(&view));
    let (frosted, lum) = frost(Source::Rgba(&view));
    Some((accent_of(&small), backdrop_of(&small), frosted, lum))
}

/// Picks just the accent colour from decoded RGBA pixels without blurring or building a backdrop.
pub fn accent_from_rgba(pixels: &Pixels) -> Option<Color> {
    let view = rgba_view(pixels)?;
    Some(accent_of(&sample(Source::Rgba(&view))))
}

/// Dark scrim alpha over frosted artwork so white text stays legible.
pub fn frost_scrim(luminance: f32) -> f32 {
    (1.0 - 0.25 / luminance.max(0.01)).clamp(0.3, 0.65)
}

fn rgba_view(pixels: &Pixels) -> Option<RgbaView<'_>> {
    let (w, h) = dimensions_ok((pixels.width(), pixels.height()))?;
    RgbaView::from_raw(w, h, pixels.as_bytes())
}

fn frost(source: Source<'_>) -> (Pixels, f32) {
    let mut raw = resize_to_fill_rgb(source, FROST, FROST).into_raw();
    box_blur_rgb(&mut raw, FROST as usize, FROST as usize, FROST_RADII);
    let mut pixels = Pixels::new(FROST, FROST);
    let mut sum = [0.0f32; 3];
    let (chunks, _) = raw.as_chunks::<3>();
    // Lift saturation a touch since blurring washes neighbouring colours out,
    // scaling chroma directly around lightness `l` (exact with HSL, hue-free).
    for (dst, &[rb, gb, bb]) in pixels.make_mut_slice().iter_mut().zip(chunks) {
        let r = f32::from(rb) / 255.0;
        let g = f32::from(gb) / 255.0;
        let b = f32::from(bb) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let (r, g, b) = if d < 1e-6 {
            (r, g, b)
        } else {
            let l = f32::midpoint(max, min);
            let c_max = 1.0 - (2.0 * l - 1.0).abs();
            let k = FROST_SATURATION.min(c_max / d);
            (
                (l + (r - l) * k).clamp(0.0, 1.0),
                (l + (g - l) * k).clamp(0.0, 1.0),
                (l + (b - l) * k).clamp(0.0, 1.0),
            )
        };
        sum[0] += r;
        sum[1] += g;
        sum[2] += b;
        let byte = |c: f32| (c * 255.0).round() as u8;
        *dst = Rgba8Pixel::new(byte(r), byte(g), byte(b), 255);
    }
    let count = (FROST * FROST) as f32;
    let lum = luminance(sum[0] / count, sum[1] / count, sum[2] / count);
    (pixels, lum)
}

/// A half-res wide strip, about a page header's shape; GPU bilinear stretches it smoothly.
const BLURRED: (u32, u32) = (96, 32);
/// σ≈2.94 at 96×32: σ 6 at 192×64 (~40 logical px across a page) less what the coarser
/// resample and stretch already add.
const BLUR_RADII: [usize; 3] = [3, 3, 1];
const FROST: u32 = 64;
/// 3-pass box blur radii approximating σ≈3.2 at 64×64.
const FROST_RADII: [usize; 3] = [3, 3, 2];
const FROST_SATURATION: f32 = 1.15;

/// The least saturation `accent_of` gives, which greyish artwork gets.
const MIN_ACCENT_SATURATION: f32 = 0.25;
/// How much colour, summed over `accent_of`'s 256 pixels, makes a hue
/// worth following: a few strong pixels, or a faint wash over a tenth.
const COLOURFUL_WEIGHT: f32 = 2.0;

/// A saturated take on an `accent`, for controls drawn in it rather than
/// backgrounds behind white text, or `None` for greyish artwork, whose hue
/// means nothing.
pub fn vivid(accent: Color) -> Option<Color> {
    let (r, g, b) = channels(accent);
    let (h, s, _) = rgb_to_hsl(r, g, b);
    // A little above the floor, as the colour went through 8-bit channels.
    (s > MIN_ACCENT_SATURATION + 0.05).then(|| from_hsl(h, s.max(0.5), 0.5))
}

/// `colour` made just light or dark enough to read: as text on the light
/// look's white, or, in the dark looks, as text on black and behind white
/// icons. WCAG asks 4.5:1 of text and 3:1 of icons.
pub fn readable(colour: Color, light: bool) -> Color {
    let (lowest, highest) = if light { (0.0, 0.18) } else { (0.175, 0.3) };
    let (r, g, b) = channels(colour);
    let lum = luminance(r, g, b);
    if (lowest..=highest).contains(&lum) {
        return colour;
    }
    // A little inside, so rounding to 8-bit channels can't step out.
    let target = if lum > highest {
        highest - 0.01
    } else {
        lowest + 0.01
    };
    // Luminance rises with lightness, so halve the range towards the target.
    let (h, s, _) = rgb_to_hsl(r, g, b);
    let (mut low, mut high) = (0.0f32, 1.0f32);
    for _ in 0..10 {
        let mid = f32::midpoint(low, high);
        let (r, g, b) = hsl_to_rgb(h, s, mid);
        let l = luminance(r, g, b);
        if (l - target).abs() < 0.002 {
            return from_hsl(h, s, mid);
        }
        if l < target {
            low = mid;
        } else {
            high = mid;
        }
    }
    from_hsl(h, s, f32::midpoint(low, high))
}

fn srgb_lut() -> &'static [f32; 256] {
    static SRGB_LUT: OnceLock<[f32; 256]> = OnceLock::new();
    SRGB_LUT.get_or_init(|| {
        std::array::from_fn(|i| {
            let c = i as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        })
    })
}

#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    let lut = srgb_lut();
    let scaled = c.clamp(0.0, 1.0) * 255.0;
    let idx = scaled as usize;
    if idx >= 255 {
        return lut[255];
    }
    let frac = scaled - idx as f32;
    lut[idx] + (lut[idx + 1] - lut[idx]) * frac
}

/// WCAG's relative luminance, evaluated via the 256-entry sRGB->linear LUT.
fn luminance(r: f32, g: f32, b: f32) -> f32 {
    0.2126 * srgb_to_linear(r) + 0.7152 * srgb_to_linear(g) + 0.0722 * srgb_to_linear(b)
}

fn channels(colour: Color) -> (f32, f32, f32) {
    let [r, g, b] = [colour.red(), colour.green(), colour.blue()].map(|c| f32::from(c) / 255.0);
    (r, g, b)
}

fn from_hsl(h: f32, s: f32, l: f32) -> Color {
    let (r, g, b) = hsl_to_rgb(h, s, l);
    let byte = |c: f32| (c * 255.0).round() as u8;
    Color::from_rgb_u8(byte(r), byte(g), byte(b))
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = f32::midpoint(max, min);
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_hsl() {
        for (r, g, b) in [
            (1.0, 0.0, 0.0),
            (0.2, 0.6, 0.4),
            (0.5, 0.5, 0.5),
            (0.1, 0.2, 0.9),
        ] {
            let (h, s, l) = rgb_to_hsl(r, g, b);
            let (r2, g2, b2) = hsl_to_rgb(h, s, l);
            assert!((r - r2).abs() < 1e-4 && (g - g2).abs() < 1e-4 && (b - b2).abs() < 1e-4);
        }
    }

    #[test]
    fn accent_keeps_the_hue_and_darkens() {
        let red = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([230, 20, 20]),
        ));
        let accent = accent_of(&sample(Source::Dynamic(&red)));
        assert!(accent.red() > accent.green() && accent.red() > accent.blue());
        assert!(accent.red() < 180, "dark enough for white text");

        let bright = vivid(accent).expect("red artwork has a hue");
        assert!(bright.red() > accent.red(), "brighter");
        assert!(
            bright.red() > bright.green() && bright.red() > bright.blue(),
            "same hue"
        );

        let grey = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([128, 128, 128]),
        ));
        assert_eq!(
            vivid(accent_of(&sample(Source::Dynamic(&grey)))),
            None,
            "no hue to follow"
        );
    }

    #[test]
    fn follows_muted_and_mixed_artwork() {
        let muted = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([90, 100, 130]),
        ));
        let blue =
            vivid(accent_of(&sample(Source::Dynamic(&muted)))).expect("a bluish photo has a hue");
        assert!(blue.blue() > blue.red() && blue.blue() > blue.green());

        // Red and cyan halves, which average to grey.
        let halves = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(8, 8, |x, _| {
            if x < 4 {
                image::Rgb([230, 20, 20])
            } else {
                image::Rgb([20, 230, 230])
            }
        }));
        let (r, g, b) = channels(
            vivid(accent_of(&sample(Source::Dynamic(&halves)))).expect("one of the two colours"),
        );
        let (h, _, _) = rgb_to_hsl(r, g, b);
        assert!(
            !(15.0..165.0).contains(&h) && !(195.0..345.0).contains(&h),
            "red or cyan"
        );

        // A quarter of sky over beige buildings, the dull area the larger.
        let sky = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(8, 8, |_, y| {
            if y < 2 {
                image::Rgb([90, 150, 220])
            } else {
                image::Rgb([200, 170, 130])
            }
        }));
        let blue = vivid(accent_of(&sample(Source::Dynamic(&sky)))).expect("the sky's colour");
        assert!(blue.blue() > blue.red(), "the sky, not the beige");

        let near_black = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([40, 36, 32]),
        ));
        assert_eq!(
            vivid(accent_of(&sample(Source::Dynamic(&near_black)))),
            None,
            "a cast isn't a colour"
        );

        let yellow = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([240, 220, 20]),
        ));
        let (r, g, b) = channels(accent_of(&sample(Source::Dynamic(&yellow))));
        assert!(luminance(r, g, b) <= 0.18, "white text still reads on it");
    }

    #[test]
    fn samples_the_same_grid_at_any_size() {
        // Noise, where picking a few pixels per cell would land on different ones at each size.
        let small = image::RgbImage::from_fn(48, 32, |x, y| {
            let n = (x * 7_919 + y * 104_729).wrapping_mul(2_654_435_761);
            image::Rgb([n as u8, (n >> 8) as u8, (n >> 16) as u8])
        });
        let big = image::RgbaImage::from_fn(96, 64, |x, y| {
            let [r, g, b] = small.get_pixel(x / 2, y / 2).0;
            image::Rgba([r, g, b, 255])
        });
        let view = RgbaView::from_raw(96, 64, big.as_raw()).unwrap();
        let at_big = sample(Source::Rgba(&view));
        let at_small = sample(Source::Dynamic(&image::DynamicImage::ImageRgb8(small)));
        for (a, b) in at_small.iter().zip(&at_big) {
            assert!(
                a.iter().zip(b).all(|(&a, &b)| a.abs_diff(b) <= 1),
                "{a:?} vs {b:?}"
            );
        }
    }

    #[test]
    fn makes_accents_readable_in_each_look() {
        let lum = |c: Color| {
            let (r, g, b) = channels(c);
            luminance(r, g, b)
        };
        let green = Color::from_rgb_u8(0x1d, 0xb9, 0x54);
        assert!(lum(readable(green, true)) <= 0.18, "darkened on white");
        let red = Color::from_rgb_u8(0xff, 0x00, 0x33);
        assert_eq!(readable(red, false), red, "already fine on black");
        let blue = Color::from_rgb_u8(0, 0, 0xff);
        assert!(lum(readable(blue, false)) >= 0.175, "lightened on black");
        let yellow = Color::from_rgb_u8(0xee, 0xee, 0x22);
        let fixed = readable(yellow, false);
        assert!(lum(fixed) <= 0.3, "dark enough behind white icons");
        assert!(fixed.red() > fixed.blue(), "keeps its hue");
    }

    #[test]
    fn blurs_header_artwork_into_a_strip() {
        // Red above and below a blue middle third.
        let square = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(240, 240, |_, y| {
            image::Rgb(if (80..160).contains(&y) {
                [0, 0, 255]
            } else {
                [255, 0, 0]
            })
        }));
        let pixels = blurred(Source::Dynamic(&square));
        assert_eq!((pixels.width(), pixels.height()), BLURRED);
        let middle = pixels.as_slice()[(BLURRED.1 / 2 * BLURRED.0) as usize];
        assert!(
            middle.b > middle.r,
            "the blue middle third stays in the middle"
        );
        let red = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            240,
            240,
            image::Rgb([200, 0, 0]),
        ));
        let corner = blurred(Source::Dynamic(&red)).as_slice()[0];
        assert!(
            corner.r >= 195 && corner.a == 255,
            "edges don't darken: {corner:?}"
        );
    }

    #[test]
    fn backdrop_keeps_colours_where_they_sit() {
        let halves = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(8, 8, |x, _| {
            image::Rgb(if x < 4 { [240, 220, 20] } else { [20, 60, 220] })
        }));
        let pixels = backdrop_of(&sample(Source::Dynamic(&halves)));
        let at = |x: usize, y: usize| {
            let p = pixels.as_slice()[y * BACKDROP + x];
            (
                f32::from(p.r) / 255.0,
                f32::from(p.g) / 255.0,
                f32::from(p.b) / 255.0,
            )
        };
        let (r, _, b) = at(0, 0);
        assert!(r > b, "yellow at the left");
        let (r, _, b) = at(BACKDROP - 1, 0);
        assert!(b > r, "blue at the right");
        for p in pixels.as_slice() {
            let [r, g, b] = [p.r, p.g, p.b].map(|c| f32::from(c) / 255.0);
            assert!(luminance(r, g, b) <= 0.18, "white text reads on it");
        }
        let lum = |(r, g, b)| luminance(r, g, b);
        assert!(
            lum(at(0, BACKDROP - 1)) < lum(at(0, 0)),
            "darker at the bottom"
        );
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![137, 80, 78, 71, 13, 10, 26, 10];
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(b"IHDR");
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 2, 0, 0, 0]);
        bytes.extend([0u8; 4]);
        bytes
    }

    fn encode_png(image: &image::DynamicImage) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn bomb_guard_rejects_huge_and_extreme_images_and_bounds_tall_art() {
        assert!(decode(&png_header(10_000, 10_000), 100, PLAYER).is_none());
        assert!(decode(&png_header(5_000, 5_000), 100, PLAYER).is_none());
        assert!(decode(&png_header(1, 500), 100, PLAYER).is_none());
        assert!(decode(&png_header(0, 100), 100, PLAYER).is_none());
        assert!(frost_of(&png_header(10_000, 10_000)).is_none());

        // 100×2000 (20:1) is valid artwork whose longer side caps at 4× target pixels.
        let tall = encode_png(&image::DynamicImage::ImageRgb8(
            image::RgbImage::from_pixel(100, 2_000, image::Rgb([20, 80, 200])),
        ));
        let (buf, ..) = decode(&tall, 50, PLAYER).expect("valid 20:1 art decodes");
        assert_eq!((buf.width(), buf.height()), (10, 200));

        // Wide 2560×400 artist banners keep full 340px height under the 8× banner cap.
        let banner = encode_png(&image::DynamicImage::ImageRgb8(
            image::RgbImage::from_pixel(2_560, 400, image::Rgb([30, 60, 120])),
        ));
        let (buf, ..) = decode(&banner, BANNER, BANNER).expect("wide artist banner decodes");
        assert_eq!((buf.width(), buf.height()), (2_176, 340));
    }

    #[test]
    fn frost_of_produces_a_blurred_square_with_luminance() {
        let square = encode_png(&image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(
            128,
            128,
            |x, _| image::Rgb(if x < 64 { [220, 40, 40] } else { [40, 40, 220] }),
        )));
        let (frosted, lum) = frost_of(&square).unwrap();
        assert_eq!((frosted.width(), frosted.height()), (FROST, FROST));
        let left = frosted.as_slice()[(FROST / 2 * FROST + 4) as usize];
        let right = frosted.as_slice()[(FROST / 2 * FROST + FROST - 5) as usize];
        assert!(left.r > left.b && right.b > right.r && left.a == 255);
        assert!(lum > 0.05 && lum < 0.5, "mid-tone mean luminance: {lum}");

        let white = encode_png(&image::DynamicImage::ImageRgb8(
            image::RgbImage::from_pixel(64, 64, image::Rgb([255, 255, 255])),
        ));
        let black = encode_png(&image::DynamicImage::ImageRgb8(
            image::RgbImage::from_pixel(64, 64, image::Rgb([0, 0, 0])),
        ));
        let (_, white_lum) = frost_of(&white).unwrap();
        let (_, black_lum) = frost_of(&black).unwrap();
        assert!(white_lum > 0.99 && black_lum < 0.01);

        let mut buf = Pixels::new(16, 16);
        buf.make_mut_slice()
            .fill(Rgba8Pixel::new(255, 255, 255, 255));
        let (rgba_frosted, rgba_lum) = frost_from_rgba(&buf).unwrap();
        assert_eq!(
            (rgba_frosted.width(), rgba_frosted.height()),
            (FROST, FROST)
        );
        assert!(rgba_lum > 0.99);
        assert!((frost_scrim(0.05) - 0.30).abs() < 1e-4);
        assert!((frost_scrim(1.0) - 0.65).abs() < 1e-4);
        assert!(frost_scrim(0.45) > 0.30 && frost_scrim(0.45) < 0.65);

        let mut red_buf = Pixels::new(32, 32);
        red_buf
            .make_mut_slice()
            .fill(Rgba8Pixel::new(230, 20, 20, 255));
        let accent = accent_from_rgba(&red_buf).unwrap();
        let (look_accent, _, _, _) = look_from_rgba(&red_buf).unwrap();
        assert_eq!(accent, look_accent);
        assert!(accent_from_rgba(&Pixels::new(0, 0)).is_none());
    }

    #[test]
    fn webp_to_jpeg_transcodes_valid_webp_for_windows_consumers() {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([220, 60, 40]),
        ));
        let mut webp = Cursor::new(Vec::new());
        img.write_to(&mut webp, image::ImageFormat::WebP).unwrap();
        let webp = webp.into_inner();
        assert!(is_webp(&webp));
        assert!(!is_webp(&encode_png(&img)));

        let jpeg = webp_to_jpeg(&webp).expect("transcodes WebP to JPEG");
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]), "valid JPEG SOI");
        assert!(!is_webp(&jpeg));
        assert_eq!(valid_image_dimensions(&jpeg), Some((16, 16)));
        assert!(webp_to_jpeg(b"RIFF\x00\x00\x00\x00WEBPbad").is_none());
    }

    #[test]
    fn valid_image_dimensions_rejects_truncated_jpeg_webp_and_png() {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([80, 140, 220]),
        ));

        let mut jpeg = Cursor::new(Vec::new());
        img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg = jpeg.into_inner();
        assert_eq!(valid_image_dimensions(&jpeg), Some((16, 16)));
        assert_eq!(valid_image_dimensions(&jpeg[..jpeg.len() - 2]), None);
        // Trailing metadata after EOI still passes.
        let mut jpeg_trailing = jpeg.clone();
        jpeg_trailing.extend_from_slice(b"exif");
        assert_eq!(valid_image_dimensions(&jpeg_trailing), Some((16, 16)));

        let mut webp = Cursor::new(Vec::new());
        img.write_to(&mut webp, image::ImageFormat::WebP).unwrap();
        let webp = webp.into_inner();
        assert_eq!(valid_image_dimensions(&webp), Some((16, 16)));
        assert_eq!(valid_image_dimensions(&webp[..webp.len() - 1]), None);
        assert_eq!(valid_image_dimensions(&webp[..10]), None);

        let png = encode_png(&img);
        assert_eq!(valid_image_dimensions(&png), Some((16, 16)));
        assert_eq!(valid_image_dimensions(&png[..png.len() - 4]), None);
        assert_eq!(valid_image_dimensions(&png[..png.len() - 12]), None);
    }
}
