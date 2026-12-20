//! Songs kept for playing offline: each stream's file as YouTube served it,
//! its cover and its lyrics, in `downloads\`, indexed by `downloads.json`.

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt,
    fs::OpenOptions,
    io::{self, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::SystemTime,
};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::{
    api::{Lyrics, Track},
    audio::{self, FetchFileError, Refresh, Source, TransferGuard},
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

fn part_path_in(base: &Path, id: &str) -> PathBuf {
    base.join(format!("{id}.part"))
}

fn part_meta_path_in(base: &Path, id: &str) -> PathBuf {
    base.join(format!("{id}.part.json"))
}

/// A resume backs off to the block boundary before a part's end, as a power cut
/// can leave a torn tail.
const PART_BLOCK: u64 = 1024 * 1024;

/// The format a part was written from; `lmt` changes when YouTube re-encodes it.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct PartMeta {
    itag: u32,
    size: u64,
    mime: String,
    lmt: Option<u64>,
}

fn remove_part(part: &Path, meta: &Path) {
    let _ = delete(part);
    let _ = delete(meta);
}

/// Whether `path` is a part a failed download kept, or its sidecar.
fn is_part(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|p| p.ends_with(".part") || p.ends_with(".part.json"))
}

/// Opens a part written from the same format to resume from, or starts a fresh one.
fn open_resumable_part(
    part: &Path,
    meta_path: &Path,
    stream: &ResolvedStream,
) -> Result<std::fs::File, DownloadError> {
    let wanted = PartMeta {
        itag: stream.itag,
        size: stream.size,
        mime: stream.mime.clone(),
        lmt: stream.last_modified(),
    };
    let resume_at = if stream.size > 0
        && settings::read_json_within::<PartMeta>(meta_path, 4 * 1024).as_ref() == Some(&wanted)
    {
        std::fs::metadata(part)
            .ok()
            .filter(|m| m.is_file() && m.len() < stream.size)
            .map_or(0, |m| m.len().saturating_sub(1) / PART_BLOCK * PART_BLOCK)
    } else {
        0
    };
    if resume_at > 0 {
        let mut file = OpenOptions::new()
            .write(true)
            .open(part)
            .map_err(io_download_error)?;
        file.set_len(resume_at).map_err(io_download_error)?;
        file.seek(SeekFrom::Start(resume_at))
            .map_err(io_download_error)?;
        return Ok(file);
    }
    remove_part(part, meta_path);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part)
        .map_err(io_download_error)?;
    if stream.size > 0 {
        settings::save_json(meta_path, &wanted, "a partial download");
    }
    Ok(file)
}

/// Downloads `source` into `dest` via a resumable `.part` file on the same volume.
#[allow(clippy::too_many_arguments)]
fn fetch_resumable_in(
    base: &Path,
    id: &str,
    stream: &ResolvedStream,
    source: Source,
    refresh: Refresh,
    cancel: Arc<Cancel>,
    transfer: Option<TransferGuard>,
    redirected_url: Option<String>,
) -> Result<(), DownloadError> {
    let dest = audio_path_in(base, id, &stream.mime);
    let part = part_path_in(base, id);
    let meta = part_meta_path_in(base, id);
    let mut file = open_resumable_part(&part, &meta, stream)?;
    let fetched =
        audio::fetch_to_shared(source, refresh, &mut file, cancel, transfer, redirected_url);
    let written_len = file.metadata().map_or(0, |m| m.len());
    drop(file);
    match fetched {
        Ok(()) => {
            if let Err(e) = std::fs::rename(&part, &dest) {
                remove_part(&part, &meta);
                return Err(io_download_error(e));
            }
            let _ = delete(&meta);
            Ok(())
        }
        Err(e) => {
            let err = DownloadError::from(e);
            // Only a failure the queue retries by itself keeps its bytes to resume from.
            let transient = matches!(err, DownloadError::Offline | DownloadError::Other(_));
            if stream.size == 0 || written_len <= PART_BLOCK || !transient {
                remove_part(&part, &meta);
            }
            Err(err)
        }
    }
}

fn audio_path(id: &str, mime: &str) -> PathBuf {
    audio_path_in(&dir(), id, mime)
}

