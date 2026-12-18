//! The user's library: ratings, the add-to-playlist picker, saving albums
//! and playlists and subscribing to artists, their own playlists' edits,
//! playlists imported, blocked artists, pins, and music kept offline.

mod blocked;
pub(super) mod import;
pub(super) mod local_library;
pub(super) mod offline;
pub(super) mod pins;
pub(super) mod playlist_edit;
mod radar;
pub(super) mod replay;
mod uploads;

use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::{
    App,
    browse::{
        actions::find_song,
        row_search::{RowQuery, filter_indices, next_gen},
    },
    state::{PageStamp, Ratings},
    undo::Edit,
};
use crate::{
    Api as ApiGlobal, AppWindow, PageHeaderState, PlaylistChoice, PlaylistPickerExtras,
    api::{
        self, Card, Header, LibraryList, LibrarySort, More, Page, PlaylistOption, Rating, Route,
        Section, Track,
    },
    i18n::{self, tr, trn},
    settings,
};
use local_library::created_playlist_card;

/// How long a song's library state is trusted before its menu asks again.
const SONG_LIBRARY_TTL: Duration = Duration::from_secs(600);
/// Maximum tracks kept in Library's Songs preview shelf when patched in place.
const LIBRARY_SONGS_PREVIEW_LIMIT: usize = 10;

#[derive(Default)]
struct PickerSession {
    generation: u64,
    tracks: Vec<Track>,
    ids: Vec<String>,
    initial_contains: HashSet<String>,
    selected: HashSet<String>,
    keys: Vec<String>,
    parsed_filter: Option<RowQuery>,
    filtered_indices: Vec<usize>,
    local: bool,
    account: u64,
}

impl PickerSession {
    fn load_options(&mut self, keys: Vec<String>, initial: HashSet<String>) {
        self.initial_contains.clone_from(&initial);
        self.selected = initial;
        self.keys = keys;
        self.parsed_filter = None;
        self.filtered_indices = (0..self.keys.len()).collect();
    }

    fn apply_filter(&mut self, parsed: Option<RowQuery>) {
        self.parsed_filter = parsed;
        self.rebuild_filtered();
    }

    fn rebuild_filtered(&mut self) {
        self.filtered_indices = filter_indices(&self.keys, self.parsed_filter.as_ref());
    }

    /// Flips the check on the row shown at `visible_index`, saying whether it is now checked.
    fn toggle_visible(&mut self, offered: &[PlaylistOption], visible_index: usize) -> Option<bool> {
        let orig = *self.filtered_indices.get(visible_index)?;
        let id = offered.get(orig)?.id.clone();
        if !self.selected.remove(&id) {
            self.selected.insert(id);
            Some(true)
        } else {
            Some(false)
        }
    }

    /// Checks a new playlist, putting its key first to match where it goes in the list.
    fn insert_option(&mut self, id: String, key: Option<String>) {
        if let Some(key) = key {
            self.keys.insert(0, key);
        }
        self.selected.insert(id);
        self.rebuild_filtered();
    }

    fn set_key(&mut self, index: usize, key: String) -> bool {
        let Some(slot) = self.keys.get_mut(index) else {
            return false;
        };
        *slot = key;
        true
    }

    /// Empties the session and hands its memory back.
    fn clear(&mut self) {
        self.tracks = Vec::new();
        self.ids = Vec::new();
        self.initial_contains = HashSet::new();
        self.selected = HashSet::new();
        self.keys = Vec::new();
        self.parsed_filter = None;
        self.filtered_indices = Vec::new();
    }
}

thread_local! {
    /// Active multi-track playlist picker selection on the UI thread; offered options live in `State.saving`.
    static PICKER: RefCell<PickerSession> = RefCell::default();
}

/// Deduplicates picker tracks by ID in order, optionally requiring valid YouTube video IDs.
fn dedupe_picker_tracks(tracks: Vec<Track>, require_video_id: bool) -> (Vec<Track>, Vec<String>) {
    let mut seen = HashSet::with_capacity(tracks.len());
    let mut kept = Vec::with_capacity(tracks.len());
    let mut ids = Vec::with_capacity(tracks.len());
    for track in tracks {
        if track.id.is_empty() || (require_video_id && !api::is_video_id(&track.id)) {
            continue;
        }
        if seen.insert(track.id.clone()) {
            ids.push(track.id.clone());
            kept.push(track);
        }
    }
    (kept, ids)
}

/// Computes playlists to add to and playlists to remove from, in their displayed order.
fn picker_diff(
    offered: &[PlaylistOption],
    initial_contains: &HashSet<String>,
    selected: &HashSet<String>,
) -> (Vec<PlaylistOption>, Vec<PlaylistOption>) {
    let mut to_add = Vec::new();
    let mut to_remove = Vec::new();
    for playlist in offered {
        let was = initial_contains.contains(&playlist.id);
        let now = selected.contains(&playlist.id);
        if !was && now {
            to_add.push(playlist.clone());
        } else if was && !now {
            to_remove.push(playlist.clone());
        }
    }
    (to_add, to_remove)
}

/// Removes every playlist entry matching `video_ids` from one of the account's
/// own playlists, saying how many went.
async fn remove_ids_from_playlist(
    api: &api::Api,
    playlist_id: &str,
    video_ids: &[String],
) -> api::Result<usize> {
    let page = api
        .page(&Route::Playlist(playlist_id.to_owned()), true)
        .await?;
    let (page, true) = crate::app::browse::navigation::complete_all(api, page).await else {
        return Err(tr!("Could not load the whole playlist").to_owned());
    };
    let wanted: HashSet<&str> = video_ids.iter().map(String::as_str).collect();
    let matching: Vec<Track> = page
        .into_header_tracks()
        .into_iter()
        .filter(|t| wanted.contains(t.id.as_str()) && t.set_video_id.is_some())
        .collect();
    if matching.is_empty() {
        return Ok(0);
    }
    api.remove_from_playlist(playlist_id, &matching).await?;
    Ok(matching.len())
}

fn picker_choices_model(
    offered: &[PlaylistOption],
    indices: &[usize],
    selected: &HashSet<String>,
) -> ModelRc<PlaylistChoice> {
    let choices: Vec<PlaylistChoice> = indices
        .iter()
        .filter_map(|&i| offered.get(i))
        .map(|p| PlaylistChoice {
            title: p.title.as_str().into(),
            contains: selected.contains(&p.id),
        })
        .collect();
    ModelRc::new(VecModel::from(choices))
}

fn reset_picker_ui(ui: &AppWindow) {
    ui.set_picker_open(false);
    ui.set_picker_loading(false);
    ui.set_playlist_choices(ModelRc::default());
    let extras = ui.global::<PlaylistPickerExtras>();
    extras.set_dirty(false);
    extras.set_creating(false);
    extras.set_filter(SharedString::new());
    extras.set_total_count(0);
}

fn album_year(meta: &str) -> Option<&str> {
    let first = meta.split(" \u{2022} ").next()?.trim();
    (first.len() == 4 && first.bytes().all(|b| b.is_ascii_digit())).then_some(first)
}

/// Builds a Library shelf card from `header`, formatting album subtitles to match YouTube's
/// `"Album • Artist • Year"` so local Artist and Year sorts stay accurate.
fn library_card_for(route: &Route, header: &Header) -> Option<Card> {
    let mut card = Card::pinning(route, header)?;
    if matches!(route, Route::Album(_)) && !header.label.is_empty() && !header.subtitle.is_empty() {
        card.subtitle = match album_year(&header.meta) {
            Some(year) => format!(
                "{} \u{2022} {} \u{2022} {year}",
                header.label, header.subtitle
            ),
            None => format!("{} \u{2022} {}", header.label, header.subtitle),
        };
    }
    Some(card)
}

fn shelf_matches(section: &Section, list: LibraryList) -> bool {
    let Section::Cards { title, cards, .. } = section else {
        return false;
    };
    cards
        .first()
        .is_some_and(|c| Some(c.kind) == list.card_kind())
        || title == list.title()
}

