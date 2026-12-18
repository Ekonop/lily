//! Edits to the account's own playlists, from the page showing one, and new
//! ones saved. Songs removed or moved show so at once, and go back should
//! YouTube refuse.

use std::{
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
    rc::Rc,
};

use slint::{ComponentHandle, Model};

use super::local_library::created_playlist_card;
use crate::app::{
    App, HistoryEntry,
    browse::{items::track_row_for, page::sorted_here},
    s,
    undo::Edit,
};
use crate::{
    Api as ApiGlobal, RowKind,
    api::{
        self, Card, CardKind, CardLayout, LibraryList, Page, PlaylistPrivacy, Route, Section,
        Track, lyrics::matching,
    },
    i18n::{self, tr, trn},
    settings,
};

/// Matches `api::library::PER_REQUEST`, above which a failed delete may have partially applied.
const REMOVE_BATCH_LIMIT: usize = 100;

/// The playlist an edit is made to.
pub(in crate::app) struct Target {
    pub(in crate::app) id: String,
    account: u64,
}

/// Songs taken off one of the account's playlists, each with where it was.
pub(in crate::app) struct Removed {
    pub(in crate::app) target: Target,
    pub(in crate::app) taken: Vec<(usize, Track)>,
    pub(in crate::app) dedup: bool,
}

impl Removed {
    /// Its playlist, should a refusal have let earlier batches through.
    pub(in crate::app) fn partly_sent(&self) -> Option<Route> {
        (self.taken.len() > REMOVE_BATCH_LIMIT).then(|| Route::Playlist(self.target.id.clone()))
    }
}

/// A playlist gone from the sidebar, with its card and where it was.
pub(in crate::app) struct Deleted {
    pub(in crate::app) id: String,
    pub(in crate::app) title: String,
    account: u64,
    card: Option<(usize, Card)>,
    /// The page left for, should the playlist have been on screen.
    left_for: Option<Route>,
}

pub(in crate::app) fn songs(page: &mut Page) -> Option<&mut Vec<Track>> {
    match page.sections.first_mut() {
        Some(Section::Tracks { tracks, .. }) => Some(tracks),
        _ => None,
    }
}

/// Counts `change` more songs in the header, whose count takes in those past
/// the ones loaded.
pub(super) fn recount(page: &mut Page, change: i64) {
    let count = song_count(page).map(|n| n.saturating_add_signed(change));
    let meta = api::playlist_meta(count, page.header_tracks(), page.more.is_none());
    if let Some(header) = &mut page.header {
        header.count = count;
        header.meta = meta;
    }
}

fn song_count(page: &Page) -> Option<u64> {
    page.header.as_ref()?.count
}

/// Takes the entry `entry` out of the page's songs: where it was, the song,
/// and the entry that followed it.
fn take(page: &mut Page, entry: &str) -> Option<(usize, Track, Option<String>)> {
    let tracks = songs(page)?;
    let at = tracks
        .iter()
        .position(|t| t.set_video_id.as_deref() == Some(entry))?;
    let track = tracks.remove(at);
    let next = tracks.get(at).and_then(|t| t.set_video_id.clone());
    recount(page, -1);
    Some((at, track, next))
}

/// Puts `track` among the page's songs before the entry `before`, last
/// without one, or at `at` should that entry be gone too; answers where.
/// None should the songs hold it already, as a fresh copy would.
fn put(page: &mut Page, track: Track, before: Option<&str>, at: usize) -> Option<usize> {
    let tracks = songs(page)?;
    if tracks.iter().any(|t| t.set_video_id == track.set_video_id) {
        return None;
    }
    let at = match before {
        None => tracks.len(),
        Some(before) => tracks
            .iter()
            .position(|t| t.set_video_id.as_deref() == Some(before))
            .unwrap_or(at.min(tracks.len())),
    };
    tracks.insert(at, track);
    recount(page, 1);
    Some(at)
}

/// Takes every matching entry out in one go, returning each original index and track in order.
fn take_entries(page: &mut Page, entries: &HashSet<String>) -> Option<Vec<(usize, Track)>> {
    let tracks = songs(page)?;
    let taken: Vec<(usize, Track)> = tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            t.set_video_id
                .as_deref()
                .is_some_and(|e| entries.contains(e))
        })
        .map(|(i, t)| (i, t.clone()))
        .collect();
    if taken.is_empty() {
        return None;
    }
    tracks.retain(|t| {
        !t.set_video_id
            .as_deref()
            .is_some_and(|e| entries.contains(e))
    });
    recount(page, -(taken.len() as i64));
    Some(taken)
}

/// Puts batch-removed entries back at their original indices, skipping any already present.
fn put_entries(page: &mut Page, taken: &[(usize, Track)]) -> Vec<(usize, Track)> {
    let Some(tracks) = songs(page) else {
        return Vec::new();
    };
    let mut to_insert: Vec<(usize, usize)> = Vec::with_capacity(taken.len());
    {
        let mut existing: HashSet<Option<&str>> =
            HashSet::with_capacity(tracks.len() + taken.len());
        for t in tracks.iter() {
            existing.insert(t.set_video_id.as_deref());
        }
        for (idx, (at, track)) in taken.iter().enumerate() {
            if existing.insert(track.set_video_id.as_deref()) {
                to_insert.push((*at, idx));
            }
        }
    }
    if to_insert.is_empty() {
        return Vec::new();
    }
    let mut restored = Vec::with_capacity(to_insert.len());
    if to_insert.len() > 1 && to_insert.windows(2).all(|w| w[0].0 < w[1].0) {
        let mut kept = std::mem::take(tracks).into_iter();
        let mut merged = Vec::with_capacity(kept.len() + to_insert.len());
        for (at, idx) in to_insert {
            merged.extend(kept.by_ref().take(at.saturating_sub(merged.len())));
            let pos = merged.len();
            let track = &taken[idx].1;
            merged.push(track.clone());
            restored.push((pos, track.clone()));
        }
        merged.extend(kept);
        *tracks = merged;
    } else {
        for (at, idx) in to_insert {
            let track = &taken[idx].1;
            let pos = at.min(tracks.len());
            tracks.insert(pos, track.clone());
            restored.push((pos, track.clone()));
        }
    }
    recount(page, restored.len() as i64);
    restored
}