/// Large-thumb URL -> saved `.jpg` path so sibling tracks reuse album art via hard link.
static SAVED_COVERS: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);

fn saved_cover_for(base: &Path, url: &str) -> Option<PathBuf> {
    SAVED_COVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()?
        .get(url)
        .filter(|p| p.parent() == Some(base))
        .cloned()
}

fn remember_saved_cover(url: String, path: PathBuf) {
    let mut guard = SAVED_COVERS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.get_or_insert_with(HashMap::new).insert(url, path);
}

fn forget_saved_cover(url: &str, path: &Path) {
    if let Some(map) = SAVED_COVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        && map.get(url).is_some_and(|p| p == path)
    {
        map.remove(url);
    }
}

fn sync_saved_covers(songs: &HashMap<String, Saved>) {
    let mut map = HashMap::new();
    for saved in songs.values() {
        if saved.cover
            && let Some(url) = saved.track.large_thumb()
        {
            map.insert(url, cover_path(&saved.track.id));
        }
    }
    *SAVED_COVERS.lock().unwrap_or_else(PoisonError::into_inner) = Some(map);
}

/// Whether `id`'s audio is downloaded, in either format. Blocking, and asked of the
/// disk, as only a played song's cache write asks and a file may go in Explorer.
pub fn holds(id: &str) -> bool {
    holds_in(&dir(), id)
}

fn holds_in(base: &Path, id: &str) -> bool {
    crate::api::is_video_id(id)
        && ["audio/webm", "audio/mp4"]
            .into_iter()
            .any(|mime| audio_path_in(base, id, mime).is_file())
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
        let cover_url = track.large_thumb();
        // Fetch cover before moving audio so a mid-fetch exit leaves the cache intact.
        let cover = cover_url
            .as_deref()
            .and_then(|url| prepare_cover_in(base, &track.id, url));
        let audio = audio_path_in(base, &track.id, &stream.mime);
        // Same volume as the cache, so a rename; on failure the caller downloads it afresh.
        std::fs::rename(&src_path, &audio).map_err(|e| {
            log::debug!("could not adopt a cached song into downloads: {e}");
            format!("couldn't adopt cached audio: {e}")
        })?;
        // Saved downloads derive their local path from `audio_path` on load.
        stream.file = None;
        let cover = commit_cover_in(base, &track.id, cover_url.as_deref(), cover);
        Ok(Self {
            track,
            stream,
            added: SystemTime::now(),
            cover,
        })
    }

    /// Moves `track`'s stream from the audio cache if it holds that file, else downloads
    /// it (borrowing live bytes from `transfer` when active), then saves its cover.
    pub fn fetch_shared(
        track: Track,
        stream: ResolvedStream,
        source: Source,
        refresh: Refresh,
        cancel: Arc<Cancel>,
        transfer: Option<TransferGuard>,
        redirected_url: Option<String>,
    ) -> Result<Self, DownloadError> {
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if !crate::api::is_video_id(&track.id) {
            return Err(DownloadError::Unavailable);
        }
        let base = dir();
        std::fs::create_dir_all(&base).map_err(io_download_error)?;
        let cover_url = track.large_thumb();
        // First, so the audio lands just before the index can hold it.
        let cover = cover_url
            .as_deref()
            .and_then(|url| prepare_cover_in(&base, &track.id, url));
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
            fetch_resumable_in(
                &base,
                &track.id,
                &stream,
                source,
                refresh,
                cancel,
                transfer,
                redirected_url,
            )?;
        }
        // Without its cover it still plays, with the cover online.
        let cover = commit_cover_in(&base, &track.id, cover_url.as_deref(), cover);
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
        let base = dir();
        let audio = audio_path_in(&base, id, &self.stream.mime);
        for path in [
            audio,
            cover_path_in(&base, id),
            lyrics_path(id),
            part_path_in(&base, id),
            part_meta_path_in(&base, id),
        ] {
            remove_file(&path);
        }
    }
}

fn remove_file(path: &Path) {
    if let Err(e) = delete(path) {
        log::warn!("could not delete a download: {e}");
    }
}

