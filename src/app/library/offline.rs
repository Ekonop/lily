//! Songs downloaded to play offline, and the user's own music in the
//! folders they add.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Model, SharedString, VecModel};

use crate::app::{
    App, State,
    browse::{items::download_status, page::track_list_page},
    playback::premium_state::PREMIUM_NO,
    state::FailedDownload,
};
use crate::{
    Api as ApiGlobal, PageHeaderState, RowItem, RowKind, TrackItem,
    api::{self, Header, Page, QueueMode, Route, Section, Track},
    audio::Normalise,
    audio_cache::AudioCache,
    downloads::{self, DownloadError, Downloads, Saved},
    i18n::{tr, trn},
    local::{self, cache::LocalCache},
    platform::{
        file_dialog::Pick,
        network::{self, Online},
    },
    settings::Quality,
    streams::{self, ResolvedStream, sabr::Cancel},
};

/// How long a song waits on its own FLAC file before it streams.
const OWN_FLAC_WAIT: Duration = Duration::from_secs(2);
/// The first rest before downloads try again while Windows says online, doubling each time.
const DOWNLOAD_RETRY_REST: Duration = Duration::from_secs(60);
/// Timed retries before only the user or Windows coming back online starts them again.
const DOWNLOAD_RETRIES: u32 = 4;
/// Coalesces rapid `downloads.json` writes while a batch download is actively draining.
const DOWNLOADS_SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

/// Serialises off-thread and synchronous `downloads.json` writes in ticket order so a stale
/// background save never overwrites a newer index or a `remove_all_downloads` empty write.
struct DownloadSaves {
    issued: AtomicU64,
    written: Mutex<u64>,
}

impl DownloadSaves {
    const fn new() -> Self {
        Self {
            issued: AtomicU64::new(0),
            written: Mutex::new(0),
        }
    }

    fn ticket(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn save_with(&self, ticket: u64, write: impl FnOnce() -> bool) -> bool {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if ticket < *written {
            return true;
        }
        let saved = write();
        if saved {
            *written = ticket;
        }
        saved
    }
}

static DOWNLOADS_SAVES: DownloadSaves = DownloadSaves::new();

/// Reads the folders' music, saving what changed, with the library's
/// revision. The folders are read once locked, so a scan waiting behind
/// another never lists a folder taken away meanwhile. Blocking.
fn scan_library(library: &Mutex<Option<local::Library>>) -> (Vec<Track>, u64) {
    let mut library = library.lock().unwrap_or_else(PoisonError::into_inner);
    let library = library.get_or_insert_with(local::Library::load);
    let (tracks, changed) = library.scan(&local::folders());
    if changed {
        library.save();
    }
    (tracks, library.revision())
}

/// Downloads: the songs downloaded, those that failed, then cached songs heard lately.
/// `keep_header` keeps it with none, for a batch's progress or Remove all.
pub(super) fn downloads_page<'a>(
    downloaded: Vec<Track>,
    failed: Vec<Track>,
    heard: impl IntoIterator<Item = &'a Track>,
    cached_ids: &HashSet<String>,
    keep_header: bool,
) -> Option<Page> {
    let held: HashSet<&str> = downloaded.iter().map(|t| t.id.as_str()).collect();
    let failed: Vec<Track> = failed
        .into_iter()
        .filter(|t| !held.contains(t.id.as_str()))
        .collect();
    let saved_while_playing: Vec<Track> = heard
        .into_iter()
        .filter(|t| cached_ids.contains(&t.id) && !held.contains(t.id.as_str()))
        .cloned()
        .collect();
    if !keep_header && downloaded.is_empty() && failed.is_empty() && saved_while_playing.is_empty()
    {
        return None;
    }
    let meta = if downloaded.is_empty() {
        String::new()
    } else {
        api::songs(downloaded.len() as u64)
    };
    let mut sections = Vec::with_capacity(3);
    if !downloaded.is_empty() {
        sections.push(Section::Tracks {
            title: String::new(),
            tracks: downloaded,
            mode: QueueMode::Section,
            numbered: false,
        });
    }
    if !failed.is_empty() {
        sections.push(Section::Tracks {
            title: tr!("Couldn't download").to_owned(),
            tracks: failed,
            mode: QueueMode::Section,
            numbered: false,
        });
    }
    if !saved_while_playing.is_empty() {
        sections.push(Section::Tracks {
            title: tr!("Saved while playing").to_owned(),
            tracks: saved_while_playing,
            mode: QueueMode::Section,
            numbered: false,
        });
    }
    Some(Page {
        header: Some(Header {
            label: tr!("Offline").to_owned(),
            title: tr!("Downloads").to_owned(),
            meta,
            ..Default::default()
        }),
        sections,
        ..Default::default()
    })
}

/// Keeps where it first failed in the list, and shows it again should it have been cleared.
fn record_download_failure(
    failed: &mut HashMap<String, FailedDownload>,
    track: Track,
    error: DownloadError,
) {
    match failed.entry(track.id.clone()) {
        Entry::Occupied(mut held) => {
            let held = held.get_mut();
            held.track = track;
            held.error = error;
            held.cleared = false;
        }
        Entry::Vacant(slot) => {
            slot.insert(FailedDownload {
                track,
                error,
                at: Instant::now(),
                cleared: false,
            });
        }
    }
}

fn clear_failure(failed: &mut HashMap<String, FailedDownload>, id: &str) -> bool {
    failed
        .get_mut(id)
        .is_some_and(|f| !std::mem::replace(&mut f.cleared, true))
}

/// The failed songs `keep` picks, in the order they first failed.
fn failed_tracks(
    failed: &HashMap<String, FailedDownload>,
    keep: impl Fn(&FailedDownload) -> bool,
) -> Vec<Track> {
    let mut picked: Vec<&FailedDownload> = failed.values().filter(|f| keep(f)).collect();
    picked.sort_unstable_by(|a, b| (a.at, &a.track.id).cmp(&(b.at, &b.track.id)));
    picked.into_iter().map(|f| f.track.clone()).collect()
}

fn visible_failed_downloads(state: &State) -> Vec<Track> {
    failed_tracks(&state.download_failed, |f| {
        !f.cleared && !state.downloads.contains(&f.track.id)
    })
}

/// An album or playlist whose missing songs all failed, with none still queued.
fn is_download_incomplete(
    route: &Route,
    tracks: &[Track],
    is_downloaded: impl Fn(&str) -> bool,
    is_failed: impl Fn(&str) -> bool,
    is_queued: impl Fn(&str) -> bool,
) -> bool {
    if tracks.is_empty() || !matches!(route, Route::Album(_) | Route::Playlist(_)) {
        return false;
    }
    let mut all_downloaded = true;
    let mut any_failed = false;
    for track in tracks {
        if is_downloaded(&track.id) {
            continue;
        }
        all_downloaded = false;
        if is_queued(&track.id) {
            return false;
        }
        if is_failed(&track.id) {
            any_failed = true;
        } else {
            return false;
        }
    }
    !all_downloaded && any_failed
}

fn page_download_incomplete_with_queued(
    state: &State,
    route: &Route,
    tracks: &[Track],
    queued_ids: &HashSet<String>,
) -> bool {
    if state.download_failed.is_empty() {
        return false;
    }
    is_download_incomplete(
        route,
        tracks,
        |id| state.downloads.contains(id),
        |id| state.download_failed_contains(id),
        |id| queued_ids.contains(id),
    )
}

pub(in crate::app) fn page_download_incomplete(
    state: &State,
    route: &Route,
    tracks: &[Track],
) -> bool {
    if state.download_failed.is_empty()
        || tracks.is_empty()
        || !matches!(route, Route::Album(_) | Route::Playlist(_))
    {
        return false;
    }
    if state.download_queue.is_empty() {
        return is_download_incomplete(
            route,
            tracks,
            |id| state.downloads.contains(id),
            |id| state.download_failed_contains(id),
            |_| false,
        );
    }
    let queued: HashSet<&str> = state.download_queue.iter().map(|t| t.id.as_str()).collect();
    is_download_incomplete(
        route,
        tracks,
        |id| state.downloads.contains(id),
        |id| state.download_failed_contains(id),
        |id| queued.contains(id),
    )
}

