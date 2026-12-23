use std::{collections::HashSet, rc::Rc};

use slint::{Model, SharedString};

use super::items::track_select_key;
use crate::RowKind;
use crate::api::{self, ArtistRef, Card, CardKind, More, Page, QueueMode, Route, Section, Track};
use crate::app::{
    App, State,
    library::{
        import::ExportFormat,
        offline::page_download_incomplete,
        pins::{find_card, shown_cards},
    },
    playback::DeferredRadio,
    state::{PageStamp, Played, Ratings, leaves_out},
};
use crate::i18n::{tr, trn};
use crate::settings::{self, Episodes, Settings};

// Extracts tracks from a completed page's first section without cloning when uniquely owned.
fn take_section_tracks(page: Rc<Page>, from: usize) -> Vec<Track> {
    match Rc::try_unwrap(page) {
        Ok(mut page) => match page.sections.first_mut() {
            Some(Section::Tracks { tracks, .. }) if from == 0 => std::mem::take(tracks),
            Some(Section::Tracks { tracks, .. }) => tracks.split_off(from.min(tracks.len())),
            _ => Vec::new(),
        },
        Err(page) => match page.sections.first() {
            Some(Section::Tracks { tracks, .. }) => tracks[from.min(tracks.len())..].to_vec(),
            _ => Vec::new(),
        },
    }
}

fn filter_listened(tracks: &mut Vec<Track>, episodes: &Episodes, hiding_listened: bool) {
    if hiding_listened {
        tracks.retain(|t| !episodes.is_listened(&t.id));
    }
}

fn take_batch_tracks(
    page: Rc<Page>,
    from: usize,
    episodes: &Episodes,
    hiding_listened: bool,
) -> Vec<Track> {
    let mut tracks = take_section_tracks(page, from);
    filter_listened(&mut tracks, episodes, hiding_listened);
    tracks
}

/// Where `shown` ends in the unfiltered list, past hidden ones right after it,
/// so later batches neither repeat nor skip a song.
fn unfiltered_slice_offset(
    source: &[Track],
    shown: &[Track],
    is_hidden: impl Fn(&Track) -> bool,
) -> Option<usize> {
    let mut cursor = 0;
    for track in shown {
        let rel = source[cursor..].iter().position(|u| u.id == track.id)?;
        cursor += rel + 1;
    }
    while cursor < source.len() && is_hidden(&source[cursor]) {
        cursor += 1;
    }
    Some(cursor)
}

struct Continuation {
    page: Rc<Page>,
    queued: usize,
    hiding_listened: bool,
    from_cache: bool,
    first_version: Option<u64>,
}

/// Steps from the unfiltered cached copy when it covers what shows, else from `page`.
fn continuation_source(
    state: &State,
    route: &Route,
    page: &Rc<Page>,
    shown: &[Track],
    hiding_listened: bool,
) -> Option<Continuation> {
    let cached = state
        .page_cache
        .get(route)
        .map(|(cached, stamp)| (cached, stamp.first_version));
    continuation_from_cached(
        cached,
        route,
        page,
        shown,
        &state.settings,
        &state.episodes,
        hiding_listened,
    )
}

fn continuation_from_cached(
    cached: Option<(&Rc<Page>, u64)>,
    route: &Route,
    page: &Rc<Page>,
    shown: &[Track],
    settings: &Settings,
    episodes: &Episodes,
    hiding_listened: bool,
) -> Option<Continuation> {
    let picked = cached.and_then(|(cached, first_version)| {
        if Rc::ptr_eq(cached, page) {
            return Some((
                Rc::clone(cached),
                cached.header_tracks().len(),
                first_version,
            ));
        }
        let unfiltered = cached.header_tracks();
        if unfiltered.len() < shown.len() {
            return None;
        }
        let hiding_explicit = super::page::hides_explicit_on(route, cached, settings);
        let queued = unfiltered_slice_offset(unfiltered, shown, |track| {
            (hiding_listened && episodes.is_listened(&track.id))
                || (hiding_explicit && track.explicit)
        })?;
        Some((Rc::clone(cached), queued, first_version))
    });
    let from_cache = picked.is_some();
    let (source, queued, first_version) = picked
        .map(|(p, q, fv)| (p, q, Some(fv)))
        .unwrap_or_else(|| (Rc::clone(page), page.header_tracks().len(), None));
    (queued > 0).then_some(Continuation {
        page: source,
        queued,
        hiding_listened,
        from_cache,
        first_version,
    })
}

/// A newer cached copy stands in only for a continuation from the same lineage.
fn queue_rest_step<'a>(
    page: &Rc<Page>,
    from_cache: bool,
    first_version: Option<u64>,
    cached: impl FnOnce() -> Option<(&'a Rc<Page>, u64, u64)>,
) -> (Option<u64>, Page) {
    let picked = from_cache.then(cached).flatten().filter(|(c, _, fv)| {
        Some(*fv) == first_version && c.header_tracks().len() >= page.header_tracks().len()
    });
    let taken = picked.map(|(_, version, _)| version);
    let page = (**picked.map_or(page, |(c, _, _)| c)).clone();
    (taken, page)
}

fn all_batch_excluded(
    tracks: &[Track],
    settings: &Settings,
    ratings: &Ratings,
    episodes: &Episodes,
    hiding_listened: bool,
) -> bool {
    tracks.iter().all(|t| {
        leaves_out(settings, ratings, t) || (hiding_listened && episodes.is_listened(&t.id))
    })
}

fn export_format(action: &str) -> Option<ExportFormat> {
    match action {
        "export-csv" => Some(ExportFormat::Csv),
        "export-m3u8" => Some(ExportFormat::M3u8),
        "export-json" => Some(ExportFormat::Json),
        _ => None,
    }
}

/// What Play and Shuffle take, which on Downloads is never the failed ones.
pub(super) fn header_tracks_for<'a>(route: &Route, page: &'a Page) -> &'a [Track] {
    if *route != Route::Downloads {
        return page.header_tracks();
    }
    if page.header.is_none() {
        return &[];
    }
    page.sections
        .iter()
        .find_map(|s| match s {
            Section::Tracks { title, tracks, .. }
                if !super::page::is_failed_downloads(route, title) && !tracks.is_empty() =>
            {
                Some(tracks.as_slice())
            }
            _ => None,
        })
        .unwrap_or(&[])
}

pub(in crate::app) fn card_kind(kind: &str) -> Option<CardKind> {
    match kind {
        "album" => Some(CardKind::Album),
        "playlist" => Some(CardKind::Playlist),
        "artist" => Some(CardKind::Artist),
        "song" => Some(CardKind::Song),
        "podcast" => Some(CardKind::Podcast),
        _ => None,
    }
}

/// A song by its ID: from the queue, the page's rows and cards, or the pins.
pub(in crate::app) fn find_song<'a>(state: &'a State, id: &str) -> Option<&'a Track> {
    let rows = || {
        state.page.sections.iter().find_map(|s| match s {
            Section::Tracks { tracks, .. } => tracks.iter().find(|t| t.id == id),
            Section::Cards { .. } => None,
        })
    };
    let cards = || shown_cards(state).find_map(|c| c.track.as_deref().filter(|t| t.id == id));
    (state.queue.items().find(|t| t.id == id))
        .or_else(rows)
        .or_else(cards)
}

pub(in crate::app) fn row_track(state: &State, section: usize, index: usize) -> Option<&Track> {
    match state.page.sections.get(section)? {
        Section::Tracks { tracks, .. } => tracks.get(index),
        Section::Cards { .. } => None,
    }
}

/// Selection keys of the songs `rows` show, shelves included, so a find takes
/// only its matches and a list still loading only what's in.
fn shown_select_keys(
    sections: &[Section],
    rows: &impl Model<Data = crate::RowItem>,
) -> HashSet<String> {
    let mut keys = HashSet::new();
    for row in rows.iter() {
        let Some(Section::Tracks { tracks, .. }) = usize::try_from(row.section)
            .ok()
            .and_then(|s| sections.get(s))
        else {
            continue;
        };
        match row.kind {
            RowKind::Track => keys.extend(
                usize::try_from(row.index)
                    .ok()
                    .and_then(|i| tracks.get(i))
                    .map(|t| track_select_key(t).to_owned()),
            ),
            RowKind::Songs => keys.extend(
                tracks
                    .iter()
                    .take(row.tracks.row_count())
                    .map(|t| track_select_key(t).to_owned()),
            ),
            _ => {}
        }
    }
    keys
}

/// Drops picked songs `rows` don't show, so the count and actions match what's ticked.
pub(super) fn keep_shown(
    selected: &mut HashSet<String>,
    sections: &[Section],
    rows: &impl Model<Data = crate::RowItem>,
) {
    let shown = shown_select_keys(sections, rows);
    selected.retain(|key| shown.contains(key));
}

/// Picks every song on show, or clears the lot once they're all picked.
fn toggle_all(selected: &mut HashSet<String>, shown: HashSet<String>) {
    if shown.is_empty() {
        return;
    }
    if shown.is_subset(selected) {
        selected.clear();
    } else {
        *selected = shown;
    }
}

fn block_song_label(state: &State, track: &Track) -> SharedString {
    if track.is_episode() {
        return SharedString::new();
    }
    if state.settings.blocked_songs.has(track) {
        tr!("Unblock song").into()
    } else {
        tr!("Block song").into()
    }
}

fn listened_label(state: &State, track: &Track) -> SharedString {
    if !track.is_episode() {
        return SharedString::new();
    }
    if state.episodes.is_listened(&track.id) {
        tr!("Mark as unplayed").into()
    } else {
        tr!("Mark as listened").into()
    }
}

impl App {
    pub(in crate::app) fn section_track(&self, section: usize, index: usize) -> Option<Track> {
        row_track(&self.state.borrow(), section, index).cloned()
    }

    /// The artist a song row's "block" acts on.
    pub(in crate::app) fn track_artist(&self, section: usize, index: usize) -> Option<ArtistRef> {
        row_track(&self.state.borrow(), section, index)?
            .artists
            .first()
            .cloned()
    }