/// Finds duplicate playlist entries by `video_id` or folded title + artist + duration within 2 s,
/// always keeping the first occurrence and returning later duplicates that carry a `set_video_id`.
pub(in crate::app) fn duplicate_tracks(tracks: &[Track]) -> Vec<(usize, Track)> {
    let mut seen_ids: HashSet<&str> = HashSet::with_capacity(tracks.len());
    let mut by_title: HashMap<String, Vec<(usize, u32)>> = HashMap::new();
    let mut duplicates = Vec::new();

    for (index, track) in tracks.iter().enumerate() {
        let (base_title, versions) = matching::parts(&track.title);
        let duplicate_id = !seen_ids.insert(track.id.as_str());
        let duplicate_song = !duplicate_id
            && by_title.get(&base_title).is_some_and(|candidates| {
                let artists = track.artist_names();
                candidates.iter().any(|&(kept_idx, kept_versions)| {
                    let kept = &tracks[kept_idx];
                    versions == kept_versions
                        && matches!(
                            (kept.duration, track.duration),
                            (Some(a), Some(b)) if a.abs_diff(b) <= 2
                        )
                        && matching::same_song(
                            kept,
                            &track.title,
                            &artists,
                            track.duration.map(f64::from),
                        )
                })
            });
        if duplicate_id || duplicate_song {
            if track.set_video_id.is_some() {
                duplicates.push((index, track.clone()));
            }
        } else {
            by_title
                .entry(base_title)
                .or_default()
                .push((index, versions));
        }
    }
    duplicates
}

/// Inserts a newly created playlist card after Liked music in a Library or Playlists page.
fn insert_playlist_card_in_page(route: &Route, page: &mut Page, card: &Card) -> bool {
    let playlists_title = tr!("Playlists");
    for section in &mut page.sections {
        let Section::Cards { title, cards, .. } = section else {
            continue;
        };
        let is_playlist_section = *route == Route::LibraryPlaylists
            || title == playlists_title
            || cards.iter().any(|c| c.kind == CardKind::Playlist);
        if !is_playlist_section {
            continue;
        }
        if cards.iter().any(|c| c.id == card.id) {
            return false;
        }
        let at = cards.iter().position(|c| c.id.starts_with("PL"));
        cards.insert(at.unwrap_or(cards.len()), card.clone());
        return true;
    }
    match route {
        Route::Library => {
            page.sections.insert(
                0,
                Section::Cards {
                    title: tr!("Playlists").to_owned(),
                    cards: vec![card.clone()],
                    layout: CardLayout::Grid,
                },
            );
            true
        }
        Route::LibraryPlaylists => {
            page.sections.push(Section::Cards {
                title: String::new(),
                cards: vec![card.clone()],
                layout: CardLayout::Grid,
            });
            true
        }
        _ => false,
    }
}

/// Moves the entry `entry` before `before`, as `put` places it: from where to
/// where, and the entry that followed it.
fn shift(
    page: &mut Page,
    entry: &str,
    before: Option<&str>,
    at: usize,
) -> Option<(usize, usize, Option<String>)> {
    let (from, track, next) = take(page, entry)?;
    Some((from, put(page, track, before, at)?, next))
}

/// The entry song `from` lands before at `to`, `Some(None)` for the end.
fn successor(page: &Page, from: usize, to: usize) -> Option<Option<String>> {
    let tracks = page.header_tracks();
    let mut rest = tracks
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != from)
        .map(|(_, t)| t);
    match rest.nth(to) {
        Some(t) => t.set_video_id.clone().map(Some),
        None => (song_count(page).is_none_or(|n| n <= tracks.len() as u64)).then_some(None),
    }
}

/// Takes `route` out of the history, and the repeats that leaves side by
/// side; answers the entry to go back to should `route` be the one `shown`.
fn forget(
    back: &mut Vec<HistoryEntry>,
    forward: &mut Vec<HistoryEntry>,
    route: &Route,
    shown: &Route,
) -> Option<HistoryEntry> {
    for stack in [&mut *back, &mut *forward] {
        stack.retain(|e| e.route != *route);
        stack.dedup_by(|a, b| a.route == b.route);
    }
    let to = (shown == route).then(|| back.pop()).flatten();
    let here = match &to {
        Some(entry) => entry.route.clone(),
        None if shown == route => Route::Library,
        None => shown.clone(),
    };
    for stack in [back, forward] {
        if stack.last().is_some_and(|e| e.route == here) {
            stack.pop();
        }
    }
    to
}

impl App {
    /// The account's own playlist on screen, loaded whole, which the page's
    /// menus and dragging offer to edit.
    fn own_playlist(&self) -> Option<Target> {
        if !self.ui().global::<ApiGlobal>().get_own_playlist() {
            return None;
        }
        let state = self.state.borrow();
        let Route::Playlist(id) = &state.route else {
            return None;
        };
        Some(Target {
            id: id.clone(),
            account: state.account,
        })
    }

    /// Offers the page's edits should it be one of the account's own
    /// playlists, or uploads, loaded whole, so every entry's place is known.
    pub(in crate::app) fn offer_edits(&self) {
        let state = self.state.borrow();
        let whole = (state.signed_in && state.page.more.is_none())
            .then_some(state.page.header.as_ref())
            .flatten();
        let header = whole.filter(|h| h.editable);
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        let uploads = whole.is_some() && state.route.is_upload();
        api.set_uploads_shown(uploads);
        api.set_upload_album(uploads && state.route.upload_entity().is_some());
        api.set_own_playlist(header.is_some());
        // Dragging only makes sense with the songs in YouTube's order, all shown.
        api.set_can_reorder(
            header.is_some() && !sorted_here(&state.route, &state.settings) && !self.finding(),
        );
        api.set_own_songs(state.page.header_tracks().len() as i32);
        api.set_own_privacy(match header.and_then(|h| h.privacy) {
            Some(PlaylistPrivacy::Public) => 0,
            Some(PlaylistPrivacy::Unlisted) => 1,
            _ => 2,
        });
    }

