//! Songs kept for playing offline: each stream's file as YouTube served it,
//! its cover and its lyrics, in `downloads\`, indexed by `downloads.json`.

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::{
    api::{Lyrics, Track},
    audio::{self, FetchFileError, Refresh, Source},
    audio_cache::AudioCache,
    i18n::tr,
    settings,
    streams::{ResolvedStream, sabr::Cancel},
};

/// Why a download failed: offline and disk full pause the queue, the rest
/// show a short reason on the Downloads page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadError {
    Offline,
    StorageFull,
    Refused,
    NoAudio,
    Damaged,
    Unavailable,
    NeedsSignIn,
    Cancelled,
    Other(String),
}

impl DownloadError {
    /// Translated as asked, so a language change shows at once.
    pub fn short_reason(&self) -> &'static str {
        match self {
            Self::Refused => tr!("Refused by YouTube"),
            Self::NoAudio => tr!("YouTube sent no audio"),
            Self::Damaged => tr!("Damaged file"),
            Self::Unavailable => tr!("Not available"),
            Self::NeedsSignIn => tr!("Needs sign-in"),
            Self::Offline => tr!("Offline"),
            Self::StorageFull => tr!("Not enough space"),
            Self::Cancelled | Self::Other(_) => tr!("Something went wrong"),
        }
    }
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline => f.write_str("offline"),
            Self::StorageFull => f.write_str("not enough disk space"),
            Self::Refused => f.write_str("refused by YouTube"),
            Self::NoAudio => f.write_str("YouTube sent no audio"),
            Self::Damaged => f.write_str("damaged file"),
            Self::Unavailable => f.write_str("not available"),
            Self::NeedsSignIn => f.write_str("needs sign-in"),
            Self::Cancelled => f.write_str("download cancelled"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DownloadError {}

// std maps Win32 112 and 39 to StorageFull
fn io_download_error(e: io::Error) -> DownloadError {
    if e.kind() == io::ErrorKind::StorageFull {
        DownloadError::StorageFull
    } else {
        DownloadError::Other(format!("couldn't save it: {e}"))
    }
}

impl From<FetchFileError> for DownloadError {
    fn from(err: FetchFileError) -> Self {
        match err {
            FetchFileError::Io(e) => io_download_error(e),
            FetchFileError::Cancelled => Self::Cancelled,
            FetchFileError::Offline(_) => Self::Offline,
            FetchFileError::Refused(_) => Self::Refused,
            FetchFileError::NoAudio(_) => Self::NoAudio,
            FetchFileError::Damaged(_) => Self::Damaged,
            FetchFileError::Other(msg) => Self::Other(msg),
        }
    }
}

thread_local! {
    /// Each saved cover by the thumbnail it was saved from, so artwork shows
    /// from the file wherever the song does, online or not.
    static COVERS: RefCell<HashMap<String, PathBuf>> = RefCell::default();
}

/// The saved cover for the thumbnail `url`. On the UI thread.
pub fn cover(url: &str) -> Option<PathBuf> {
    COVERS.with_borrow(|covers| covers.get(url).cloned())
}

fn dir() -> PathBuf {
    settings::data_dir().join("downloads")
}

/// Whether `path` is a download, which stats name as the song's source.
pub fn owns(path: &Path) -> bool {
    path.file_name().is_some() && path.parent() == Some(dir().as_path())
}

fn index_path() -> PathBuf {
    settings::data_dir().join("downloads.json")
}

/// IDs are checked to be YouTube's before anything is saved, so they make
/// safe file names.
fn audio_path_in(base: &Path, id: &str, mime: &str) -> PathBuf {
    let extension = if mime.contains("webm") { "webm" } else { "m4a" };
    base.join(format!("{id}.{extension}"))
}

fn audio_path(id: &str, mime: &str) -> PathBuf {
    audio_path_in(&dir(), id, mime)
}

/// Whether `id`'s audio is downloaded, in either format. Blocking.
pub fn holds(id: &str) -> bool {
    ["audio/webm", "audio/mp4"]
        .into_iter()
        .any(|mime| audio_path(id, mime).exists())
}

fn cover_path_in(base: &Path, id: &str) -> PathBuf {
    base.join(format!("{id}.jpg"))
}

fn cover_path(id: &str) -> PathBuf {
    cover_path_in(&dir(), id)
}

fn lyrics_path(id: &str) -> PathBuf {
    dir().join(format!("{id}.lyrics.json"))
}

/// Saved lyrics run to a few KB; more is a file not ours.
const LYRICS_MAX: u64 = 4 << 20;

/// A downloaded song's lyrics as `Api::lyrics` found them, `None` without any.
pub async fn read_lyrics(id: String) -> Option<Vec<Lyrics>> {
    let path = lyrics_path(&id);
    let read = tokio::task::spawn_blocking(move || settings::read_json_within(&path, LYRICS_MAX));
    let mut found: Vec<Lyrics> = read.await.ok().flatten()?;
    // Held to what the sites' are, as the file may have been edited.
    found.retain(Lyrics::within_limits);
    (!found.is_empty()).then_some(found)
}

/// Saves a downloaded song's lyrics as JSON, read before the network from
/// then on. Blocking.
pub fn keep_lyrics(id: &str, json: &[u8]) {
    if let Err(e) = settings::write_atomic(&lyrics_path(id), json) {
        log::warn!("could not save a song's lyrics: {e}");
    }
}

/// Drops saved lyrics for `id`, e.g. after the user reports them wrong. Blocking.
pub fn remove_lyrics(id: &str) {
    remove_file(&lyrics_path(id));
}

#[derive(Serialize, Deserialize)]
pub struct Saved {
    pub track: Track,
    pub stream: ResolvedStream,
    /// When it was saved, for showing the newest first.
    pub added: SystemTime,
    /// Whether its cover was saved too.
    #[serde(default)]
    cover: bool,
}

impl Saved {
    /// Adopts a complete audio cache file directly into downloads with zero `/player` or
    /// audio network fetch; returns `Err` cleanly if moving `src_path` fails so callers fall back.
    pub fn adopt(track: Track, stream: ResolvedStream, src_path: PathBuf) -> Result<Self, String> {
        Self::adopt_in(&dir(), track, stream, src_path)
    }

    fn adopt_in(
        base: &Path,
        track: Track,
        mut stream: ResolvedStream,
        src_path: PathBuf,
    ) -> Result<Self, String> {
        if !crate::api::is_video_id(&track.id) {
            return Err("not a YouTube song".into());
        }
        if !src_path.is_file() {
            return Err("cached audio file is missing".into());
        }
        let saving = |e: std::io::Error| format!("couldn't save it: {e}");
        std::fs::create_dir_all(base).map_err(saving)?;
        // Fetch cover before moving audio so a mid-fetch exit leaves the cache intact.
        let cover = track.large_thumb().and_then(|url| fetch_cover(&url));
        let audio = audio_path_in(base, &track.id, &stream.mime);
        // Same volume as the cache, so a rename; on failure the caller downloads it afresh.
        std::fs::rename(&src_path, &audio).map_err(|e| {
            log::debug!("could not adopt a cached song into downloads: {e}");
            format!("couldn't adopt cached audio: {e}")
        })?;
        // Saved downloads derive their local path from `audio_path` on load.
        stream.file = None;
        let cover = save_cover_in(base, &track.id, cover);
        Ok(Self {
            track,
            stream,
            added: SystemTime::now(),
            cover,
        })
    }

    /// Moves `track`'s stream from the audio cache if it holds that file, else downloads
    /// it, then saves its cover. Blocking; `cancel` stops it, leaving nothing behind.
    pub fn fetch(
        track: Track,
        stream: ResolvedStream,
        source: Source,
        refresh: Refresh,
        cancel: Arc<Cancel>,
    ) -> Result<Self, DownloadError> {
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if !crate::api::is_video_id(&track.id) {
            return Err(DownloadError::Unavailable);
        }
        let base = dir();
        std::fs::create_dir_all(&base).map_err(io_download_error)?;
        // First, so the audio lands just before the index can hold it.
        let cover = track.large_thumb().and_then(|url| fetch_cover(&url));
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        let cache = AudioCache::default();
        let audio = audio_path_in(&base, &track.id, &stream.mime);
        let moved = cache.holding(&track.id, &stream).is_some_and(|from| {
            std::fs::rename(from, &audio)
                .map_err(|e| log::debug!("could not move a song played to the downloads: {e}"))
                .is_ok()
        });
        if !moved {
            let mut fetch_err = None;
            let write =
                |file: &mut std::fs::File| match audio::fetch_to(source, refresh, file, cancel) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        fetch_err = Some(e);
                        Err(io::Error::other("download failed"))
                    }
                };
            if let Err(err) = settings::write_atomic_parts(&audio, write) {
                return Err(match fetch_err {
                    Some(e) => DownloadError::from(e),
                    None => io_download_error(err),
                });
            }
        }
        // Without its cover it still plays, with the cover online.
        let cover = save_cover_in(&base, &track.id, cover);
        // Not on disk twice.
        cache.remove(&track.id);
        Ok(Self {
            track,
            stream,
            added: SystemTime::now(),
            cover,
        })
    }

    /// Lets its cover show from the file, or no longer.
    fn show_cover(&self, saved: bool) {
        let Some(url) = self.track.thumb.clone().filter(|_| self.cover) else {
            return;
        };
        COVERS.with_borrow_mut(|covers| {
            if saved {
                covers.insert(url, cover_path(&self.track.id));
            } else {
                covers.remove(&url);
            }
        });
    }

    pub fn remove_files(&self) {
        let id = &self.track.id;
        let audio = audio_path(id, &self.stream.mime);
        for path in [audio, cover_path(id), lyrics_path(id)] {
            remove_file(&path);
        }
    }
}