    /// Menu label for blocking or unblocking an individual song (empty for episodes).
    pub(in crate::app) fn track_song_block_label(
        &self,
        section: usize,
        index: usize,
    ) -> SharedString {
        let state = self.state.borrow();
        row_track(&state, section, index)
            .map_or_else(SharedString::new, |t| block_song_label(&state, t))
    }

    /// Menu label for marking a podcast episode listened or unplayed (empty for songs).
    pub(in crate::app) fn track_listened_label(
        &self,
        section: usize,
        index: usize,
    ) -> SharedString {
        let state = self.state.borrow();
        row_track(&state, section, index)
            .map_or_else(SharedString::new, |t| listened_label(&state, t))
    }

    /// Menu label for blocking or unblocking a song by ID (empty if missing or an episode).
    pub(in crate::app) fn song_block_label(&self, id: &str) -> SharedString {
        if id.is_empty() {
            return SharedString::new();
        }
        let state = self.state.borrow();
        find_song(&state, id).map_or_else(SharedString::new, |t| block_song_label(&state, t))
    }

    /// Menu label for marking an episode listened or unplayed by ID (empty for songs).
    pub(in crate::app) fn song_listened_label(&self, id: &str) -> SharedString {
        if id.is_empty() {
            return SharedString::new();
        }
        let state = self.state.borrow();
        find_song(&state, id).map_or_else(SharedString::new, |t| listened_label(&state, t))
    }

    /// Menu label for filing a YouTube playlist into a folder (empty when not applicable).
    pub(in crate::app) fn folder_label(&self, kind: &str, id: &str) -> SharedString {
        let state = self.state.borrow();
        if !state.signed_in {
            return SharedString::new();
        }
        let eligible = match kind {
            "playlist" => {
                !id.is_empty() && id != "LM" && state.local_library.playlist(id).is_none()
            }
            "header" => matches!(&state.route, Route::Playlist(pid) if pid != "LM"),
            _ => false,
        };
        if eligible {
            tr!("Move to folder").into()
        } else {
            SharedString::new()
        }
    }

    /// Visual indices of track rows between `a` and `b` in `section`, respecting filters and order.
    fn visual_track_range(&self, section: usize, a: usize, b: usize) -> Option<Vec<usize>> {
        // As shown, so a find's hidden songs stay out.
        let rows = self.ui().get_rows();
        let sec = section as i32;
        let (mut pos_a, mut pos_b) = (None, None);
        for r in 0..rows.row_count() {
            let Some(row) = rows.row_data(r) else {
                continue;
            };
            if row.kind == RowKind::Track && row.section == sec {
                if row.index == a as i32 {
                    pos_a = Some(r);
                }
                if row.index == b as i32 {
                    pos_b = Some(r);
                }
            }
        }
        let (ra, rb) = (pos_a?, pos_b?);
        let (lo, hi) = (ra.min(rb), ra.max(rb));
        let mut indices = Vec::with_capacity(hi - lo + 1);
        for r in lo..=hi {
            if let Some(row) = rows.row_data(r)
                && row.kind == RowKind::Track
                && row.section == sec
                && let Ok(i) = usize::try_from(row.index)
            {
                indices.push(i);
            }
        }
        Some(indices)
    }

    /// Toggles or range-selects page tracks for the floating multi-select action bar.
    pub(in crate::app) fn track_select(self: &Rc<Self>, section: usize, index: usize, shift: bool) {
        let anchor = self.state.borrow().page_select_anchor;
        if shift
            && let Some((anchor_sec, anchor_idx)) = anchor
            && anchor_sec == section
        {
            let range = self.visual_track_range(section, anchor_idx, index);
            let mut state = self.state.borrow_mut();
            if let Some(Section::Tracks { tracks, .. }) = state.page.sections.get(section) {
                let keys: Vec<String> = match range {
                    Some(indices) => indices
                        .into_iter()
                        .filter_map(|i| tracks.get(i))
                        .map(|t| track_select_key(t).to_owned())
                        .collect(),
                    None => {
                        let (lo, hi) = (anchor_idx.min(index), anchor_idx.max(index));
                        tracks
                            .get(lo..=hi)
                            .into_iter()
                            .flatten()
                            .map(|t| track_select_key(t).to_owned())
                            .collect()
                    }
                };
                state.page_selected.extend(keys);
                state.page_select_anchor = Some((section, index));
            }
        } else {
            let mut state = self.state.borrow_mut();
            let Some(key) =
                row_track(&state, section, index).map(|t| track_select_key(t).to_owned())
            else {
                return;
            };
            if !state.page_selected.remove(&key) {
                state.page_selected.insert(key);
            }
            state.page_select_anchor = if state.page_selected.is_empty() {
                None
            } else {
                Some((section, index))
            };
        }
        self.refresh_page_selection_ui();
    }

    /// Selected page tracks in page order, each selected key collected once.
    fn selected_page_tracks(&self) -> Vec<Track> {
        let state = self.state.borrow();
        if state.page_selected.is_empty() {
            return Vec::new();
        }
        let mut tracks = Vec::with_capacity(state.page_selected.len());
        let mut seen: HashSet<&str> = HashSet::with_capacity(state.page_selected.len());
        for section in &state.page.sections {
            if let Section::Tracks { tracks: list, .. } = section {
                for track in list {
                    let key = track_select_key(track);
                    if state.page_selected.contains(key) && seen.insert(key) {
                        tracks.push(track.clone());
                    }
                }
            }
        }
        tracks
    }

    fn enqueue_selected(self: &Rc<Self>, next: bool) {
        let tracks = self.selected_page_tracks();
        self.clear_page_selection();
        self.enqueue_tracks(tracks, next);
    }

    /// Play next or Add to queue, leaving out songs already waiting when the setting asks.
    pub(in crate::app) fn enqueue_tracks(self: &Rc<Self>, tracks: Vec<Track>, next: bool) {
        if tracks.is_empty() {
            return;
        }
        if self.is_playing_story_soundtrack() {
            self.cancel_story_soundtrack();
        }
        let (empty, range, removed, first_title) = {
            let mut state = self.state.borrow_mut();
            let empty = state.queue.is_empty();
            let (range, removed) = if state.settings.avoid_queue_duplicates {
                state.queue.enqueue_unique(tracks, next)
            } else {
                let at = if next {
                    state
                        .queue
                        .current_index()
                        .map_or(state.queue.len(), |c| c + 1)
                } else {
                    state.queue.queued_end()
                };
                let count = tracks.len();
                state.queue.enqueue(tracks, next);
                (at..at + count, false)
            };
            if range.is_empty() {
                drop(state);
                self.toast(tr!("Already in the queue"));
                return;
            }
            let (first_id, first_title) = match state.queue.get(range.start) {
                Some(track) => (empty.then(|| track.id.clone()), track.title.clone()),
                None => (None, String::new()),
            };
            if let Some(first_id) = first_id {
                state.playback.chosen(&first_id);
            }
            (empty, range, removed, first_title)
        };
        if empty {
            self.wake_from_sleep_fade();
            self.start_current();
            return;
        }
        let count = range.len();
        if !removed && count == 1 {
            self.queue_inserted(range.start);
        } else {
            self.refresh_queue();
            self.drop_stale_next();
            self.persist_soon();
            self.prefetch_next();
        }
        self.toast(match (next, count) {
            (true, 1) => tr!("\u{201c}{}\u{201d} plays next", first_title),
            (false, 1) => tr!("Added \u{201c}{}\u{201d} to the queue", first_title),
            (true, n) => trn!("{n} song plays next", "{n} songs play next", n as u64),
            (false, n) => trn!(
                "Added {n} song to the queue",
                "Added {n} songs to the queue",
                n as u64
            ),
        });
    }

    pub(in crate::app) fn page_select_play_next(self: &Rc<Self>) {
        self.enqueue_selected(true);
    }

    pub(in crate::app) fn page_select_queue(self: &Rc<Self>) {
        self.enqueue_selected(false);
    }

    /// With no start, so the first song doesn't count as picked by hand.
    pub(in crate::app) fn page_select_play(self: &Rc<Self>, shuffle: bool) {
        let tracks = self.selected_page_tracks();
        self.clear_page_selection();
        self.play_tracks(tracks, shuffle);
    }

    pub(in crate::app) fn page_select_all(&self) {
        let rows = self.displayed_rows();
        {
            let mut state = self.state.borrow_mut();
            let shown = shown_select_keys(&state.page.sections, &*rows);
            toggle_all(&mut state.page_selected, shown);
            state.page_select_anchor = None;
        }
        self.refresh_page_selection_ui();
    }

    pub(in crate::app) fn page_select_download(self: &Rc<Self>) {
        let tracks: Vec<Track> = self
            .selected_page_tracks()
            .into_iter()
            .filter(|t| api::is_video_id(&t.id))
            .collect();
        self.clear_page_selection();
        if tracks.is_empty() {
            return;
        }
        let all_downloaded = {
            let state = self.state.borrow();
            tracks.iter().all(|t| state.downloads.contains(&t.id))
        };
        if all_downloaded {
            let ids: Vec<String> = tracks.into_iter().map(|t| t.id).collect();
            self.remove_downloads_batch(&ids);
        } else {
            self.download_tracks_batch(tracks);
        }
    }

    pub(in crate::app) fn page_select_save(self: &Rc<Self>) {
        let signed_in = self.state.borrow().signed_in;
        let tracks: Vec<Track> = self
            .selected_page_tracks()
            .into_iter()
            .filter(|t| {
                if signed_in {
                    api::is_video_id(&t.id)
                } else {
                    !t.id.is_empty() && !t.is_episode()
                }
            })
            .collect();
        self.clear_page_selection();
        if !tracks.is_empty() {
            self.open_multi_playlist_picker(tracks);
        }
    }