    /// Applies `edit` to the playlist's cached copy and, while it is on
    /// screen, to that, answering what it gave there.
    fn edit_page<R>(&self, target: &Target, edit: impl Fn(&mut Page) -> R) -> Option<R> {
        let shown = self.own_playlist().is_some_and(|t| t.id == target.id);
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        // Signed in or out meanwhile, the playlist is the last account's.
        if state.account != target.account {
            return None;
        }
        let route = Route::Playlist(target.id.clone());
        *state.page_edits.entry(route.clone()).or_default() += 1;
        let (in_cache, given) = state.edit_page_in_place(&route, shown, edit);
        if in_cache && let Some((_, at)) = state.page_cache.get_mut(&route) {
            // As fresh as YouTube's, which may not show the edit yet.
            at.mark_fresh();
            state.page_stamp_seq += 1;
            at.version = state.page_stamp_seq;
        }
        drop(guard);
        self.keep_on_disk(&route);
        given
    }

    /// After a rollback, drops a playlist's cached copy when it's sorted here,
    /// as the shown copy's places don't fit YouTube's order.
    fn forget_if_sorted(&self, target: &Target) {
        let route = Route::Playlist(target.id.clone());
        if sorted_here(&route, &self.state.borrow().settings) {
            self.forget_page(&route);
        }
    }

    pub(in crate::app) fn header_changed(self: &Rc<Self>) {
        self.offer_edits();
        self.refresh_header();
        self.offer_find();
    }

    /// The songs' rows follow their column labels.
    fn first_song_row(&self) -> Option<usize> {
        self.find_row(RowKind::Columns).map(|row| row + 1)
    }

    /// Numbers the song rows `songs` by where they now are, which their
    /// callbacks and artwork go by.
    fn renumber(&self, first: usize, songs: RangeInclusive<usize>) {
        for index in songs {
            let r = first + index;
            let Some(mut row) = self.rows().row_data(r).filter(|r| r.kind == RowKind::Track) else {
                break;
            };
            if row.index != index as i32 {
                row.index = index as i32;
                row.track.number = s((index + 1).to_string());
                self.rows().set_row_data(r, row);
            }
        }
    }

    pub(super) fn take_row(&self, at: usize) {
        if let Some(first) = self.first_song_row()
            && first + at < self.rows().row_count()
        {
            self.rows().remove(first + at);
            self.renumber(first, at..=usize::MAX);
            if !self.state.borrow().page_selected.is_empty() {
                self.refresh_page_selection_ui();
            }
        }
    }

    /// Removes ascending track indices in reverse order and renumbers once from the earliest gap.
    fn take_rows(&self, indices: &[usize]) {
        let Some(first) = self.first_song_row() else {
            return;
        };
        let Some(&earliest) = indices.first() else {
            return;
        };
        for &at in indices.iter().rev() {
            if first + at < self.rows().row_count() {
                self.rows().remove(first + at);
            }
        }
        self.renumber(first, earliest..=usize::MAX);
        if !self.state.borrow().page_selected.is_empty() {
            self.refresh_page_selection_ui();
        }
    }

    /// Re-inserts rolled-back track rows in ascending order and renumbers once.
    fn put_rows(&self, restored: &[(usize, Track)]) {
        let Some(first) = self.first_song_row() else {
            return;
        };
        let Some(&(earliest, _)) = restored.first() else {
            return;
        };
        let rows: Vec<_> = {
            let state = self.state.borrow();
            restored
                .iter()
                .map(|(at, track)| track_row_for(track, *at, false, 0, &state, false, false))
                .collect()
        };
        for ((at, _), row) in restored.iter().zip(rows) {
            self.rows()
                .insert((first + *at).min(self.rows().row_count()), row);
        }
        self.renumber(first, earliest..=usize::MAX);
        if !self.state.borrow().page_selected.is_empty() {
            self.refresh_page_selection_ui();
        }
    }

    /// Inserts a newly created playlist card into cached Library pages, any open Library view, and sidebar.
    pub(super) fn add_created_playlist_card(self: &Rc<Self>, card: Card) {
        let mut reshow = None;
        for route in [Route::Library, Route::LibraryPlaylists] {
            let changed_cache = {
                let mut guard = self.state.borrow_mut();
                let state = &mut *guard;
                *state.page_edits.entry(route.clone()).or_default() += 1;
                let shown = state.route == route;
                let mut first_changed = None;
                let (in_cache, in_page) = state.edit_page_in_place(&route, shown, |page| {
                    let changed = insert_playlist_card_in_page(&route, page, &card);
                    first_changed.get_or_insert(changed);
                    changed
                });
                let cache_changed = in_cache && first_changed == Some(true);
                if cache_changed && let Some((_, at)) = state.page_cache.get_mut(&route) {
                    at.mark_fresh();
                    state.page_stamp_seq += 1;
                    at.version = state.page_stamp_seq;
                }
                if shown && (cache_changed || in_page == Some(true)) {
                    reshow = Some(
                        state
                            .page_cache
                            .get(&route)
                            .map(|(page, _)| Rc::clone(page))
                            .unwrap_or_else(|| Rc::clone(&state.page)),
                    );
                }
                cache_changed
            };
            if changed_cache {
                self.keep_on_disk(&route);
            } else {
                self.forget_page(&route);
            }
        }
        if let Some(page) = reshow {
            self.prepare_reshow();
            self.show_page(page);
        }
        self.edit_library(move |cards| {
            if !cards.iter().any(|c| c.id == card.id) {
                // First among the account's own, after Liked music.
                let at = cards.iter().position(|c| c.id.starts_with("PL"));
                cards.insert(at.unwrap_or(cards.len()), card);
            }
        });
    }

    /// Creates an empty private playlist and inserts it into Library and the sidebar at once.
    pub(in crate::app) fn create_empty_playlist(self: &Rc<Self>, title: String) {
        let title = title.trim().to_owned();
        if title.is_empty() {
            return;
        }
        let account = {
            let state = self.state.borrow();
            if !state.signed_in {
                return;
            }
            state.account
        };
        let api = self.edit_api.borrow().pinned();
        let name = title.clone();
        self.spawn(
            async move { api.create_playlist(&name, &[]).await },
            move |app, result| {
                let created = match result {
                    Ok(created) => created,
                    Err(e) => {
                        app.toast(tr!("Couldn't create the playlist: {}", e));
                        return;
                    }
                };
                app.toast(tr!("Created \u{201c}{}\u{201d}", title));
                if app.state.borrow().account != account {
                    return;
                }
                app.add_created_playlist_card(created_playlist_card(created.id, title, 0, None));
            },
        );
    }

