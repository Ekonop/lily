//! Uploading song files to YouTube Music and deleting uploads: once YouTube
//! deletes a song or album it leaves the lists holding it, and an album's page closes.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use slint::ComponentHandle;
use tokio::sync::Notify;

use super::playlist_edit::{recount, songs};
use crate::app::{App, s};
use crate::i18n::tr;
use crate::{
    Api as ApiGlobal, AppWindow, UploadBanner,
    api::{self, CardKind, Page, Route, Section, Track, UPLOADED_ALBUM, UPLOADED_SONG, UploadList},
    platform::file_dialog::Pick,
};

/// YouTube takes roughly ten seconds to index freshly uploaded songs.
const UPLOADS_LISTED_AFTER: Duration = Duration::from_secs(10);

/// Progress snapshot for an active upload batch shown in the upload banner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app) struct UploadProgress {
    pub uploaded: usize,
    pub total: usize,
    pub current_name: String,
    pub current_pct: u8,
    pub running: bool,
}

fn banner_label(progress: &UploadProgress) -> String {
    if !progress.running || progress.total == 0 {
        return String::new();
    }
    let current = (progress.uploaded + 1).min(progress.total);
    if progress.current_name.is_empty() {
        tr!("Uploading {} of {}", current, progress.total)
    } else {
        tr!(
            "Uploading {} of {} \u{2014} {}",
            current,
            progress.total,
            progress.current_name
        )
    }
}

fn banner_progress(progress: &UploadProgress) -> f32 {
    if !progress.running || progress.total == 0 {
        return 0.0;
    }
    let done = progress.uploaded.min(progress.total) as f32;
    let partial = if progress.uploaded < progress.total {
        f32::from(progress.current_pct.min(100)) / 100.0
    } else {
        0.0
    };
    ((done + partial) / progress.total as f32).clamp(0.0, 1.0)
}

fn apply_upload_banner(ui: &AppWindow, progress: &UploadProgress) {
    let banner = ui.global::<UploadBanner>();
    banner.set_running(progress.running);
    banner.set_label(banner_label(progress).into());
    banner.set_progress(banner_progress(progress));
}

#[derive(Default)]
struct UploadState {
    batch_id: u64,
    progress: UploadProgress,
    cancel: Option<Arc<AtomicBool>>,
    notify: Option<Arc<Notify>>,
}

thread_local! {
    /// Active song upload batch on the UI thread, so leaving an uploads page keeps Cancel working.
    static UPLOAD: RefCell<UploadState> = RefCell::default();
}

fn file_display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Splits candidate upload paths into valid files and `(filename, error)` rejections. Blocking.
pub(in crate::app) fn filter_upload_files(
    paths: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<(String, String)>) {
    let mut valid = Vec::with_capacity(paths.len());
    let mut rejected = Vec::new();
    for path in paths {
        let name = file_display_name(&path);
        if let Err(err) = api::check_upload_type(&path) {
            rejected.push((name, err));
            continue;
        }
        let meta = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => {
                rejected.push((name, tr!("That isn't a song file.").to_owned()));
                continue;
            }
            Err(e) => {
                rejected.push((name, e.to_string()));
                continue;
            }
        };
        match api::check_upload_size(meta.len()) {
            Ok(_) => valid.push(path),
            Err(err) => rejected.push((name, err)),
        }
    }
    (valid, rejected)
}

/// Updates an uploaded album's trailing song count and duration while keeping any year prefix.
fn reword_album(page: &mut Page, old_tail: &str, taken: usize) {
    let count = page
        .header
        .as_ref()
        .and_then(|h| h.count)
        .map(|n| n.saturating_sub(taken as u64));
    let new_tail = api::playlist_meta(count, page.header_tracks(), page.more.is_none());
    let Some(header) = page.header.as_mut() else {
        return;
    };
    if old_tail.is_empty() || header.meta.is_empty() {
        return;
    }
    if let Some(prefix) = header.meta.strip_suffix(old_tail) {
        header.meta = if new_tail.is_empty() {
            prefix.trim_end_matches(" \u{2022} ").to_owned()
        } else {
            format!("{prefix}{new_tail}")
        };
        if header.count.is_some() {
            header.count = count;
        }
    }
}