    pub(in crate::app) fn page_select_remove(self: &Rc<Self>) {
        let tracks = self.selected_page_tracks();
        self.clear_page_selection();
        if tracks.is_empty() {
            return;
        }
        let route = self.state.borrow().route.clone();
        match route {
            Route::LocalPlaylist(id) => {
                let ids: Vec<String> = tracks.into_iter().map(|t| t.id).collect();
                let count = ids.len() as u64;
                if self.remove_from_local_playlist(id, ids) {
                    self.toast(trn!(
                        "Removed {n} song from playlist",
                        "Removed {n} songs from playlist",
                        count
                    ));
                }
            }
            Route::Playlist(_) => self.remove_tracks_from_own_playlist(tracks),
            _ => {}
        }
    }

    pub(in crate::app) fn play_from_section(self: &Rc<Self>, section: usize, index: usize) {
        enum SectionPlay {
            Section(Vec<Track>, Option<(Route, Continuation)>),
            Radio(Track),
        }

        // With "tap keeps queue", a tapped song plays next in the queue there is.
        let keep_target = {
            let state = self.state.borrow();
            state
                .settings
                .tap_keeps_queue
                .then(|| state.queue.current_index())
                .flatten()
                .and_then(|current| {
                    row_track(&state, section, index)
                        .cloned()
                        .map(|track| (current, track))
                })
        };
        if let Some((current, track)) = keep_target {
            // a double-click's second tap lands on the song it just started, so it adds no copy
            if self.is_current(&track.id) {
                return;
            }
            self.cancel_story_soundtrack();
            {
                let mut state = self.state.borrow_mut();
                if state.settings.avoid_queue_duplicates {
                    state.queue.enqueue_unique([track], true);
                } else {
                    state.queue.enqueue([track], true);
                }
                state.queue.jump(current + 1);
                state.playback.reopen = None;
                state.playback.resume = None;
                state.current_chosen();
            }
            self.flush_pending_radio();
            self.wake_from_sleep_fade();
            self.refresh_queue();
            self.start_current();
            return;
        }

        // Only a section played whole is copied; a radio seed is one track.
        let plan = {
            let state = self.state.borrow();
            let Some(Section::Tracks { tracks, mode, .. }) = state.page.sections.get(section)
            else {
                return;
            };
            let Some(track) = tracks.get(index) else {
                return;
            };
            match mode {
                QueueMode::Section => {
                    let continuation =
                        if section == 0 && matches!(state.page.more, Some(More::Tracks(_))) {
                            let hiding_listened =
                                super::page::hides_listened_on(&state.route, &state.settings);
                            continuation_source(
                                &state,
                                &state.route,
                                &state.page,
                                tracks,
                                hiding_listened,
                            )
                            .filter(|rest| {
                                let wanted =
                                    super::page::wants_local_order(&state.route, &state.settings);
                                !super::page::sorts_locally(&state.route, &rest.page, wanted)
                            })
                            .map(|rest| (state.route.clone(), rest))
                        } else {
                            None
                        };
                    SectionPlay::Section(tracks.clone(), continuation)
                }
                QueueMode::Radio => SectionPlay::Radio(track.clone()),
            }
        };
        match plan {
            SectionPlay::Section(tracks, continuation) => {
                if self.play_queue(tracks, Some(index))
                    && let Some((route, rest)) = continuation
                {
                    self.queue_rest(route, rest, false);
                }
            }
            SectionPlay::Radio(track) => self.play_with_radio(track),
        }
    }

    /// Alone for a local file, upload or episode, which have no radio.
    pub(in crate::app) fn play_with_radio(self: &Rc<Self>, track: Track) {
        if !track.seeds_radio() {
            self.play_queue(vec![track], Some(0));
            return;
        }
        self.cancel_story_soundtrack();
        let seed = track.id.clone();
        let (queue_generation, radio_generation) = {
            let mut state = self.state.borrow_mut();
            // Shuffled, if on, so the radio is shuffled in as it arrives.
            let shuffle = state.settings.shuffle;
            state.set_queue(vec![track], 0, shuffle);
            // Autoplay would otherwise fetch the same radio once this starts.
            state.playback.extending = true;
            // So a radio still on its way for the last queue can't clear it.
            state.playback.radio_generation += 1;
            (state.queue_generation, state.playback.radio_generation)
        };
        self.wake_from_sleep_fade();
        self.start_current_with_radio(Some(DeferredRadio {
            seed,
            queue_generation,
            radio_generation,
        }));
    }

    /// Runs a deferred `track_radio` once audio starts, the fallback fires, or the user skips.
    pub(in crate::app) fn fetch_deferred_radio(self: &Rc<Self>, radio: DeferredRadio) {
        let DeferredRadio {
            seed,
            queue_generation,
            radio_generation,
        } = radio;
        if self.state.borrow().playback.radio_generation != radio_generation {
            return;
        }
        let api = self.api.clone();
        self.spawn(
            async move { api.track_radio(&seed).await },
            move |app, result| {
                // Dropped with its seed, and `extending` cleared then.
                if app.state.borrow().playback.radio_generation != radio_generation {
                    return;
                }
                app.state.borrow_mut().playback.extending = false;
                match result {
                    Ok(tracks) => {
                        if app.state.borrow().queue_generation == queue_generation {
                            app.append_unique(tracks);
                        }
                    }
                    Err(e) => {
                        log::warn!("radio failed: {e}");
                        app.extend_with_radio_if_ending();
                    }
                }
                // A skip that waited on it and was not taken would fire later.
                app.state.borrow_mut().playback.skip_waits = None;
            },
        );
    }

    /// A song known by its video ID alone, as a launch names it, with its
    /// radio after.
    pub(in crate::app) fn play_song(self: &Rc<Self>, id: String, start: u32) {
        // Bound first, as an `if let` scrutinee's borrow would outlive into the body.
        let downloaded = self.state.borrow().downloads.track(&id);
        if let Some(track) = downloaded {
            self.play_with_radio(track);
            // Before it sounds, so it starts there; unless the queue was refused.
            if start > 0 && self.is_current(&id) {
                self.seek_to(f64::from(start));
            }
            return;
        }
        let queue_generation = self.state.borrow().queue_generation;
        let api = self.api.clone();
        let seed = id.clone();
        self.spawn(
            async move { api.track_radio(&seed).await },
            move |app, result| {
                // A queue chosen meanwhile stands.
                if app.state.borrow().queue_generation != queue_generation {
                    return;
                }
                let mut tracks = match result {
                    Ok(tracks) => tracks,
                    Err(e) => return app.toast(tr!("Couldn't play that song: {}", e)),
                };
                let Some(at) = tracks.iter().position(|t| t.id == id) else {
                    return app.toast(tr!("Couldn't find that song"));
                };
                let song = tracks.remove(at);
                let mut queue = app.radio_picks(tracks, false);
                queue.insert(0, song);
                app.play_queue(queue, Some(0));
                // Before it sounds, so it starts there; unless the queue was refused.
                if start > 0 && app.is_current(&id) {
                    app.seek_to(f64::from(start));
                }
            },
        );
    }

    /// For radios, which may repeat what is queued or already heard this run.
    pub(in crate::app) fn append_unique(self: &Rc<Self>, tracks: Vec<Track>) {
        let picks = self.radio_picks(tracks, true);
        self.append_filtered(picks);
    }

    /// A radio's songs as the settings ask, less those queued if `unqueued`.
    /// Blocked artists, blocked songs and explicit skips go first so no fallback brings them back.
    fn radio_picks(&self, mut tracks: Vec<Track>, unqueued: bool) -> Vec<Track> {
        let state = self.state.borrow();
        state.filter_queue_tracks(&mut tracks, None);
        if unqueued {
            let queued: HashSet<&str> = state.queue.items().map(|t| t.id.as_str()).collect();
            tracks.retain(|t| !queued.contains(t.id.as_str()));
        }
        radio_tracks(tracks, &state.played, &state.settings)
    }

    /// Leaves out blocked artists, blocked songs and explicit skips, as none of these was chosen.
    fn append(self: &Rc<Self>, mut tracks: Vec<Track>) {
        self.state.borrow().filter_queue_tracks(&mut tracks, None);
        self.append_filtered(tracks);
    }

    pub(in crate::app) fn append_filtered(self: &Rc<Self>, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        // Replay's soundtrack holds the active queue, so playlist continuations join the stashed one.
        if self.is_playing_story_soundtrack() {
            self.append_to_saved_soundtrack_queue(tracks);
            return;
        }
        self.state.borrow_mut().queue.extend(tracks);
        self.refresh_queue();
        // Shuffled in, one may now be next.
        self.drop_stale_next();
        self.prefetch_next();
    }

    /// A Shuffle button turns shuffle on; Play leaves it, and Smart Shuffle,
    /// as they are.
    pub(in crate::app) fn play_tracks(self: &Rc<Self>, tracks: Vec<Track>, shuffle: bool) {
        if tracks.is_empty() {
            self.toast(tr!("Nothing to play here"));
            return;
        }
        // Saving the settings writes to disk, so only for a change.
        if shuffle && !self.state.borrow().settings.shuffle {
            self.update_settings(|s| s.set_shuffle(true));
        }
        self.play_queue(tracks, None);
    }

    /// `None` starts randomly if shuffling, else at the first; `start` plays even if blocked
    /// or explicit, the rest drop blocked and skipped ones. False when nothing started.
    fn play_queue(self: &Rc<Self>, mut tracks: Vec<Track>, start: Option<usize>) -> bool {
        let all_artist = {
            let state = self.state.borrow();
            tracks.iter().all(|t| state.settings.blocked_artists.has(t))
        };
        let by_hand = start.is_some();
        let start = self.state.borrow().filter_queue_tracks(&mut tracks, start);
        if tracks.is_empty() {
            let message = if all_artist {
                tr!("Every song here is by a blocked artist")
            } else {
                tr!("Every song here is blocked or filtered out")
            };
            self.toast(message);
            return false;
        }
        self.cancel_story_soundtrack();
        {
            let mut state = self.state.borrow_mut();
            let shuffle = state.settings.shuffle;
            let start = match start {
                Some(start) => start,
                None if shuffle => state.queue.random_below(tracks.len()),
                None => 0,
            };
            state.set_queue(tracks, start, shuffle);
            // Play or Shuffle's first song wasn't picked, so a dislike found late still skips it.
            if !by_hand {
                state.playback.picked.clear();
            }
        }
        self.wake_from_sleep_fade();
        self.start_current();
        true
    }