fn remove_file(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("could not delete a download: {e}");
    }
}

fn save_cover_in(base: &Path, id: &str, bytes: Option<impl AsRef<[u8]>>) -> bool {
    bytes.is_some_and(|cover| {
        settings::write_atomic(&cover_path_in(base, id), cover.as_ref())
            .map_err(|e| log::warn!("could not save a cover: {e}"))
            .is_ok()
    })
}

fn fetch_cover(url: &str) -> Option<impl AsRef<[u8]> + use<>> {
    if !crate::http::allowed(url) {
        return None;
    }
    let request = crate::http::blocking_client()
        .get(url)
        .timeout(Duration::from_secs(20));
    let response = crate::http::send_sync(request)
        .and_then(crate::http::SyncResponse::error_for_status)
        .map_err(|e| log::debug!("could not fetch a cover: {}", e.without_url()))
        .ok()?;
    response.bytes().ok()
}

/// Way past any real index, at a couple of KB a song.
const INDEX_MAX: u64 = 64 << 20;

/// Keeps saves off an index that's there but wouldn't open, so its songs aren't orphaned.
static KEEP_INDEX: settings::SaveHold = settings::SaveHold::new();

#[derive(Default, Serialize, Deserialize)]
pub struct Downloads {
    songs: HashMap<String, Saved>,
}