    /// Returns duplicate entries in `playlist_id` when its whole editable page is loaded.
    pub(in crate::app) fn find_playlist_duplicates(
        &self,
        playlist_id: &str,
    ) -> Vec<(usize, Track)> {
        let state = self.state.borrow();
        let route = Route::Playlist(playlist_id.to_owned());
        let page = if state.route == route {
            Some(&state.page)
        } else {
            state.page_cache.get(&route).map(|(p, _)| p)
        };
        match page {
            Some(page)
                if page.more.is_none() && page.header.as_ref().is_some_and(|h| h.editable) =>
            {
                duplicate_tracks(page.header_tracks())
            }
            _ => Vec::new(),
        }
    }

    /// Optimistically removes duplicate tracks from an open editable playlist, rolling back on failure.
    pub(in crate::app) fn remove_playlist_duplicates(self: &Rc<Self>, playlist_id: String) {
        let Some(target) = self.own_playlist().filter(|t| t.id == playlist_id) else {
            return;
        };
        let dupes = self.find_playlist_duplicates(&target.id);
        if dupes.is_empty() {
            self.toast(tr!("No duplicates found"));
            return;
        }
        let entries: HashSet<String> = dupes
            .iter()
            .filter_map(|(_, t)| t.set_video_id.clone())
            .collect();
        self.remove_entries_batch(target, entries, true);
    }

    /// Removes selected entries from the open editable YouTube playlist, rolling back on failure.
    pub(in crate::app) fn remove_tracks_from_own_playlist(self: &Rc<Self>, tracks: Vec<Track>) {
        let Some(target) = self.own_playlist() else {
            return;
        };
        let entries: HashSet<String> = tracks.into_iter().filter_map(|t| t.set_video_id).collect();
        if entries.is_empty() {
            self.toast(tr!("Can't remove the song"));
            return;
        }
        self.remove_entries_batch(target, entries, false);
    }

    /// Shown at once; YouTube hears of it once Undo goes.
    fn remove_entries_batch(
        self: &Rc<Self>,
        target: Target,
        entries: HashSet<String>,
        dedup: bool,
    ) {
        let Some(taken) = self
            .edit_page(&target, |page| take_entries(page, &entries))
            .flatten()
        else {
            if dedup {
                self.toast(tr!("No duplicates found"));
            }
            return;
        };
        let indices: Vec<usize> = taken.iter().map(|(i, _)| *i).collect();
        self.take_rows(&indices);
        self.header_changed();
        self.recount_in_sidebar(&target.id, -(taken.len() as i64), None);
        let count = taken.len() as u64;
        let message = if dedup {
            trn!("Removed {n} duplicate", "Removed {n} duplicates", count)
        } else {
            trn!(
                "Removed {n} song from playlist",
                "Removed {n} songs from playlist",
                count
            )
        };
        let removed = Removed {
            target,
            taken,
            dedup,
        };
        self.offer_undo(message, Edit::Songs(removed));
    }

    /// Undone, or refused: the songs back where they were.
    pub(in crate::app) fn put_back_songs(self: &Rc<Self>, removed: &Removed) {
        let back = self.edit_page(&removed.target, |page| put_entries(page, &removed.taken));
        self.forget_if_sorted(&removed.target);
        let target = &removed.target;
        if self.state.borrow().account == target.account {
            self.recount_in_sidebar(&target.id, removed.taken.len() as i64, None);
        }
        if let Some(restored) = back
            && !restored.is_empty()
        {
            self.put_rows(&restored);
            self.header_changed();
        }
    }

    fn move_row(&self, from: usize, to: usize) {
        let Some(first) = self.first_song_row() else {
            return;
        };
        let Some(row) = self.rows().row_data(first + from) else {
            return;
        };
        self.rows().remove(first + from);
        self.rows()
            .insert((first + to).min(self.rows().row_count()), row);
        self.renumber(first, from.min(to)..=from.max(to));
    }

    /// Updates and persists the sidebar's playlists without redrawing it yet.
    fn save_library_edit(self: &Rc<Self>, edit: impl FnOnce(&mut Vec<Card>)) {
        let cards = {
            let mut state = self.state.borrow_mut();
            // A load already asked for may predate the edit.
            state.library_generation += 1;
            edit(&mut state.library);
            state.library.clone()
        };
        self.spawn(async move { settings::save_library(&cards) }, |_, ()| {});
    }

    /// Shows a playlist made, renamed or deleted in the sidebar at once, as
    /// YouTube's list can take a moment to.
    pub(in crate::app) fn edit_library(self: &Rc<Self>, edit: impl FnOnce(&mut Vec<Card>)) {
        self.save_library_edit(edit);
        self.list_library();
    }

    /// Moves the sidebar playlist `id`'s song count by `change`, and gives it
    /// `thumb` should it have no art, from what's in hand rather than a reload.
    pub(in crate::app) fn recount_in_sidebar(
        self: &Rc<Self>,
        id: &str,
        change: i64,
        thumb: Option<String>,
    ) {
        let (subtitle, thumb) = {
            let state = self.state.borrow();
            let Some(card) = state.library.iter().find(|c| c.id == id) else {
                return;
            };
            let subtitle = (change != 0)
                .then(|| api::recount_songs(&card.subtitle, change))
                .flatten();
            (subtitle, thumb.filter(|_| card.thumb.is_none()))
        };
        if subtitle.is_none() && thumb.is_none() {
            return;
        }
        // Library's own cards show the count too.
        self.forget_page(&Route::Library);
        self.forget_page(&Route::LibraryPlaylists);
        let new_art = thumb.is_some();
        let shown = subtitle.clone();
        self.save_library_edit(|cards| {
            if let Some(card) = cards.iter_mut().find(|c| c.id == id) {
                if let Some(subtitle) = subtitle {
                    card.subtitle = subtitle;
                }
                if thumb.is_some() {
                    card.thumb = thumb;
                }
            }
        });
        if new_art {
            return self.list_library();
        }
        // Only the words changed, so the sidebar keeps its art.
        let at = self.library.iter().position(|item| item.id == id);
        if let (Some(at), Some(subtitle)) = (at, shown)
            && let Some(mut item) = self.library.row_data(at)
        {
            item.subtitle = s(subtitle);
            self.library.set_row_data(at, item);
        }
    }