    fn play_radio(self: &Rc<Self>, radio_id: String) {
        let queue_generation = self.state.borrow().queue_generation;
        let api = self.api.clone();
        self.spawn(
            async move { api.radio(&radio_id).await },
            move |app, result| {
                // A queue chosen meanwhile stands.
                if app.state.borrow().queue_generation != queue_generation {
                    return;
                }
                match result {
                    Ok(tracks) if tracks.is_empty() => app.play_tracks(tracks, false),
                    // Only blocking empties it, which `play_queue` says.
                    Ok(tracks) => {
                        app.play_queue(app.radio_picks(tracks, false), None);
                    }
                    Err(e) => app.toast(tr!("Couldn't start the radio: {}", e)),
                }
            },
        );
    }

    pub(in crate::app) fn header_action(self: &Rc<Self>, action: &str) {
        if action == "copy-link" {
            let state = self.state.borrow();
            let link = (state.page.header.as_ref()).and_then(|h| h.link(&state.route));
            drop(state);
            return self.copy_link(link);
        }
        if action == "save" || action == "subscribe" {
            return self.toggle_in_library(action == "subscribe");
        }
        if let "rename" | "delete" | "public" | "unlisted" | "private" = action {
            return self.edit_playlist(action);
        }
        if action == "delete-upload" {
            return self.ask_delete_upload(None);
        }
        if action == "block" {
            return self.toggle_block(self.artist_of("header", ""));
        }
        if action == "pin" {
            return self.toggle_pin("header", "");
        }
        if action == "story" {
            return self.open_replay_story();
        }
        if action == "choose-dates" {
            return self.open_replay_range();
        }
        if action == "clear-replay" {
            return self.ui().set_clear_replay_open(true);
        }
        if action == "remove-all-downloads" {
            return self.ui().set_remove_downloads_open(true);
        }
        if action == "dedup" {
            let playlist_id = match &self.state.borrow().route {
                Route::Playlist(id) => id.clone(),
                _ => return,
            };
            let count = self.find_playlist_duplicates(&playlist_id).len();
            if count == 0 {
                self.toast(tr!("No duplicates found"));
            } else {
                self.open_dedup_confirm(playlist_id, count);
            }
            return;
        }
        if action == "upload" {
            return self.pick_and_upload_songs();
        }
        if let Some(format) = export_format(action) {
            return self.export_playlist(format);
        }
        if action == "new-playlist" {
            return self.open_new_playlist_dialog();
        }
        if action == "new-folder" {
            return self.open_new_folder_dialog();
        }
        if action == "save-to-youtube" {
            let id = match &self.state.borrow().route {
                Route::LocalPlaylist(id) => id.clone(),
                _ => return,
            };
            return self.save_local_playlist_by_id(&id);
        }
        if action == "add-to-folder" {
            let card = {
                let state = self.state.borrow();
                match (&state.route, state.page.header.as_ref()) {
                    (Route::Playlist(id), Some(header)) if id != "LM" => {
                        Card::pinning(&state.route, header)
                    }
                    _ => None,
                }
            };
            if let Some(card) = card {
                self.open_folder_picker(card);
            }
            return;
        }
        if let "folder-fill" | "folder-rename" | "folder-delete" = action {
            let id = match &self.state.borrow().route {
                Route::Folder(id) => id.clone(),
                _ => return,
            };
            return match action {
                "folder-fill" => self.open_folder_fill(id),
                "folder-rename" => self.open_rename_folder_dialog(id),
                "folder-delete" => self.delete_folder(&id),
                _ => {}
            };
        }
        if action == "podcast-order" {
            return self.toggle_podcast_order();
        }
        if action == "podcast-hide-listened" {
            return self.toggle_hide_listened();
        }
        if action == "cancel-downloads" {
            return self.cancel_downloads();
        }
        let (tracks, shuffle_playlist, unloaded, radio_id, led_by) = {
            let state = self.state.borrow();
            let Some(header) = &state.page.header else {
                return;
            };
            // A long list whose rest is still loading.
            let unloaded = state.page.more.is_some()
                && matches!(
                    state.route,
                    Route::Playlist(_) | Route::Podcast(_) | Route::LibrarySongs
                );
            // A search led by an artist, whose Play and Shuffle take their top songs.
            let led_by =
                (header.artist_id.clone()).filter(|_| matches!(state.route, Route::Search(..)));
            (
                header_tracks_for(&state.route, &state.page).to_vec(),
                header.shuffle_playlist.clone(),
                unloaded,
                header.radio_id.clone(),
                led_by,
            )
        };
        match action {
            // Played from what has loaded, with the rest queued as it arrives.
            "play" | "shuffle" if unloaded || led_by.is_some() => {
                if action == "shuffle" && !self.state.borrow().settings.shuffle {
                    self.update_settings(|s| s.set_shuffle(true));
                }
                if let Some(id) = led_by {
                    return self.play_card("artist", id, false);
                }
                let (route, page) = {
                    let state = self.state.borrow();
                    (state.route.clone(), Rc::clone(&state.page))
                };
                self.play_page(route, page, false);
            }
            "play" => self.play_tracks(tracks, false),
            "open" => {
                if let Some(id) = led_by {
                    self.navigate(Route::Artist(id), true);
                }
            }
            "shuffle" => self.with_all_tracks(tracks, shuffle_playlist, |app, tracks| {
                app.play_tracks(tracks, true);
            }),
            "download" if unloaded => self.download_open_playlist(),
            "download" => {
                let (route, retry) = {
                    let state = self.state.borrow();
                    let retry =
                        page_download_incomplete(&state, &state.route, &tracks).then(|| {
                            tracks
                                .iter()
                                .filter(|t| state.download_failed_contains(&t.id))
                                .cloned()
                                .collect()
                        });
                    (state.route.clone(), retry)
                };
                self.download_page(retry.unwrap_or(tracks), route);
            }
            "radio" => {
                if let Some(radio) = radio_id {
                    self.play_radio(radio);
                }
            }
            _ => {}
        }
    }

    /// A menu action on a song, album, playlist, folder or artist, by its kind and ID.
    pub(in crate::app) fn card_action(self: &Rc<Self>, action: &str, kind: &str, id: &str) {
        match action {
            "copy-link" => self.copy_link(api::link(kind, id)),
            "pin" => self.toggle_pin(kind, id),
            "block" => self.toggle_block(self.artist_of(kind, id)),
            "folder" => {
                let card = if kind == "header" {
                    let state = self.state.borrow();
                    match (&state.route, state.page.header.as_ref()) {
                        (Route::Playlist(pid), Some(header)) if pid != "LM" => {
                            Card::pinning(&state.route, header)
                        }
                        _ => None,
                    }
                } else {
                    card_kind(kind).and_then(|k| {
                        let state = self.state.borrow();
                        find_card(&state, k, id).cloned().or_else(|| {
                            state
                                .settings
                                .folders
                                .iter()
                                .flat_map(|f| &f.playlists)
                                .find(|c| c.kind == k && c.id == id)
                                .cloned()
                        })
                    })
                };
                if let Some(card) = card {
                    self.open_folder_picker(card);
                }
            }
            "folder-fill" => self.open_folder_fill(id.to_owned()),
            "rename-folder" | "folder-rename" => self.open_rename_folder_dialog(id.to_owned()),
            "delete-folder" | "folder-delete" => self.delete_folder(id),
            "save-to-youtube" => self.save_local_playlist_by_id(id),
            "rename-local-playlist" | "delete-local-playlist" => {
                self.ask_edit_local_playlist(id, action == "rename-local-playlist");
            }
            "rename" if kind == "folder" => self.open_rename_folder_dialog(id.to_owned()),
            "delete" if kind == "folder" => self.delete_folder(id),
            "rename" if kind == "local-playlist" => self.ask_edit_local_playlist(id, true),
            "delete" if kind == "local-playlist" => self.ask_edit_local_playlist(id, false),
            "hide-listen-again" => self.hide_from_listen_again(kind, id),
            "credits" | "versions" | "block-song" | "listened" | "spare" => {
                self.song_action(action, id);
            }
            _ => {}
        }
    }

    fn ask_edit_local_playlist(&self, id: &str, rename: bool) {
        let title = self
            .state
            .borrow()
            .local_library
            .playlist(id)
            .map(|p| p.title.clone());
        if let Some(title) = title {
            self.open_playlist_edit_dialog(id, &title, None, rename);
        }
    }