fn shelf_has_more(more: Option<&More>, list: LibraryList) -> bool {
    matches!(
        more,
        Some(More::Library(rest)) if rest.iter().any(|(k, _)| Some(*k) == list.card_kind())
    )
}

/// Patches a cached `Route::Library` shelf in place; returns `false` when the caller
/// must fall back to forgetting the page (e.g. adding under a non-`Added` sort or missing shelf).
fn patch_shelf_in_page(
    page: &mut Page,
    list: LibraryList,
    card: Option<&Card>,
    id: &str,
    added: bool,
    can_prepend: bool,
) -> bool {
    let Some(index) = page.sections.iter().position(|s| shelf_matches(s, list)) else {
        return !added && !shelf_has_more(page.more.as_ref(), list);
    };
    let has_more = shelf_has_more(page.more.as_ref(), list);
    let Section::Cards { cards, .. } = &mut page.sections[index] else {
        return false;
    };
    if !added {
        cards.retain(|c| c.id != id && card.is_none_or(|k| c.id != k.id));
        if cards.is_empty() {
            if has_more {
                return false;
            }
            // Signed-in Library keeps an empty Playlists section so its action bar stays reachable.
            if list != LibraryList::Playlists {
                page.sections.remove(index);
            }
        }
        return true;
    }
    if !can_prepend {
        return false;
    }
    let Some(card) = card else {
        return false;
    };
    if cards.iter().any(|c| c.id == card.id || c.id == id) {
        return true;
    }
    let at = if list == LibraryList::Playlists && cards.first().is_some_and(|c| c.id == "LM") {
        1
    } else {
        0
    };
    cards.insert(at, card.clone());
    true
}