    /// Saves `ids` as a private playlist called `title`, toasting how it went,
    /// then `done` with whether the playlist was made.
    pub(in crate::app) fn save_playlist(
        self: &Rc<Self>,
        title: String,
        mut ids: Vec<String>,
        thumb: Option<String>,
        done: impl FnOnce(&Rc<Self>, bool) + 'static,
    ) {
        // YouTube refuses a song already in the playlist.
        let mut seen = HashSet::with_capacity(ids.len());
        ids.retain(|id| seen.insert(id.clone()));
        self.toast(trn!(
            "Saving {n} song as a playlist…",
            "Saving {n} songs as a playlist…",
            ids.len() as u64
        ));
        let api = self.edit_api.borrow().pinned();
        let name = title.clone();
        let account = self.state.borrow().account;
        self.spawn(
            async move { api.create_playlist(&name, &ids).await },
            move |app, result| {
                let created = match result {
                    Ok(created) => created,
                    Err(e) => {
                        app.toast(tr!("Couldn't save the playlist: {}", e));
                        return done(app, false);
                    }
                };
                done(app, true);
                app.toast(match &created.failed {
                    None => tr!("Saved as \u{201c}{}\u{201d}", title),
                    Some(e) => trn!(
                        "Saved only the first {n} song to \u{201c}{}\u{201d}: {}",
                        "Saved only the first {n} songs to \u{201c}{}\u{201d}: {}",
                        created.saved as u64,
                        title,
                        e
                    ),
                });
                // Signed in or out meanwhile, it is the last account's.
                if app.state.borrow().account != account {
                    return;
                }
                // YouTube's list of playlists takes a while to hold one just
                // made, so it joins Library and the sidebar here rather than by a reload.
                let card = created_playlist_card(created.id, title, created.saved, thumb);
                app.add_created_playlist_card(card);
            },
        );
    }

    /// Opens the shared rename or delete confirmation dialog for a playlist;
    /// a YouTube one's rename edits its `description` too.
    pub(in crate::app) fn open_playlist_edit_dialog(
        &self,
        id: &str,
        title: &str,
        description: Option<&str>,
        rename: bool,
    ) {
        let ui = self.ui();
        ui.set_edit_playlist(s(id));
        ui.set_edit_title(s(title));
        ui.set_edit_describes(description.is_some());
        ui.set_edit_description(s(description.unwrap_or_default()));
        if rename {
            ui.set_rename_open(true);
        } else {
            ui.set_delete_open(true);
        }
    }

    /// The header's rename, privacy and delete; the first and last ask first.
    pub(in crate::app) fn edit_playlist(self: &Rc<Self>, action: &str) {
        if matches!(action, "rename" | "delete") {
            let local = {
                let state = self.state.borrow();
                match &state.route {
                    Route::LocalPlaylist(id) => state
                        .local_library
                        .playlist(id)
                        .map(|p| (p.id.clone(), p.title.clone())),
                    _ => None,
                }
            };
            if let Some((id, title)) = local {
                self.open_playlist_edit_dialog(&id, &title, None, action == "rename");
                return;
            }
        }
        let Some(target) = self.own_playlist() else {
            return;
        };
        let privacy = match action {
            "public" => PlaylistPrivacy::Public,
            "unlisted" => PlaylistPrivacy::Unlisted,
            "private" => PlaylistPrivacy::Private,
            "rename" | "delete" => {
                let (title, description) = {
                    let state = self.state.borrow();
                    let header = state.page.header.as_ref();
                    (
                        header.map(|h| h.title.clone()).unwrap_or_default(),
                        header.and_then(|h| h.description.clone()),
                    )
                };
                self.open_playlist_edit_dialog(
                    &target.id,
                    &title,
                    Some(description.as_deref().unwrap_or_default()),
                    action == "rename",
                );
                return;
            }
            _ => return,
        };
        let current = self
            .state
            .borrow()
            .page
            .header
            .as_ref()
            .and_then(|h| h.privacy);
        if current == Some(privacy) {
            return;
        }
        let api = self.edit_api.borrow().pinned();
        let id = target.id.clone();
        self.spawn(
            async move { api.set_playlist_privacy(&id, privacy).await },
            move |app, result| match result {
                Ok(()) => {
                    let shown = app.edit_page(&target, |page| {
                        if let Some(header) = &mut page.header {
                            header.privacy = Some(privacy);
                        }
                    });
                    if shown.is_some() {
                        app.header_changed();
                    }
                    app.toast(match privacy {
                        PlaylistPrivacy::Public => tr!("Anyone can find the playlist now"),
                        PlaylistPrivacy::Unlisted => {
                            tr!("Anyone with the link can see the playlist now")
                        }
                        PlaylistPrivacy::Private => tr!("Only you can see the playlist now"),
                    });
                }
                Err(e) => app.toast(tr!(
                    "Couldn't change who can see the playlist: {}",
                    i18n::text(&e)
                )),
            },
        );
    }

    /// Renames a playlist and, for a YouTube one, sets its description;
    /// only what changed is sent.
    pub(in crate::app) fn rename_playlist(
        self: &Rc<Self>,
        id: String,
        name: &str,
        description: &str,
    ) {
        let ui = self.ui();
        let name = name.trim();
        let description = description.trim();
        let renamed = (name != ui.get_edit_title().as_str()).then(|| name.to_owned());
        let described = (ui.get_edit_describes()
            && description != ui.get_edit_description().trim())
        .then(|| description.to_owned());
        if name.is_empty() || (renamed.is_none() && described.is_none()) {
            return;
        }
        if self.state.borrow().local_library.playlist(&id).is_some() {
            if let Some(name) = renamed {
                self.rename_local_playlist(id, name);
            }
            return;
        }
        let target = Target {
            id,
            account: self.state.borrow().account,
        };
        let api = self.edit_api.borrow().pinned();
        let (id, title, about) = (target.id.clone(), renamed.clone(), described.clone());
        self.spawn(
            async move {
                api.edit_playlist_details(&id, title.as_deref(), about.as_deref())
                    .await
            },
            move |app, result| match result {
                Ok(()) => {
                    let shown = app.edit_page(&target, |page| {
                        if let Some(header) = &mut page.header {
                            if let Some(name) = &renamed {
                                header.title.clone_from(name);
                            }
                            if let Some(about) = &described {
                                header.description = (!about.is_empty()).then(|| about.clone());
                            }
                        }
                    });
                    if shown.is_some() {
                        app.header_changed();
                    }
                    let Some(name) = renamed else {
                        return;
                    };
                    if app.state.borrow().account != target.account {
                        return;
                    }
                    // Keep any folder holding this playlist showing its new title.
                    if app
                        .state
                        .borrow()
                        .settings
                        .folder_of(CardKind::Playlist, &target.id)
                        .is_some()
                    {
                        app.update_settings(|s| s.retitle_in_folders(&target.id, &name));
                    }
                    // The Library page and the sidebar show its name.
                    app.forget_page(&Route::Library);
                    app.forget_page(&Route::LibraryPlaylists);
                    app.save_library_edit(|cards| {
                        if let Some(card) = cards.iter_mut().find(|c| c.id == target.id) {
                            card.title.clone_from(&name);
                        }
                    });
                    app.refresh_library_view();
                }
                Err(e) if renamed.is_some() => {
                    app.toast(tr!("Couldn't rename the playlist: {}", e));
                }
                Err(e) => app.toast(tr!("Couldn't change the playlist's description: {}", e)),
            },
        );
    }

