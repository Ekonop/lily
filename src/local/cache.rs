//! Offline artwork and lyrics cache for YouTube songs matched to local files,
//! falling back to embedded file covers when YouTube artwork is absent or offline.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use super::tags::{self, MAX_COVER_BYTES};
use crate::{api::Lyrics, images, settings};

/// Saved lyrics run to a few KB; anything past this isn't ours.
const LYRICS_MAX: u64 = 4 << 20;
/// Room for a few hundred YouTube covers.
const BUDGET: u64 = 32 << 20;
const PARTIAL_AGE: Duration = Duration::from_secs(60 * 60);

/// Offline cover and lyrics store under `%APPDATA%\Lily\local-cache\`.
#[derive(Debug, Clone)]
pub struct LocalCache {
    dir: PathBuf,
}

impl Default for LocalCache {
    fn default() -> Self {
        Self::new(settings::data_dir().join("local-cache"))
    }
}

impl LocalCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn cover_path(&self, video_id: &str) -> Option<PathBuf> {
        crate::api::is_video_id(video_id).then(|| self.dir.join(format!("{video_id}.jpg")))
    }

    pub fn lyrics_path(&self, video_id: &str) -> Option<PathBuf> {
        crate::api::is_video_id(video_id).then(|| self.dir.join(format!("{video_id}.lyrics.json")))
    }

    /// Saves `bytes` as `video_id`'s offline cover after verifying size and dimensions.
    pub fn keep_cover(&self, video_id: &str, bytes: &[u8]) -> bool {
        let Some(path) = self.cover_path(video_id) else {
            return false;
        };
        if bytes.is_empty()
            || bytes.len() > MAX_COVER_BYTES
            || images::valid_image_dimensions(bytes).is_none()
        {
            return false;
        }
        let saved =
            std::fs::create_dir_all(&self.dir).and_then(|()| settings::write_atomic(&path, bytes));
        if let Err(e) = &saved {
            log::warn!("could not keep offline cover for local match: {e}");
            return false;
        }
        true
    }

    /// Drops the oldest covers and lyrics past the budget, in-flight writes aside.
    pub fn prune(&self) {
        let remove = |p: &Path| std::fs::remove_file(p).is_ok();
        let partial = |p: &Path| p.extension().is_some_and(|e| e == "tmp");
        settings::prune(&self.dir, BUDGET, None, remove, |p| !partial(p));
        // A crash mid-write leaves its `.tmp`; one an hour old has no write behind it.
        settings::prune(&self.dir, u64::MAX, Some(PARTIAL_AGE), remove, partial);
    }

    /// Reads `video_id`'s cached cover, falling back to `local_file`'s embedded cover when absent.
    pub fn read_cover(&self, video_id: &str, local_file: Option<&Path>) -> Option<Vec<u8>> {
        self.cover_path(video_id)
            .and_then(|path| tags::picture(&path))
            .or_else(|| local_file.and_then(tags::cover))
    }

    /// Saves a matched song's lyrics as gzipped JSON for offline playback.
    pub fn keep_lyrics(&self, video_id: &str, lyrics: &[Lyrics]) -> bool {
        let Some(path) = self.lyrics_path(video_id) else {
            return false;
        };
        if std::fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        if let Err(e) = settings::try_write_json_gz(&path, &lyrics) {
            log::warn!("could not save matched local file lyrics: {e}");
            return false;
        }
        true
    }

    /// Reads `video_id`'s cached lyrics, checking limits against hand edits.
    pub fn read_lyrics(&self, video_id: &str) -> Option<Vec<Lyrics>> {
        let path = self.lyrics_path(video_id)?;
        let mut found: Vec<Lyrics> = settings::read_json_within(&path, LYRICS_MAX)?;
        found.retain(Lyrics::within_limits);
        (!found.is_empty()).then_some(found)
    }

    pub fn remove(&self, video_id: &str) {
        if let Some(path) = self.cover_path(video_id) {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.lyrics_path(video_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Drops every cached cover and lyric.
    pub fn clear(&self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("could not clear the local files' cache: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png() -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([20, 120, 220]),
        ));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn flac_with_picture(picture: &[u8]) -> Vec<u8> {
        let mut bytes = crate::local::tests::flac(&[0; crate::local::tests::FLAC_BLOCK], &[]);
        // Clear last-metadata-block bit on STREAMINFO and splice a PICTURE block before frames.
        bytes[4] &= 0x7F;
        let mime = b"image/png";
        let mut body = Vec::new();
        body.extend(3u32.to_be_bytes()); // FrontCover
        body.extend((mime.len() as u32).to_be_bytes());
        body.extend(mime);
        body.extend(0u32.to_be_bytes()); // description
        body.extend([0u8; 16]); // width, height, depth, colours
        body.extend((picture.len() as u32).to_be_bytes());
        body.extend(picture);
        let mut block = vec![0x86]; // last + PICTURE (6)
        block.extend(&(body.len() as u32).to_be_bytes()[1..]);
        block.extend(body);
        bytes.splice(
            crate::local::tests::FLAC_HEAD..crate::local::tests::FLAC_HEAD,
            block,
        );
        bytes
    }

    #[test]
    fn caches_cover_and_lyrics_and_falls_back_to_embedded_cover() {
        let dir = std::env::temp_dir().join(format!("lily-local-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cache = LocalCache::new(dir.join("cache"));
        let png = tiny_png();
        let flac_path = dir.join("song.flac");
        std::fs::write(&flac_path, flac_with_picture(&png)).unwrap();

        let id = "dQw4w9WgXcQ";
        assert!(!cache.keep_cover("../bad", &png));
        assert!(!cache.keep_cover(id, b"not an image"));
        // Missing cached cover falls back directly to embedded FLAC cover.
        assert_eq!(
            cache.read_cover(id, Some(&flac_path)).as_deref(),
            Some(png.as_slice())
        );
        assert!(cache.keep_cover(id, &png));
        assert_eq!(cache.read_cover(id, None).as_deref(), Some(png.as_slice()));

        let stored = vec![Lyrics::plain(
            "Line one\nLine two",
            "Source: YouTube".into(),
        )];
        assert!(cache.keep_lyrics(id, &stored));
        assert_eq!(cache.read_lyrics(id), Some(stored));

        // Oversized cached cover is rejected on both write and read.
        let other = "abcdefghijk";
        let huge = vec![0u8; MAX_COVER_BYTES + 1];
        assert!(!cache.keep_cover(other, &huge));
        std::fs::write(cache.cover_path(other).unwrap(), &huge).unwrap();
        assert_eq!(cache.read_cover(other, None), None);

        cache.remove(id);
        assert_eq!(cache.read_cover(id, None), None);
        assert_eq!(cache.read_lyrics(id), None);

        assert!(cache.keep_cover(id, &png));
        cache.clear();
        assert_eq!(cache.read_cover(id, None), None);
        assert_eq!(cache.read_cover(other, None), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_sweeps_only_old_partial_files() {
        let dir = std::env::temp_dir().join(format!("lily-local-tmp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (old, fresh) = (dir.join("a.1-0.tmp"), dir.join("a.1-1.tmp"));
        std::fs::write(&fresh, b"x").unwrap();
        std::fs::File::create(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * PARTIAL_AGE)
            .unwrap();
        LocalCache::new(dir.clone()).prune();
        assert!(!old.exists() && fresh.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