/// Takes the songs `gone` picks out of `route`'s page, answering the first
/// and where it was, and updates the header's song count and length.
fn take_songs(
    route: &Route,
    page: &mut Page,
    gone: impl Fn(&Track) -> bool,
) -> Option<(usize, Track)> {
    let old_tail = matches!(route, Route::Album(_)).then(|| {
        let count = page.header.as_ref().and_then(|h| h.count);
        api::playlist_meta(count, page.header_tracks(), page.more.is_none())
    });
    let tracks = songs(page)?;
    let at = tracks.iter().position(&gone)?;
    let first = tracks.remove(at);
    let before = tracks.len();
    tracks.retain(|t| !gone(t));
    let taken = 1 + before - tracks.len();
    if let Some(old_tail) = old_tail {
        reword_album(page, &old_tail, taken);
    } else {
        recount(page, -(taken as i64));
    }
    Some((at, first))
}

/// Takes the uploaded album `id`'s card out of a list of them, saying
/// whether it held it.
fn take_card(page: &mut Page, id: &str) -> bool {
    let Some(Section::Cards { cards, .. }) = page.sections.first_mut() else {
        return false;
    };
    let held = cards.len();
    cards.retain(|c| c.id != id);
    cards.len() < held
}

impl App {
    /// Current upload batch progress snapshot for UI banners.
    pub(in crate::app) fn upload_progress(&self) -> UploadProgress {
        UPLOAD.with_borrow(|state| state.progress.clone())
    }

    fn sync_upload_banner(&self) {
        let progress = self.upload_progress();
        apply_upload_banner(&self.ui(), &progress);
    }

    /// Whether an upload may start, saying so should a brand channel be why not.
    fn allow_upload(self: &Rc<Self>) -> bool {
        if !self.state.borrow().signed_in || UPLOAD.with_borrow(|state| state.progress.running) {
            return false;
        }
        if self.api.is_brand_channel() {
            self.toast(tr!("Switch to your own channel to upload songs."));
            return false;
        }
        true
    }

    /// Opens a multi-file audio picker and uploads the chosen songs.
    pub(in crate::app) fn pick_and_upload_songs(self: &Rc<Self>) {
        if !self.allow_upload() {
            return;
        }
        self.pick_many(Pick::AudioFiles, std::convert::identity, Self::upload_files);
    }

    /// Cancels an active song upload batch; files already sent still trigger the delayed refresh.
    pub(in crate::app) fn cancel_upload(&self) {
        UPLOAD.with_borrow_mut(|state| {
            if let Some(cancel) = state.cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            if let Some(notify) = state.notify.take() {
                notify.notify_one();
            }
            state.batch_id = state.batch_id.wrapping_add(1);
            state.progress = UploadProgress::default();
        });
        self.sync_upload_banner();
    }

    /// Validates and uploads song files sequentially off Tokio, then schedules a delayed refresh.
    pub(in crate::app) fn upload_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() || !self.allow_upload() {
            return;
        }
        let account = self.state.borrow().account;
        let cancel = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let first_name = file_display_name(&paths[0]);
        let batch_id = UPLOAD.with_borrow_mut(|state| {
            if state.progress.running {
                return None;
            }
            state.batch_id = state.batch_id.wrapping_add(1);
            state.progress = UploadProgress {
                uploaded: 0,
                total: paths.len(),
                current_name: first_name,
                current_pct: 0,
                running: true,
            };
            state.cancel = Some(Arc::clone(&cancel));
            state.notify = Some(Arc::clone(&notify));
            Some(state.batch_id)
        });
        let Some(batch_id) = batch_id else {
            return;
        };
        self.sync_upload_banner();