    fn delete_folder(self: &Rc<Self>, id: &str) {
        let name = self
            .state
            .borrow()
            .settings
            .folders
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.name.clone());
        let Some(name) = name else { return };
        self.update_settings(|s| {
            s.delete_folder(id);
        });
        self.toast(tr!("Deleted \u{201c}{}\u{201d}", name));
        self.leave_deleted(Route::Folder(id.to_owned()));
        self.refresh_library_view();
    }

    fn copy_link(self: &Rc<Self>, link: Option<String>) {
        let Some(link) = link else { return };
        match crate::platform::clipboard::set_text(&link) {
            Ok(()) => self.toast(tr!("Link copied")),
            Err(e) => self.toast(tr!("Couldn't copy the link: {}", e)),
        }
    }

    /// Warms a clicked card's cover at `images::CARD` while its destination page loads.
    pub(super) fn prefetch_card_header(&self, route: &Route) {
        if self.skips_prefetch() || self.art_hidden.get() {
            return;
        }
        let (kind, id) = match route {
            Route::Album(id) => (CardKind::Album, id.as_str()),
            Route::Playlist(id) => (CardKind::Playlist, id.as_str()),
            Route::Podcast(id) => (CardKind::Podcast, id.as_str()),
            Route::Artist(id) => (CardKind::Artist, id.as_str()),
            _ => return,
        };
        let thumb = {
            let state = self.state.borrow();
            find_card(&state, kind, id).and_then(|c| c.thumb.clone())
        };
        if let Some(thumb) = thumb {
            crate::images::prefetch(&self.rt, &thumb, crate::images::CARD);
        }
    }

    // Updates the cached copy if it matches the same lineage and version, else adopts any ahead batch.
    #[allow(clippy::too_many_arguments)]
    fn store_completed_page(
        &self,
        route: &Route,
        account: u64,
        edits: Option<u64>,
        first_version: Option<u64>,
        taken: Option<u64>,
        asked_more: Option<&More>,
        mut page: Page,
        whole: bool,
    ) -> (Rc<Page>, bool) {
        let valid = {
            let state = self.state.borrow();
            state.account == account && state.page_edits.get(route).copied() == edits
        };
        if !valid {
            return (Rc::new(page), whole);
        }
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        let matches = whole
            && state.page_cache.get(route).is_some_and(|(_, stamp)| {
                Some(stamp.first_version) == first_version && Some(stamp.version) == taken
            });
        if matches && let Some((cached, stamp)) = state.page_cache.get_mut(route) {
            super::page::keep_library_state(&mut page, Some(cached.as_ref()));
            let complete = page.more.is_none();
            let rc = Rc::new(page);
            *cached = Rc::clone(&rc);
            state.page_stamp_seq += 1;
            stamp.version = state.page_stamp_seq;
            drop(guard);
            if complete {
                self.keep_on_disk(route);
            }
            return (rc, true);
        }
        if let Some(latest) =
            super::page::cached_ahead(state, route, first_version, asked_more, false)
        {
            return (latest, true);
        }
        (Rc::new(page), whole)
    }

    /// Continues a scroll-paged open playlist from `page.more` instead of re-fetching batch 1.
    fn download_open_playlist(self: &Rc<Self>) {
        let (route, page, account, edits, first_version, taken) = {
            let state = self.state.borrow();
            let route = state.route.clone();
            let cached = state.page_cache.get(&route);
            let page = cached.map_or_else(|| (*state.page).clone(), |(p, _)| (**p).clone());
            let edits = state.page_edits.get(&route).copied();
            let first_version = cached.map(|(_, stamp)| stamp.first_version);
            let taken = cached.map(|(_, stamp)| stamp.version);
            (route, page, state.account, edits, first_version, taken)
        };
        let api = self.api.clone();
        self.spawn(
            async move { super::navigation::complete_all(&api, page).await },
            move |app, (page, whole)| {
                let (page, _) = app.store_completed_page(
                    &route,
                    account,
                    edits,
                    first_version,
                    taken,
                    None,
                    page,
                    whole,
                );
                let tracks = match Rc::try_unwrap(page) {
                    Ok(page) => page.into_header_tracks(),
                    Err(page) => page.header_tracks().to_vec(),
                };
                app.download_page(tracks, route);
            },
        );
    }

    /// Runs `then` with the page's tracks, or the whole playlist when the
    /// page shows only part of it.
    fn with_all_tracks(
        self: &Rc<Self>,
        shown: Vec<Track>,
        playlist: Option<String>,
        then: impl FnOnce(&Rc<Self>, Vec<Track>) + 'static,
    ) {
        let Some(playlist) = playlist else {
            then(self, shown);
            return;
        };
        let queue_generation = self.state.borrow().queue_generation;
        let api = self.api.clone();
        self.spawn(
            async move { api.playlist_tracks(&playlist).await },
            move |app, result| {
                // A queue chosen meanwhile stands.
                if app.state.borrow().queue_generation != queue_generation {
                    return;
                }
                match result {
                    Ok(found) if !found.is_empty() => then(app, found),
                    _ => then(app, shown),
                }
            },
        );
    }

    fn song_card(&self, id: &str) -> Option<Track> {
        find_song(&self.state.borrow(), id).cloned()
    }

    /// Runs a song menu action (`credits`, `versions`, `block-song`, `spare`, `listened`) by ID.
    pub(in crate::app) fn song_action(self: &Rc<Self>, action: &str, id: &str) {
        if id.is_empty() {
            return;
        }
        if let Some(track) = self.song_card(id) {
            self.apply_song_action(action, track);
        }
    }

    fn apply_song_action(self: &Rc<Self>, action: &str, track: Track) {
        match action {
            "credits" if !track.is_local() && !track.is_episode() && !track.upload => {
                self.open_credits(track);
            }
            "versions" if !track.is_local() && !track.is_episode() && !track.upload => {
                self.open_versions(track);
            }
            "block-song" if !track.is_episode() => self.toggle_block_song(&track),
            "spare" => self.toggle_spared(&track),
            "listened" if track.is_episode() => {
                let was = self.state.borrow().episodes.is_listened(&track.id);
                self.set_episode_listened(&track.id, !was);
                self.reshow_page();
            }
            _ => {}
        }
    }

    pub(in crate::app) fn play_song_card(self: &Rc<Self>, id: &str) {
        if let Some(track) = self.song_card(id) {
            self.play_with_radio(track);
        }
    }

    pub(in crate::app) fn play_card(self: &Rc<Self>, kind: &str, id: String, radio: bool) {
        if kind == "song" {
            self.play_song_card(&id);
            return;
        }
        if kind == "local-playlist" {
            let tracks = self
                .state
                .borrow()
                .local_library
                .playlist(&id)
                .map(|p| p.tracks.clone())
                .unwrap_or_default();
            self.play_card_tracks(tracks, radio);
            return;
        }
        let Some(kind) = card_kind(kind) else {
            return;
        };
        match kind {
            CardKind::Playlist if radio => return self.play_radio(format!("RDAMPL{id}")),
            // A show starts no radio.
            CardKind::Podcast if radio => return,
            _ => {}
        }
        // A queue chosen while it loads stands.
        let queue_generation = self.state.borrow().queue_generation;
        let route = match kind {
            CardKind::Album => Route::Album(id.clone()),
            CardKind::Playlist => Route::Playlist(id.clone()),
            CardKind::Podcast => Route::Podcast(id.clone()),
            CardKind::Artist => Route::Artist(id.clone()),
            CardKind::Song | CardKind::Genre => return,
        };
        let public_artist = kind == CardKind::Artist && !route.is_upload();
        // An expired copy may be missing songs added since.
        if let Some((page, true, _)) = self.cached_page(&route)
            && (!public_artist || !page.header_tracks().is_empty())
        {
            self.play_page(route, page, radio);
            return;
        }
        let disk_check = {
            let state = self.state.borrow();
            (settings::keeps_page(&route)
                && !state.page_cache.contains_key(&route)
                && !state.page_loads.contains_key(&route))
            .then(|| {
                (
                    state.account,
                    state.page_edits.get(&route).copied(),
                    state.settings.effective_locale(),
                )
            })
        };
        if let Some((account, edits, (hl, gl))) = disk_check {
            let disk_route = route.clone();
            let load = self.rt.spawn_blocking(move || {
                settings::load_page_with_age(&disk_route, &hl, gl.as_deref())
            });
            self.spawn(load, move |app, kept| {
                if app.state.borrow().queue_generation != queue_generation {
                    return;
                }
                let usable = {
                    let state = app.state.borrow();
                    state.account == account
                        && state.page_edits.get(&route).copied() == edits
                        && !state.page_cache.contains_key(&route)
                };
                if usable
                    && let Some((page, Some(fetched_at))) = kept.ok().flatten()
                    && settings::page_is_fresh(&route, Some(fetched_at), PageStamp::unix_now())
                    && (!public_artist || !page.header_tracks().is_empty())
                {
                    let page = Rc::new(page);
                    app.admit_page(route.clone(), Rc::clone(&page), fetched_at);
                    app.play_page(route, page, radio);
                    return;
                }
                app.play_card_remote(kind, id, route, public_artist, radio, queue_generation);
            });
            return;
        }
        self.play_card_remote(kind, id, route, public_artist, radio, queue_generation);
    }

    /// Fetches a card's playable tracks after RAM and disk caches miss.
    fn play_card_remote(
        self: &Rc<Self>,
        kind: CardKind,
        id: String,
        route: Route,
        public_artist: bool,
        radio: bool,
        queue_generation: u64,
    ) {
        if public_artist {
            // Only top songs are needed on a miss; leave the artist's discography alone.
            let api = self.api.clone();
            self.spawn(
                async move { api.card_tracks(kind, &id).await },
                move |app, result| {
                    if app.state.borrow().queue_generation != queue_generation {
                        return;
                    }
                    match result {
                        Ok(tracks) => app.play_card_tracks(tracks, radio),
                        Err(e) => app.toast(tr!("Couldn't load: {}", e)),
                    }
                },
            );
            return;
        }
        let signed_in = self.state.borrow().signed_in;
        let play_route = route.clone();
        self.fetch_page_shared(route, signed_in, false, move |app, result| {
            if app.state.borrow().queue_generation != queue_generation {
                return;
            }
            match result {
                Ok(page) => app.play_page(play_route, page, radio),
                Err(e) => app.toast(tr!("Couldn't load: {}", e)),
            }
        });
    }

    /// Plays `tracks`, or with `radio` the first playable one's radio.
    fn play_card_tracks(self: &Rc<Self>, tracks: Vec<Track>, radio: bool) {
        if !radio {
            self.play_tracks(tracks, false);
            return;
        }
        let first = {
            let state = self.state.borrow();
            tracks.into_iter().find(|t| !state.leaves_out(t))
        };
        match first {
            Some(first) => self.play_with_radio(first),
            None => self.toast(tr!("Nothing to play here")),
        }
    }

    /// Plays an album or playlist page's tracks, or its first one's radio, at
    /// once, and queues the rest of a long playlist as it arrives.
    fn play_page(self: &Rc<Self>, route: Route, page: Rc<Page>, radio: bool) {
        let more = page.more.is_some() && !radio;
        let mut tracks = match page.sections.first() {
            Some(Section::Tracks { tracks, .. }) => tracks.clone(),
            Some(Section::Cards { .. }) | None => Vec::new(),
        };
        let (continuation, waits) = {
            let state = self.state.borrow();
            let hiding_listened = super::page::hides_listened_on(&route, &state.settings);
            let continuation = if more {
                continuation_source(&state, &route, &page, &tracks, hiding_listened)
            } else {
                None
            };
            filter_listened(&mut tracks, &state.episodes, hiding_listened);
            // A first page with every track filtered out starts once the rest is in.
            let waits = continuation.is_some()
                && all_batch_excluded(
                    &tracks,
                    &state.settings,
                    &state.ratings,
                    &state.episodes,
                    hiding_listened,
                );
            (continuation, waits)
        };
        if !waits {
            self.play_card_tracks(tracks, radio);
        }
        if let Some(rest) = continuation {
            self.queue_rest(route, rest, waits);
        }
    }

    /// Fetches a long list's next step and queues its songs past the `queued`
    /// first, then the step after, for as long as the queue is this one.
    fn queue_rest(self: &Rc<Self>, route: Route, rest: Continuation, waits: bool) {
        let Continuation {
            page,
            queued,
            hiding_listened,
            from_cache,
            first_version,
        } = rest;
        // Read once the queue is set, so it is this queue's.
        let (ahead, queue_generation, account, edits, taken, step_page) = {
            let state = self.state.borrow();
            let edits = state.page_edits.get(&route).copied();
            let ahead = from_cache
                .then(|| {
                    super::page::cached_ahead(
                        &state,
                        &route,
                        first_version,
                        page.more.as_ref(),
                        false,
                    )
                })
                .flatten();
            let (taken, step_page) = if ahead.is_some() {
                (None, Page::default())
            } else {
                queue_rest_step(&page, from_cache, first_version, || {
                    state
                        .page_cache
                        .get(&route)
                        .map(|(c, stamp)| (c, stamp.version, stamp.first_version))
                })
            };
            (
                ahead,
                state.queue_generation,
                state.account,
                edits,
                taken,
                step_page,
            )
        };
        if let Some(latest) = ahead {
            self.finish_queue_rest(
                route,
                latest,
                true,
                queued,
                hiding_listened,
                from_cache,
                first_version,
                waits,
                queue_generation,
            );
            return;
        }
        let asked_more = step_page.more.clone();
        let api = self.api.clone();
        self.spawn(
            async move { api.complete(step_page).await },
            move |app, (page, whole)| {
                let (page, whole) = app.store_completed_page(
                    &route,
                    account,
                    edits,
                    first_version,
                    taken,
                    asked_more.as_ref(),
                    page,
                    whole,
                );
                app.finish_queue_rest(
                    route,
                    page,
                    whole,
                    queued,
                    hiding_listened,
                    from_cache,
                    first_version,
                    waits,
                    queue_generation,
                );
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_queue_rest(
        self: &Rc<Self>,
        route: Route,
        page: Rc<Page>,
        whole: bool,
        queued: usize,
        hiding_listened: bool,
        from_cache: bool,
        first_version: Option<u64>,
        waits: bool,
        queue_generation: u64,
    ) {
        if self.state.borrow().queue_generation != queue_generation {
            return;
        }
        let tracks = page.header_tracks();
        let len = tracks.len();
        let all_out = waits && {
            let state = self.state.borrow();
            all_batch_excluded(
                tracks,
                &state.settings,
                &state.ratings,
                &state.episodes,
                hiding_listened,
            )
        };
        let next = (whole && page.more.is_some()).then(|| Rc::clone(&page));
        if all_out {
            // Every song filtered, it says so only once the whole list is in.
            if let Some(next) = next {
                self.queue_rest(
                    route,
                    Continuation {
                        page: next,
                        queued: 0,
                        hiding_listened,
                        from_cache,
                        first_version,
                    },
                    true,
                );
                return;
            }
            if !whole {
                self.toast(tr!("Couldn't load the rest of this playlist"));
                return;
            }
        }
        if waits {
            let batch = take_batch_tracks(page, 0, &self.state.borrow().episodes, hiding_listened);
            self.play_tracks(batch, false);
        } else if len > queued {
            let batch =
                take_batch_tracks(page, queued, &self.state.borrow().episodes, hiding_listened);
            // Not deduplicated, as a playlist may list a song twice.
            self.append(batch);
        }
        if let Some(next) = next {
            self.queue_rest(
                route,
                Continuation {
                    page: next,
                    queued: len,
                    hiding_listened,
                    from_cache,
                    first_version,
                },
                false,
            );
        }
    }

    pub(in crate::app) fn download_card(self: &Rc<Self>, kind: &str, id: String) {
        if kind == "song" {
            if let Some(track) = self.song_card(&id) {
                self.download(vec![track]);
            }
            return;
        }
        let Some(kind) = card_kind(kind) else {
            return;
        };
        let api = self.api.clone();
        self.spawn(
            async move { api.card_tracks(kind, &id).await },
            |app, result| match result {
                Ok(tracks) => app.download(tracks),
                Err(e) => app.toast(tr!("Couldn't load: {}", e)),
            },
        );
    }

    /// A song in the queue, from its row or the player bar.
    pub(in crate::app) fn download_queued(self: &Rc<Self>, id: &str, remove: bool) {
        if remove {
            self.remove_download(id);
            return;
        }
        let track = self
            .state
            .borrow()
            .queue
            .items()
            .find(|t| t.id == id)
            .cloned();
        if let Some(track) = track {
            self.download(vec![track]);
        }
    }

    pub(in crate::app) fn track_action(
        self: &Rc<Self>,
        action: &str,
        section: usize,
        index: usize,
    ) {
        let Some(track) = self.section_track(section, index) else {
            return;
        };
        match action {
            "next" | "queue" => self.enqueue_tracks(vec![track], action == "next"),
            "radio" => self.play_with_radio(track),
            "download" => self.download(vec![track]),
            "remove-download" => self.remove_download(&track.id),
            "remove-failed-download" => self.remove_failed_download(&track.id),
            "clear-download-failure" => self.clear_download_failure(&track.id),
            "remove-saved" => self.remove_saved(track.id),
            // An episode's show, in place of an artist.
            "artist" => {
                if let Some(route) = track.artist_route() {
                    self.navigate(route, true);
                }
            }
            "album" => {
                if let Some(id) = track.album_id() {
                    self.navigate(Route::Album(id.to_owned()), true);
                }
            }
            "copy-link" if !track.is_local() => self.copy_link(api::link("song", &track.id)),
            "remove-from-playlist" => {
                let local_id = match &self.state.borrow().route {
                    Route::LocalPlaylist(id) if section == 0 => Some(id.clone()),
                    _ => None,
                };
                if let Some(id) = local_id {
                    self.remove_from_local_playlist(id, vec![track.id]);
                } else {
                    self.remove_from_playlist(section, track);
                }
            }
            "remove-from-history" if section == 0 => self.remove_from_history(index, track),
            "delete-upload" if section == 0 => self.ask_delete_upload(Some(track)),
            "block" => self.toggle_block(track.artists.into_iter().next()),
            "select" => self.track_select(section, index, false),
            "block-song" | "credits" | "versions" | "listened" | "spare" => {
                self.apply_song_action(action, track);
            }
            "match-local" => self.open_local_match(track),
            _ => {}
        }
    }
}

/// Leaves out episodes, then songs over the length set (unknown lengths
/// stay), videos if asked and songs heard this run, falling back to heard
/// songs, then all.
fn radio_tracks(mut tracks: Vec<Track>, played: &Played, settings: &Settings) -> Vec<Track> {
    tracks.retain(|t| !t.is_episode());
    let longest = match settings.radio_max_minutes {
        0 => u32::MAX,
        minutes => minutes * 60,
    };
    let songs_only = |t: &Track| !(settings.radio_songs_only && t.video);
    let wanted = |t: &Track| t.duration.unwrap_or(0) <= longest && songs_only(t);
    let fresh = |t: &Track| wanted(t) && !played.contains(&t.id);
    if tracks.iter().any(fresh) {
        tracks.retain(fresh);
    } else if tracks.iter().any(wanted) {
        tracks.retain(wanted);
    }
    tracks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            ..Default::default()
        }
    }

    fn ids(tracks: Vec<Track>) -> Vec<String> {
        tracks.into_iter().map(|t| t.id).collect()
    }

    fn song(id: &str, secs: Option<u32>, video: bool) -> Track {
        Track {
            duration: secs,
            video,
            ..track(id)
        }
    }

    #[test]
    fn radio_leaves_out_played_songs_unless_nothing_else_remains() {
        let mut played = Played::default();
        played.record("p1");
        played.record("p2");
        let settings = Settings::default();

        let kept = radio_tracks(
            vec![track("p1"), track("new1"), track("p2"), track("new2")],
            &played,
            &settings,
        );
        assert_eq!(ids(kept), vec!["new1", "new2"]);

        let fallback = radio_tracks(vec![track("p1"), track("p2")], &played, &settings);
        assert_eq!(ids(fallback), vec!["p1", "p2"]);
    }

    #[test]
    fn radio_leaves_out_long_songs_and_videos_as_asked() {
        let mut played = Played::default();
        played.record("heard");
        let radio = vec![
            song("heard", Some(60), false),
            song("long", Some(601), false),
            song("video", Some(60), true),
            song("unknown", None, false),
            song("ten", Some(600), false),
        ];
        let mut settings = Settings {
            radio_max_minutes: 10,
            radio_songs_only: true,
            ..Default::default()
        };
        assert_eq!(
            ids(radio_tracks(radio.clone(), &played, &settings)),
            vec!["unknown", "ten"]
        );
        // Heard songs come back before the settings give way.
        let heard_only = vec![radio[0].clone(), radio[2].clone()];
        assert_eq!(
            ids(radio_tracks(heard_only, &played, &settings)),
            vec!["heard"]
        );
        // A radio the settings would empty plays whole.
        let filtered_out = vec![radio[1].clone(), radio[2].clone()];
        assert_eq!(
            ids(radio_tracks(filtered_out, &played, &settings)),
            vec!["long", "video"]
        );
        settings.radio_max_minutes = 0;
        settings.radio_songs_only = false;
        assert_eq!(
            ids(radio_tracks(radio, &played, &settings)),
            vec!["long", "video", "unknown", "ten"]
        );
    }

    #[test]
    fn radio_leaves_out_episodes() {
        let episode = Track {
            episode: Some(Default::default()),
            ..track("episode")
        };
        let settings = Settings {
            radio_songs_only: false,
            ..Default::default()
        };
        let played = Played::default();
        let radio = vec![episode.clone(), track("song")];
        assert_eq!(ids(radio_tracks(radio, &played, &settings)), ["song"]);
        let radio = radio_tracks(vec![episode], &played, &settings);
        assert!(radio.is_empty(), "never kept as the fallback");
    }

    fn episode(id: &str) -> Track {
        Track {
            episode: Some(Default::default()),
            ..track(id)
        }
    }

    fn track_page(tracks: Vec<Track>) -> Rc<Page> {
        Rc::new(Page {
            header: Some(api::Header::default()),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks,
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        })
    }

    #[test]
    fn unfiltered_slice_offset_handles_hidden_listened_and_cached_batches() {
        let mut episodes = Episodes::default();
        episodes.set_listened("e1", true);
        episodes.set_listened("e3", true);
        episodes.set_listened("e4", true);
        episodes.set_listened("e6", true);

        let batch1 = vec![episode("e1"), episode("e2"), episode("e3"), episode("e5")];
        let shown = vec![episode("e2"), episode("e5")];
        assert_eq!(
            unfiltered_slice_offset(&batch1, &shown, |t| episodes.is_listened(&t.id)),
            Some(4)
        );

        // trailing listened episodes in batch 1 advance the offset so they never duplicate
        let trailing_hidden = vec![episode("e1"), episode("e2"), episode("e3"), episode("e4")];
        let shown_one = vec![episode("e2")];
        assert_eq!(
            unfiltered_slice_offset(&trailing_hidden, &shown_one, |t| episodes
                .is_listened(&t.id)),
            Some(4)
        );

        // an already-cached batch 2 stays past the offset instead of getting skipped
        let with_cached_batch2 = vec![
            episode("e1"),
            episode("e2"),
            episode("e3"),
            episode("e5"),
            episode("e6"),
            episode("e7"),
        ];
        assert_eq!(
            unfiltered_slice_offset(&with_cached_batch2, &shown_one, |t| {
                episodes.is_listened(&t.id)
            }),
            Some(3)
        );

        // all-listened batch 1 advances across the hidden prefix only
        let all_listened_then_new = vec![episode("e1"), episode("e3"), episode("e5")];
        assert_eq!(
            unfiltered_slice_offset(&all_listened_then_new, &[], |t| episodes.is_listened(&t.id)),
            Some(2)
        );

        // duplicate tracks in an unfiltered playlist stop right after batch 1
        let dupes = vec![track("a"), track("b"), track("a"), track("c"), track("a")];
        let shown_dupes = vec![track("a"), track("b"), track("a")];
        assert_eq!(
            unfiltered_slice_offset(&dupes, &shown_dupes, |_| false),
            Some(3)
        );

        // diverged cache returns none so continuation_source falls back to the open page
        assert_eq!(
            unfiltered_slice_offset(&[track("a"), track("b")], &[track("z")], |_| false),
            None
        );
    }

    #[test]
    fn continuation_source_falls_back_when_page_cache_is_stale_or_diverged() {
        let route = Route::Playlist("VLPLtest".into());
        let mut settings = Settings::default();
        let episodes = Episodes::default();

        // stale 2-track cache behind a 4-track open page must fall back to the open page
        let stale_cache = track_page(vec![track("t1"), track("t2")]);
        let open_tracks = vec![track("t1"), track("t2"), track("t3"), track("t4")];
        let open_page = track_page(open_tracks.clone());
        let cont = continuation_from_cached(
            Some((&stale_cache, 1)),
            &route,
            &open_page,
            &open_tracks,
            &settings,
            &episodes,
            false,
        )
        .unwrap();
        assert!(Rc::ptr_eq(&cont.page, &open_page));
        assert_eq!(cont.queued, 4);
        assert!(!cont.from_cache);
        assert_eq!(cont.first_version, None);

        // same-length diverged cache missing a shown track also falls back to the open page
        let diverged_cache = track_page(vec![track("t1"), track("t2"), track("x3"), track("x4")]);
        let cont = continuation_from_cached(
            Some((&diverged_cache, 2)),
            &route,
            &open_page,
            &open_tracks,
            &settings,
            &episodes,
            false,
        )
        .unwrap();
        assert!(Rc::ptr_eq(&cont.page, &open_page));
        assert_eq!(cont.queued, 4);
        assert!(!cont.from_cache);
        assert_eq!(cont.first_version, None);

        // matching unfiltered cache is reused with the offset past hidden items
        let mut hidden_explicit = track("t2");
        hidden_explicit.explicit = true;
        settings.explicit_filter = crate::settings::ExplicitFilter::Hide;
        let unfiltered_cache = track_page(vec![track("t1"), hidden_explicit, track("t3")]);
        let shown = vec![track("t1"), track("t3")];
        let filtered_page = track_page(shown.clone());
        let cont = continuation_from_cached(
            Some((&unfiltered_cache, 42)),
            &route,
            &filtered_page,
            &shown,
            &settings,
            &episodes,
            false,
        )
        .unwrap();
        assert!(Rc::ptr_eq(&cont.page, &unfiltered_cache));
        assert_eq!(cont.queued, 3);
        assert!(cont.from_cache);
        assert_eq!(cont.first_version, Some(42));
    }

    #[test]
    fn queue_rest_step_keeps_filtered_fallback_page_over_larger_stale_cache() {
        let podcast = Route::Podcast("MPSPPtest".into());
        let mut episodes = Episodes::default();
        let mut batch1_raw = Vec::with_capacity(100);
        let mut shown_90 = Vec::with_capacity(90);
        for i in 0..100 {
            let id = format!("ep{i:03}");
            if i < 60 {
                episodes.set_listened(&id, true);
            } else {
                shown_90.push(episode(&id));
            }
            batch1_raw.push(episode(&id));
        }
        for i in 100..150 {
            shown_90.push(episode(&format!("ep{i:03}")));
        }

        // stale batch-1 cache has 100 raw tracks while filtered page has 90 shown tracks across batches 1+2
        let stale_cache = track_page(batch1_raw);
        let filtered_page = track_page(shown_90.clone());
        let settings = Settings {
            hides_listened: true,
            ..Default::default()
        };

        let cont = continuation_from_cached(
            Some((&stale_cache, 7)),
            &podcast,
            &filtered_page,
            &shown_90,
            &settings,
            &episodes,
            true,
        )
        .unwrap();
        assert!(Rc::ptr_eq(&cont.page, &filtered_page));
        assert_eq!(cont.queued, 90);
        assert!(!cont.from_cache);

        let mut looked_up = false;
        let (taken, step_page) =
            queue_rest_step(&cont.page, cont.from_cache, cont.first_version, || {
                looked_up = true;
                Some((&stale_cache, 7, 7))
            });
        assert!(!looked_up);
        assert_eq!(taken, None);
        assert_eq!(
            ids(step_page.header_tracks().to_vec()),
            ids(shown_90.clone())
        );

        // completing from the fallback page appends only batch 3 without duplicating batches 1 or 2
        let mut batch3_page = step_page.header_tracks().to_vec();
        episodes.set_listened("ep150", true);
        batch3_page.push(episode("ep150"));
        batch3_page.push(episode("ep151"));
        let appended = take_batch_tracks(track_page(batch3_page), cont.queued, &episodes, true);
        assert_eq!(ids(appended), vec!["ep151"]);

        // same fallback protection applies when a playlist hides explicit tracks
        let playlist = Route::Playlist("VLPLfiltered".into());
        let mut pl_batch1_raw = Vec::with_capacity(100);
        let mut pl_shown_90 = Vec::with_capacity(90);
        for i in 0..100 {
            let mut t = track(&format!("pl{i:03}"));
            if i < 60 {
                t.explicit = true;
            } else {
                pl_shown_90.push(t.clone());
            }
            pl_batch1_raw.push(t);
        }
        for i in 100..150 {
            pl_shown_90.push(track(&format!("pl{i:03}")));
        }
        let pl_stale_cache = track_page(pl_batch1_raw);
        let pl_filtered_page = track_page(pl_shown_90.clone());
        let pl_settings = Settings {
            explicit_filter: crate::settings::ExplicitFilter::Hide,
            ..Default::default()
        };
        let pl_cont = continuation_from_cached(
            Some((&pl_stale_cache, 9)),
            &playlist,
            &pl_filtered_page,
            &pl_shown_90,
            &pl_settings,
            &episodes,
            false,
        )
        .unwrap();
        assert!(Rc::ptr_eq(&pl_cont.page, &pl_filtered_page));
        assert_eq!(pl_cont.queued, 90);
        assert!(!pl_cont.from_cache);
        let (pl_taken, pl_step) = queue_rest_step(
            &pl_cont.page,
            pl_cont.from_cache,
            pl_cont.first_version,
            || Some((&pl_stale_cache, 9, 9)),
        );
        assert_eq!(pl_taken, None);
        assert_eq!(ids(pl_step.header_tracks().to_vec()), ids(pl_shown_90));

        // cache-backed continuations step from a newer batch in the same lineage only
        let advanced_cache = track_page((0..120).map(|i| track(&format!("pl{i:03}"))).collect());
        let (taken, step) = queue_rest_step(&pl_stale_cache, true, Some(5), || {
            Some((&advanced_cache, 11, 5))
        });
        assert_eq!(taken, Some(11));
        assert_eq!(step.header_tracks().len(), 120);

        // A refreshed copy with a different first_version is never mixed with an older continuation.
        let (taken, step) = queue_rest_step(&pl_stale_cache, true, Some(5), || {
            Some((&advanced_cache, 11, 6))
        });
        assert_eq!(taken, None);
        assert_eq!(step.header_tracks().len(), 100);

        let shorter_cache = track_page(vec![track("pl000")]);
        let (taken, step) = queue_rest_step(&pl_stale_cache, true, Some(5), || {
            Some((&shorter_cache, 12, 5))
        });
        assert_eq!(taken, None);
        assert_eq!(step.header_tracks().len(), 100);
    }

    #[test]
    fn take_batch_tracks_drops_listened_from_later_batches_without_duplicating_batch_one() {
        let mut episodes = Episodes::default();
        episodes.set_listened("e1", true);
        episodes.set_listened("e3", true);
        episodes.set_listened("e5", true);

        let batch1_unfiltered = vec![episode("e1"), episode("e2"), episode("e3"), episode("e4")];
        let batch1_shown = vec![episode("e2"), episode("e4")];
        let queued = unfiltered_slice_offset(&batch1_unfiltered, &batch1_shown, |t| {
            episodes.is_listened(&t.id)
        })
        .unwrap();
        assert_eq!(queued, 4);

        let completed = track_page(vec![
            episode("e1"),
            episode("e2"),
            episode("e3"),
            episode("e4"),
            episode("e5"),
            episode("e6"),
        ]);
        let appended = take_batch_tracks(Rc::clone(&completed), queued, &episodes, true);
        assert_eq!(ids(appended), vec!["e6"]);

        // when not hiding listened, later batches keep listened episodes untouched
        let kept = take_batch_tracks(Rc::clone(&completed), queued, &episodes, false);
        assert_eq!(ids(kept), vec!["e5", "e6"]);

        // uniquely owned page takes from 0 and filters listened for the `waits` start path
        let waited = take_batch_tracks(completed, 0, &episodes, true);
        assert_eq!(ids(waited), vec!["e2", "e4", "e6"]);
    }

    #[test]
    fn all_batch_excluded_combines_listened_and_queue_filters() {
        let mut episodes = Episodes::default();
        episodes.set_listened("e1", true);
        episodes.set_listened("e2", true);
        let mut ratings = Ratings::new();
        let mut settings = Settings::default();

        let all_listened = vec![episode("e1"), episode("e2")];
        assert!(all_batch_excluded(
            &all_listened,
            &settings,
            &ratings,
            &episodes,
            true
        ));
        assert!(!all_batch_excluded(
            &all_listened,
            &settings,
            &ratings,
            &episodes,
            false
        ));

        // one unplayed episode makes the batch playable
        let mixed = vec![episode("e1"), episode("e3")];
        assert!(!all_batch_excluded(
            &mixed, &settings, &ratings, &episodes, true
        ));

        // listened plus explicit-skipped or disliked counts as all excluded when hiding listened
        let mut explicit_ep = episode("e3");
        explicit_ep.explicit = true;
        settings.explicit_filter = crate::settings::ExplicitFilter::Skip;
        let listened_and_explicit = vec![episode("e1"), explicit_ep];
        assert!(all_batch_excluded(
            &listened_and_explicit,
            &settings,
            &ratings,
            &episodes,
            true
        ));
        assert!(!all_batch_excluded(
            &listened_and_explicit,
            &settings,
            &ratings,
            &episodes,
            false
        ));

        settings.explicit_filter = crate::settings::ExplicitFilter::Off;
        settings.skip_disliked = true;
        ratings.insert("e4".into(), api::Rating::Dislike);
        let listened_and_disliked = vec![episode("e1"), episode("e4")];
        assert!(all_batch_excluded(
            &listened_and_disliked,
            &settings,
            &ratings,
            &episodes,
            true
        ));
    }

    #[test]
    fn export_format_maps_header_actions() {
        assert!(matches!(
            export_format("export-csv"),
            Some(ExportFormat::Csv)
        ));
        assert!(matches!(
            export_format("export-m3u8"),
            Some(ExportFormat::M3u8)
        ));
        assert!(matches!(
            export_format("export-json"),
            Some(ExportFormat::Json)
        ));
        assert!(export_format("export-txt").is_none());
        assert!(export_format("").is_none());
    }

    #[test]
    fn filter_listened_drops_only_listened_episodes_when_hiding() {
        let mut episodes = Episodes::default();
        episodes.set_listened("e1", true);
        episodes.set_listened("e3", true);

        let mut kept = vec![episode("e1"), episode("e2"), episode("e3"), episode("e4")];
        filter_listened(&mut kept, &episodes, false);
        assert_eq!(ids(kept), vec!["e1", "e2", "e3", "e4"]);

        let mut filtered = vec![episode("e1"), episode("e2"), episode("e3"), episode("e4")];
        filter_listened(&mut filtered, &episodes, true);
        assert_eq!(ids(filtered), vec!["e2", "e4"]);
    }

    #[test]
    fn header_tracks_for_skips_failed_downloads_section() {
        let section = |title: &str, tracks: Vec<Track>| Section::Tracks {
            title: title.into(),
            tracks,
            mode: QueueMode::Section,
            numbered: false,
        };
        let failed = tr!("Couldn't download");
        let saved = tr!("Saved while playing");

        // downloaded songs win over failed and saved sections
        let all_three = Page {
            header: Some(api::Header::default()),
            sections: vec![
                section("", vec![track("d1")]),
                section(failed, vec![track("f1")]),
                section(saved, vec![track("s1")]),
            ],
            ..Default::default()
        };
        assert_eq!(
            ids(header_tracks_for(&Route::Downloads, &all_three).to_vec()),
            vec!["d1"]
        );

        // when only failed and saved exist, play falls through to saved and skips failed
        let failed_and_saved = Page {
            header: Some(api::Header::default()),
            sections: vec![
                section(failed, vec![track("f1")]),
                section(saved, vec![track("s1"), track("s2")]),
            ],
            ..Default::default()
        };
        assert_eq!(
            ids(header_tracks_for(&Route::Downloads, &failed_and_saved).to_vec()),
            vec!["s1", "s2"]
        );

        // failed-only downloads page exposes nothing for header play or shuffle
        let failed_only = Page {
            header: Some(api::Header::default()),
            sections: vec![section(failed, vec![track("f1")])],
            ..Default::default()
        };
        assert!(header_tracks_for(&Route::Downloads, &failed_only).is_empty());

        // headerless page and non-Downloads routes keep standard header_tracks behaviour
        let headerless = Page {
            header: None,
            sections: vec![section(saved, vec![track("s1")])],
            ..Default::default()
        };
        assert!(header_tracks_for(&Route::Downloads, &headerless).is_empty());
        assert_eq!(
            ids(header_tracks_for(&Route::Playlist("PL1".into()), &failed_only).to_vec()),
            vec!["f1"]
        );
    }

    #[test]
    fn select_all_takes_only_the_songs_on_show() {
        use crate::{RowItem, TrackItem};
        use slint::{ModelRc, VecModel};

        let section = |ids: &[&str]| Section::Tracks {
            title: Default::default(),
            tracks: ids.iter().map(|&id| track(id)).collect(),
            mode: QueueMode::Section,
            numbered: false,
        };
        // A list still loading holds only its first batch, and the shelf shows two of three.
        let sections = [section(&["a", "b", "c"]), section(&["s1", "s2", "s3"])];
        let row = |kind, section, index| RowItem {
            kind,
            section,
            index,
            ..Default::default()
        };
        let shelf = RowItem {
            tracks: ModelRc::new(VecModel::from(vec![TrackItem::default(); 2])),
            ..row(RowKind::Songs, 1, 0)
        };
        let page = VecModel::from(vec![
            row(RowKind::Title, 0, 0),
            row(RowKind::Track, 0, 0),
            row(RowKind::Track, 0, 1),
            row(RowKind::Track, 0, 2),
            row(RowKind::Track, 0, 9),
            row(RowKind::Track, -1, 0),
            shelf,
        ]);
        let keys = |rows: &VecModel<RowItem>| {
            let mut keys: Vec<String> = shown_select_keys(&sections, rows).into_iter().collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&page), ["a", "b", "c", "s1", "s2"]);
        // A find narrowed to one match takes only that one.
        let found = VecModel::from(vec![row(RowKind::Track, 0, 1)]);
        assert_eq!(keys(&found), ["b"]);
    }

    #[test]
    fn select_all_picks_every_shown_song_then_clears_them() {
        let set = |keys: &[&str]| keys.iter().map(|&k| k.to_owned()).collect::<HashSet<_>>();
        let mut selected = set(&["a", "hidden"]);
        toggle_all(&mut selected, set(&["a", "b"]));
        assert_eq!(selected, set(&["a", "b"]), "songs out of a find drop out");
        toggle_all(&mut selected, set(&["a", "b"]));
        assert!(selected.is_empty());
        toggle_all(&mut selected, HashSet::new());
        assert!(selected.is_empty(), "nothing on show changes nothing");
    }

    #[test]
    fn a_find_keeps_only_the_picked_songs_it_shows() {
        use crate::RowItem;
        use slint::VecModel;

        let sections = [Section::Tracks {
            title: Default::default(),
            tracks: ["a", "b", "c", "d"].map(track).to_vec(),
            mode: QueueMode::Section,
            numbered: false,
        }];
        let found = VecModel::from(
            [1, 3]
                .map(|index| RowItem {
                    kind: RowKind::Track,
                    index,
                    ..Default::default()
                })
                .to_vec(),
        );
        let set = |keys: &[&str]| keys.iter().map(|&k| k.to_owned()).collect::<HashSet<_>>();
        let mut selected = set(&["a", "b", "c"]);
        keep_shown(&mut selected, &sections, &found);
        assert_eq!(selected, set(&["b"]));
    }
}