    /// Takes the playlist off the sidebar and, should it be on screen, leaves
    /// it for the page before, or the library; YouTube hears once Undo goes.
    pub(in crate::app) fn delete_playlist(self: &Rc<Self>, id: String) {
        if self.state.borrow().local_library.playlist(&id).is_some() {
            self.delete_local_playlist(id);
            return;
        }
        let title = self.ui().get_edit_title().to_string();
        let (account, card) = {
            let mut state = self.state.borrow_mut();
            // A second delete would be refused as gone.
            if !state.library_edits.insert(id.clone()) {
                return;
            }
            let at = state.library.iter().position(|c| c.id == id);
            (state.account, at.map(|at| (at, state.library[at].clone())))
        };
        if card.is_some() {
            self.save_library_edit(|cards| cards.retain(|c| c.id != id));
        }
        // Before leaving, as Library is likely the page left for.
        let shown = card.as_ref().map(|(_, card)| card);
        self.patch_library_shelf(LibraryList::Playlists, shown, &id, false);
        let route = Route::Playlist(id.clone());
        let message = tr!("Deleted \u{201c}{}\u{201d}", title);
        let deleted = Deleted {
            id,
            title,
            account,
            card,
            left_for: None,
        };
        // Held first, so the page left for doesn't load YouTube's copy with it still there.
        self.offer_undo(message, Edit::Delete(deleted));
        let left_for = self.leave(&route);
        if left_for.is_some() {
            self.list_library();
        } else {
            self.refresh_library_view();
        }
        // Unless leaving for an uncached Library sent it already.
        if let Some(Edit::Delete(deleted)) = self.undo.borrow_mut().as_mut() {
            deleted.left_for = left_for;
        }
    }

    /// YouTube took the delete: off the sidebar for good, as a load meanwhile
    /// may have brought it back.
    pub(in crate::app) fn playlist_gone(self: &Rc<Self>, deleted: &Deleted) {
        if self.state.borrow().account == deleted.account {
            self.save_library_edit(|cards| cards.retain(|c| c.id != deleted.id));
        }
        self.refresh_library_view();
    }

    /// Undone, or refused: back in the sidebar and, should nothing have moved
    /// on since, on screen again.
    pub(in crate::app) fn put_back_playlist(self: &Rc<Self>, deleted: Deleted) {
        let Deleted {
            id,
            account,
            card,
            left_for,
            ..
        } = deleted;
        let (here, ours) = {
            let mut state = self.state.borrow_mut();
            state.library_edits.remove(&id);
            (state.route.clone(), state.account == account)
        };
        if !ours {
            return;
        }
        if let Some((at, card)) = card {
            self.patch_library_shelf(LibraryList::Playlists, Some(&card), &id, true);
            self.save_library_edit(|cards| {
                if cards.iter().all(|c| c.id != card.id) {
                    cards.insert(at.min(cards.len()), card);
                }
            });
        }
        if left_for == Some(here) {
            self.list_library();
            self.navigate(Route::Playlist(id), true);
        } else {
            self.refresh_library_view();
        }
    }

    /// YouTube took the delete, or will never hear of it again: its page,
    /// pin and folder place go too.
    pub(in crate::app) fn playlist_deleted(&self, deleted: &Deleted) {
        let id = &deleted.id;
        let ours = {
            let mut state = self.state.borrow_mut();
            state.library_edits.remove(id);
            state.account == deleted.account
        };
        if !ours {
            return;
        }
        let route = Route::Playlist(id.clone());
        self.forget_page(&route);
        self.forget_page(&Route::Library);
        self.forget_page(&Route::LibraryPlaylists);
        self.unpin_deleted(&route);
        if (self.state.borrow().settings)
            .folder_of(CardKind::Playlist, id)
            .is_some()
        {
            self.update_settings(|s| {
                s.remove_from_folder(CardKind::Playlist, id);
            });
        }
    }

    fn unpin_deleted(&self, route: &Route) {
        match route {
            Route::Album(id) => self.unpin(CardKind::Album, id),
            Route::Playlist(id) | Route::LocalPlaylist(id) => self.unpin(CardKind::Playlist, id),
            _ => {}
        }
    }

    /// Unpins something deleted, should it be pinned.
    pub(super) fn unpin(&self, kind: CardKind, id: &str) {
        if (self.state.borrow().settings.pinned).has(kind, id) {
            self.update_settings(|s| {
                s.pinned.remove(kind, id);
            });
        }
    }

    /// Forgets the page of a deleted playlist or album, and its pin; should
    /// it be on screen, leaves it for the page before, or the library.
    pub(in crate::app) fn leave_deleted(self: &Rc<Self>, route: Route) {
        self.forget_page(&route);
        self.unpin_deleted(&route);
        self.leave(&route);
    }

    /// Should `route` be on screen, leaves it for the page before, or the
    /// library, answering which; Back and Forward land on it no more.
    fn leave(self: &Rc<Self>, route: &Route) -> Option<Route> {
        let (shown, back) = {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            let back = forget(&mut state.back, &mut state.forward, route, &state.route);
            (state.route == *route, back)
        };
        if !shown {
            self.update_nav(&self.ui());
            return None;
        }
        match back {
            Some(entry) => {
                self.state.borrow_mut().restore_scroll = Some(entry.scroll);
                self.navigate(entry.route, false);
            }
            None => self.navigate(Route::Library, false),
        }
        Some(self.state.borrow().route.clone())
    }