/// One already gone is fine, as another removal may have got there first.
fn delete(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Deletes every song's files in the downloads folder but `keep`'s, then any set-aside
/// index once nothing failed, as a failure leaves Remove all offered to retry. Blocking.
pub fn sweep(keep: Option<&str>) -> io::Result<()> {
    sweep_in(&dir(), &index_path(), |id| keep == Some(id))
}

fn sweep_in(base: &Path, index: &Path, keep: impl Fn(&str) -> bool) -> io::Result<()> {
    let mut failed = Ok(());
    for path in sweep_targets(base, keep)? {
        if let Err(e) = delete(&path) {
            failed = Err(e);
        }
    }
    failed?;
    set_aside_indexes(index).iter().try_for_each(|p| delete(p))
}

/// Errs on a downloads folder that's a junction or link, so Remove all forgets
/// nothing it then couldn't sweep. Blocking, though only one stat.
pub fn sweepable() -> io::Result<()> {
    folder_there(&dir()).map(drop)
}

/// Whether `base` is there. A junction or link reads as neither, so nothing outside is ever swept.
fn folder_there(base: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(base) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::other(
            "the downloads folder isn't a plain folder",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Files right in `base` named for a song `keep` says no to. Never follows a link, nor
/// takes this run's own part-written files, as a write may still be under way.
fn sweep_targets(base: &Path, keep: impl Fn(&str) -> bool) -> io::Result<Vec<PathBuf>> {
    if !folder_there(base)? {
        return Ok(Vec::new());
    }
    let writing = format!(".{}-", std::process::id());
    let mut targets = Vec::new();
    for entry in std::fs::read_dir(base)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((id, _)) = name.split_once('.') else {
            continue;
        };
        let ours_writing = name.contains(&writing) && name.ends_with(".tmp");
        if crate::api::is_video_id(id) && !keep(id) && !ours_writing {
            targets.push(entry.path());
        }
    }
    Ok(targets)
}

/// Copies of `index` that wouldn't read and were set aside, as plain files only.
fn set_aside_indexes(index: &Path) -> Vec<PathBuf> {
    let (Some(folder), Some(stem)) = (index.parent(), index.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let prefix = format!("{stem}.unreadable-");
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            (e.file_name().to_str()).is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
        })
        .map(|e| e.path())
        .collect()
}

enum PreparedCover {
    HardLink(PathBuf),
    Bytes(Bytes),
}

fn prepare_cover_in(base: &Path, id: &str, url: &str) -> Option<PreparedCover> {
    if !crate::http::allowed(url) {
        return None;
    }
    let dest = cover_path_in(base, id);
    if let Some(existing) = saved_cover_for(base, url) {
        if existing == dest || existing.is_file() {
            return Some(PreparedCover::HardLink(existing));
        }
        forget_saved_cover(url, &existing);
    }
    if let Some(bytes) = crate::images::read_cached(url)
        && !bytes.is_empty()
    {
        return Some(PreparedCover::Bytes(Bytes::from(bytes)));
    }
    crate::images::fetch_or_join_bytes(url)
        .map(Bytes::from)
        .map(PreparedCover::Bytes)
}

fn hard_link_over(existing: &Path, dest: &Path) -> bool {
    match std::fs::hard_link(existing, dest) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let tmp = settings::partial(dest, "tmp");
            let linked =
                std::fs::hard_link(existing, &tmp).and_then(|()| std::fs::rename(&tmp, dest));
            if linked.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            linked.is_ok()
        }
        Err(_) => false,
    }
}

fn write_cover_bytes(dest: &Path, bytes: &[u8]) -> bool {
    settings::write_atomic(dest, bytes)
        .map_err(|e| log::warn!("could not save a cover: {e}"))
        .is_ok()
}