/// The ID names a file in the cache, so only a video ID, and never the song playing.
fn can_remove_saved(id: &str, is_current: bool) -> bool {
    !is_current && api::is_video_id(id)
}

/// Waits for Windows to say the internet is back, or `rest` should that come
/// first; true when Windows said so.
async fn wait_downloads_online(
    online: Option<impl Future<Output = ()>>,
    rest: Option<Duration>,
) -> bool {
    match (online, rest) {
        (Some(back), Some(rest)) => tokio::time::timeout(rest, back).await.is_ok(),
        (Some(back), None) => {
            back.await;
            true
        }
        (None, Some(rest)) => {
            tokio::time::sleep(rest).await;
            false
        }
        (None, None) => std::future::pending().await,
    }
}

/// The rest before timed retry `tries`, or none once they've run out.
fn download_retry_rest(tries: u32) -> Option<Duration> {
    (tries < DOWNLOAD_RETRIES).then(|| DOWNLOAD_RETRY_REST * 2u32.pow(tries))
}

fn update_track_download_state(
    track: &mut TrackItem,
    downloaded: bool,
    download_failed: bool,
    download_error: Option<&str>,
) -> bool {
    let expected_error = download_error.unwrap_or("");
    let dl_changed = std::mem::replace(&mut track.downloaded, downloaded) != downloaded;
    let failed_changed =
        std::mem::replace(&mut track.download_failed, download_failed) != download_failed;
    let err_changed = if track.download_error.as_str() != expected_error {
        track.download_error = expected_error.into();
        true
    } else {
        false
    };
    dl_changed || failed_changed || err_changed
}

/// Brings each row's download flags up to date; only Downloads' failed list shows why.
fn sync_rows_downloaded_with<'a>(
    rows: &VecModel<RowItem>,
    downloads_route: bool,
    is_downloaded: impl Fn(&str) -> bool,
    status: impl Fn(&str, bool) -> (bool, Option<&'a str>),
) {
    let sync_track = |track: &mut TrackItem, show_error: bool| {
        let downloaded = is_downloaded(&track.id);
        let (failed, error) = status(&track.id, show_error);
        update_track_download_state(track, downloaded, failed, error)
    };
    let mut in_failed_section = false;
    for i in 0..rows.row_count() {
        let Some(mut row) = rows.row_data(i) else {
            continue;
        };
        let changed = match row.kind {
            RowKind::Title => {
                in_failed_section = downloads_route && row.retry_downloads;
                false
            }
            RowKind::Columns | RowKind::Header => {
                in_failed_section = false;
                false
            }
            RowKind::Track => sync_track(&mut row.track, in_failed_section),
            RowKind::Songs => {
                for t in 0..row.tracks.row_count() {
                    if let Some(mut track) = row.tracks.row_data(t)
                        && sync_track(&mut track, in_failed_section)
                    {
                        row.tracks.set_row_data(t, track);
                    }
                }
                false
            }
            _ => false,
        };
        if changed {
            rows.set_row_data(i, row);
        }
    }
}

fn sync_rows_downloaded(rows: &VecModel<RowItem>, state: &State) {
    sync_rows_downloaded_with(
        rows,
        state.route == Route::Downloads,
        |id| state.downloads.contains(id),
        |id, show_error| download_status(state, id, show_error),
    );
}

/// The song downloading and how many were queued, while a batch of them is under way.
fn download_count(total: usize, left: usize) -> Option<(usize, usize)> {
    (total > 1 && left > 0).then(|| (total.saturating_sub(left) + 1, total))
}

/// What `route`'s header says of the downloads: on Downloads, and on the page
/// a batch came from.
pub(in crate::app) fn download_progress(state: &State, route: &Route) -> SharedString {
    let shown = *route == Route::Downloads || state.download_page.as_ref() == Some(route);
    match download_count(state.download_total, state.download_queue.len()) {
        Some((n, total)) if shown => tr!("Downloading {} of {}", n, total).into(),
        _ => SharedString::new(),
    }
}

/// A local file plays as the decoders find it, which the badge names by
/// its extension.
fn local_stream(path: &Path) -> ResolvedStream {
    ResolvedStream {
        codec: path
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default(),
        file: Some(path.to_owned()),
        ..Default::default()
    }
}

impl App {
    /// The user's own local file matched to `track`, if `own_flacs` is enabled.
    pub(in crate::app) fn matched_local_file(&self, track: &Track) -> Option<PathBuf> {
        let own = self.own_flacs.borrow();
        let matches = &own.as_ref()?.1;
        if !api::is_video_id(&track.id) || self.own_flacs_failed.borrow().contains(&track.id) {
            return None;
        }
        let (path, _) = matches.find(track)?;
        Some(PathBuf::from(path))
    }

    /// Keeps YouTube's cover in `LocalCache` for a matched file with none of its
    /// own; embedded art is read from the file when shown, never copied.
    pub(in crate::app) fn keep_matched_cover(self: &Rc<Self>, track: &Track) {
        let Some(local_file) = self.matched_local_file(track) else {
            return;
        };
        let checked_key = local_file.to_string_lossy().into_owned();
        if self.embedded_cover_checked.borrow().contains(&checked_key) {
            return;
        }
        let id = track.id.clone();
        let url = track.large_thumb().filter(|u| crate::http::allowed(u));
        let rt = self.rt.clone();
        self.spawn(
            async move {
                let cache = LocalCache::default();
                let path = cache.cover_path(&id)?;
                let (probe, probe_id) = (cache.clone(), id.clone());
                // Some(true): the file has its own cover; Some(false): YouTube's is kept already.
                // Only its own cover or no thumbnail settles it; a kept one can be removed.
                let found = rt
                    .spawn_blocking(move || {
                        if path.is_file() {
                            return Some(false);
                        }
                        probe.read_cover(&probe_id, Some(&local_file)).map(|_| true)
                    })
                    .await
                    .ok()
                    .flatten();
                if let Some(embedded) = found {
                    return embedded.then_some(());
                }
                // No cover of its own and no thumbnail either: nothing to retry.
                let Some(url) = url else {
                    return Some(());
                };
                let bytes = match crate::http::client()
                    .get(&url)
                    .timeout(Duration::from_secs(20))
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                {
                    Ok(response) => crate::http::body(response, 10 << 20).await.ok(),
                    Err(_) => None,
                };
                if let Some(bytes) = bytes {
                    let _ = rt
                        .spawn_blocking(move || {
                            cache.keep_cover(&id, &bytes);
                        })
                        .await;
                }
                None
            },
            move |app, settled| {
                if settled.is_some() {
                    app.embedded_cover_checked.borrow_mut().insert(checked_key);
                }
            },
        );
    }