impl Downloads {
    pub fn load() -> Self {
        Self::load_from(&index_path())
    }

    /// A corrupt index is set aside rather than saved over.
    fn load_from(path: &Path) -> Self {
        let read = settings::read_or_set_aside(path, INDEX_MAX, "the downloads index");
        KEEP_INDEX.set(read.is_err());
        let downloads: Self = read
            .unwrap_or_else(|e| {
                log::warn!("could not read the downloads index: {e}");
                None
            })
            .unwrap_or_default();
        downloads.songs.values().for_each(|s| s.show_cover(true));
        downloads
    }

    /// On the UI thread, as it changes only as a song finishes or is removed.
    pub fn save(&self) {
        let path = index_path();
        if KEEP_INDEX.allows::<Self>(&path, INDEX_MAX, "the downloads index") {
            settings::save_json(&path, self, "the downloads");
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.songs.contains_key(id)
    }

    pub fn track(&self, id: &str) -> Option<Track> {
        self.songs.get(id).map(|s| s.track.clone())
    }

    /// The stream to play `id` from, or `None` should it not be downloaded,
    /// or its file have gone.
    pub fn stream(&self, id: &str) -> Option<ResolvedStream> {
        let saved = self.songs.get(id)?;
        let path = audio_path(id, &saved.stream.mime);
        path.is_file().then(|| ResolvedStream {
            file: Some(path),
            ..saved.stream.clone()
        })
    }

    /// In no order.
    pub fn iter(&self) -> impl Iterator<Item = &Track> {
        self.songs.values().map(|s| &s.track)
    }

    /// Newest first.
    pub fn tracks(&self) -> Vec<Track> {
        let mut saved: Vec<&Saved> = self.songs.values().collect();
        saved.sort_unstable_by_key(|s| std::cmp::Reverse(s.added));
        saved.into_iter().map(|s| s.track.clone()).collect()
    }

    pub fn insert(&mut self, saved: Saved) {
        saved.show_cover(true);
        self.songs.insert(saved.track.id.clone(), saved);
    }

    /// Deletes lyrics saved for `id` should it have been removed meanwhile.
    pub fn drop_stray_lyrics(&self, id: &str) {
        if !self.contains(id) {
            remove_file(&lyrics_path(id));
        }
    }

    /// Deletes `id`'s files; returns whether it was downloaded.
    pub fn remove(&mut self, id: &str) -> bool {
        self.take(id).map(|s| s.remove_files()).is_some()
    }

    /// Forgets `id` but leaves its files, for the caller to delete off the UI thread.
    pub fn take(&mut self, id: &str) -> Option<Saved> {
        let saved = self.songs.remove(id)?;
        saved.show_cover(false);
        Some(saved)
    }

    /// Without the stat `stream` does, for the UI thread.
    pub fn duration(&self, id: &str) -> Option<f64> {
        self.songs.get(id)?.stream.duration
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owns_matches_only_files_inside_the_downloads_folder() {
        let base = dir();
        assert!(owns(&base.join("dQw4w9WgXcQ.webm")));
        assert!(owns(&base.join("dQw4w9WgXcQ.m4a")));
        assert!(!owns(&base));
        assert!(!owns(&base.join(".")));
        assert!(!owns(&base.join("..")));
        assert!(!owns(&base.join("nested").join("dQw4w9WgXcQ.webm")));
        assert!(!owns(
            &base.with_file_name("audio_cache").join("dQw4w9WgXcQ.webm")
        ));
        assert!(!owns(&base.with_file_name("downloads.json")));
        assert!(!owns(Path::new("dQw4w9WgXcQ.webm")));
        assert!(!owns(Path::new("")));
    }

    #[test]
    fn adopt_moves_cached_audio_and_falls_back_cleanly_on_error() {
        let root = std::env::temp_dir().join(format!("lily-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let downloads_dir = root.join("downloads");
        std::fs::create_dir_all(&root).unwrap();

        let src = root.join("cached.webm");
        std::fs::write(&src, b"opus-audio-bytes").unwrap();
        let track = Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Test".into(),
            ..Default::default()
        };
        let stream = ResolvedStream {
            mime: "audio/webm".into(),
            file: Some(src.clone()),
            ..Default::default()
        };

        let saved = Saved::adopt_in(&downloads_dir, track.clone(), stream.clone(), src.clone())
            .expect("adopts cached file");
        assert!(!src.exists(), "source file moved out of cache");
        let dest = downloads_dir.join("dQw4w9WgXcQ.webm");
        assert_eq!(std::fs::read(&dest).unwrap(), b"opus-audio-bytes");
        assert!(saved.stream.file.is_none());

        // Missing source returns Err cleanly before creating the downloads folder.
        let untouched = root.join("missing-dest");
        assert!(Saved::adopt_in(&untouched, track, stream.clone(), src).is_err());
        assert!(!untouched.exists(), "bailed before touching downloads dir");

        // Non-YouTube ID is rejected before touching disk.
        let bad = Track {
            id: "../evil".into(),
            ..Default::default()
        };
        assert!(Saved::adopt_in(&downloads_dir, bad, stream, root.join("x")).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_corrupt_index_is_set_aside_not_lost() {
        let root = std::env::temp_dir().join(format!("lily-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("downloads.json");

        assert!(Downloads::load_from(&path).songs.is_empty(), "none yet");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);

        std::fs::write(&path, b"{\"songs\":{\"x\":").unwrap();
        assert!(Downloads::load_from(&path).songs.is_empty());
        assert!(!path.exists(), "moved out of the way of the next save");
        let aside: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(
            std::fs::read(aside[0].path()).unwrap(),
            b"{\"songs\":{\"x\":",
            "kept as it was"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn win32_disk_full_codes_pause_as_storage_full() {
        for code in [112, 39] {
            assert_eq!(
                DownloadError::from(FetchFileError::Io(io::Error::from_raw_os_error(code))),
                DownloadError::StorageFull
            );
        }
        assert!(matches!(
            DownloadError::from(FetchFileError::Io(io::Error::from_raw_os_error(5))),
            DownloadError::Other(_)
        ));
    }

    #[test]
    fn track_returns_cloned_track_when_present() {
        let mut downloads = Downloads::default();
        assert!(downloads.track("dQw4w9WgXcQ").is_none());

        downloads.insert(Saved {
            track: Track {
                id: "dQw4w9WgXcQ".into(),
                title: "Offline Hit".into(),
                ..Default::default()
            },
            stream: ResolvedStream::default(),
            added: SystemTime::now(),
            cover: false,
        });

        let found = downloads.track("dQw4w9WgXcQ").expect("returns saved track");
        assert_eq!(found.id, "dQw4w9WgXcQ");
        assert_eq!(found.title, "Offline Hit");
        assert!(downloads.track("other123456").is_none());
    }
}