    pub(in crate::app) fn remove_from_playlist(self: &Rc<Self>, section: usize, track: Track) {
        if section == 0 {
            self.remove_tracks_from_own_playlist(vec![track]);
        }
    }

    /// Moves song `from` of the playlist on screen, the song `id`, to `to`, as
    /// dragged; not should the rows have changed under the drag.
    pub(in crate::app) fn move_in_playlist(self: &Rc<Self>, from: usize, to: usize, id: &str) {
        let Some(target) = self.own_playlist() else {
            return;
        };
        if !self.ui().global::<ApiGlobal>().get_can_reorder() {
            return;
        }
        let (entry, before, to) = {
            let state = self.state.borrow();
            let tracks = state.page.header_tracks();
            let to = to.min(tracks.len().saturating_sub(1));
            let Some(entry) = tracks
                .get(from)
                .filter(|t| t.id == id)
                .and_then(|t| t.set_video_id.clone())
            else {
                return;
            };
            if from == to {
                return;
            }
            let Some(before) = successor(&state.page, from, to) else {
                drop(state);
                self.toast(tr!("Can't move the song there"));
                return;
            };
            (entry, before, to)
        };
        let moved = self.edit_page(&target, |page| shift(page, &entry, before.as_deref(), to));
        let Some(Some((from, to, after))) = moved else {
            return;
        };
        self.move_row(from, to);
        let api = self.edit_api.borrow().pinned();
        let (id, moving) = (target.id.clone(), entry.clone());
        self.spawn(
            async move { api.move_in_playlist(&id, &moving, before.as_deref()).await },
            move |app, result| {
                let Err(e) = result else { return };
                // Back before the entry it followed.
                let back =
                    app.edit_page(&target, |page| shift(page, &entry, after.as_deref(), from));
                if let Some(Some((now, back, _))) = back {
                    app.move_row(now, back);
                }
                app.toast(tr!("Couldn't move the song: {}", e));
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Header, QueueMode};

    fn page(entries: &[&str]) -> Page {
        let tracks: Vec<Track> = entries
            .iter()
            .map(|e| Track {
                id: format!("video{e}"),
                set_video_id: Some((*e).to_owned()),
                duration: Some(60),
                ..Default::default()
            })
            .collect();
        Page {
            header: Some(Header {
                count: Some(entries.len() as u64 + 500),
                meta: api::playlist_meta(Some(entries.len() as u64 + 500), &tracks, true),
                ..Default::default()
            }),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks,
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        }
    }

    fn order(page: &Page) -> Vec<&str> {
        page.header_tracks()
            .iter()
            .filter_map(|t| t.set_video_id.as_deref())
            .collect()
    }

    #[test]
    fn moves_before_the_song_then_there() {
        let mut p = page(&["a", "b", "c", "d"]);
        assert_eq!(successor(&p, 3, 0), Some(Some("a".into())));
        assert_eq!(successor(&p, 0, 2), Some(Some("d".into())));
        // The page's end isn't the playlist's: it has 500 more.
        assert_eq!(successor(&p, 0, 3), None);
        let mut whole = page(&["a", "b"]);
        whole.header = Some(Header {
            count: Some(2),
            ..Default::default()
        });
        assert_eq!(successor(&whole, 0, 1), Some(None), "last");
        if let Some(Section::Tracks { tracks, .. }) = whole.sections.first_mut() {
            tracks[0].set_video_id = None;
        }
        assert_eq!(successor(&whole, 1, 0), None, "no entry ID to go by");

        let before = successor(&p, 3, 0).flatten();
        assert_eq!(shift(&mut p, "d", before.as_deref(), 0), Some((3, 0, None)));
        assert_eq!(order(&p), ["d", "a", "b", "c"]);
        // Undone, it goes back to the end, where nothing followed it.
        assert_eq!(shift(&mut p, "d", None, 3), Some((0, 3, Some("a".into()))));
        assert_eq!(order(&p), ["a", "b", "c", "d"]);
        assert!(p.header.unwrap().meta.starts_with("504 songs"));
    }

    #[test]
    fn forgets_a_deleted_page_and_the_repeats_it_leaves() {
        let entries = |routes: &[&str]| -> Vec<HistoryEntry> {
            routes
                .iter()
                .map(|r| HistoryEntry {
                    route: Route::Playlist((*r).to_owned()),
                    scroll: 0.0,
                })
                .collect()
        };
        let ids = |stack: &[HistoryEntry]| -> Vec<Route> {
            stack.iter().map(|e| e.route.clone()).collect()
        };
        let gone = Route::Playlist("p".into());
        // A p A, shown A: Back steps over neither p nor A.
        let (mut back, mut forward) = (entries(&["x", "a", "p", "a"]), entries(&["b", "p"]));
        let a = Route::Playlist("a".into());
        assert!(forget(&mut back, &mut forward, &gone, &a).is_none());
        assert_eq!(ids(&back), ids(&entries(&["x"])));
        assert_eq!(ids(&forward), ids(&entries(&["b"])));
        // Shown, it goes back to the page before, which Forward doesn't repeat.
        let (mut back, mut forward) = (entries(&["x", "a"]), entries(&["a"]));
        let to = forget(&mut back, &mut forward, &gone, &gone);
        assert_eq!(to.map(|e| e.route), Some(a));
        assert_eq!(ids(&back), ids(&entries(&["x"])));
        assert!(forward.is_empty());
    }

    #[test]
    fn removes_and_puts_back_by_entry() {
        let mut p = page(&["a", "b", "c"]);
        let (at, track, next) = take(&mut p, "b").unwrap();
        assert_eq!((at, next.as_deref()), (1, Some("c")));
        assert_eq!(order(&p), ["a", "c"]);
        assert!(p.header.as_ref().unwrap().meta.starts_with("502 songs"));
        assert!(take(&mut p, "b").is_none(), "already gone");

        // A song removed before it meanwhile doesn't put it out of place.
        take(&mut p, "a").unwrap();
        assert_eq!(put(&mut p, track.clone(), next.as_deref(), at), Some(0));
        assert_eq!(order(&p), ["b", "c"]);
        // With what followed it gone too, it goes back where it was.
        let mut q = page(&["a", "c"]);
        take(&mut q, "c").unwrap();
        assert_eq!(put(&mut q, track.clone(), Some("c"), 1), Some(1));
        assert_eq!(order(&q), ["a", "b"]);
        // A fresh copy that still holds it isn't given it twice.
        assert_eq!(put(&mut q, track, None, 0), None);
        assert_eq!(order(&q), ["a", "b"]);
    }

    #[test]
    fn finds_duplicates_by_video_id_and_folded_song_within_two_seconds() {
        let entry = |set_id: Option<&str>, id: &str, title: &str, artist: &str, duration| Track {
            id: id.into(),
            title: title.into(),
            artists: vec![api::ArtistRef {
                id: None,
                name: artist.into(),
            }],
            duration,
            set_video_id: set_id.map(str::to_owned),
            ..Default::default()
        };
        let tracks = vec![
            entry(
                Some("a"),
                "song0000001",
                "Let It Happen",
                "Tame Impala",
                Some(467),
            ),
            entry(
                Some("b"),
                "song0000001",
                "Let It Happen",
                "Tame Impala",
                Some(467),
            ),
            entry(
                Some("c"),
                "video000001",
                "let it happen",
                "Tame Impala - Topic",
                Some(469),
            ),
            entry(
                Some("d"),
                "video000002",
                "Let It Happen",
                "Tame Impala",
                Some(470),
            ),
            entry(
                Some("e"),
                "song0000002",
                "Let It Happen (Live)",
                "Tame Impala",
                Some(467),
            ),
            entry(
                Some("f"),
                "song0000003",
                "Let It Happen",
                "Tame Impala",
                None,
            ),
            entry(
                Some("g"),
                "song0000004",
                "Let It Happen",
                "Someone Else",
                Some(467),
            ),
            entry(
                None,
                "song0000001",
                "Let It Happen",
                "Tame Impala",
                Some(467),
            ),
            entry(Some("h"), "song0000005", "Rosé", "ROSÉ", Some(200)),
            entry(
                Some("i"),
                "video000003",
                "ROSE (Official Video)",
                "Rose",
                Some(198),
            ),
            // Chaining across 2 s steps must not merge tracks 4 s apart from the first kept copy.
            entry(Some("j"), "video000004", "Rosé", "Rose", Some(203)),
            // First copy lacking set_video_id still counts as first occurrence so later copy removes.
            entry(None, "song0000006", "Borderline", "Tame Impala", Some(237)),
            entry(
                Some("k"),
                "song0000006",
                "Borderline",
                "Tame Impala",
                Some(237),
            ),
        ];

        let dupes = duplicate_tracks(&tracks);
        let found: Vec<(usize, &str)> = dupes
            .iter()
            .map(|(i, t)| (*i, t.set_video_id.as_deref().unwrap()))
            .collect();
        assert_eq!(
            found,
            [(1, "b"), (2, "c"), (9, "i"), (12, "k")],
            "keeps first occurrence, matches video ID and title+artist+duration within 2 s only"
        );
    }

    #[test]
    fn takes_and_restores_duplicate_batches_in_place() {
        let mut p = page(&["a", "b", "c", "d", "e"]);
        let entries = HashSet::from(["b".to_owned(), "d".to_owned()]);
        let taken = take_entries(&mut p, &entries).unwrap();
        let taken_ids: Vec<(usize, &str)> = taken
            .iter()
            .map(|(i, t)| (*i, t.set_video_id.as_deref().unwrap()))
            .collect();
        assert_eq!(taken_ids, [(1, "b"), (3, "d")]);
        assert_eq!(order(&p), ["a", "c", "e"]);
        assert_eq!(p.header.as_ref().unwrap().count, Some(503));
        assert!(take_entries(&mut p, &entries).is_none());

        let restored = put_entries(&mut p, &taken);
        assert_eq!(restored.len(), 2);
        assert_eq!(order(&p), ["a", "b", "c", "d", "e"]);
        assert_eq!(p.header.as_ref().unwrap().count, Some(505));
        assert!(
            put_entries(&mut p, &taken).is_empty(),
            "never duplicates on retry"
        );
    }

    #[test]
    fn inserts_new_playlist_card_into_library_pages_right_after_liked_music() {
        let liked = Card::bare(CardKind::Playlist, "LM", "Liked music");
        let older = Card::bare(CardKind::Playlist, "PLold", "Older");
        let created = Card::bare(CardKind::Playlist, "PLnew", "Fresh");

        let mut lib = Page {
            sections: vec![Section::Cards {
                title: "Playlists".into(),
                cards: vec![liked, older],
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        };
        assert!(insert_playlist_card_in_page(
            &Route::Library,
            &mut lib,
            &created
        ));
        assert!(!insert_playlist_card_in_page(
            &Route::Library,
            &mut lib,
            &created
        ));
        let ids: Vec<&str> = lib.sections[0]
            .cards()
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["LM", "PLnew", "PLold"]);

        // Empty Library seeds a Playlists section at the top.
        let mut empty_lib = Page::default();
        assert!(insert_playlist_card_in_page(
            &Route::Library,
            &mut empty_lib,
            &created
        ));
        assert_eq!(empty_lib.sections.len(), 1);
        assert_eq!(empty_lib.sections[0].title(), "Playlists");
        assert_eq!(empty_lib.sections[0].cards()[0].id, "PLnew");

        // An empty Playlists section (all playlists filed in folders) receives the card in place.
        let mut filed_lib = Page {
            sections: vec![Section::Cards {
                title: "Playlists".into(),
                cards: Vec::new(),
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        };
        assert!(insert_playlist_card_in_page(
            &Route::Library,
            &mut filed_lib,
            &created
        ));
        assert_eq!(filed_lib.sections.len(), 1);
        assert_eq!(filed_lib.sections[0].cards()[0].id, "PLnew");

        // LibraryPlaylists inserts even when its grid starts empty.
        let mut playlists_page = Page {
            sections: vec![Section::Cards {
                title: String::new(),
                cards: Vec::new(),
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        };
        assert!(insert_playlist_card_in_page(
            &Route::LibraryPlaylists,
            &mut playlists_page,
            &created
        ));
        assert_eq!(playlists_page.sections[0].cards()[0].id, "PLnew");
    }
}