    /// Loads offline cover bytes from `LocalCache` or tags, decoded single-copy with accent only.
    pub(in crate::app) fn load_matched_offline_cover(
        self: &Rc<Self>,
        video_id: String,
        local_file: PathBuf,
        edge: u32,
        apply: impl FnOnce(&Rc<Self>, slint::Image, Option<slint::Color>) + 'static,
    ) {
        let target = crate::images::target_pixels(edge);
        self.spawn(
            async move {
                // Probe cached or embedded cover bytes before taking a decode slot.
                let bytes = tokio::task::spawn_blocking(move || {
                    LocalCache::default().read_cover(&video_id, Some(&local_file))
                })
                .await
                .ok()??;
                let slot = crate::images::acquire_decode_slot().await?;
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    let (buf, ..) = crate::images::decode(&bytes, target, crate::images::ROW)?;
                    let accent = (edge != crate::images::COVER)
                        .then(|| crate::images::accent_from_rgba(&buf))
                        .flatten();
                    Some((buf, accent))
                })
                .await
                .ok()?
            },
            move |app, decoded| {
                if let Some((buf, accent)) = decoded {
                    apply(app, slint::Image::from_rgba8_premultiplied(buf), accent);
                }
            },
        );
    }

    /// `video_id`'s song among the user's own FLAC files, while the setting
    /// is on and its file hasn't failed this run, once its file is found there.
    pub(in crate::app) fn own_flac(
        self: &Rc<Self>,
        video_id: &str,
    ) -> Option<impl Future<Output = Option<ResolvedStream>> + Send + use<>> {
        let matches = Arc::clone(&self.own_flacs.borrow().as_ref()?.1);
        // A local track plays from its own file.
        if !api::is_video_id(video_id) || self.own_flacs_failed.borrow().contains(video_id) {
            return None;
        }
        let (path, loudness_db) = {
            let state = self.state.borrow();
            // As the queue has it, with the names and length it is matched by.
            let song = state.queue.items().find(|t| t.id == video_id)?;
            let (path, loudness) = matches.find(song)?;
            (path.to_owned(), loudness)
        };
        let loudness_db = loudness_db.or_else(|| self.youtube_loudness(video_id));
        Some(async move {
            let file = PathBuf::from(&path);
            let found = move || (local::owns(&file) && file.is_file()).then_some(file);
            // Off Tokio's workers, and not for long, as a share may have gone
            // to sleep since it was read.
            match tokio::time::timeout(OWN_FLAC_WAIT, tokio::task::spawn_blocking(found)).await {
                Ok(found) => Some(ResolvedStream {
                    loudness_db,
                    ..local_stream(&found.ok()??)
                }),
                Err(_) => {
                    matches.stall(&path);
                    None
                }
            }
        })
    }

    /// YouTube's loudness for `id`, for its own file without ReplayGain. Asked
    /// once, off the song's path, so known by the time it follows another;
    /// one started first plays as it is.
    fn youtube_loudness(self: &Rc<Self>, id: &str) -> Option<f32> {
        if let Some(&known) = self.own_flacs_loudness.borrow().get(id) {
            return known;
        }
        if self.state.borrow().settings.normalise == Normalise::Off {
            return None;
        }
        let (api, id, video_id) = (self.api.clone(), id.to_owned(), id.to_owned());
        (self.own_flacs_loudness.borrow_mut()).insert(id.clone(), None);
        let ask = async move {
            let visitor = api.visitor_data(false).await?;
            match streams::loudness(&video_id, &visitor).await {
                Ok(db) => Ok(db),
                // One these clients never play, as an upload, has none to give.
                Err(e) if e.lasting => Ok(None),
                Err(e) => Err(e.message),
            }
        };
        self.spawn(ask, move |app, loudness| {
            let mut known = app.own_flacs_loudness.borrow_mut();
            match loudness {
                Ok(db) => known.insert(id, db),
                // Asked again next time.
                Err(_) => known.remove(&id),
            };
        });
        None
    }

    /// Whether `file`, playing as `id`, was the user's own FLAC of the song,
    /// which then streams for the rest of the run.
    pub(in crate::app) fn own_flac_failed(&self, id: &str, file: &Path) -> bool {
        let own = api::is_video_id(id) && local::owns(file);
        if own {
            self.own_flacs_failed.borrow_mut().insert(id.to_owned());
        }
        own
    }

    /// Plays songs from the user's own audio files, or stops and clears their offline cache.
    pub(in crate::app) fn set_own_flacs(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.own_flacs = on);
        // The next track, queued from one or the other, is queued again.
        self.unqueue_next();
        if !on {
            self.embedded_cover_checked.borrow_mut().clear();
            self.rt.spawn_blocking(|| {
                LocalCache::default().clear();
            });
        }
        self.local_files_changed();
    }

    /// The file `id` plays from: a local file's own path, or its download.
    pub(in crate::app) fn offline_stream(self: &Rc<Self>, id: &str) -> Option<ResolvedStream> {
        let path = Path::new(id);
        if local::owns(path) {
            return Some(local_stream(path));
        }
        let (stream, gone) = {
            let mut state = self.state.borrow_mut();
            let stream = state.downloads.stream(id);
            let gone = stream.is_none() && state.downloads.remove(id);
            (stream, gone)
        };
        if gone {
            log::warn!("a downloaded song's file has gone; streaming it instead");
            self.downloads_changed();
        }
        stream
    }

    /// Queues `tracks` to download one after another, skipping those
    /// downloaded or on their way.
    pub(in crate::app) fn download(self: &Rc<Self>, tracks: Vec<Track>) {
        self.enqueue_downloads(tracks, None, false);
    }

    /// An album's or playlist's songs, its page then showing how far they've got.
    pub(in crate::app) fn download_page(self: &Rc<Self>, tracks: Vec<Track>, route: Route) {
        self.enqueue_downloads(tracks, Some(route), false);
    }

    /// Every failed song again, cleared ones too, which also wakes a paused queue.
    pub(in crate::app) fn retry_failed(self: &Rc<Self>) {
        let (tracks, paused) = {
            let state = self.state.borrow();
            let paused = (state.download_paused_offline || state.download_out_of_room)
                && !state.download_queue.is_empty();
            (failed_tracks(&state.download_failed, |_| true), paused)
        };
        if tracks.is_empty() && !paused {
            return;
        }
        self.enqueue_downloads(tracks, None, false);
    }

    /// Hides a failed song from Downloads until it fails again.
    pub(in crate::app) fn clear_download_failure(self: &Rc<Self>, id: &str) {
        let changed = clear_failure(&mut self.state.borrow_mut().download_failed, id);
        if changed {
            self.refresh_downloads_page();
        }
    }

    pub(in crate::app) fn remove_failed_download(self: &Rc<Self>, id: &str) {
        let removed = self.state.borrow_mut().download_failed.remove(id).is_some();
        if removed {
            self.show_downloaded();
            self.refresh_downloads_page();
        }
    }

    /// Deletes a song from Saved while playing, unless it's playing or open.
    pub(in crate::app) fn remove_saved(self: &Rc<Self>, id: String) {
        if !can_remove_saved(&id, self.is_current(&id)) {
            return;
        }
        let remove = self
            .rt
            .spawn_blocking(move || AudioCache::default().remove_if_unused(&id));
        self.spawn(remove, |app, result| {
            if !matches!(result, Ok(true)) {
                return;
            }
            app.refresh_downloads_page();
            if app.ui().get_settings_open() {
                app.show_storage(|| {});
            }
        });
    }

    /// Drops the wait to resume downloads, so one already waking does nothing.
    pub(in crate::app) fn disarm_downloads_online_wait(&self) -> u64 {
        let next = self.download_online_gen.get().wrapping_add(1);
        self.download_online_gen.set(next);
        if let Some(wait) = self.download_online_wait.take() {
            wait.abort();
        }
        next
    }

    /// `quiet` is the network coming back rather than the user, so no toast
    /// and the timed retries keep counting.
    fn enqueue_downloads(self: &Rc<Self>, tracks: Vec<Track>, page: Option<Route>, quiet: bool) {
        if downloads::held() {
            return self.reread_downloads(move |app| app.enqueue_downloads(tracks, page, quiet));
        }
        self.disarm_downloads_online_wait();
        if !quiet {
            self.download_online_tries.set(0);
        }
        let (added, waiting, failed_changed, resumed) = {
            let mut state_guard = self.state.borrow_mut();
            let state = &mut *state_guard;
            let was_paused = state.download_paused_offline || state.download_out_of_room;
            state.download_out_of_room = false;
            state.download_paused_offline = false;
            let before = state.download_queue.len();
            let mut waiting = false;
            let mut failed_changed = false;
            let mut queued_ids = self.download_queued_ids.borrow_mut();
            for track in tracks {
                streams::forget_refusal(&track.id);
                failed_changed |= state.download_failed.remove(&track.id).is_some();
                if queued_ids.contains(&track.id) {
                    waiting = true;
                } else if !state.downloads.contains(&track.id) && api::is_video_id(&track.id) {
                    queued_ids.insert(track.id.clone());
                    state.download_queue.push_back(track);
                }
            }
            let added = state.download_queue.len() - before;
            if before == 0 {
                state.download_total = 0;
            }
            state.download_total += added;
            if added > 0 && page.is_some() {
                state.download_page = page;
            }
            let resumed = was_paused && !state.download_queue.is_empty();
            (added, waiting, failed_changed, resumed)
        };
        if !quiet {
            match added {
                0 if waiting || resumed => self.toast(tr!("Already downloading")),
                0 => self.toast(tr!("Already downloaded")),
                1 => self.toast(tr!("Downloading the song")),
                n => self.toast(trn!(
                    "Downloading {n} song",
                    "Downloading {n} songs",
                    n as u64
                )),
            }
        }
        if failed_changed {
            self.show_downloaded();
        }
        if self.show_download_progress() || failed_changed {
            self.refresh_downloads_page();
        }
        self.download_next();
    }

    /// Stops the song downloading and drops those waiting; finished ones stay.
    pub(in crate::app) fn cancel_downloads(self: &Rc<Self>) {
        self.drop_download_queue();
        self.show_downloaded();
        if self.show_download_progress() {
            self.refresh_downloads_page();
        }
    }

    /// `cancel_downloads` without showing it, for a caller that shows more.
    fn drop_download_queue(&self) {
        self.disarm_downloads_online_wait();
        let state = &mut *self.state.borrow_mut();
        if let Some((_, cancel)) = &state.downloading {
            cancel.cancel();
        }
        // a paused queue lists its waiting song as failed, which a cancel takes back
        if (state.download_paused_offline || state.download_out_of_room)
            && let Some(waiting) = state.download_queue.front()
        {
            state.download_failed.remove(&waiting.id);
        }
        // drop the queued batch now so a fresh download counts only its own tracks
        state.download_queue.clear();
        self.download_queued_ids.borrow_mut().clear();
        state.download_total = 0;
        state.download_page = None;
        state.download_paused_offline = false;
        state.download_out_of_room = false;
    }

    /// Waits for Windows to say the internet is back. While it says online,
    /// a few timed retries back off too, then only it or the user starts them again.
    fn watch_downloads_online(self: &Rc<Self>) {
        let generation = self.disarm_downloads_online_wait();
        let online = Online::watch();
        let tries = self.download_online_tries.get();
        // Windows saying offline will say when it's back, so no timer then.
        let rest = if online.is_some() && network::offline() {
            self.download_online_tries.set(0);
            None
        } else {
            download_retry_rest(tries)
        };
        if online.is_none() && rest.is_none() {
            return;
        }
        if rest.is_some() {
            self.download_online_tries.set(tries + 1);
        }
        let wait = wait_downloads_online(online.map(Online::back), rest);
        let wait = self.spawn(async move { Some(wait.await) }, move |app, back| {
            if app.download_online_gen.get() != generation {
                return;
            }
            app.download_online_wait.take();
            if back == Some(true) {
                app.download_online_tries.set(0);
            }
            app.resume_downloads_online();
        });
        self.download_online_wait.set(Some(wait));
    }

    /// The paused queue carries on, with any song that failed on the network;
    /// lasting failures wait for the user.
    fn resume_downloads_online(self: &Rc<Self>) {
        let (tracks, paused) = {
            let state = self.state.borrow();
            if state.download_out_of_room {
                return;
            }
            for queued in &state.download_queue {
                streams::forget_refusal(&queued.id);
            }
            let tracks = failed_tracks(&state.download_failed, |f| {
                matches!(f.error, DownloadError::Offline | DownloadError::Other(_))
            });
            (
                tracks,
                state.download_paused_offline && !state.download_queue.is_empty(),
            )
        };
        if tracks.is_empty() && !paused {
            return;
        }
        self.enqueue_downloads(tracks, None, true);
    }

    /// Shows the open page how far the downloads have got; true when the
    /// Downloads page must be shown again for it.
    fn show_download_progress(&self) -> bool {
        let progress = {
            let state = self.state.borrow();
            download_progress(&state, &state.route)
        };
        let ui = self.ui();
        let header = ui.global::<PageHeaderState>();
        let reshow = header.get_download_progress().is_empty() != progress.is_empty();
        header.set_download_progress(progress);
        // An empty Downloads page has a header only while a batch runs.
        reshow
    }

    /// Starts the first queued download unless one is under way. Adopts a complete
    /// `AudioCache` copy before calling `/player` so played tracks download with zero wire cost.
    fn download_next(self: &Rc<Self>) {
        let (track, quality, allow_premium, cancel) = {
            let mut state = self.state.borrow_mut();
            if state.downloading.is_some()
                || state.removing_downloads > 0
                || state.download_out_of_room
                || state.download_paused_offline
            {
                return;
            }
            let Some(track) = state.download_queue.front().cloned() else {
                return;
            };
            let cancel = Arc::new(Cancel::default());
            state.downloading = Some((track.id.clone(), Arc::clone(&cancel)));
            let quality = state.settings.quality;
            let allow_premium = state.signed_in
                && !track.video
                && quality == Quality::High
                && self.premium.status() != PREMIUM_NO;
            (track, quality, allow_premium, cancel)
        };
        if !track.upload && AudioCache::default().may_hold(&track.id) {
            let probe_track = track.clone();
            let adopt = self.rt.spawn_blocking(move || {
                let cache = AudioCache::default();
                let mut stream = cache.find(&probe_track.id, quality, allow_premium)?;
                let src = stream.file.take()?;
                match Saved::adopt(probe_track, stream, src) {
                    Ok(saved) => {
                        cache.remove(&saved.track.id);
                        Some(saved)
                    }
                    Err(e) => {
                        log::debug!("could not adopt cached download; resolving fresh: {e}");
                        None
                    }
                }
            });
            self.spawn(adopt, move |app, result| match result {
                Ok(Some(saved)) => {
                    // Cache copy is already gone, so flush the index once immediately.
                    app.download_done_with(Ok(saved), true);
                }
                _ if cancel.is_cancelled() => {
                    app.download_done(Err((track, DownloadError::Cancelled)))
                }
                _ => app.resolve_download(track, cancel),
            });
            return;
        }
        self.resolve_download(track, cancel);
    }

    fn resolve_download(self: &Rc<Self>, track: Track, cancel: Arc<Cancel>) {
        let resolve = self.keeping_future(&track);
        // wrap in Option so App::spawn's Outcome impl reports panics back to download_done
        self.spawn(
            async move { Some(resolve.await) },
            move |app, result| match result {
                Some(Ok(stream)) if !cancel.is_cancelled() => {
                    app.save_download(track, stream, cancel)
                }
                Some(Ok(_)) => app.download_done(Err((track, DownloadError::Cancelled))),
                _ if cancel.is_cancelled() => {
                    app.download_done(Err((track, DownloadError::Cancelled)))
                }
                Some(Err(err)) => app.download_done(Err((track, err))),
                None => app.download_done(Err((
                    track,
                    DownloadError::Other("the download stopped".into()),
                ))),
            },
        );
    }

    fn save_download(self: &Rc<Self>, track: Track, stream: ResolvedStream, cancel: Arc<Cancel>) {
        let quality = stream
            .asked
            .map_or(self.state.borrow().settings.quality, |(q, _)| q);
        let transfer = self.join_live_transfer(&track.id, &stream, quality);
        let redirected_url = stream.redirected_url.get().cloned();
        let (source, refresh) = self.remote_source(&track.id, stream.clone());
        let failed_track = track.clone();
        // Blocking, as the player's download is, so off Tokio's workers.
        let save = self.rt.spawn_blocking(move || {
            Saved::fetch_shared(
                track,
                stream,
                source,
                refresh,
                cancel,
                transfer,
                redirected_url,
            )
        });
        self.spawn(save, move |app, result| {
            let result = match result {
                Ok(Ok(saved)) => Ok(saved),
                Ok(Err(err)) => Err((failed_track, err)),
                Err(_) => Err((
                    failed_track,
                    DownloadError::Other("the download stopped".into()),
                )),
            };
            app.download_done(result);
        });
    }

    fn download_done(self: &Rc<Self>, result: Result<Saved, (Track, DownloadError)>) {
        self.download_done_with(result, false);
    }

    fn download_done_with(
        self: &Rc<Self>,
        result: Result<Saved, (Track, DownloadError)>,
        immediate_save: bool,
    ) {
        let cancelled = self
            .state
            .borrow_mut()
            .downloading
            .take()
            .is_some_and(|(_, c)| c.is_cancelled());
        match result {
            // Finished before the cancel reached it, so the file stays.
            Ok(saved) => {
                self.download_online_tries.set(0);
                let track = saved.track.clone();
                let finished = {
                    let mut state_guard = self.state.borrow_mut();
                    let state = &mut *state_guard;
                    // A cancel already cleared the old queue.
                    if !cancelled && let Some(popped) = state.download_queue.pop_front() {
                        self.download_queued_ids.borrow_mut().remove(&popped.id);
                    }
                    state.download_failed.remove(&track.id);
                    state.download_out_of_room = false;
                    state.download_paused_offline = false;
                    state.downloads.insert(saved);
                    let finished = state.download_queue.is_empty();
                    if finished {
                        state.download_page = None;
                    }
                    finished
                };
                self.downloads_changed_with(immediate_save);
                self.keep_download_lyrics(track.clone());
                self.prefetch_sponsorblock(track);
                if finished && !cancelled {
                    self.toast(tr!("Downloads are ready to play offline"));
                }
                // `downloads_changed` already showed Downloads again.
                self.show_download_progress();
                self.download_next();
            }
            Err((_, error)) if cancelled || error == DownloadError::Cancelled => {
                if self.downloads_dirty.get() {
                    self.save_downloads_async();
                }
                if self.show_download_progress() {
                    self.refresh_downloads_page();
                }
                self.download_next();
            }
            // The queue waits on this song, listed as failed meanwhile so Retry all wakes it.
            Err((track, error @ (DownloadError::StorageFull | DownloadError::Offline))) => {
                log::warn!(
                    "downloads paused ({error}) on {} ({})",
                    track.title,
                    track.id
                );
                let offline = error == DownloadError::Offline;
                let first_full = {
                    let mut state = self.state.borrow_mut();
                    record_download_failure(&mut state.download_failed, track, error);
                    if offline {
                        state.download_paused_offline = true;
                        false
                    } else {
                        !std::mem::replace(&mut state.download_out_of_room, true)
                    }
                };
                if self.downloads_dirty.get() {
                    self.save_downloads_async();
                }
                if first_full {
                    self.toast(tr!(
                        "There's no room to download more songs. Free some space and try again."
                    ));
                }
                if offline {
                    self.watch_downloads_online();
                }
                self.show_downloaded();
                self.show_download_progress();
                self.refresh_downloads_page();
            }
            Err((track, error)) => {
                log::warn!("couldn't download {} ({}): {error}", track.title, track.id);
                let empty = {
                    let mut state = self.state.borrow_mut();
                    if let Some(popped) = state.download_queue.pop_front() {
                        self.download_queued_ids.borrow_mut().remove(&popped.id);
                    }
                    if !state.downloads.contains(&track.id) {
                        record_download_failure(&mut state.download_failed, track, error);
                    }
                    let empty = state.download_queue.is_empty();
                    if empty {
                        state.download_page = None;
                    }
                    empty
                };
                if empty && self.downloads_dirty.get() {
                    self.save_downloads_async();
                }
                self.show_downloaded();
                self.show_download_progress();
                self.refresh_downloads_page();
                self.download_next();
            }
        }
    }

    /// Queues a batch of selected tracks for offline download.
    pub(in crate::app) fn download_tracks_batch(self: &Rc<Self>, tracks: Vec<Track>) {
        if !tracks.is_empty() {
            self.download(tracks);
        }
    }

    pub(in crate::app) fn remove_download(self: &Rc<Self>, id: &str) {
        let removed = {
            let mut state = self.state.borrow_mut();
            // Its file is going, so it's prefetched afresh.
            state.playback.prefetched.remove(id);
            state.downloads.remove(id)
        };
        if removed {
            self.drop_download_lyrics(id);
            self.downloads_changed();
        }
    }

    /// Removes multiple downloaded tracks in one save and UI refresh.
    pub(in crate::app) fn remove_downloads_batch(self: &Rc<Self>, ids: &[String]) {
        let mut removed = Vec::new();
        let mut taken = Vec::new();
        {
            let mut state = self.state.borrow_mut();
            for id in ids {
                state.playback.prefetched.remove(id.as_str());
                if let Some(saved) = state.downloads.take(id) {
                    taken.push(saved);
                    removed.push(id.clone());
                }
            }
            if removed.is_empty() {
                return;
            }
            state.removing_downloads += 1;
        }
        // A big batch deletes many files, so not on the UI thread. Files are
        // named by id, so a re-download waits for the delete to finish.
        let delete = self
            .rt
            .spawn_blocking(move || taken.iter().for_each(Saved::remove_files));
        self.spawn(delete, |app, _| {
            app.state.borrow_mut().removing_downloads -= 1;
            app.download_next();
        });
        for id in &removed {
            self.drop_download_lyrics(id);
        }
        self.downloads_changed();
        self.toast(trn!(
            "Removed {n} download",
            "Removed {n} downloads",
            removed.len() as u64
        ));
    }

    /// Reads a held index again, then runs `then` should it open now; a toast if not,
    /// as anything downloaded meanwhile could never be saved into it.
    fn reread_downloads(self: &Rc<Self>, then: impl FnOnce(&Rc<Self>) + 'static) {
        let read = self.rt.spawn_blocking(Downloads::reread);
        self.spawn(read, move |app, read| {
            // Another reread may have taken it meanwhile.
            if downloads::held() {
                let Ok(Some(read)) = read else {
                    return app.toast(tr!(
                        "Couldn't read your downloads list. Try again in a moment."
                    ));
                };
                app.state.borrow_mut().downloads.adopt(read);
                app.downloads_changed();
            }
            then(app);
        });
    }

    /// Deletes every download, and the files a set-aside index left behind. The song
    /// downloading is cancelled and spared, staying downloaded should it finish first.
    pub(in crate::app) fn remove_all_downloads(self: &Rc<Self>) {
        // Its songs are unknown till it reads, so every file would look orphaned.
        if downloads::held() {
            return self.reread_downloads(Self::remove_all_downloads);
        }
        // A linked folder is refused before anything's forgotten, so the list stays whole.
        if let Err(e) = downloads::sweepable() {
            log::warn!("could not remove every download: {e}");
            return self.toast(tr!("Couldn't remove every download"));
        }
        self.downloads_save_timer.stop();
        let (keep, taken, saved) = {
            let mut state = self.state.borrow_mut();
            let keep = state.downloading.as_ref().map(|(id, _)| id.clone());
            let taken = state.downloads.take_all();
            // Saved empty before any file goes, so it never names a deleted one.
            let ticket = DOWNLOADS_SAVES.ticket();
            let saved = DOWNLOADS_SAVES.save_with(ticket, || state.downloads.save());
            if saved {
                self.downloads_dirty.set(false);
                self.downloads_pending_ticket.set(ticket);
                self.downloads_saved_ticket
                    .fetch_max(ticket, Ordering::Release);
            }
            (keep, taken, saved)
        };
        if !saved {
            self.state.borrow_mut().downloads.restore(taken);
            return self.toast(tr!("Couldn't remove every download"));
        }
        self.drop_download_queue();
        for track in taken.iter() {
            self.state
                .borrow_mut()
                .playback
                .prefetched
                .remove(track.id.as_str());
            self.drop_download_lyrics(&track.id);
        }
        self.show_download_progress();
        self.show_downloaded();
        self.refresh_downloads_page();
        self.state.borrow_mut().removing_downloads += 1;
        let sweep = self
            .rt
            .spawn_blocking(move || downloads::sweep(keep.as_deref()));
        self.spawn(sweep, |app, swept| {
            let swept = swept.unwrap_or_else(|_| Err(std::io::Error::other("the sweep stopped")));
            {
                let mut state = app.state.borrow_mut();
                state.removing_downloads -= 1;
                state.downloads.set_leftovers(swept.is_err());
            }
            match swept {
                Ok(()) => app.toast(tr!("Removed all downloads")),
                Err(e) => {
                    log::warn!("could not remove every download: {e}");
                    app.toast(tr!("Couldn't remove every download"));
                }
            }
            app.refresh_downloads_page();
            app.download_next();
        });
    }

    fn save_downloads_async(&self) {
        self.downloads_save_timer.stop();
        self.downloads_dirty.set(false);
        let Some(bytes) = self.state.borrow().downloads.index_bytes() else {
            return;
        };
        let ticket = DOWNLOADS_SAVES.ticket();
        self.downloads_pending_ticket.set(ticket);
        let saved_ticket = Arc::clone(&self.downloads_saved_ticket);
        self.rt.spawn_blocking(move || {
            if DOWNLOADS_SAVES.save_with(ticket, || downloads::save_index(&bytes)) {
                saved_ticket.fetch_max(ticket, Ordering::Release);
            }
        });
    }

    fn schedule_downloads_save(self: &Rc<Self>, debounce: bool) {
        if !debounce {
            self.save_downloads_async();
            return;
        }
        self.downloads_dirty.set(true);
        if !self.downloads_save_timer.running() {
            self.after(&self.downloads_save_timer, DOWNLOADS_SAVE_DEBOUNCE, |app| {
                if app.downloads_dirty.get() {
                    app.save_downloads_async();
                }
            });
        }
    }

    /// Flushes any debounced or in-flight `downloads.json` write synchronously, on exit.
    pub(in crate::app) fn flush_downloads_now(&self) {
        self.downloads_save_timer.stop();
        let pending = self.downloads_saved_ticket.load(Ordering::Acquire)
            < self.downloads_pending_ticket.get();
        if !self.downloads_dirty.get() && !pending {
            return;
        }
        let ticket = DOWNLOADS_SAVES.ticket();
        let saved = DOWNLOADS_SAVES.save_with(ticket, || self.state.borrow().downloads.save());
        if saved {
            self.downloads_dirty.set(false);
            self.downloads_pending_ticket.set(ticket);
            self.downloads_saved_ticket
                .fetch_max(ticket, Ordering::Release);
        }
    }

    /// Saves the index off the UI thread (debounced mid-batch) and refreshes download badges.
    fn downloads_changed(self: &Rc<Self>) {
        self.downloads_changed_with(false);
    }

    fn downloads_changed_with(self: &Rc<Self>, immediate_save: bool) {
        let debounce = !immediate_save && !self.state.borrow().download_queue.is_empty();
        self.schedule_downloads_save(debounce);
        self.show_downloaded();
        self.refresh_downloads_page();
    }

    /// Marks the rows and the playing song as downloaded, failed or not, after one changed.
    fn show_downloaded(&self) {
        let state = self.state.borrow();
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        api.set_playing_downloaded(state.downloads.contains(&api.get_playing_id()));
        api.set_downloads_revision(api.get_downloads_revision().wrapping_add(1));
        if !ui.get_page_loading()
            && ui.get_page_error().is_empty()
            && state.page.header.is_some()
            && self.find_row(RowKind::Header).is_some()
        {
            let header = state.page.header_tracks();
            let all = !header.is_empty() && header.iter().all(|t| state.downloads.contains(&t.id));
            let incomplete = page_download_incomplete_with_queued(
                &state,
                &state.route,
                header,
                &self.download_queued_ids.borrow(),
            );
            let hdr = ui.global::<PageHeaderState>();
            if hdr.get_downloaded() != all {
                hdr.set_downloaded(all);
            }
            if hdr.get_download_incomplete() != incomplete {
                hdr.set_download_incomplete(incomplete);
            }
        }
        let base = self.rows();
        sync_rows_downloaded(&base, &state);
        let displayed = self.displayed_rows();
        if !Rc::ptr_eq(&base, &displayed) {
            sync_rows_downloaded(&displayed, &state);
        }
    }

    pub(in crate::app) fn show_downloads(self: &Rc<Self>) {
        let cache = AudioCache::default();
        if let Some(cached_ids) = cache.ready_complete_ids() {
            self.show_downloads_with(&cached_ids);
            return;
        }
        // Startup sweep hasn't finished yet, so show permanent downloads now and fill cached ones off-thread.
        self.show_downloads_with(&HashSet::new());
        let generation = self.state.borrow().page_generation;
        let scan = self.rt.spawn_blocking(move || cache.complete_ids());
        self.spawn(scan, move |app, result| {
            let Ok(cached_ids) = result else { return };
            let still_here = {
                let state = app.state.borrow();
                state.route == Route::Downloads && state.page_generation == generation
            };
            if still_here && !cached_ids.is_empty() {
                app.prepare_reshow();
                app.show_downloads_with(&cached_ids);
            }
        });
    }

    fn show_downloads_with(self: &Rc<Self>, cached_ids: &HashSet<String>) {
        let page = {
            let state = self.state.borrow();
            let batching =
                download_count(state.download_total, state.download_queue.len()).is_some();
            downloads_page(
                state.downloads.tracks(),
                visible_failed_downloads(&state),
                state.history.heard(),
                cached_ids,
                batching || state.downloads.removable(),
            )
        };
        self.show_or_empty(page, tr!("Songs you download will show up here."));
    }

    /// Shows the Downloads page again where it was scrolled, should it be open.
    fn refresh_downloads_page(self: &Rc<Self>) {
        if self.state.borrow().route != Route::Downloads {
            return;
        }
        self.prepare_reshow();
        self.show_downloads();
    }

    /// Lists the folders' music, reading only files new since the last time.
    pub(in crate::app) fn load_local_files(self: &Rc<Self>, generation: u64) {
        if self.state.borrow().settings.local_folders.is_empty() {
            self.show_or_empty(None, tr!("Add a folder of your music to play it here."));
            return;
        }
        let library = Arc::clone(&self.local);
        let scan = self.rt.spawn_blocking(move || scan_library(&library));
        self.spawn(scan, move |app, scanned| {
            if app.state.borrow().page_generation == generation {
                let (tracks, revision) = scanned.unwrap_or_default();
                app.show_local_files(tracks, revision);
            }
        });
    }

    fn show_local_files(self: &Rc<Self>, tracks: Vec<Track>, revision: u64) {
        self.local_shown.set(revision);
        let page = track_list_page(tr!("On this PC"), tr!("Local files"), tracks);
        self.show_or_empty(page, tr!("No music was found in your folders."));
    }

    fn next_own_flacs_generation(&self) -> u64 {
        let next = self.own_flacs_generation.get().wrapping_add(1);
        self.own_flacs_generation.set(next);
        next
    }

    /// Installs freshly built local FLAC matches and re-queues the next track if its file changed.
    fn apply_own_flacs(self: &Rc<Self>, flacs: Option<(u64, Arc<local::Matches>)>) {
        if flacs.is_some() && self.state.borrow().settings.own_flacs {
            let old = self.own_flacs.replace(flacs);
            self.own_flacs_failed.borrow_mut().clear();
            self.embedded_cover_checked.borrow_mut().clear();
            let differs = (self.state.borrow().queue.peek_next()).is_some_and(|next| {
                let new = self.own_flacs.borrow();
                let was = old.as_ref().and_then(|(_, m)| m.find(next));
                was != new.as_ref().and_then(|(_, m)| m.find(next))
            });
            if differs {
                self.unqueue_next();
            }
        }
    }

    /// Rebuilds `own_flacs` from the in-memory scan with current manual match overrides.
    pub(in crate::app) fn reload_own_flacs_with_overrides(self: &Rc<Self>) {
        let matches_gen = self.next_own_flacs_generation();
        let overrides = {
            let state = self.state.borrow();
            if !state.settings.own_flacs || state.settings.local_folders.is_empty() {
                drop(state);
                self.own_flacs.take();
                return;
            }
            state.local_matches.clone()
        };
        // Mark the cached revision dirty so a concurrent folder scan still rebuilds with these overrides.
        if let Some((revision, _)) = self.own_flacs.borrow_mut().as_mut() {
            *revision = u64::MAX;
        }
        let library = Arc::clone(&self.local);
        let rebuild = self.rt.spawn_blocking(move || {
            let mut library = library.lock().unwrap_or_else(PoisonError::into_inner);
            let library = library.get_or_insert_with(local::Library::load);
            (
                library.revision(),
                Arc::new(local::Matches::with_overrides(library, &overrides)),
            )
        });
        self.spawn(rebuild, move |app, result| {
            if app.own_flacs_generation.get() != matches_gen {
                return;
            }
            if let Ok(flacs) = result {
                app.apply_own_flacs(Some(flacs));
            }
        });
    }

    /// After files in the folders came, went or changed, as at the start:
    /// songs whose files have gone leave the queue, and Local files is read
    /// again should it be open, as are the FLAC files songs play from. One
    /// check runs at a time, and changes meanwhile bring one more.
    pub(in crate::app) fn local_files_changed(self: &Rc<Self>) {
        let matching = {
            let settings = &self.state.borrow().settings;
            settings.own_flacs && !settings.local_folders.is_empty()
        };
        if !matching {
            self.next_own_flacs_generation();
            self.own_flacs.take();
        }
        if self.local_check.get().is_some() {
            self.local_check.set(Some(true));
            return;
        }
        let (paths, scan, shown, generation, overrides) = {
            let state = self.state.borrow();
            let paths: HashSet<String> = (state.queue.items())
                .filter(|t| t.is_local())
                .map(|t| t.id.clone())
                .collect();
            let shown =
                state.route == Route::LocalFiles && !state.settings.local_folders.is_empty();
            let scan = (matching || shown).then(|| Arc::clone(&self.local));
            let overrides = matching.then(|| state.local_matches.clone());
            (paths, scan, shown, state.page_generation, overrides)
        };
        if paths.is_empty() && scan.is_none() {
            return;
        }
        let matches_gen = matching.then(|| self.next_own_flacs_generation());
        // Read again only once the library changed.
        let read = (self.own_flacs.borrow().as_ref()).map(|(revision, _)| *revision);
        self.local_check.set(Some(false));
        let check = self.rt.spawn_blocking(move || {
            let (scanned, flacs) = if let Some(library) = scan {
                let mut guard = library.lock().unwrap_or_else(PoisonError::into_inner);
                let lib = guard.get_or_insert_with(local::Library::load);
                let (tracks, changed) = lib.scan(&local::folders());
                if changed {
                    lib.save();
                }
                let revision = lib.revision();
                // Drop discarded track clones immediately off the UI thread when Local files isn't open.
                let scanned = if shown {
                    Some((tracks, revision))
                } else {
                    drop(tracks);
                    None
                };
                let flacs = overrides.and_then(|overrides| {
                    (read != Some(revision)).then(|| {
                        (
                            revision,
                            Arc::new(local::Matches::with_overrides(lib, &overrides)),
                        )
                    })
                });
                (scanned, flacs)
            } else {
                (None, None)
            };
            (local::gone(paths), scanned, flacs)
        });
        self.spawn(check, move |app, result| {
            let again = app.local_check.take() == Some(true);
            if let Ok((gone, scanned, flacs)) = result {
                if matches_gen == Some(app.own_flacs_generation.get()) {
                    app.apply_own_flacs(flacs);
                }
                if !gone.is_empty() {
                    app.remove_gone(&gone);
                }
                if let Some((tracks, revision)) = scanned.filter(|_| shown)
                    && revision != app.local_shown.get()
                    && app.state.borrow().page_generation == generation
                {
                    let ui = app.ui();
                    {
                        let mut state = app.state.borrow_mut();
                        // A page still loading takes this as its first list, so its
                        // scroll, as Back gives, stands.
                        if !ui.get_page_loading() {
                            state.restore_scroll = Some(ui.get_page_scroll());
                        }
                        // Rows move, so art still on its way to their old places is
                        // dropped, as is a first list now older than this.
                        state.page_generation += 1;
                    }
                    app.show_local_files(tracks, revision);
                }
            }
            if again {
                app.local_files_changed();
            }
        });
    }

    /// One playing moves on to the next; one paused or not yet started stays,
    /// and plays on from what it read, as its file is still open, or fails to start.
    fn remove_gone(self: &Rc<Self>, gone: &HashSet<String>) {
        let (rows, current) = {
            let state = self.state.borrow();
            let rows = (state.queue.items().enumerate())
                .filter(|(_, t)| gone.contains(&t.id))
                .map(|(i, _)| i)
                .collect();
            let current = state.queue.current().is_some_and(|t| gone.contains(&t.id));
            (rows, current)
        };
        // All but the current go first, so what it moves on to is still there.
        self.queue_remove(rows);
        if !current || !self.ui().global::<ApiGlobal>().get_is_playing() {
            return;
        }
        let (old, moved) = {
            let mut state = self.state.borrow_mut();
            let old = state.queue.current_index();
            let moved = state.queue.advance(true).is_some() && state.queue.current_index() != old;
            (old, moved)
        };
        if moved {
            self.queue_remove(old.into_iter().collect());
            self.start_current();
        } else {
            // Last in the queue, it stops and stays shown, as one that failed to play.
            self.stop();
        }
    }

    /// Asks for a folder of music to add, and shows Local files with it.
    pub(in crate::app) fn add_folder(self: &Rc<Self>) {
        self.pick(Pick::Folder, |folder| folder, Self::folder_added);
    }

    fn folder_added(self: &Rc<Self>, folder: PathBuf) {
        if !self.state.borrow().settings.local_folders.contains(&folder) {
            self.update_settings(|s| s.local_folders.push(folder));
            self.show_folders();
            self.local_files_changed();
        }
        self.show_fresh(Route::LocalFiles);
    }

    pub(in crate::app) fn remove_folder(self: &Rc<Self>, index: usize) {
        if index >= self.state.borrow().settings.local_folders.len() {
            return;
        }
        self.update_settings(|s| {
            s.local_folders.remove(index);
        });
        self.show_folders();
        self.local_files_changed();
        if self.state.borrow().route == Route::LocalFiles {
            self.reload();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::History;

    fn song(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            ..Default::default()
        }
    }

    #[test]
    fn downloads_page_lists_saved_while_playing_newest_heard_first_excluding_downloaded() {
        let mut history = History::default();
        for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"] {
            history.record(&song(id));
            if id != "ccccccccccc" {
                history.mark_heard(id);
            }
        }
        let cached = HashSet::from([
            "bbbbbbbbbbb".to_owned(),
            "ccccccccccc".to_owned(),
            "ddddddddddd".to_owned(),
            "xxxxxxxxxxx".to_owned(),
        ]);

        // only cached songs show under "Saved while playing" with blank download count
        let page = downloads_page(Vec::new(), Vec::new(), history.heard(), &cached, false).unwrap();
        assert_eq!(page.header.as_ref().unwrap().meta, "");
        assert_eq!(page.sections.len(), 1);
        assert_eq!(page.sections[0].title(), "Saved while playing");
        let ids: Vec<&str> = page.header_tracks().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["ddddddddddd", "bbbbbbbbbbb"],
            "heard only, newest first, skipping unplayed/skipped"
        );

        // once ddddddddddd is downloaded it leaves "Saved while playing" and leads Downloads
        let both = downloads_page(
            vec![song("ddddddddddd")],
            Vec::new(),
            history.heard(),
            &cached,
            false,
        )
        .unwrap();
        assert_eq!(both.header.as_ref().unwrap().meta, "1 song");
        assert_eq!(both.sections.len(), 2);
        assert_eq!(both.sections[0].title(), "");
        assert_eq!(both.sections[1].title(), "Saved while playing");
        let Section::Tracks { tracks, .. } = &both.sections[1] else {
            panic!("expected tracks section");
        };
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "bbbbbbbbbbb");

        // nothing downloaded, failed, or cached returns None
        assert!(
            downloads_page(
                Vec::new(),
                Vec::new(),
                history.heard(),
                &HashSet::new(),
                false
            )
            .is_none()
        );
        // a batch under way keeps a header for its progress
        let batching = downloads_page(
            Vec::new(),
            Vec::new(),
            history.heard(),
            &HashSet::new(),
            true,
        )
        .unwrap();
        assert!(batching.header.is_some() && batching.sections.is_empty());
    }

    #[test]
    fn downloads_page_orders_downloaded_failed_and_saved_sections() {
        let mut history = History::default();
        history.record(&song("ccccccccccc"));
        history.mark_heard("ccccccccccc");
        let cached = HashSet::from(["ccccccccccc".to_owned()]);

        let page = downloads_page(
            vec![song("aaaaaaaaaaa")],
            vec![song("aaaaaaaaaaa"), song("bbbbbbbbbbb")],
            history.heard(),
            &cached,
            false,
        )
        .unwrap();
        let titles: Vec<&str> = page.sections.iter().map(Section::title).collect();
        assert_eq!(titles, ["", "Couldn't download", "Saved while playing"]);
        let Section::Tracks { tracks, .. } = &page.sections[1] else {
            panic!("expected failed tracks section");
        };
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "bbbbbbbbbbb");

        // failed-only still builds a page so "Couldn't download" is reachable
        let failed_only = downloads_page(
            Vec::new(),
            vec![song("bbbbbbbbbbb")],
            std::iter::empty(),
            &HashSet::new(),
            false,
        )
        .unwrap();
        assert_eq!(failed_only.header.as_ref().unwrap().meta, "");
        assert_eq!(failed_only.sections.len(), 1);
        assert_eq!(failed_only.sections[0].title(), "Couldn't download");
    }

    #[test]
    fn clear_download_failure_hides_until_it_fails_again() {
        let mut failed = HashMap::new();
        let ids = |tracks: Vec<Track>| tracks.into_iter().map(|t| t.id).collect::<Vec<_>>();
        let shown =
            |failed: &HashMap<String, FailedDownload>| failed_tracks(failed, |f| !f.cleared);
        record_download_failure(&mut failed, song("aaaaaaaaaaa"), DownloadError::Unavailable);
        record_download_failure(&mut failed, song("bbbbbbbbbbb"), DownloadError::Refused);

        assert!(!clear_failure(&mut failed, "zzzzzzzzzzz"));
        assert!(clear_failure(&mut failed, "aaaaaaaaaaa"));
        assert!(!clear_failure(&mut failed, "aaaaaaaaaaa"));
        assert_eq!(ids(shown(&failed)), ["bbbbbbbbbbb"]);
        assert_eq!(failed.len(), 2, "cleared track stays in failed for retry");

        // failing again unhides it in its first place, with the new reason
        record_download_failure(&mut failed, song("aaaaaaaaaaa"), DownloadError::NeedsSignIn);
        assert_eq!(ids(shown(&failed)), ["aaaaaaaaaaa", "bbbbbbbbbbb"]);
        assert_eq!(failed["aaaaaaaaaaa"].error, DownloadError::NeedsSignIn);
    }

    #[test]
    fn timed_download_retries_back_off_then_stop() {
        let rests: Vec<_> = (0..=DOWNLOAD_RETRIES).map(download_retry_rest).collect();
        assert_eq!(
            rests,
            [
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(120)),
                Some(Duration::from_secs(240)),
                Some(Duration::from_secs(480)),
                None,
            ]
        );
    }

    #[test]
    fn page_download_incomplete_only_when_every_missing_track_failed_and_none_queued() {
        let tracks = [song("aaaaaaaaaaa"), song("bbbbbbbbbbb")];
        let album = Route::Album("MPREb_test".into());
        let playlist = Route::Playlist("PLtest".into());
        fn dl<'a>(ids: &'a [&'a str]) -> impl Fn(&str) -> bool + 'a {
            move |id: &str| ids.contains(&id)
        }

        assert!(!is_download_incomplete(
            &Route::Downloads,
            &tracks,
            dl(&["aaaaaaaaaaa"]),
            dl(&["bbbbbbbbbbb"]),
            dl(&[]),
        ));
        assert!(!is_download_incomplete(
            &album,
            &[],
            dl(&[]),
            dl(&[]),
            dl(&[]),
        ));
        assert!(!is_download_incomplete(
            &album,
            &tracks,
            dl(&["aaaaaaaaaaa", "bbbbbbbbbbb"]),
            dl(&[]),
            dl(&[]),
        ));
        assert!(is_download_incomplete(
            &album,
            &tracks,
            dl(&["aaaaaaaaaaa"]),
            dl(&["bbbbbbbbbbb"]),
            dl(&[]),
        ));
        assert!(is_download_incomplete(
            &playlist,
            &tracks,
            dl(&[]),
            dl(&["aaaaaaaaaaa", "bbbbbbbbbbb"]),
            dl(&[]),
        ));
        assert!(!is_download_incomplete(
            &album,
            &tracks,
            dl(&["aaaaaaaaaaa"]),
            dl(&["bbbbbbbbbbb"]),
            dl(&["bbbbbbbbbbb"]),
        ));
        assert!(!is_download_incomplete(
            &album,
            &tracks,
            dl(&[]),
            dl(&["bbbbbbbbbbb"]),
            dl(&[]),
        ));
    }

    #[test]
    fn can_remove_saved_rejects_current_and_invalid_ids() {
        let id = "dQw4w9WgXcQ";
        assert!(!can_remove_saved("../evil", false));
        assert!(!can_remove_saved("", false));
        assert!(!can_remove_saved(id, true));
        assert!(can_remove_saved(id, false));
    }

    #[test]
    fn sync_rows_downloaded_sets_failed_everywhere_and_scopes_error_to_failed_section() {
        let make_track = |id: &str, error: &str| TrackItem {
            id: id.into(),
            download_error: error.into(),
            ..Default::default()
        };
        let shelf_tracks = slint::ModelRc::new(VecModel::from(vec![make_track("b", "stale")]));
        let rows = VecModel::from(vec![
            RowItem {
                kind: RowKind::Header,
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Columns,
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Track,
                track: make_track("a", "stale"),
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Title,
                retry_downloads: true,
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Track,
                track: make_track("b", ""),
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Title,
                retry_downloads: false,
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Track,
                track: make_track("b", "stale"),
                ..Default::default()
            },
            RowItem {
                kind: RowKind::Songs,
                tracks: shelf_tracks.clone(),
                ..Default::default()
            },
        ]);

        let is_dl = |id: &str| id == "a";
        let status = |id: &str, show_error: bool| {
            let reason = (id == "b").then_some("Refused by YouTube");
            (reason.is_some(), reason.filter(|_| show_error))
        };

        sync_rows_downloaded_with(&rows, true, is_dl, status);
        let dl_row = rows.row_data(2).unwrap().track;
        assert!(dl_row.downloaded && !dl_row.download_failed && dl_row.download_error.is_empty());
        let failed_row = rows.row_data(4).unwrap().track;
        assert!(
            !failed_row.downloaded
                && failed_row.download_failed
                && failed_row.download_error == "Refused by YouTube"
        );
        let saved_row = rows.row_data(6).unwrap().track;
        assert!(
            !saved_row.downloaded
                && saved_row.download_failed
                && saved_row.download_error.is_empty()
        );
        let shelf_row = shelf_tracks.row_data(0).unwrap();
        assert!(
            !shelf_row.downloaded
                && shelf_row.download_failed
                && shelf_row.download_error.is_empty()
        );

        // off the Downloads route, even a retry-flagged title never populates download_error
        sync_rows_downloaded_with(&rows, false, is_dl, status);
        let non_dl_row = rows.row_data(4).unwrap().track;
        assert!(non_dl_row.download_failed && non_dl_row.download_error.is_empty());
    }

    #[test]
    fn wait_downloads_online_wakes_on_windows_or_the_rest() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // without a rest it waits on Windows alone
            let notify = Arc::new(tokio::sync::Notify::new());
            let n = Arc::clone(&notify);
            let mut task = tokio::spawn(wait_downloads_online(
                Some(async move { n.notified().await }),
                None,
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(60), &mut task)
                    .await
                    .is_err()
            );
            notify.notify_one();
            let back = tokio::time::timeout(Duration::from_millis(200), task)
                .await
                .expect("wakes once online")
                .unwrap();
            assert!(back);

            // a silent watcher gives way to the rest
            let back = tokio::time::timeout(
                Duration::from_millis(200),
                wait_downloads_online(
                    Some(std::future::pending::<()>()),
                    Some(Duration::from_millis(20)),
                ),
            )
            .await
            .expect("the rest ends it");
            assert!(!back);

            // with no watcher it sleeps the rest
            let back = tokio::time::timeout(
                Duration::from_millis(200),
                wait_downloads_online(
                    None::<std::future::Pending<()>>,
                    Some(Duration::from_millis(20)),
                ),
            )
            .await
            .expect("the rest ends it");
            assert!(!back);
        });
    }

    #[test]
    fn counts_a_batch_from_the_song_downloading() {
        assert_eq!(download_count(12, 12), Some((1, 12)));
        assert_eq!(download_count(12, 1), Some((12, 12)));
        assert_eq!(download_count(1, 1), None, "a lone song isn't a batch");
        assert_eq!(download_count(12, 0), None, "all done");
    }
}
