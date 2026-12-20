//! Copying text and images out of Lily: the clipboard belongs to the desktop,
//! and each desktop spells it its own way.

/// Puts `text` on the clipboard, replacing what was there.
#[cfg(windows)]
pub fn set_text(text: &str) -> Result<(), String> {
    clipboard_win::set_clipboard_string(text).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
pub fn set_text(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .map_err(|e| e.to_string())?
        .set_text(text.to_owned())
        .map_err(|e| e.to_string())
}

/// Puts a picture on the clipboard. Windows also offers the bitmap, so older
/// programs that don't read PNG still paste it; `rgba` is the picture itself
/// and `png` the same picture encoded.
#[cfg(windows)]
pub fn set_picture(rgba: &[u8], width: usize, height: usize, png: &[u8]) -> Result<(), String> {
    let bitmap = dib(rgba, width, height);
    let _open = clipboard_win::Clipboard::new_attempts(10).map_err(|e| e.to_string())?;
    clipboard_win::raw::set(clipboard_win::formats::CF_DIB, &bitmap).map_err(|e| e.to_string())?;
    if let Some(format) = clipboard_win::raw::register_format("PNG") {
        clipboard_win::raw::set_without_clear(format.get(), png).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_picture(rgba: &[u8], width: usize, height: usize, _png: &[u8]) -> Result<(), String> {
    arboard::Clipboard::new()
        .map_err(|e| e.to_string())?
        .set_image(arboard::ImageData {
            width,
            height,
            bytes: std::borrow::Cow::Borrowed(rgba),
        })
        .map_err(|e| e.to_string())
}

/// A 32-bit device-independent bitmap: its header, then the rows from the
/// bottom up in blue, green, red and alpha, which is the plainest picture
/// every Windows program pastes from.
#[cfg(windows)]
fn dib(rgba: &[u8], width: usize, height: usize) -> Vec<u8> {
    const HEADER: u32 = 40;
    let (width32, height32) = (width as u32, height as u32);
    let mut dib = Vec::with_capacity(HEADER as usize + rgba.len());
    for field in [HEADER, width32, height32] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    // One plane of 32 bits.
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    // Uncompressed, its size, no resolution, and no palette.
    for field in [0, width32 * height32 * 4, 0, 0, 0, 0] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    let body_offset = dib.len();
    dib.resize(body_offset + rgba.len(), 0);
    let row_bytes = width * 4;
    if row_bytes > 0 {
        for (src_row, dst_row) in rgba
            .chunks_exact(row_bytes)
            .rev()
            .zip(dib[body_offset..].chunks_exact_mut(row_bytes))
        {
            for (pixel, out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                out[0] = pixel[2];
                out[1] = pixel[1];
                out[2] = pixel[0];
                out[3] = pixel[3];
            }
        }
    }
    dib
}