fn commit_cover_in(
    base: &Path,
    id: &str,
    url: Option<&str>,
    prepared: Option<PreparedCover>,
) -> bool {
    let dest = cover_path_in(base, id);
    let saved = match prepared {
        Some(PreparedCover::HardLink(existing)) => {
            (existing == dest && dest.is_file())
                || hard_link_over(&existing, &dest)
                || url
                    .and_then(|u| {
                        forget_saved_cover(u, &existing);
                        crate::images::read_cached(u)
                            .filter(|b| !b.is_empty())
                            .or_else(|| crate::images::fetch_or_join_bytes(u))
                            .map(Bytes::from)
                    })
                    .is_some_and(|bytes| write_cover_bytes(&dest, &bytes))
        }
        Some(PreparedCover::Bytes(bytes)) => write_cover_bytes(&dest, &bytes),
        None => false,
    };
    if saved && let Some(url) = url {
        remember_saved_cover(url.to_owned(), dest);
        // Drop the duplicate artwork cache file now that the download owns its cover.
        crate::images::evict_disk_entry(url);
    }
    saved
}

/// Way past any real index, at a couple of KB a song.
const INDEX_MAX: u64 = 64 << 20;

/// Keeps saves off an index that's there but wouldn't open, so its songs aren't orphaned.
static KEEP_INDEX: settings::SaveHold = settings::SaveHold::new();

#[derive(Default)]
struct DownloadOrder {
    /// Cached newest-first track IDs, rebuilt on demand after invalidation.
    ordered_ids: Option<Vec<String>>,
    /// Timestamp of the newest entry represented in `ordered_ids` + `arrivals`.
    latest: Option<SystemTime>,
    /// Monotonically newer IDs inserted since `ordered_ids` was last materialised.
    arrivals: Vec<String>,
}