/// Patches a cached `Route::Library` entry in place without renewing `stamp.fetched_at`.
fn patch_cached_library(
    entry: &mut (Rc<Page>, PageStamp),
    stamp_seq: &mut u64,
    list: LibraryList,
    card: Option<&Card>,
    id: &str,
    added: bool,
    can_prepend: bool,
) -> bool {
    let (page, stamp) = entry;
    if !patch_shelf_in_page(Rc::make_mut(page), list, card, id, added, can_prepend) {
        return false;
    }
    *stamp_seq += 1;
    stamp.version = *stamp_seq;
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchSongs {
    Patched,
    Unchanged,
    Forget,
}

/// Patches Library's 10-track Songs preview shelf in place when sorted by `Added`.
fn patch_songs_preview_in_page(
    page: &mut Page,
    track: Option<&Track>,
    id: &str,
    added: bool,
    can_prepend: bool,
) -> PatchSongs {
    let songs_title = LibraryList::Songs.title();
    let Some(index) = page
        .sections
        .iter()
        .position(|s| matches!(s, Section::Tracks { title, .. } if title == songs_title))
    else {
        return PatchSongs::Unchanged;
    };
    if !can_prepend {
        return PatchSongs::Forget;
    }
    let Section::Tracks { tracks, .. } = &mut page.sections[index] else {
        return PatchSongs::Forget;
    };
    if added {
        let Some(track) = track else {
            return PatchSongs::Forget;
        };
        tracks.retain(|t| t.id != track.id);
        tracks.insert(0, track.clone());
        tracks.truncate(LIBRARY_SONGS_PREVIEW_LIMIT);
        return PatchSongs::Patched;
    }
    let before = tracks.len();
    tracks.retain(|t| t.id != id);
    if tracks.len() == before {
        return PatchSongs::Unchanged;
    }
    if tracks.is_empty() {
        return PatchSongs::Forget;
    }
    PatchSongs::Patched
}

fn reset_rating_state(
    rating_generation: &mut u64,
    owed_rating: &mut Option<u64>,
    deferred_rating: &mut Option<String>,
) {
    *rating_generation += 1;
    *owed_rating = None;
    *deferred_rating = None;
}

fn clear_rating_state(
    ratings: &mut Ratings,
    rating_generation: &mut u64,
    owed_rating: &mut Option<u64>,
    deferred_rating: &mut Option<String>,
) {
    ratings.clear();
    ratings.shrink_to_fit();
    reset_rating_state(rating_generation, owed_rating, deferred_rating);
}

/// Starts a rating fetch, deferring while offline, or returning `None` signed out.
fn begin_rating_load(
    rating_generation: &mut u64,
    owed_rating: &mut Option<u64>,
    deferred_rating: &mut Option<String>,
    signed_in: bool,
    offline: bool,
    id: &str,
) -> Option<u64> {
    reset_rating_state(rating_generation, owed_rating, deferred_rating);
    if !signed_in {
        return None;
    }
    if offline {
        *deferred_rating = Some(id.to_owned());
        return None;
    }
    Some(*rating_generation)
}

/// Whether a confirmed rating should love or unlove the song on Last.fm. A dislike of a song
/// we never saw rated sends nothing, as an unlove there would only be a guess.
fn should_sync_lastfm_love(
    rating: Rating,
    before: Rating,
    known_before: bool,
    unlike_held: bool,
) -> bool {
    rating == Rating::Like
        || before == Rating::Like
        || unlike_held
        || (!known_before && rating != Rating::Dislike)
}

impl App {
    pub(super) fn playing_id(&self) -> Option<String> {
        self.state.borrow().queue.current().map(|t| t.id.clone())
    }

    /// The playing song's rating as its row shows it: this session's, else its list's.
    pub(super) fn playing_rating(&self) -> Rating {
        let state = self.state.borrow();
        let rated = (state.queue.current()).and_then(|t| state.ratings.get(&t.id).copied());
        rated.unwrap_or_else(|| {
            Rating::from_index(self.ui().global::<ApiGlobal>().get_playing_rating())
        })
    }

    /// Records `id`'s rating, or forgets it for `None`, and redraws what shows it.
    fn set_rating(&self, id: &str, rating: Option<Rating>) {
        let changed = {
            let mut state = self.state.borrow_mut();
            if state.deferred_rating.as_deref() == Some(id) {
                state.deferred_rating = None;
            }
            let ratings = &mut state.ratings;
            match rating {
                Some(r) => ratings.insert(id.to_owned(), r) != Some(r),
                None => ratings.remove(id).is_some(),
            }
        };
        if changed {
            self.redraw_ratings();
        }
    }

    fn redraw_ratings(&self) {
        let ui = self.ui();
        let global = ui.global::<ApiGlobal>();
        global.set_ratings_revision(global.get_ratings_revision().wrapping_add(1));
        self.sync_mini();
    }

    /// Forgets every rating, as they were another account's, and any lookup on its way.
    pub(super) fn clear_ratings(&self) {
        {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            clear_rating_state(
                &mut state.ratings,
                &mut state.rating_generation,
                &mut state.owed_rating,
                &mut state.deferred_rating,
            );
        }
        self.redraw_ratings();
    }

    /// From Settings: turned on, disliked songs already queued go too.
    pub(super) fn set_skip_disliked(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.skip_disliked = on);
        if on {
            self.leave_out(|t| self.state.borrow().skips_disliked(t));
        }
    }

    /// Drops a rating lookup still on its way, as the song changed.
    pub(super) fn reset_rating(&self) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        reset_rating_state(
            &mut state.rating_generation,
            &mut state.owed_rating,
            &mut state.deferred_rating,
        );
    }

    /// Runs a rating lookup deferred while offline once connectivity returns.
    pub(in crate::app) fn flush_deferred_rating(self: &Rc<Self>) {
        if crate::platform::network::offline() {
            return;
        }
        let due = {
            let mut state = self.state.borrow_mut();
            let deferred = state.deferred_rating.take();
            let current = state.queue.current().map(|t| t.id.as_str());
            deferred.filter(|id| Some(id.as_str()) == current)
        };
        if let Some(id) = due {
            self.load_rating(id);
        }
    }

    pub(super) fn load_rating(self: &Rc<Self>, id: String) {
        let offline = crate::platform::network::offline();
        let generation = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            begin_rating_load(
                &mut state.rating_generation,
                &mut state.owed_rating,
                &mut state.deferred_rating,
                state.signed_in,
                offline,
                &id,
            )
        };
        let Some(generation) = generation else {
            return;
        };
        let api = self.api.clone();
        let asked = id.clone();
        self.spawn(
            async move { api.rating(&asked).await },
            move |app, result| {
                if app.state.borrow().rating_generation != generation {
                    return;
                }
                let rating = match result {
                    Ok(rating) => rating,
                    Err(e) => {
                        log::debug!("could not load the song's rating: {e}");
                        return;
                    }
                };
                let (keep, skip) = {
                    let state = app.state.borrow();
                    let listed = state.queue.current().map(|t| t.rating);
                    (
                        // Only kept when its list was wrong, so the map stays small;
                        // never over an unlike YouTube hasn't heard of yet.
                        (listed != Some(rating) || state.ratings.contains_key(&id))
                            && !(app.undo.borrow().as_ref()).is_some_and(
                                |edit| matches!(edit, Edit::Unlike { id: held, .. } if *held == id),
                            ),
                        rating == Rating::Dislike && state.settings.skip_disliked,
                    )
                };
                if keep {
                    app.set_rating(&id, Some(rating));
                }
                if skip {
                    app.leave_out_found(std::slice::from_ref(&id), true);
                }
            },
        );
    }

    /// Blocks or unblocks a single song, purging future queue copies and skipping if playing.
    pub(in crate::app) fn toggle_block_song(self: &Rc<Self>, track: &Track) {
        let mut blocked = false;
        self.update_settings(|s| blocked = s.blocked_songs.toggle(track));
        self.show_blocked();
        if blocked {
            self.toast(tr!("Blocked {}", track.title));
            self.leave_out_and_skip(|t| t.id == track.id, true);
        } else {
            self.toast(tr!("Unblocked {}", track.title));
        }
    }

    /// Rating a song as it already is, `before`, takes that back. Disliking the
    /// playing song skips it. The UI offers this only when signed in.
    pub(super) fn rate(self: &Rc<Self>, id: String, rating: Rating, before: Rating) {
        let rating = if rating == before {
            Rating::None
        } else {
            rating
        };
        // YouTube never heard of an unlike still held, so this rating replaces it.
        let unliked = |edit: &Edit| matches!(edit, Edit::Unlike { id: held, .. } if *held == id);
        if rating == Rating::Like && self.undo.borrow().as_ref().is_some_and(unliked) {
            // Still liked there, so it's an Undo.
            return self.toast_acted();
        }
        let mut held = None;
        let mut held_track = None;
        if rating != Rating::None
            && let Some(Edit::Unlike { was, track, .. }) = self.take_undo_if(unliked)
        {
            self.drop_toast_action();
            held = Some(was);
            held_track = track;
        }
        // A held unlike taken here is still liked there, so a refusal counts it back.
        let unlike_held = held.is_some();
        let (undo, track, known_before, account, serialize_rating) = {
            let mut state = self.state.borrow_mut();
            let track = find_song(&state, &id).cloned().or(held_track);
            let known_before = state.queue.current().is_some_and(|t| t.id == id)
                || state.ratings.contains_key(&id);
            // A lookup on its way would show the old rating.
            state.rating_generation += 1;
            // A refusal puts back what YouTube still has, not the held unlike.
            let undo = held.unwrap_or_else(|| state.ratings.get(&id).copied());
            (
                undo,
                track,
                known_before,
                state.account,
                state.settings.lastfm_love,
            )
        };
        self.set_rating(&id, Some(rating));
        if rating == Rating::Dislike {
            if self.state.borrow().settings.skip_disliked {
                self.leave_out(|t| t.id == id);
            }
            if self.playing_id().as_deref() == Some(id.as_str()) {
                self.skip_past(&id);
            }
        }
        if (before, rating) == (Rating::Like, Rating::None) {
            self.recount_in_sidebar("LM", -1, None);
            let message = tr!("Removed from your liked songs").into();
            return self.offer_undo(
                message,
                Edit::Unlike {
                    id,
                    was: undo,
                    track,
                },
            );
        }
        let api = self.edit_api.borrow().pinned();
        let rated = id.clone();
        // Liked music gains or loses the song.
        let liked = i64::from(rating == Rating::Like) - i64::from(before == Rating::Like);
        let rating_lock = serialize_rating.then(|| Arc::clone(&self.rating_lock));
        self.spawn(
            async move {
                let _guard = match rating_lock {
                    Some(lock) => Some(lock.lock_owned().await),
                    None => None,
                };
                api.rate(&rated, rating).await
            },
            move |app, result| match result {
                Ok(()) => {
                    if app.state.borrow().account == account {
                        app.recount_in_sidebar("LM", liked, None);
                    }
                    app.ratings_changed();
                    if let Some(track) = &track
                        && should_sync_lastfm_love(rating, before, known_before, unlike_held)
                    {
                        app.scrobble_love(track, rating == Rating::Like);
                    }
                    app.toast(match (rating, before) {
                        (Rating::Like, _) => tr!("Added to your liked songs"),
                        (Rating::Dislike, _) => tr!("Disliked"),
                        (Rating::None, Rating::Dislike) => tr!("Dislike removed"),
                        // An unlike waits behind its Undo instead.
                        (Rating::None, _) => tr!("Rating removed"),
                    });
                }
                Err(e) => {
                    // Undone, unless rated again meanwhile.
                    if app.state.borrow().ratings.get(&id) == Some(&rating) {
                        app.set_rating(&id, undo);
                        if unlike_held && app.state.borrow().account == account {
                            app.recount_in_sidebar("LM", 1, None);
                        }
                    }
                    app.toast(tr!("Couldn't rate the song: {}", e));
                }
            },
        );
    }

    /// The menu's library entry for `id`: 0 hides it, 1 offers saving, 2 removing.
    fn show_song_library(&self, id: &str, saved: Option<bool>) {
        let ui = self.ui();
        let global = ui.global::<ApiGlobal>();
        global.set_library_song(id.into());
        global.set_library_song_state(saved.map_or(0, |saved| 1 + i32::from(saved)));
    }

    /// Asks, as a song menu opens, whether its song is in the library, so the
    /// menu can offer to save or remove it.
    pub(super) fn ask_song_library(self: &Rc<Self>, id: String) {
        if crate::platform::network::offline() {
            return;
        }
        let (generation, account) = {
            let mut state = self.state.borrow_mut();
            let account = state.account;
            // Known from a moment ago, or still being changed.
            let known = state.library_edits.contains(&id)
                || (state.song_library.as_ref()).is_some_and(|(of, song, _, at)| {
                    *of == account && *song == id && at.elapsed() < SONG_LIBRARY_TTL
                });
            if !state.signed_in || known || !api::is_video_id(&id) {
                return;
            }
            state.song_library_generation += 1;
            state.song_library = None;
            (state.song_library_generation, account)
        };
        self.show_song_library(&id, None);
        let api = self.api.clone();
        let asked = id.clone();
        self.spawn(
            async move { api.song_library(&asked).await },
            move |app, found| {
                {
                    let state = app.state.borrow();
                    if state.song_library_generation != generation || state.account != account {
                        return;
                    }
                }
                match found {
                    Ok(library) => {
                        app.show_song_library(&id, Some(library.saved));
                        app.state.borrow_mut().song_library =
                            Some((account, id, library, Instant::now()));
                    }
                    Err(e) => log::debug!("could not tell whether the song is saved: {e}"),
                }
            },
        );
    }

    /// Saves the menu's song to the library or takes it out: shown at once,
    /// and put back should YouTube refuse.
    pub(super) fn toggle_song_library(self: &Rc<Self>, id: String) {
        let (token, saved, account, track) = {
            let mut state = self.state.borrow_mut();
            let account = state.account;
            let Some((_, _, library, _)) = (state.song_library.as_ref())
                .filter(|(of, song, ..)| *of == account && *song == id)
            else {
                return;
            };
            let (token, saved) = (library.toggle().to_owned(), library.saved);
            if !state.library_edits.insert(id.clone()) {
                return;
            }
            let track = find_song(&state, &id).cloned();
            (token, saved, account, track)
        };
        self.show_song_library(&id, Some(!saved));
        let api = self.edit_api.borrow().pinned();
        self.spawn(
            async move { api.set_song_library(&token).await },
            move |app, result| {
                let mut state = app.state.borrow_mut();
                state.library_edits.remove(&id);
                if state.account != account {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Some((_, song, library, at)) = &mut state.song_library
                            && *song == id
                        {
                            library.saved = !saved;
                            *at = Instant::now();
                        }
                        state.songs_revision += 1;
                        drop(state);
                        app.forget_page(&Route::LibrarySongs);
                        app.patch_library_songs_preview(track.as_ref(), &id, !saved);
                        app.drop_library_artists_disk();
                        app.toast(if saved {
                            tr!("Removed from your library")
                        } else {
                            tr!("Saved to your library")
                        });
                    }
                    Err(e) => {
                        drop(state);
                        // Put back, unless the menu has moved on to another song.
                        let ui = app.ui();
                        if ui.global::<ApiGlobal>().get_library_song() == id.as_str() {
                            app.show_song_library(&id, Some(saved));
                        }
                        app.toast(if saved {
                            tr!("Couldn't remove it from your library: {}", e)
                        } else {
                            tr!("Couldn't save it to your library: {}", e)
                        });
                    }
                }
            },
        );
    }

    /// Patches Library's cached 10-track Songs preview in place when sorted by `Added`.
    fn patch_library_songs_preview(self: &Rc<Self>, track: Option<&Track>, id: &str, added: bool) {
        let (outcome, on_library) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let can_prepend = state.settings.library_sort(LibraryList::Songs) == LibrarySort::Added;
            let on_library = state.route == Route::Library;
            let outcome = match state.page_cache.get_mut(&Route::Library) {
                Some((page, stamp)) => {
                    let result = patch_songs_preview_in_page(
                        Rc::make_mut(page),
                        track,
                        id,
                        added,
                        can_prepend,
                    );
                    if result == PatchSongs::Patched {
                        state.page_stamp_seq += 1;
                        stamp.version = state.page_stamp_seq;
                        *state.page_edits.entry(Route::Library).or_default() += 1;
                    }
                    result
                }
                None => PatchSongs::Unchanged,
            };
            (outcome, on_library)
        };
        match outcome {
            PatchSongs::Patched => {
                self.keep_on_disk(&Route::Library);
                if on_library {
                    self.reshow_page();
                }
            }
            PatchSongs::Forget => self.forget_page(&Route::Library),
            PatchSongs::Unchanged => {}
        }
    }

    /// Removes the saved library artists, taking a save ticket so an older write cannot bring them back.
    pub(in crate::app) fn drop_library_artists_disk(&self) {
        let ticket = settings::LIBRARY_ARTISTS_SAVES.ticket();
        self.rt.spawn_blocking(move || {
            settings::LIBRARY_ARTISTS_SAVES.save_with(ticket, || {
                settings::LibraryArtistsDisk::remove();
                true
            });
        });
    }

    /// Liked music, the "LM" playlist, and Library's songs show afresh when next opened.
    pub(in crate::app) fn ratings_changed(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.songs_revision += 1;
            // A like saves the song too, so the menu asks afresh rather than offer to save it;
            // the bump stops an answer from before the like landing.
            state.song_library_generation += 1;
            state.song_library = None;
        }
        self.forget_page(&Route::Playlist("LM".into()));
        self.forget_page(&Route::LibrarySongs);
        self.forget_page(&Route::Library);
        self.drop_library_artists_disk();
    }

    /// An unlike undone, or refused: back as it was, unless rated again since.
    pub(in crate::app) fn put_back_like(self: &Rc<Self>, id: &str, was: Option<Rating>) {
        if self.state.borrow().ratings.get(id) == Some(&Rating::None) {
            self.set_rating(id, was);
            self.recount_in_sidebar("LM", 1, None);
        }
    }

    /// Saves the page's album or playlist to the library, or subscribes to
    /// its artist, or undoes that: shown at once, and put back should YouTube
    /// refuse.
    pub(super) fn toggle_in_library(self: &Rc<Self>, subscribe: bool) {
        let ui = self.ui();
        // The last page's header stays on screen while the next loads or fails.
        if ui.get_page_loading() || !ui.get_page_error().is_empty() {
            return;
        }
        if !subscribe && !self.state.borrow().signed_in {
            let saved_target = {
                let state = self.state.borrow();
                state.page.header.as_ref().and_then(|header| {
                    let card = Card::pinning(&state.route, header)
                        .filter(local_library::can_save_locally)?;
                    Some((state.route.clone(), card))
                })
            };
            if let Some((route, card)) = saved_target
                && let Some(saved) = self.toggle_saved_locally(card)
            {
                self.show_local_saved(&route, saved);
            }
            return;
        }
        let (route, id, on, done, failed, account, card) = {
            let mut state = self.state.borrow_mut();
            let Some(header) = &state.page.header else {
                return;
            };
            let (now, id) = if subscribe {
                (header.subscribed, &header.channel_id)
            } else {
                (header.saved, &header.save_id)
            };
            let (Some(now), Some(id)) = (now, id.clone()) else {
                return;
            };
            let card = library_card_for(&state.route, header);
            // `failed` is filled with the error once it comes.
            let (done, failed) = match (subscribe, !now) {
                (false, true) => (
                    tr!("Saved to your library").to_owned(),
                    tr!("Couldn't save it to your library: {}"),
                ),
                (false, false) => (
                    tr!("Removed from your library").to_owned(),
                    tr!("Couldn't remove it from your library: {}"),
                ),
                (true, true) => (
                    tr!("Subscribed to {}", header.title),
                    tr!("Couldn't subscribe: {}"),
                ),
                (true, false) => (
                    tr!("Unsubscribed from {}", header.title),
                    tr!("Couldn't unsubscribe: {}"),
                ),
            };
            if !state.library_edits.insert(id.clone()) {
                return;
            }
            (
                state.route.clone(),
                id,
                !now,
                done,
                failed,
                state.account,
                card,
            )
        };
        self.show_in_library(&route, subscribe, &id, on);
        let api = self.edit_api.borrow().pinned();
        let target = id.clone();
        self.spawn(
            async move { api.set_in_library(subscribe, &target, on).await },
            move |app, result| {
                app.state.borrow_mut().library_edits.remove(&id);
                // Signed in or out meanwhile: the pages shown are another account's.
                if app.state.borrow().account != account {
                    return;
                }
                app.show_in_library(
                    &route,
                    subscribe,
                    &id,
                    if result.is_ok() { on } else { !on },
                );
                match result {
                    Ok(()) => {
                        {
                            let mut state = app.state.borrow_mut();
                            if subscribe {
                                state.artists_revision += 1;
                            } else if matches!(route, Route::Album(_)) {
                                state.artists_revision += 1;
                                state.songs_revision += 1;
                            }
                        }
                        if subscribe || matches!(route, Route::Album(_)) {
                            app.drop_library_artists_disk();
                        }
                        let list = if subscribe {
                            Some(LibraryList::Artists)
                        } else {
                            match &route {
                                Route::Album(_) => Some(LibraryList::Albums),
                                Route::Playlist(_) => Some(LibraryList::Playlists),
                                Route::Podcast(_) => Some(LibraryList::Podcasts),
                                _ => None,
                            }
                        };
                        match list {
                            Some(list) => app.patch_library_shelf(list, card.as_ref(), &id, on),
                            None => app.forget_page(&Route::Library),
                        }
                        if !subscribe && matches!(route, Route::Playlist(_)) {
                            app.load_library();
                        }
                        app.toast(done);
                    }
                    Err(e) => app.toast(i18n::fill(failed, None, &[&e])),
                }
            },
        );
    }

    /// Forgets the affected subpage and patches cached `Route::Library` in place without renewing
    /// its TTL, falling back to forgetting `Route::Library` when the shelf cannot be patched.
    fn patch_library_shelf(&self, list: LibraryList, card: Option<&Card>, id: &str, added: bool) {
        // Subpages reload afresh so extras like LibraryPodcasts' "New episodes" stay up to date.
        self.forget_page(&list.route());
        let (can_prepend, hides_podcasts) = {
            let state = self.state.borrow();
            (
                state.settings.library_sort(list) == LibrarySort::Added,
                state.settings.hides_podcasts,
            )
        };
        if list == LibraryList::Podcasts && hides_podcasts {
            return;
        }
        let patched = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            if let Some(entry) = state.page_cache.get_mut(&Route::Library)
                && patch_cached_library(
                    entry,
                    &mut state.page_stamp_seq,
                    list,
                    card,
                    id,
                    added,
                    can_prepend,
                )
            {
                *state.page_edits.entry(Route::Library).or_default() += 1;
                true
            } else {
                false
            }
        };
        if patched {
            self.keep_on_disk(&Route::Library);
        } else {
            self.forget_page(&Route::Library);
        }
    }

    /// Updates the open page header's saved icon after a signed-out local save toggle.
    fn show_local_saved(&self, route: &Route, saved: bool) {
        let shown = {
            let mut state = self.state.borrow_mut();
            let on_route = state.route == *route;
            let (_, shown) = state.edit_page_in_place(route, on_route, |page| {
                if let Some(header) = page.header.as_mut() {
                    header.saved = Some(saved);
                    true
                } else {
                    false
                }
            });
            shown.unwrap_or(false)
        };
        if shown {
            self.ui().global::<PageHeaderState>().set_saved(saved);
        }
    }

    /// Shows whether the page of `route` that saves or subscribes by `id` is
    /// in the library, on screen and in its cached copy.
    fn show_in_library(&self, route: &Route, subscribe: bool, id: &str, on: bool) {
        let set = |header: Option<&mut Header>| {
            let Some(h) = header else { return false };
            let (flag, target) = if subscribe {
                (&mut h.subscribed, &h.channel_id)
            } else {
                (&mut h.saved, &h.save_id)
            };
            let ours = flag.is_some() && target.as_deref() == Some(id);
            if ours {
                *flag = Some(on);
            }
            ours
        };
        let mut state = self.state.borrow_mut();
        state.library_revision += 1;
        let on_route = state.route == *route;
        // `set` matches the ID too, as the last page stays while one loads.
        let (_, shown) =
            state.edit_page_in_place(route, on_route, |page| set(page.header.as_mut()));
        drop(state);
        self.keep_on_disk(route);
        if shown.unwrap_or(false) {
            let ui = self.ui();
            let hdr = ui.global::<PageHeaderState>();
            if subscribe {
                hdr.set_subscribed(on);
            } else {
                hdr.set_saved(on);
            }
        }
    }

    /// Opens the playlist picker for one song, sharing the multi-track code path.
    pub(super) fn open_playlist_picker(self: &Rc<Self>, id: String) {
        let track = find_song(&self.state.borrow(), &id)
            .cloned()
            .unwrap_or_else(|| Track {
                id,
                ..Default::default()
            });
        self.open_multi_playlist_picker(vec![track]);
    }

    /// Opens the multi-playlist picker for one or more tracks (YouTube signed in, LocalLibrary signed out).
    pub(in crate::app) fn open_multi_playlist_picker(self: &Rc<Self>, tracks: Vec<Track>) {
        let (signed_in, account) = {
            let state = self.state.borrow();
            (state.signed_in, state.account)
        };
        let (tracks, ids) = dedupe_picker_tracks(tracks, signed_in);
        if ids.is_empty() {
            return;
        }
        next_gen(&self.picker_filter_gen);
        let ui = self.ui();
        let extras = ui.global::<PlaylistPickerExtras>();
        extras.set_dirty(false);
        extras.set_creating(false);
        extras.set_local(!signed_in);
        extras.set_filter(SharedString::new());
        extras.set_total_count(0);
        ui.set_playlist_choices(ModelRc::default());
        ui.set_picker_loading(true);
        ui.set_picker_open(true);

        let generation = PICKER.with_borrow_mut(|session| {
            let generation = session.generation.wrapping_add(1);
            *session = PickerSession {
                generation,
                tracks,
                ids: ids.clone(),
                initial_contains: HashSet::new(),
                selected: HashSet::new(),
                keys: Vec::new(),
                parsed_filter: None,
                filtered_indices: Vec::new(),
                local: !signed_in,
                account,
            };
            generation
        });
        let key = generation.to_string();
        self.state.borrow_mut().saving = Some((key.clone(), Vec::new()));

        if !signed_in {
            let playlists = self.state.borrow().local_library.options(&ids);
            self.key_picker_playlists(generation, account, key, playlists);
            return;
        }

        let api = self.api.clone();
        self.spawn(
            async move { api.playlists_for(&ids).await },
            move |app, result| match result {
                Ok(playlists) => app.key_picker_playlists(generation, account, key, playlists),
                Err(e) => {
                    if app.is_picker_active(account, &key) {
                        app.close_playlist_picker();
                        app.toast(tr!("Couldn't load your playlists: {}", e));
                    }
                }
            },
        );
    }

    /// Shows the picker's playlists once their search keys are built.
    fn key_picker_playlists(
        self: &Rc<Self>,
        generation: u64,
        account: u64,
        key: String,
        playlists: Vec<PlaylistOption>,
    ) {
        let titles = playlists.iter().map(|p| p.title.clone()).collect();
        self.row_keys(titles, move |app, keys| match keys {
            Some(keys) => app.finish_picker_load(generation, account, &key, playlists, keys),
            None => {
                if app.is_picker_active(account, &key) {
                    app.close_playlist_picker();
                }
            }
        });
    }

    fn is_picker_active(&self, account: u64, key: &str) -> bool {
        let state = self.state.borrow();
        state.account == account
            && state
                .saving
                .as_ref()
                .is_some_and(|(saving, _)| saving == key)
    }

    fn finish_picker_load(
        &self,
        generation: u64,
        account: u64,
        key: &str,
        playlists: Vec<PlaylistOption>,
        keys: Vec<String>,
    ) {
        let mut state = self.state.borrow_mut();
        if state.account != account {
            return;
        }
        let Some((_, offered)) = state.saving.as_mut().filter(|(saving, _)| saving == key) else {
            return;
        };
        let initial: HashSet<String> = playlists
            .iter()
            .filter(|p| p.contains)
            .map(|p| p.id.clone())
            .collect();
        let total = playlists.len() as i32;
        let choices = PICKER.with_borrow_mut(|session| {
            if session.generation != generation {
                return None;
            }
            session.load_options(keys, initial);
            Some(picker_choices_model(
                &playlists,
                &session.filtered_indices,
                &session.selected,
            ))
        });
        let Some(choices) = choices else {
            return;
        };
        *offered = playlists;
        drop(state);
        next_gen(&self.picker_filter_gen);
        let ui = self.ui();
        let extras = ui.global::<PlaylistPickerExtras>();
        extras.set_total_count(total);
        extras.set_filter(SharedString::new());
        ui.set_playlist_choices(choices);
        ui.set_picker_loading(false);
    }

    pub(in crate::app) fn filter_playlist_picker(self: &Rc<Self>, query: &str) {
        let filter_gen = next_gen(&self.picker_filter_gen);
        if self.state.borrow().saving.is_none() {
            return;
        }
        let picker_gen = PICKER.with_borrow(|session| session.generation);
        self.row_query(query, move |app, parsed| {
            if app.picker_filter_gen.get() == filter_gen
                && PICKER.with_borrow(|session| session.generation == picker_gen)
            {
                app.apply_picker_query(parsed);
            }
        });
    }

    fn apply_picker_query(&self, parsed: Option<RowQuery>) {
        let state = self.state.borrow();
        let Some((_, offered)) = state.saving.as_ref() else {
            return;
        };
        let choices = PICKER.with_borrow_mut(|session| {
            session.apply_filter(parsed);
            picker_choices_model(offered, &session.filtered_indices, &session.selected)
        });
        drop(state);
        self.ui().set_playlist_choices(choices);
    }

    /// Toggles selection of the playlist at `index` in the open picker and returns its checked state.
    pub(in crate::app) fn toggle_playlist_pick(&self, index: usize) -> bool {
        let checked = {
            let state = self.state.borrow();
            let Some((_, offered)) = state.saving.as_ref() else {
                return false;
            };
            let Some(checked) =
                PICKER.with_borrow_mut(|session| session.toggle_visible(offered, index))
            else {
                return false;
            };
            checked
        };
        let ui = self.ui();
        let choices = ui.get_playlist_choices();
        if let Some(mut choice) = choices.row_data(index) {
            choice.contains = checked;
            choices.set_row_data(index, choice);
        }
        ui.global::<PlaylistPickerExtras>()
            .set_dirty(self.picker_has_changes());
        checked
    }

    /// Whether the user has added or removed any playlist checks since the picker opened.
    pub(in crate::app) fn picker_has_changes(&self) -> bool {
        PICKER.with_borrow(|session| session.selected != session.initial_contains)
    }

    /// Creates a new playlist inline inside the open picker and checks it immediately.
    pub(in crate::app) fn create_picker_playlist(self: &Rc<Self>, title: String) {
        let title = title.trim().to_owned();
        if title.is_empty() {
            return;
        }
        let (generation, local, account) =
            PICKER.with_borrow(|session| (session.generation, session.local, session.account));
        let key = generation.to_string();
        if !self
            .state
            .borrow()
            .saving
            .as_ref()
            .is_some_and(|(saving, _)| *saving == key)
        {
            return;
        }
        if local {
            let Some(id) = self.create_local_playlist(title.clone(), Vec::new()) else {
                return;
            };
            self.insert_picker_playlist(generation, id, title);
            return;
        }
        let ui = self.ui();
        let extras = ui.global::<PlaylistPickerExtras>();
        if extras.get_creating() {
            return;
        }
        extras.set_creating(true);
        let api = self.edit_api.borrow().pinned();
        let name = title.clone();
        self.spawn(
            async move { api.create_playlist(&name, &[]).await },
            move |app, result| {
                if PICKER.with_borrow(|session| session.generation == generation) {
                    app.ui()
                        .global::<PlaylistPickerExtras>()
                        .set_creating(false);
                }
                let created = match result {
                    Ok(created) => created,
                    Err(e) => {
                        app.toast(tr!("Couldn't create the playlist: {}", e));
                        return;
                    }
                };
                if app.state.borrow().account != account {
                    return;
                }
                let card = created_playlist_card(created.id.clone(), title.clone(), 0, None);
                app.add_created_playlist_card(card);
                app.insert_picker_playlist(generation, created.id, title);
            },
        );
    }

    fn insert_picker_playlist(self: &Rc<Self>, generation: u64, id: String, title: String) {
        let key = generation.to_string();
        let (inserted, total, model) = {
            let mut state = self.state.borrow_mut();
            let Some((_, offered)) = state.saving.as_mut().filter(|(saving, _)| *saving == key)
            else {
                return;
            };
            let inserted = !offered.iter().any(|p| p.id == id);
            if inserted {
                offered.insert(
                    0,
                    PlaylistOption {
                        id: id.clone(),
                        title: title.clone(),
                        contains: false,
                    },
                );
            }
            let total = offered.len() as i32;
            let model = PICKER.with_borrow_mut(|session| {
                if session.generation != generation {
                    return None;
                }
                // Keyed below, so a filter shows it once its key is in.
                session.insert_option(id.clone(), inserted.then(String::new));
                Some(picker_choices_model(
                    offered,
                    &session.filtered_indices,
                    &session.selected,
                ))
            });
            (inserted, total, model)
        };
        let Some(model) = model else {
            return;
        };
        let ui = self.ui();
        let extras = ui.global::<PlaylistPickerExtras>();
        extras.set_total_count(total);
        ui.set_playlist_choices(model);
        extras.set_dirty(self.picker_has_changes());
        if !inserted {
            return;
        }
        self.row_keys(vec![title], move |app, keys| {
            let Some(computed_key) = keys.and_then(|keys| keys.into_iter().next()) else {
                return;
            };
            let model = {
                let state = app.state.borrow();
                let Some((_, offered)) = state.saving.as_ref().filter(|(saving, _)| *saving == key)
                else {
                    return;
                };
                let Some(pos) = offered.iter().position(|p| p.id == id) else {
                    return;
                };
                PICKER.with_borrow_mut(|session| {
                    if session.generation != generation || !session.set_key(pos, computed_key) {
                        return None;
                    }
                    session.parsed_filter.is_some().then(|| {
                        session.rebuild_filtered();
                        picker_choices_model(offered, &session.filtered_indices, &session.selected)
                    })
                })
            };
            if let Some(model) = model {
                app.ui().set_playlist_choices(model);
            }
        });
    }

    /// Closes the playlist picker and clears any unsaved selection state.
    pub(in crate::app) fn close_playlist_picker(&self) {
        next_gen(&self.picker_filter_gen);
        reset_picker_ui(&self.ui());
        self.state.borrow_mut().saving = None;
        PICKER.with_borrow_mut(|session| {
            session.generation = session.generation.wrapping_add(1);
            session.clear();
        });
    }

    /// Commits every checked addition and unchecked removal from the picker in parallel.
    pub(in crate::app) fn save_multi_playlist_picks(self: &Rc<Self>) {
        next_gen(&self.picker_filter_gen);
        reset_picker_ui(&self.ui());
        let Some((_, offered)) = self.state.borrow_mut().saving.take() else {
            return;
        };
        let (tracks, ids, initial, selected, local, account) = PICKER.with_borrow_mut(|session| {
            session.generation = session.generation.wrapping_add(1);
            let tracks = std::mem::take(&mut session.tracks);
            let ids = std::mem::take(&mut session.ids);
            let initial = std::mem::take(&mut session.initial_contains);
            let selected = std::mem::take(&mut session.selected);
            session.clear();
            (
                tracks,
                ids,
                initial,
                selected,
                session.local,
                session.account,
            )
        });
        let (to_add, to_remove) = picker_diff(&offered, &initial, &selected);
        if to_add.is_empty() && to_remove.is_empty() {
            return;
        }
        if local {
            self.edit_local_library(|lib| {
                let mut changed = false;
                for playlist in &to_add {
                    changed |= lib.add(&playlist.id, tracks.clone());
                }
                for playlist in &to_remove {
                    changed |= lib.remove(&playlist.id, &ids);
                }
                ((), changed)
            });
            self.refresh_local_view(None);
            self.toast_picker_summary(&to_add, &to_remove, &[], None);
            return;
        }

        let api = self.edit_api.borrow().pinned();
        let art = local_library::card_thumb(&tracks);
        let add_count = to_add.len();
        let total = add_count + to_remove.len();
        self.spawn(
            async move {
                let mut tasks = tokio::task::JoinSet::new();
                for (idx, playlist) in to_add.into_iter().enumerate() {
                    let api = api.clone();
                    let ids = ids.clone();
                    tasks.spawn(async move {
                        let res = api.add_missing(&playlist.id, &ids).await;
                        (idx, playlist, true, res)
                    });
                }
                for (offset, playlist) in to_remove.into_iter().enumerate() {
                    let api = api.clone();
                    let ids = ids.clone();
                    tasks.spawn(async move {
                        let res = remove_ids_from_playlist(&api, &playlist.id, &ids).await;
                        (add_count + offset, playlist, false, res)
                    });
                }
                let mut outcomes = Vec::with_capacity(total);
                while let Some(joined) = tasks.join_next().await {
                    if let Ok(item) = joined {
                        outcomes.push(item);
                    }
                }
                outcomes.sort_unstable_by_key(|(idx, ..)| *idx);
                outcomes
            },
            move |app, outcomes| {
                let same_account = app.state.borrow().account == account;
                let mut added_ok = Vec::new();
                let mut removed_ok = Vec::new();
                let mut failed = Vec::new();
                let mut first_error = None;
                for (_, playlist, added, res) in outcomes {
                    match res {
                        Ok(changed) => {
                            if same_account {
                                // Shown afresh with the new songs when next opened.
                                app.forget_page(&Route::Playlist(playlist.id.clone()));
                                let (change, art) = if added {
                                    (changed as i64, art.clone().filter(|_| changed > 0))
                                } else {
                                    (-(changed as i64), None)
                                };
                                app.recount_in_sidebar(&playlist.id, change, art);
                            }
                            if added {
                                added_ok.push(playlist);
                            } else {
                                removed_ok.push(playlist);
                            }
                        }
                        Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(err);
                            }
                            failed.push(format!("\u{201c}{}\u{201d}", playlist.title));
                        }
                    }
                }
                if same_account && (!added_ok.is_empty() || !removed_ok.is_empty()) {
                    app.forget_page(&Route::Library);
                    app.forget_page(&Route::LibraryPlaylists);
                }
                app.toast_picker_summary(&added_ok, &removed_ok, &failed, first_error.as_deref());
            },
        );
    }

    fn toast_picker_summary(
        self: &Rc<Self>,
        added: &[PlaylistOption],
        removed: &[PlaylistOption],
        failed: &[String],
        first_error: Option<&str>,
    ) {
        if !failed.is_empty() {
            let reason = first_error.unwrap_or_default();
            self.toast(tr!("Couldn't save to {}: {}", failed.join(", "), reason));
        } else if added.len() == 1 && removed.is_empty() {
            self.toast(tr!("Saved to \u{201c}{}\u{201d}", added[0].title));
        } else if removed.len() == 1 && added.is_empty() {
            self.toast(tr!("Removed from \u{201c}{}\u{201d}", removed[0].title));
        } else if !added.is_empty() && removed.is_empty() {
            self.toast(trn!(
                "Saved to {n} playlist",
                "Saved to {n} playlists",
                added.len() as u64
            ));
        } else {
            let changed = (added.len() + removed.len()) as u64;
            if changed > 0 {
                self.toast(trn!(
                    "Updated {n} playlist",
                    "Updated {n} playlists",
                    changed
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    fn option(id: &str, title: &str, contains: bool) -> PlaylistOption {
        PlaylistOption {
            id: id.into(),
            title: title.into(),
            contains,
        }
    }

    #[test]
    fn dedupes_picker_tracks_and_computes_add_remove_diffs() {
        let track = |id: &str| Track {
            id: id.into(),
            title: id.into(),
            ..Default::default()
        };
        let (kept, ids) = dedupe_picker_tracks(
            vec![
                track("dQw4w9WgXcQ"),
                track("kJQP7kiw5Fk"),
                track("dQw4w9WgXcQ"),
                track(r"C:\Music\local.flac"),
            ],
            true,
        );
        assert_eq!(ids, ["dQw4w9WgXcQ", "kJQP7kiw5Fk"]);
        assert_eq!(kept.len(), 2);

        // Signed-out picker still deduplicates tracks without rejecting non-YouTube IDs.
        let (_, local_ids) = dedupe_picker_tracks(
            vec![track("dQw4w9WgXcQ"), track("dQw4w9WgXcQ"), track("local-1")],
            false,
        );
        assert_eq!(local_ids, ["dQw4w9WgXcQ", "local-1"]);

        let offered = vec![
            option("PLnew", "Created Inline", false),
            option("PL1", "Road Trip", false),
            option("PL2", "Gym", true),
            option("PL3", "Chill", true),
        ];
        let initial = HashSet::from(["PL2".into(), "PL3".into()]);
        // Check PLnew and PL1, uncheck PL2, leave PL3 checked.
        let selected = HashSet::from(["PLnew".into(), "PL1".into(), "PL3".into()]);
        let (to_add, to_remove) = picker_diff(&offered, &initial, &selected);
        assert_eq!(
            to_add.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["PLnew", "PL1"]
        );
        assert_eq!(
            to_remove.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["PL2"]
        );
    }

    #[test]
    fn patches_library_shelves_in_place_and_falls_back_when_needed() {
        use crate::api::CardLayout;

        let lib = Page {
            sections: vec![
                Section::Cards {
                    title: "Playlists".into(),
                    cards: vec![
                        Card::bare(CardKind::Playlist, "LM", "Liked music"),
                        Card::bare(CardKind::Playlist, "PLold", "Old Mix"),
                    ],
                    layout: CardLayout::Grid,
                },
                Section::Cards {
                    title: "Albums".into(),
                    cards: vec![Card::bare(CardKind::Album, "MPREb_1", "First")],
                    layout: CardLayout::Grid,
                },
            ],
            ..Default::default()
        };

        let mut entry = (
            Rc::new(lib),
            PageStamp {
                fetched_at: 1_000,
                touched: 1,
                version: 1,
                first_version: 1,
            },
        );
        let mut seq = 1;

        // Prepending a playlist under Added sort keeps Liked music first and preserves original TTL.
        let new_pl = Card::bare(CardKind::Playlist, "PLnew", "Fresh");
        assert!(patch_cached_library(
            &mut entry,
            &mut seq,
            LibraryList::Playlists,
            Some(&new_pl),
            "PLnew",
            true,
            true,
        ));
        assert_eq!(entry.1.fetched_at, 1_000);
        assert_eq!(entry.1.version, 2);
        let pl_ids: Vec<&str> = entry.0.sections[0]
            .cards()
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(pl_ids, ["LM", "PLnew", "PLold"]);

        // Adding under a non-Added sort falls back to forgetting the page.
        let album_card = library_card_for(
            &Route::Album("MPREb_2".into()),
            &Header {
                label: "Album".into(),
                title: "Second".into(),
                subtitle: "Artist".into(),
                meta: "2024 \u{2022} 10 songs".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(album_card.subtitle, "Album \u{2022} Artist \u{2022} 2024");
        assert!(!patch_cached_library(
            &mut entry,
            &mut seq,
            LibraryList::Albums,
            Some(&album_card),
            "OLAK5uy_save",
            true,
            false,
        ));
        assert_eq!(entry.1.version, 2);

        // Adding under Added sort prepends the album card in place without renewing `fetched_at`.
        assert!(patch_cached_library(
            &mut entry,
            &mut seq,
            LibraryList::Albums,
            Some(&album_card),
            "OLAK5uy_save",
            true,
            true,
        ));
        assert_eq!(entry.1.fetched_at, 1_000);
        assert_eq!(entry.1.version, 3);
        let album_ids: Vec<&str> = entry.0.sections[1]
            .cards()
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(album_ids, ["MPREb_2", "MPREb_1"]);

        // Removing works under any sort and matches `card.id` even when `id` is `save_id`.
        assert!(patch_cached_library(
            &mut entry,
            &mut seq,
            LibraryList::Albums,
            Some(&album_card),
            "OLAK5uy_save",
            false,
            false,
        ));
        assert_eq!(entry.1.fetched_at, 1_000);
        assert_eq!(entry.1.version, 4);
        let album_ids: Vec<&str> = entry.0.sections[1]
            .cards()
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(album_ids, ["MPREb_1"]);

        // Missing shelf on add falls back to forget.
        let artist_card = Card::bare(CardKind::Artist, "UC1", "Band");
        assert!(!patch_cached_library(
            &mut entry,
            &mut seq,
            LibraryList::Artists,
            Some(&artist_card),
            "UC1",
            true,
            true,
        ));
        assert_eq!(entry.1.version, 4);
    }

    #[test]
    fn owed_rating_tracks_generation_and_clears_on_reset_or_load() {
        let mut ratings = Ratings::from([("song-a".into(), Rating::Like)]);
        let mut rating_generation = 0;
        let mut owed_rating = None;
        let mut deferred_rating = None;

        // deferring a new song bumps the generation and starts with no stale owed lookup
        reset_rating_state(
            &mut rating_generation,
            &mut owed_rating,
            &mut deferred_rating,
        );
        assert_eq!(rating_generation, 1);
        assert_eq!(owed_rating, None);
        assert_eq!(deferred_rating, None);

        // before a manual rate() bump, the owed generation still matches the active one
        owed_rating = Some(rating_generation);
        assert_eq!(owed_rating, Some(rating_generation));
        assert_eq!(owed_rating.take(), Some(rating_generation));
        assert_eq!(owed_rating, None);

        // after a manual rate() bump, the previously owed generation fails to match
        owed_rating = Some(rating_generation);
        rating_generation += 1;
        assert_ne!(owed_rating, Some(rating_generation));
        assert_ne!(owed_rating.take(), Some(rating_generation));
        assert_eq!(owed_rating, None);

        // explicit load_rating() clears any pending owed_rating whether signed in or out
        owed_rating = Some(rating_generation);
        assert_eq!(
            begin_rating_load(
                &mut rating_generation,
                &mut owed_rating,
                &mut deferred_rating,
                true,
                false,
                "song-b",
            ),
            Some(3)
        );
        assert_eq!(rating_generation, 3);
        assert_eq!(owed_rating, None);
        assert_eq!(deferred_rating, None);

        // offline signed-in load_rating defers the track ID without issuing a request
        assert_eq!(
            begin_rating_load(
                &mut rating_generation,
                &mut owed_rating,
                &mut deferred_rating,
                true,
                true,
                "song-offline",
            ),
            None
        );
        assert_eq!(deferred_rating.as_deref(), Some("song-offline"));

        owed_rating = Some(rating_generation);
        assert_eq!(
            begin_rating_load(
                &mut rating_generation,
                &mut owed_rating,
                &mut deferred_rating,
                false,
                false,
                "song-c",
            ),
            None
        );
        assert_eq!(rating_generation, 5);
        assert_eq!(owed_rating, None);
        assert_eq!(deferred_rating, None);

        // clear_ratings() wipes cached ratings, bumps the generation, and drops deferred_rating
        owed_rating = Some(rating_generation);
        deferred_rating = Some("song-d".into());
        clear_rating_state(
            &mut ratings,
            &mut rating_generation,
            &mut owed_rating,
            &mut deferred_rating,
        );
        assert!(ratings.is_empty());
        assert_eq!(rating_generation, 6);
        assert_eq!(owed_rating, None);
        assert_eq!(deferred_rating, None);

        // switching songs via reset_rating() drops any leftover owed_rating and deferred_rating too
        owed_rating = Some(rating_generation);
        deferred_rating = Some("song-e".into());
        reset_rating_state(
            &mut rating_generation,
            &mut owed_rating,
            &mut deferred_rating,
        );
        assert_eq!(rating_generation, 7);
        assert_eq!(owed_rating, None);
        assert_eq!(deferred_rating, None);
    }

    #[test]
    fn patches_library_songs_preview_shelf_in_place() {
        use crate::api::QueueMode;

        let track = |id: &str| Track {
            id: id.into(),
            title: id.into(),
            ..Default::default()
        };
        let mut page = Page {
            sections: vec![Section::Tracks {
                title: LibraryList::Songs.title().to_owned(),
                tracks: (0..LIBRARY_SONGS_PREVIEW_LIMIT)
                    .map(|i| track(&format!("s{i}")))
                    .collect(),
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        };

        // Adding prepends and caps at 10 tracks.
        let added = track("s_new");
        assert_eq!(
            patch_songs_preview_in_page(&mut page, Some(&added), "s_new", true, true),
            PatchSongs::Patched
        );
        let Section::Tracks { tracks, .. } = &page.sections[0] else {
            unreachable!()
        };
        assert_eq!(tracks.len(), LIBRARY_SONGS_PREVIEW_LIMIT);
        assert_eq!(tracks[0].id, "s_new");
        assert_eq!(tracks[1].id, "s0");

        // Removing takes the song out without forgetting the page.
        assert_eq!(
            patch_songs_preview_in_page(&mut page, None, "s_new", false, true),
            PatchSongs::Patched
        );
        assert_eq!(
            patch_songs_preview_in_page(&mut page, None, "missing", false, true),
            PatchSongs::Unchanged
        );

        // Non-Added sort falls back to forgetting Library.
        assert_eq!(
            patch_songs_preview_in_page(&mut page, Some(&added), "s_new", true, false),
            PatchSongs::Forget
        );

        // Library without a Songs shelf stays untouched.
        let mut no_songs = Page::default();
        assert_eq!(
            patch_songs_preview_in_page(&mut no_songs, Some(&added), "s_new", true, true),
            PatchSongs::Unchanged
        );
    }

    #[test]
    fn picker_session_filters_remaps_toggles_and_preserves_checks_across_edits() {
        let mut offered = vec![
            option("PL0", "Caf\u{00e9} Chill", false),
            option("PL1", "Road Trip", false),
            option("PL2", "Gym Hits", true),
            option("PL3", "Late Night Jazz", false),
        ];
        let titles: Vec<String> = offered.iter().map(|p| p.title.clone()).collect();
        let keys = crate::app::browse::row_search::keys_for(&titles);
        let initial = HashSet::from(["PL2".to_owned()]);
        let mut session = PickerSession::default();
        session.load_options(keys, initial);
        assert_eq!(session.filtered_indices, [0, 1, 2, 3]);

        // diacritic-folded query narrows to Cafe Chill at visible index 0
        session.apply_filter(RowQuery::new("cafe"));
        assert_eq!(session.filtered_indices, [0]);
        assert_eq!(session.toggle_visible(&offered, 0), Some(true));
        assert_eq!(session.toggle_visible(&offered, 1), None);
        assert!(session.selected.contains("PL0"));
        assert!(session.selected.contains("PL2"));

        // switching filters remaps visible index 0 to Gym Hits and unchecks it
        session.apply_filter(RowQuery::new("gym"));
        assert_eq!(session.filtered_indices, [2]);
        assert_eq!(session.toggle_visible(&offered, 0), Some(false));
        assert!(session.selected.contains("PL0"));
        assert!(!session.selected.contains("PL2"));

        // inline creation inserts at index 0, checks it, and respects the active filter
        let created_key = RowQuery::key("Gym Warmup");
        offered.insert(0, option("PLnew", "Gym Warmup", false));
        session.insert_option("PLnew".into(), Some(created_key));
        assert_eq!(session.filtered_indices, [0, 3]);
        assert!(session.selected.contains("PLnew"));

        // a placeholder key hides the new row from the filter until its key comes in
        offered.insert(0, option("PLnonascii", "Gym \u{00e9}tude", false));
        session.insert_option("PLnonascii".into(), Some(String::new()));
        assert_eq!(session.filtered_indices, [1, 4]);
        assert!(session.set_key(0, RowQuery::key("Gym \u{00e9}tude")));
        session.rebuild_filtered();
        assert_eq!(session.filtered_indices, [0, 1, 4]);

        session.apply_filter(RowQuery::new("   "));
        assert_eq!(session.filtered_indices, [0, 1, 2, 3, 4, 5]);
        let (to_add, to_remove) =
            picker_diff(&offered, &session.initial_contains, &session.selected);
        assert_eq!(
            to_add.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["PLnonascii", "PLnew", "PL0"]
        );
        assert_eq!(
            to_remove.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["PL2"]
        );

        session.clear();
        assert_eq!(session.keys.capacity(), 0);
        assert_eq!(session.filtered_indices.capacity(), 0);
        assert_eq!(session.tracks.capacity(), 0);
        assert_eq!(session.ids.capacity(), 0);
        assert!(session.parsed_filter.is_none());
    }

    #[test]
    fn lastfm_love_sync_decision_respects_known_before_and_held_unlike() {
        assert!(should_sync_lastfm_love(
            Rating::Like,
            Rating::None,
            true,
            false
        ));
        assert!(should_sync_lastfm_love(
            Rating::Like,
            Rating::Dislike,
            true,
            false
        ));
        assert!(should_sync_lastfm_love(
            Rating::Dislike,
            Rating::Like,
            true,
            false
        ));
        assert!(!should_sync_lastfm_love(
            Rating::Dislike,
            Rating::None,
            true,
            false
        ));
        assert!(!should_sync_lastfm_love(
            Rating::None,
            Rating::Dislike,
            true,
            false
        ));
        assert!(!should_sync_lastfm_love(
            Rating::Dislike,
            Rating::None,
            false,
            false
        ));
        assert!(should_sync_lastfm_love(
            Rating::None,
            Rating::None,
            false,
            false
        ));
        assert!(should_sync_lastfm_love(
            Rating::Dislike,
            Rating::None,
            true,
            true
        ));
    }
}