        let api = self.api.clone();
        let weak_ui = self.ui.clone();
        self.spawn(
            async move {
                let filtered = tokio::select! {
                    biased;
                    () = notify.notified() => return (0usize, true, None),
                    res = tokio::task::spawn_blocking(move || filter_upload_files(paths)) => {
                        match res {
                            Ok(pair) => pair,
                            Err(_) => return (0, false, Some((String::new(), "upload stopped".into()))),
                        }
                    }
                };
                let (valid, rejected) = filtered;
                let first_rejected = rejected.into_iter().next();
                let total = valid.len();
                let ui_total = weak_ui.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let snapshot = UPLOAD.with_borrow_mut(|state| {
                        if state.batch_id != batch_id {
                            return None;
                        }
                        state.progress.total = total;
                        if total == 0 {
                            state.progress.running = false;
                        }
                        Some(state.progress.clone())
                    });
                    if let (Some(progress), Some(ui)) = (snapshot, ui_total.upgrade()) {
                        apply_upload_banner(&ui, &progress);
                    }
                });

                let mut sent = 0usize;
                let mut cancelled = false;
                let mut failure = None;
                for (index, path) in valid.into_iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                        break;
                    }
                    let name = file_display_name(&path);
                    let shown_name = name.clone();
                    let ui_start = weak_ui.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let snapshot = UPLOAD.with_borrow_mut(|state| {
                            if state.batch_id != batch_id {
                                return None;
                            }
                            state.progress.uploaded = index;
                            state.progress.current_name = shown_name;
                            state.progress.current_pct = 0;
                            Some(state.progress.clone())
                        });
                        if let (Some(progress), Some(ui)) = (snapshot, ui_start.upgrade()) {
                            apply_upload_banner(&ui, &progress);
                        }
                    });
                    let progress_cancel = Arc::clone(&cancel);
                    let ui_pct = weak_ui.clone();
                    let outcome = tokio::select! {
                        biased;
                        () = notify.notified() => {
                            cancelled = true;
                            break;
                        }
                        res = api.upload_file(path, progress_cancel, move |pct| {
                            let ui_pct = ui_pct.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                let snapshot = UPLOAD.with_borrow_mut(|state| {
                                    if state.batch_id == batch_id
                                        && state.progress.uploaded == index
                                        && pct > state.progress.current_pct
                                    {
                                        state.progress.current_pct = pct;
                                        Some(state.progress.clone())
                                    } else {
                                        None
                                    }
                                });
                                if let (Some(progress), Some(ui)) = (snapshot, ui_pct.upgrade()) {
                                    apply_upload_banner(&ui, &progress);
                                }
                            });
                        }) => res,
                    };
                    match outcome {
                        Ok(()) => {
                            sent += 1;
                            let ui_done = weak_ui.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                let snapshot = UPLOAD.with_borrow_mut(|state| {
                                    if state.batch_id != batch_id {
                                        return None;
                                    }
                                    state.progress.uploaded = index;
                                    state.progress.current_pct = 100;
                                    Some(state.progress.clone())
                                });
                                if let (Some(progress), Some(ui)) = (snapshot, ui_done.upgrade()) {
                                    apply_upload_banner(&ui, &progress);
                                }
                            });
                        }
                        Err(_) if cancel.load(Ordering::Relaxed) => {
                            cancelled = true;
                            break;
                        }
                        Err(err) => {
                            if failure.is_none() {
                                failure = Some((name, err));
                            }
                        }
                    }
                }
                (sent, cancelled, failure.or(first_rejected))
            },
            move |app, (sent, cancelled, failure)| {
                UPLOAD.with_borrow_mut(|state| {
                    if state.batch_id == batch_id {
                        state.cancel = None;
                        state.notify = None;
                        state.progress = UploadProgress::default();
                    }
                });
                app.sync_upload_banner();
                if let Some((name, err)) = failure {
                    if name.is_empty() {
                        app.toast(tr!("Couldn't upload the songs"));
                    } else {
                        app.toast(tr!("Couldn't upload \u{201c}{}\u{201d}: {}", name, err));
                    }
                } else if !cancelled && sent > 0 {
                    app.toast(tr!(
                        "Uploaded. Songs show up once YouTube has processed them."
                    ));
                }
                if sent > 0 {
                    app.schedule_uploads_refresh(account);
                }
            },
        );
    }

    /// Forgets cached Uploads pages after YouTube finishes indexing newly uploaded tracks.
    fn schedule_uploads_refresh(self: &Rc<Self>, account: u64) {
        self.spawn(
            async move {
                tokio::time::sleep(UPLOADS_LISTED_AFTER).await;
            },
            move |app, ()| {
                if app.state.borrow().account != account {
                    return;
                }
                for list in [UploadList::Songs, UploadList::Albums, UploadList::Artists] {
                    app.forget_page(&Route::Uploads(list));
                }
                if matches!(app.state.borrow().route, Route::Uploads(_)) {
                    app.reload();
                }
            },
        );
    }

    /// Asks before deleting `track`, an uploaded song's row, or without one
    /// the uploaded album on screen; only while its page, loaded whole, offers it.
    pub(in crate::app) fn ask_delete_upload(self: &Rc<Self>, track: Option<Track>) {
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        let asked = match &track {
            Some(track) if api.get_uploads_shown() => {
                (track.upload_entity()).map(|e| (e.to_owned(), track.title.clone()))
            }
            None if api.get_upload_album() => {
                let state = self.state.borrow();
                let title = state.page.header.as_ref().map(|h| h.title.clone());
                (state.route.upload_entity()).map(|e| (e.to_owned(), title.unwrap_or_default()))
            }
            _ => return,
        };
        let Some((entity, title)) = asked else {
            return self.toast(tr!("Can't delete this upload"));
        };
        ui.set_edit_playlist(s(entity));
        ui.set_edit_title(s(title));
        ui.set_delete_upload_open(true);
    }

    /// Deletes the uploaded song or album `entity`, as the dialog captured
    /// it, so a page left meanwhile doesn't matter.
    pub(in crate::app) fn delete_upload(self: &Rc<Self>, entity: String) {
        let title = self.ui().get_edit_title().to_string();
        let account = {
            let mut state = self.state.borrow_mut();
            // A second delete would be refused as gone.
            if !state.library_edits.insert(entity.clone()) {
                return;
            }
            state.account
        };
        let api = self.edit_api.borrow().pinned();
        let asked = entity.clone();
        self.spawn(
            async move { api.delete_upload(&asked).await },
            move |app, result| {
                app.state.borrow_mut().library_edits.remove(&entity);
                if let Err(e) = result {
                    app.toast(tr!("Couldn't delete \u{201c}{}\u{201d}: {}", title, e));
                    return;
                }
                app.toast(tr!("Deleted \u{201c}{}\u{201d}", title));
                if app.state.borrow().account != account {
                    return;
                }
                if !entity.starts_with(UPLOADED_SONG) {
                    // An album's songs go with it, from every list.
                    let id = format!("{UPLOADED_ALBUM}{entity}");
                    let _ = app.forget_uploads(|t| t.album_id() == Some(id.as_str()), Some(&id));
                    return app.leave_deleted(Route::Album(id));
                }
                let gone = |t: &Track| t.upload_entity() == Some(entity.as_str());
                let (held, shown) = app.forget_uploads(gone, None);
                if let Some((at, _)) = &shown {
                    app.take_row(*at);
                    app.header_changed();
                }
                if let Some(song) = shown.map(|(_, song)| song).or(held) {
                    app.unpin(CardKind::Song, &song.id);
                }
            },
        );
    }

    // Edits cached and shown upload pages in place, returning a removed song and any shown row.
    fn forget_uploads(
        &self,
        gone: impl Fn(&Track) -> bool,
        album: Option<&str>,
    ) -> (Option<Track>, Option<(usize, Track)>) {
        let mut taken = None;
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let current = state.route.clone();
        let routes: Vec<Route> = state
            .page_cache
            .keys()
            .filter(|route| route.is_upload())
            .cloned()
            .collect();
        let mut shown_handled = false;
        let mut shown_taken = None;
        for route in routes {
            *state.page_edits.entry(route.clone()).or_default() += 1;
            let drop_entry = match &route {
                Route::Uploads(UploadList::Artists) => true,
                Route::Uploads(UploadList::Albums) => album.is_none(),
                _ => false,
            };
            if drop_entry {
                state.page_cache.remove(&route);
                continue;
            }
            let is_shown = current == route;
            if is_shown {
                shown_handled = true;
            }
            let mut cached_held = None;
            let (_, given) = state.edit_page_in_place(&route, is_shown, |page| {
                let (held, pair) = match &route {
                    Route::Uploads(UploadList::Albums) => {
                        (album.is_some_and(|id| take_card(page, id)), None)
                    }
                    _ => match take_songs(&route, page, &gone) {
                        Some(pair) => (true, Some(pair)),
                        None => (false, None),
                    },
                };
                if held {
                    // Emptied, it shows as having none.
                    page.sections.retain(|s| !s.is_empty());
                }
                if cached_held.is_none() {
                    cached_held = Some(held);
                    if let Some((_, ref song)) = pair {
                        taken = Some(song.clone());
                    }
                }
                pair
            });
            if is_shown {
                shown_taken = given.flatten();
            }
            if cached_held == Some(true) {
                if let Some((_, at)) = state.page_cache.get_mut(&route) {
                    at.mark_fresh();
                    state.page_stamp_seq += 1;
                    at.version = state.page_stamp_seq;
                }
            } else if state
                .page_cache
                .get(&route)
                .is_some_and(|(page, _)| page.more.is_some())
            {
                // Drop partial pages that may still hold the deleted upload in unloaded rows.
                state.page_cache.remove(&route);
            }
        }
        // If the open upload page wasn't cached, edit `state.page` in place directly.
        if !shown_handled
            && album.is_none()
            && current.is_upload()
            && !matches!(
                current,
                Route::Uploads(UploadList::Artists | UploadList::Albums)
            )
        {
            let (_, given) =
                state.edit_page_in_place(&current, true, |page| take_songs(&current, page, &gone));
            shown_taken = given.flatten();
        }
        (taken, shown_taken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Card, CardLayout, Header, QueueMode};

    fn page(tracks: &[(&str, &str, Option<u32>)], meta: &str) -> Page {
        let tracks = tracks.iter().map(|&(id, album, duration)| Track {
            id: id.into(),
            album: Some((album.into(), String::new())),
            duration,
            ..Default::default()
        });
        Page {
            header: Some(Header {
                meta: meta.into(),
                ..Default::default()
            }),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: tracks.collect(),
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn takes_an_albums_songs_and_recounts_lists_and_uploaded_albums() {
        let songs = [
            ("a1", "A", Some(180)),
            ("b1", "B", Some(240)),
            ("a2", "A", Some(120)),
        ];
        let in_a = |t: &Track| t.album_id() == Some("A");
        let list = Route::Uploads(UploadList::Songs);
        let mut listed = page(&songs, "3 songs • 9 min");
        let (at, first) = take_songs(&list, &mut listed, in_a).unwrap();
        assert_eq!((at, &*first.id), (0, "a1"));
        assert_eq!(listed.header_tracks().len(), 1);
        assert_eq!(listed.header.unwrap().meta, "1 song • 4 min");

        // Uploaded album with a year prefix recounts songs and total time while keeping the year.
        let mut album = page(&songs, "2015 • 3 songs • 9 min");
        take_songs(&Route::Album("A".into()), &mut album, in_a).unwrap();
        assert_eq!(album.header.unwrap().meta, "2015 • 1 song • 4 min");

        // Uploaded album without a year prefix still recounts cleanly.
        let mut bare_album = page(&songs, "3 songs • 9 min");
        take_songs(&Route::Album("A".into()), &mut bare_album, in_a).unwrap();
        assert_eq!(bare_album.header.unwrap().meta, "1 song • 4 min");

        // Partially-loaded uploaded album decrements its total count without leaving a bare year.
        let mut partial = page(&songs, "2015 • 20 songs");
        partial.header.as_mut().unwrap().count = Some(20);
        partial.more = Some(api::More::Search(String::new()));
        take_songs(&Route::Album("A".into()), &mut partial, in_a).unwrap();
        let partial_header = partial.header.unwrap();
        assert_eq!(partial_header.count, Some(18));
        assert_eq!(partial_header.meta, "2015 • 18 songs");

        // Unexpected album meta stays untouched rather than corrupting custom wording.
        let mut custom = page(&songs, "2015 • Custom");
        take_songs(&Route::Album("A".into()), &mut custom, in_a).unwrap();
        assert_eq!(custom.header.unwrap().meta, "2015 • Custom");

        assert!(take_songs(&list, &mut page(&songs, "3 songs • 9 min"), |_| false).is_none());
    }

    #[test]
    fn filters_upload_files() {
        let dir = std::env::temp_dir().join(format!("lily-upload-val-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.flac");
        let empty = dir.join("empty.mp3");
        let bad_ext = dir.join("nope.wav");
        let missing = dir.join("missing.ogg");
        let subdir = dir.join("folder.mp3");
        std::fs::write(&good, [1u8; 32]).unwrap();
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&bad_ext, [1u8; 32]).unwrap();
        std::fs::create_dir(&subdir).unwrap();

        let (valid, rejected) =
            filter_upload_files(vec![good.clone(), empty, bad_ext, missing, subdir]);
        assert_eq!(valid, vec![good]);
        assert_eq!(rejected.len(), 4);
        assert_eq!(rejected[0].0, "empty.mp3");
        assert_eq!(rejected[1].0, "nope.wav");
        assert!(rejected[1].1.contains("FLAC"));
        assert_eq!(rejected[2].0, "missing.ogg");
        assert_eq!(rejected[3].0, "folder.mp3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn takes_an_albums_card() {
        let cards = ["A", "B"].map(|id| Card::bare(CardKind::Album, id, ""));
        let mut albums = Page {
            sections: vec![Section::Cards {
                title: String::new(),
                cards: cards.into(),
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        };
        assert!(take_card(&mut albums, "A") && !take_card(&mut albums, "A"));
        assert_eq!(albums.sections[0].cards().len(), 1);
    }

    #[test]
    fn formats_upload_banner_label_and_monotonic_progress() {
        let idle = UploadProgress::default();
        assert_eq!(banner_label(&idle), "");
        assert_eq!(banner_progress(&idle), 0.0);

        let mid = UploadProgress {
            uploaded: 0,
            total: 3,
            current_name: "song.mp3".into(),
            current_pct: 50,
            running: true,
        };
        assert_eq!(banner_label(&mid), "Uploading 1 of 3 \u{2014} song.mp3");
        assert!((banner_progress(&mid) - (0.5 / 3.0)).abs() < 1e-6);

        let done_first = UploadProgress {
            current_pct: 100,
            ..mid
        };
        assert!((banner_progress(&done_first) - (1.0 / 3.0)).abs() < 1e-6);

        let start_second = UploadProgress {
            uploaded: 1,
            total: 3,
            current_name: "next.flac".into(),
            current_pct: 0,
            running: true,
        };
        assert_eq!(
            banner_label(&start_second),
            "Uploading 2 of 3 \u{2014} next.flac"
        );
        assert!((banner_progress(&start_second) - (1.0 / 3.0)).abs() < 1e-6);

        let done_last = UploadProgress {
            uploaded: 2,
            total: 3,
            current_name: "last.ogg".into(),
            current_pct: 100,
            running: true,
        };
        assert_eq!(banner_progress(&done_last), 1.0);
    }
}