impl DownloadOrder {
    fn invalidate(&mut self) {
        self.ordered_ids = None;
        self.latest = None;
        self.arrivals.clear();
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Downloads {
    songs: HashMap<String, Saved>,
    /// Files no song names may be in the folder, from a set-aside index or a failed Remove all.
    #[serde(skip)]
    leftovers: bool,
    /// Cached newest-first listing; `Mutex` keeps `Downloads: Send` for background rereads.
    #[serde(skip)]
    order: Mutex<DownloadOrder>,
}

/// Whether the index was there at launch but wouldn't open, so nothing may download
/// until it reads, as its songs could never be saved into it.
pub fn held() -> bool {
    KEEP_INDEX.is_held()
}

/// Writes `index_bytes` over the index unless a held one is still there. Blocking, so
/// any thread; callers order saves through their ticket.
pub fn save_index(bytes: &[u8]) -> bool {
    let path = index_path();
    KEEP_INDEX.allows::<Downloads>(&path, INDEX_MAX, "the downloads index")
        && settings::write_atomic(&path, bytes)
            .map_err(|e| log::warn!("could not save the downloads: {e}"))
            .is_ok()
}

impl Downloads {
    pub fn load() -> Self {
        let downloads = Self::load_from(&index_path(), &KEEP_INDEX);
        downloads.show_covers();
        sync_saved_covers(&downloads.songs);
        downloads
    }

    /// A corrupt index is set aside rather than saved over.
    fn load_from(path: &Path, hold: &settings::SaveHold) -> Self {
        let read = Self::read(path);
        hold.set(read.is_err());
        read.unwrap_or_else(|e| {
            log::warn!("could not read the downloads index: {e}");
            Self::default()
        })
    }

    /// `Err` while it's there but won't open. Blocking, and off the UI thread is fine.
    fn read(path: &Path) -> io::Result<Self> {
        let read = settings::read_or_set_aside(path, INDEX_MAX, "the downloads index")?;
        let mut downloads: Self = read.unwrap_or_default();
        // The folder sits beside its index; files it doesn't name outlive a Remove all cut short.
        let orphans = sweep_targets(&path.with_extension(""), |id| {
            downloads.songs.contains_key(id)
        });
        // Nothing downloads before this or resumes across a restart, so parts go.
        let left = |o: Vec<PathBuf>| {
            o.iter()
                .filter(|p| !(is_part(p) && delete(p).is_ok()))
                .count()
        };
        downloads.leftovers =
            orphans.is_ok_and(|o| left(o) > 0) || !set_aside_indexes(path).is_empty();
        Ok(downloads)
    }

    /// Tries a held index again, for `adopt` on the UI thread. Blocking.
    pub fn reread() -> Option<Self> {
        Self::read(&index_path())
            .map_err(|e| log::warn!("the downloads index still won't open: {e}"))
            .ok()
    }

    /// Takes a reread index in place of this held one, which has no songs as nothing
    /// downloads while held, and lifts the hold so it saves again.
    pub fn adopt(&mut self, read: Self) {
        self.restore(read);
        KEEP_INDEX.set(false);
    }

    fn show_covers(&self) {
        self.songs.values().for_each(|s| s.show_cover(true));
    }

    /// Whether Remove all has anything to free, leftovers included.
    pub fn removable(&self) -> bool {
        self.leftovers || !self.songs.is_empty()
    }

    /// After a Remove all, so a failed one is offered again to retry.
    pub fn set_leftovers(&mut self, left: bool) {
        self.leftovers = left;
    }

    /// Forgets every song, for `sweep` to delete their files off the UI thread, with
    /// Remove all offered till it's done. Hands back what it took, for `restore`.
    pub fn take_all(&mut self) -> Self {
        let taken = std::mem::replace(
            self,
            Self {
                songs: HashMap::new(),
                leftovers: true,
                order: Mutex::default(),
            },
        );
        taken.songs.values().for_each(|s| s.show_cover(false));
        if let Some(covers) = SAVED_COVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            covers.clear();
        }
        taken
    }

    /// Swaps in `taken` with its covers, e.g. what `take_all` took should the emptied list not save.
    pub fn restore(&mut self, taken: Self) {
        *self = taken;
        self.show_covers();
        // Only once `load` has filled the map, as `saved_cover_for` reads none before.
        let loaded = SAVED_COVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if loaded {
            sync_saved_covers(&self.songs);
        }
    }

    /// Blocking, for an exit or Remove all. Whether it saved.
    pub fn save(&self) -> bool {
        self.index_bytes().is_some_and(|bytes| save_index(&bytes))
    }

    /// The index as `save_index` takes it; cheap enough for the UI thread.
    pub fn index_bytes(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(self)
            .map_err(|e| log::warn!("could not serialise the downloads: {e}"))
            .ok()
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

    /// Newest first, with deterministic `(Reverse(added), id)` tie-break.
    pub fn tracks(&self) -> Vec<Track> {
        let mut guard = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        let order = &mut *guard;
        if let Some(ref mut ids) = order.ordered_ids {
            if !order.arrivals.is_empty() {
                let mut merged = Vec::with_capacity(order.arrivals.len() + ids.len());
                merged.extend(order.arrivals.drain(..).rev());
                merged.append(ids);
                *ids = merged;
            }
            return ids
                .iter()
                .filter_map(|id| self.songs.get(id).map(|s| s.track.clone()))
                .collect();
        }
        let mut entries: Vec<(&str, SystemTime)> = self
            .songs
            .iter()
            .map(|(id, saved)| (id.as_str(), saved.added))
            .collect();
        entries.sort_unstable_by(|(id_a, added_a), (id_b, added_b)| {
            added_b.cmp(added_a).then_with(|| id_a.cmp(id_b))
        });
        order.latest = entries.first().map(|&(_, added)| added);
        let ids: Vec<String> = entries.iter().map(|&(id, _)| id.to_owned()).collect();
        let out: Vec<Track> = entries
            .into_iter()
            .filter_map(|(id, _)| self.songs.get(id).map(|s| s.track.clone()))
            .collect();
        order.ordered_ids = Some(ids);
        order.arrivals.clear();
        out
    }

    pub fn insert(&mut self, saved: Saved) {
        saved.show_cover(true);
        if saved.cover
            && let Some(url) = saved.track.large_thumb()
        {
            remember_saved_cover(url, cover_path(&saved.track.id));
        }
        let id = saved.track.id.clone();
        let added = saved.added;
        let replaced = self.songs.insert(id.clone(), saved).is_some();
        let order = self.order.get_mut().unwrap_or_else(PoisonError::into_inner);
        if replaced {
            order.invalidate();
        } else if order.ordered_ids.is_some() {
            // Only strictly newer timestamps stay O(1); ties or clock jumps rebuild cleanly.
            if order.latest.is_some_and(|latest| added <= latest) {
                order.invalidate();
            } else {
                order.latest = Some(added);
                order.arrivals.push(id);
            }
        }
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
        self.order
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .invalidate();
        saved.show_cover(false);
        if saved.cover
            && let Some(url) = saved.track.large_thumb()
        {
            forget_saved_cover(&url, &cover_path(id));
        }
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
        // Held only while its file is there, so one deleted in Explorer caches again.
        assert!(holds_in(&downloads_dir, "dQw4w9WgXcQ"));
        std::fs::remove_file(&dest).unwrap();
        assert!(!holds_in(&downloads_dir, "dQw4w9WgXcQ"));
        assert!(!holds_in(&root, "../evil"));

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
        let hold = settings::SaveHold::new();

        let fresh = Downloads::load_from(&path, &hold);
        assert!(fresh.songs.is_empty() && !fresh.removable(), "none yet");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);

        std::fs::write(&path, b"{\"songs\":{\"x\":").unwrap();
        let read = Downloads::load_from(&path, &hold);
        assert!(read.songs.is_empty() && !hold.is_held());
        assert!(
            read.removable(),
            "Remove all stays offered for its songs' files"
        );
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

    fn saved(id: &str) -> Saved {
        Saved {
            track: Track {
                id: id.into(),
                ..Default::default()
            },
            stream: ResolvedStream::default(),
            added: SystemTime::now(),
            cover: false,
        }
    }

    #[test]
    fn an_index_that_wont_open_is_held_until_it_reads() {
        let root = std::env::temp_dir().join(format!("lily-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // A folder in its place opens with an error other than NotFound, as a locked file does.
        let path = root.join("downloads.json");
        std::fs::create_dir_all(&path).unwrap();
        let hold = settings::SaveHold::new();

        assert!(Downloads::load_from(&path, &hold).songs.is_empty());
        assert!(hold.is_held(), "nothing downloads meanwhile");
        assert!(!hold.allows::<Downloads>(&path, INDEX_MAX, "a test"));
        assert!(path.is_dir(), "neither saved over nor set aside");
        assert!(
            Downloads::read(&path).is_err(),
            "still held when asked again"
        );

        std::fs::remove_dir(&path).unwrap();
        let mut index = Downloads::default();
        index.insert(saved("aaaaaaaaaaa"));
        std::fs::write(&path, serde_json::to_vec(&index).unwrap()).unwrap();
        let mut held = Downloads::default();
        held.adopt(Downloads::read(&path).expect("reads now"));
        assert!(held.contains("aaaaaaaaaaa"), "its songs come back");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_sweep_frees_orphans_and_a_set_aside_index_but_nothing_else() {
        let root = std::env::temp_dir().join(format!("lily-dl-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let base = root.join("downloads");
        std::fs::create_dir_all(base.join("bbbbbbbbbbb.webm")).unwrap();
        let index = root.join("downloads.json");
        let mut listed = Downloads::default();
        listed.insert(saved("kkkkkkkkkkk"));
        listed.insert(saved("fffffffffff"));
        std::fs::write(&index, serde_json::to_vec(&listed).unwrap()).unwrap();
        let pid = std::process::id();
        let file = |path: PathBuf| {
            std::fs::write(&path, b"x").unwrap();
            path
        };
        let orphans = [
            file(base.join("ooooooooooo.webm")),
            file(base.join("ooooooooooo.jpg")),
            file(base.join("ooooooooooo.lyrics.json")),
            file(base.join("ppppppppppp.m4a")),
            // Left by a run that's gone
            file(base.join(format!("ppppppppppp.{}-0.tmp", pid.wrapping_add(1)))),
        ];
        let kept = [
            file(base.join("kkkkkkkkkkk.webm")),
            file(base.join("kkkkkkkkkkk.jpg")),
            // The song downloading as Remove all began
            file(base.join("fffffffffff.m4a")),
            file(base.join(format!("fffffffffff.{pid}-3.tmp"))),
            // Lyrics still being written for a song just removed
            file(base.join(format!("ooooooooooo.lyrics.{pid}-4.tmp"))),
            file(base.join("notes.txt")),
            file(root.join("qqqqqqqqqqq.webm")),
            index.clone(),
            file(root.join("replay.unreadable-1.json")),
        ];
        let aside = file(root.join("downloads.unreadable-1.json"));
        let keep = |id: &str| listed.contains(id);

        let mut targets = sweep_targets(&base, keep).unwrap();
        targets.sort();
        let mut expected = orphans.to_vec();
        expected.sort();
        assert_eq!(targets, expected);
        assert_eq!(set_aside_indexes(&index), std::slice::from_ref(&aside));

        sweep_in(&base, &index, keep).unwrap();
        assert!(orphans.iter().chain([&aside]).all(|p| !p.exists()));
        assert!(kept.iter().all(|p| p.exists()));
        assert!(
            base.join("bbbbbbbbbbb.webm").is_dir(),
            "folders are never swept"
        );
        assert!(
            !Downloads::read(&index).is_ok_and(|d| d.leftovers),
            "nothing set aside or unlisted now"
        );
        // As a Remove all cut short leaves them after the emptied list saved.
        file(base.join("ooooooooooo.webm"));
        assert!(
            Downloads::read(&index).is_ok_and(|d| d.leftovers),
            "an unlisted song's file keeps Remove all offered"
        );

        // A missing folder has nothing to sweep, and a file in its place isn't swept through.
        assert!(sweep_targets(&root.join("none"), keep).unwrap().is_empty());
        assert!(sweep_targets(&index, keep).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_all_puts_the_list_back_when_it_cant_save() {
        let mut downloads = Downloads::default();
        downloads.insert(saved("aaaaaaaaaaa"));
        let taken = downloads.take_all();
        assert!(!downloads.contains("aaaaaaaaaaa"));
        assert!(
            downloads.removable(),
            "offered till the sweep says otherwise"
        );
        downloads.restore(taken);
        assert!(downloads.contains("aaaaaaaaaaa") && !downloads.leftovers);
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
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

    #[test]
    fn resumable_part_backs_off_to_block_boundary_checks_lmt_and_cleans_up() {
        let root = std::env::temp_dir().join(format!("lily-dl-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let id = "dQw4w9WgXcQ";
        let lmt = 1_700_000_000_000_000u64;
        let url = format!("https://rr1.googlevideo.com/videoplayback?itag=251&lmt={lmt}");
        let big_stream = ResolvedStream {
            url: url.clone(),
            itag: 251,
            size: 2 * PART_BLOCK,
            mime: "audio/webm".into(),
            ..Default::default()
        };
        let part = part_path_in(&root, id);
        let meta = part_meta_path_in(&root, id);

        // Matching (itag, size, mime, lmt) backs off a partial tail to `PART_BLOCK`.
        let seed = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part)
            .unwrap();
        seed.set_len(PART_BLOCK + 512).unwrap();
        drop(seed);
        settings::save_json(
            &meta,
            &PartMeta {
                itag: 251,
                size: 2 * PART_BLOCK,
                mime: "audio/webm".into(),
                lmt: Some(lmt),
            },
            "test part",
        );
        let mut resumed = open_resumable_part(&part, &meta, &big_stream).unwrap();
        assert_eq!(resumed.stream_position().unwrap(), PART_BLOCK);
        assert_eq!(resumed.metadata().unwrap().len(), PART_BLOCK);
        drop(resumed);

        // Mismatched lmt wipes stale `.part` and starts at offset 0.
        let reencoded = ResolvedStream {
            url: format!(
                "https://rr1.googlevideo.com/videoplayback?itag=251&lmt={}",
                lmt + 1
            ),
            ..big_stream.clone()
        };
        let mut fresh = open_resumable_part(&part, &meta, &reencoded).unwrap();
        assert_eq!(fresh.stream_position().unwrap(), 0);
        drop(fresh);

        // Mismatched itag wipes stale `.part` and starts at offset 0.
        let mut f = open_resumable_part(
            &part,
            &meta,
            &ResolvedStream {
                itag: 140,
                mime: "audio/mp4".into(),
                ..big_stream
            },
        )
        .unwrap();
        assert_eq!(f.stream_position().unwrap(), 0);
        drop(f);

        // Full fetch renames `.part` into `.webm` and drops its sidecar.
        let small_stream = ResolvedStream {
            url: url.clone(),
            itag: 251,
            size: 16,
            mime: "audio/webm".into(),
            ..Default::default()
        };
        let src = Source {
            url: url.clone(),
            size: 16,
            headers: Vec::new(),
            head: b"0123456789abcdef".to_vec(),
            sabr: None,
        };
        fetch_resumable_in(
            &root,
            id,
            &small_stream,
            src,
            Box::new(|_| Err("no refresh".into())),
            Arc::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(audio_path_in(&root, id, "audio/webm")).unwrap(),
            b"0123456789abcdef"
        );
        assert!(!part.exists() && !meta.exists());

        // Cancelled download leaves no `.part` or sidecar behind.
        std::fs::write(&part, b"partial").unwrap();
        let cancel = Arc::new(Cancel::default());
        cancel.cancel();
        let err = fetch_resumable_in(
            &root,
            id,
            &small_stream,
            Source {
                url,
                size: 16,
                headers: Vec::new(),
                head: Vec::new(),
                sabr: None,
            },
            Box::new(|_| Err("no refresh".into())),
            cancel,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err, DownloadError::Cancelled);
        assert!(!part.exists() && !meta.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tracks_orders_newest_first_with_deterministic_id_tie_break() {
        use std::time::{Duration, UNIX_EPOCH};

        let saved_at = |id: &str, secs: u64| Saved {
            track: Track {
                id: id.into(),
                ..Default::default()
            },
            stream: ResolvedStream::default(),
            added: UNIX_EPOCH + Duration::from_secs(secs),
            cover: false,
        };
        let ids = |d: &Downloads| d.tracks().into_iter().map(|t| t.id).collect::<Vec<_>>();

        let mut downloads = Downloads::default();
        downloads.insert(saved_at("c", 100));
        downloads.insert(saved_at("a", 100));
        downloads.insert(saved_at("b", 100));
        assert_eq!(ids(&downloads), ["a", "b", "c"]);

        // Monotonic newer insertions use the O(1) arrivals fast path.
        downloads.insert(saved_at("d", 105));
        downloads.insert(saved_at("e", 110));
        assert_eq!(downloads.order.lock().unwrap().arrivals, ["d", "e"]);
        assert_eq!(ids(&downloads), ["e", "d", "a", "b", "c"]);

        // Equal timestamp invalidates the cache so tie-breaking stays deterministic.
        downloads.insert(saved_at("0", 110));
        assert!(downloads.order.lock().unwrap().ordered_ids.is_none());
        assert_eq!(ids(&downloads), ["0", "e", "d", "a", "b", "c"]);

        // Replacing an existing entry invalidates and re-sorts cleanly.
        downloads.insert(saved_at("c", 120));
        assert_eq!(ids(&downloads), ["c", "0", "e", "d", "a", "b"]);

        // Removing an entry invalidates and drops it from the listing.
        assert!(downloads.take("d").is_some());
        assert_eq!(ids(&downloads), ["c", "0", "e", "a", "b"]);
    }

    #[test]
    fn tracks_stays_newest_first_after_clock_moves_back() {
        use std::time::{Duration, UNIX_EPOCH};

        let saved_at = |id: &str, secs: u64| Saved {
            track: Track {
                id: id.into(),
                ..Default::default()
            },
            stream: ResolvedStream::default(),
            added: UNIX_EPOCH + Duration::from_secs(secs),
            cover: false,
        };
        let ids = |d: &Downloads| d.tracks().into_iter().map(|t| t.id).collect::<Vec<_>>();

        let mut downloads = Downloads::default();
        downloads.insert(saved_at("future", 2_000_000_000));
        assert_eq!(ids(&downloads), ["future"]);

        // A clock jump backwards produces an earlier timestamp and must rebuild the listing.
        downloads.insert(saved_at("earlier", 1_700_000_000));
        assert!(downloads.order.lock().unwrap().ordered_ids.is_none());
        assert_eq!(ids(&downloads), ["future", "earlier"]);
    }
}
