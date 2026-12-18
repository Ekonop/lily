use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::{
    App, HistoryEntry, HomeAheadOutcome, library, s,
    state::{HistoryCache, InFlightPage, PageStamp},
};
use crate::{
    Api as ApiGlobal, AppWindow, PageFind,
    api::{
        self, Card, CardLayout, Header, HomeChip, LibraryList, LibrarySort, More, Page, QueueMode,
        ReplayPeriod, Route, Section, UploadList,
    },
    i18n::{self, tr, trn},
    launch::Link,
    platform::network::Online,
    settings,
};

const PAGE_CACHE_SIZE: usize = 10;
const SUGGEST_DELAY: Duration = Duration::from_millis(280);
/// Short-lived History copy, valid while no new play or edit happened within 60 s.
const HISTORY_CACHE_TTL: Duration = Duration::from_secs(60);
/// Bounded read cap for the signed-out public Home cache file.
const PUBLIC_HOME_MAX_BYTES: u64 = 4 << 20;

thread_local! {
    /// True while Explore's "Your artists" cache walk is in flight on the UI thread.
    static EXPLORE_ARTISTS_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Monotonic ticket distinguishing coalesced in-flight page loads and refreshes.
    static IN_FLIGHT_TICKET: Cell<u64> = const { Cell::new(0) };
}

fn next_in_flight_ticket() -> u64 {
    IN_FLIGHT_TICKET.with(|c| {
        let next = c.get().wrapping_add(1).max(1);
        c.set(next);
        next
    })
}

#[derive(Serialize, Deserialize)]
struct SavedPublicHome {
    sections: Vec<Section>,
    fetched_at: u64,
}

fn sanitise_locale_tag(tag: &str) -> String {
    let cleaned: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "auto".to_owned()
    } else {
        cleaned
    }
}

fn public_home_path(dir: &Path, app_lang: &str, hl: &str, gl: Option<&str>) -> PathBuf {
    dir.join(format!(
        "public-home-{}-{}-{}.json",
        sanitise_locale_tag(app_lang),
        sanitise_locale_tag(hl),
        sanitise_locale_tag(gl.unwrap_or("auto")),
    ))
}

fn load_public_home_at(path: &Path, now: u64) -> Option<(Page, u64)> {
    let saved: SavedPublicHome = settings::read_json_within(path, PUBLIC_HOME_MAX_BYTES)?;
    if saved.sections.is_empty()
        || !settings::page_is_fresh(&Route::Home, Some(saved.fetched_at), now)
    {
        return None;
    }
    Some((
        Page {
            sections: saved.sections,
            ..Page::default()
        },
        saved.fetched_at,
    ))
}

fn save_public_home_at(path: &Path, sections: Vec<Section>, fetched_at: u64) {
    if sections.is_empty() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(&SavedPublicHome {
        sections,
        fetched_at,
    }) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = settings::write_atomic(path, &bytes);
}

fn history_cache_valid(
    cached: &HistoryCache,
    plays: u64,
    edits: u64,
    pending_undo: bool,
    now: Instant,
) -> bool {
    !pending_undo
        && cached.plays == plays
        && cached.edits == edits
        && now.saturating_duration_since(cached.fetched_at) < HISTORY_CACHE_TTL
}

/// Whether a background refresh drains every batch instead of stopping at the first screenful;
/// `wanted` is `wants_local_order`'s answer for `route`.
fn should_complete_refresh(route: &Route, page: &Page, was_whole: bool, wanted: bool) -> bool {
    if matches!(page.more, Some(More::SearchShelves(_))) {
        return false;
    }
    was_whole || !route.pages_on_scroll() || super::page::needs_full_page_for(route, page, wanted)
}

pub(super) fn explore_artists_loading() -> bool {
    EXPLORE_ARTISTS_ACTIVE.with(Cell::get)
}

/// Whether an expired copy shows while it reloads: any page loaded whole,
/// including scroll-paged lists that finished, so stale continuations never show.
fn shows_expired(page: &Page) -> bool {
    page.more.is_none()
}

/// Legacy disk copies of own playlists had `editable` stripped without `entry_ids`,
/// so those still revalidate once to upgrade onto the editable persisted format.
fn is_stripped_own_playlist(route: &Route, page: &Page, signed_in: bool) -> bool {
    signed_in
        && matches!(route, Route::Playlist(id) if id.starts_with("PL"))
        && page
            .header
            .as_ref()
            .is_some_and(|h| !h.editable && h.saved.is_none())
}

#[derive(Debug, PartialEq, Eq)]
enum SectionMore {
    Navigate(Route),
    ImportFile,
    ImportSpotify,
    RetryDownloads,
}

fn parse_section_more(route: &str) -> Option<SectionMore> {
    if let Some(id) = route.strip_prefix("playlist:") {
        return (!id.is_empty()).then(|| SectionMore::Navigate(Route::Playlist(id.to_owned())));
    }
    match route {
        "library-playlists" => Some(SectionMore::Navigate(Route::LibraryPlaylists)),
        "library-albums" => Some(SectionMore::Navigate(Route::LibraryAlbums)),
        "library-artists" => Some(SectionMore::Navigate(Route::LibraryArtists)),
        "library-songs" => Some(SectionMore::Navigate(Route::LibrarySongs)),
        "library-podcasts" => Some(SectionMore::Navigate(Route::LibraryPodcasts)),
        "import-file" => Some(SectionMore::ImportFile),
        "import-spotify" => Some(SectionMore::ImportSpotify),
        "release-radar" => Some(SectionMore::Navigate(Route::ReleaseRadar)),
        "replay" => Some(SectionMore::Navigate(Route::Replay(ReplayPeriod::Month(
            library::replay::this_month(),
        )))),
        "uploads" => Some(SectionMore::Navigate(Route::Uploads(UploadList::Songs))),
        "uploaded-albums" => Some(SectionMore::Navigate(Route::Uploads(UploadList::Albums))),
        "uploaded-artists" => Some(SectionMore::Navigate(Route::Uploads(UploadList::Artists))),
        "retry-downloads" => Some(SectionMore::RetryDownloads),
        _ => None,
    }
}

/// The cached copy worth saving, with when it was fetched so a re-save never looks fresher.
fn disk_entry_for(
    cache: &HashMap<Route, (Rc<Page>, PageStamp)>,
    route: &Route,
) -> (Option<Page>, u64) {
    cache
        .get(route)
        .filter(|(page, _)| settings::worth_saving(page.as_ref()))
        .map(|(page, stamp)| (Some(page.as_ref().clone()), stamp.fetched_at))
        .unwrap_or((None, 0))
}

/// A half saved in another language is dropped, as its names would not match.
fn merge_explore_artists_disk(
    disk: Option<settings::LibraryArtistsDisk>,
    hl: String,
    now: u64,
    artists: Option<(&HashSet<String>, &HashSet<String>)>,
    liked: Option<(&HashSet<String>, &HashSet<String>)>,
) -> settings::LibraryArtistsDisk {
    let mut updated = disk
        .filter(|d| d.language.as_deref() == Some(hl.as_str()))
        .unwrap_or_default();
    updated.language = Some(hl);
    if let Some((ids, names)) = artists {
        updated.artists_fetched_at = now;
        updated.library_ids = ids.iter().cloned().collect();
        updated.library_names = names.iter().cloned().collect();
    }
    if let Some((ids, names)) = liked {
        updated.liked_fetched_at = now;
        updated.liked_ids = ids.iter().cloned().collect();
        updated.liked_names = names.iter().cloned().collect();
    }
    updated
}

// Drop expired disk-backed or partial pages, keeping non-disk expired pages and the open route.
fn prune_page_cache(
    cache: &mut HashMap<Route, (Rc<Page>, PageStamp)>,
    incoming: &Route,
    current: &Route,
    now: u64,
) {
    cache.retain(|kept, (copy, stamp)| {
        settings::page_is_fresh(kept, Some(stamp.fetched_at), now)
            || (shows_expired(copy)
                && (*kept == *current || (!settings::keeps_page(kept) && *kept != Route::Home)))
    });
    while !cache.contains_key(incoming) && cache.len() >= PAGE_CACHE_SIZE {
        let Some(oldest) = cache
            .iter()
            .filter(|(kept, _)| **kept != *current)
            .min_by_key(|(_, (_, stamp))| stamp.touched)
            .map(|(r, _)| r.clone())
        else {
            break;
        };
        cache.remove(&oldest);
    }
}

/// Fetches a page from YouTube using per-section Library sorts where relevant.
async fn fetch_route(
    api: &api::Api,
    route: &Route,
    signed_in: bool,
    sorts: &HashMap<LibraryList, LibrarySort>,
    include_podcasts: bool,
) -> api::Result<Page> {
    let sort = |list: LibraryList| sorts.get(&list).copied().unwrap_or_default();
    match route {
        Route::Library => api.library_with_sorts_opts(sorts, include_podcasts).await,
        Route::LibraryPlaylists => {
            api.library_list_page(LibraryList::Playlists, sort(LibraryList::Playlists))
                .await
        }
        Route::LibraryAlbums => {
            api.library_list_page(LibraryList::Albums, sort(LibraryList::Albums))
                .await
        }
        Route::LibraryArtists => {
            api.library_list_page(LibraryList::Artists, sort(LibraryList::Artists))
                .await
        }
        Route::LibrarySongs => {
            api.library_list_page(LibraryList::Songs, sort(LibraryList::Songs))
                .await
        }
        Route::LibraryPodcasts => fetch_podcasts_page(api, sort(LibraryList::Podcasts)).await,
        _ => api.page(route, signed_in).await,
    }
}

/// Fetches Podcasts subpage: all subscribed shows plus the `RDPN` new-episodes list in parallel.
async fn fetch_podcasts_page(api: &api::Api, sort: LibrarySort) -> api::Result<Page> {
    // Drain show continuations up front so `More::Cards` doesn't collide with prepended sections.
    let shows_fut = async {
        let page = api.library_list_page(LibraryList::Podcasts, sort).await?;
        Ok::<Page, String>(complete_all(api, page).await.0)
    };
    let rdpn_route = Route::Playlist("RDPN".into());
    let rdpn_fut = api.page(&rdpn_route, true);
    let (shows_res, rdpn_res) = tokio::join!(shows_fut, rdpn_fut);
    let shows_page = shows_res?;
    let header = shows_page.header.unwrap_or_else(|| Header {
        label: tr!("Library").to_owned(),
        title: LibraryList::Podcasts.title().to_owned(),
        ..Default::default()
    });
    let mut sections = Vec::with_capacity(2);
    if let Ok(rdpn) = rdpn_res {
        let episodes = rdpn.into_header_tracks();
        if !episodes.is_empty() {
            sections.push(Section::Tracks {
                title: tr!("New episodes").to_owned(),
                tracks: episodes,
                mode: QueueMode::Section,
                numbered: false,
            });
        }
    }
    let shows: Vec<Card> = shows_page
        .sections
        .into_iter()
        .flat_map(|section| match section {
            Section::Cards { cards, .. } => cards,
            Section::Tracks { .. } => Vec::new(),
        })
        .filter(|card| !matches!(card.id.as_str(), "RDPN" | "SE"))
        .collect();
    if !shows.is_empty() {
        sections.push(Section::Cards {
            title: tr!("Your shows").to_owned(),
            cards: shows,
            layout: CardLayout::Grid,
        });
    }
    Ok(Page {
        header: Some(header),
        sections,
        ..Default::default()
    })
}

/// Loads every batch of a Library list (`Artists` or `Songs`) for Explore filtering.
async fn fetch_whole_library_list(api: &api::Api, list: LibraryList) -> api::Result<Page> {
    let page = api.library_list_page(list, LibrarySort::Added).await?;
    Ok(complete_all(api, page).await.0)
}

/// Every batch of `page`, and whether all of them came; stops at the first that fails.
pub(in crate::app) async fn complete_all(api: &api::Api, mut page: Page) -> (Page, bool) {
    while page.more.is_some() {
        let whole;
        (page, whole) = api.complete(page).await;
        if !whole {
            return (page, false);
        }
    }
    (page, true)
}

impl App {
    pub(in crate::app) fn navigate(self: &Rc<Self>, route: Route, push: bool) {
        self.navigate_inner(route, push, false);
    }

    fn navigate_inner(self: &Rc<Self>, mut route: Route, push: bool, reload: bool) {
        let ui = self.ui();
        let (generation, from_search, hides_podcasts) = {
            let mut state = self.state.borrow_mut();
            let hides_podcasts = state.settings.hides_podcasts;
            if let Route::Search(query, Some(kind)) = &mut route
                && !kind.offered(hides_podcasts, state.signed_in)
            {
                route = Route::Search(std::mem::take(query), None);
            }
            // Mood feeds are the account's, so Back or a reload signed out lands on Home.
            if !state.signed_in && matches!(route, Route::HomeMood(_)) {
                route = Route::Home;
            }
            if push {
                if state.route == route && state.page_generation > 0 {
                    return;
                }
                let current = HistoryEntry {
                    route: state.route.clone(),
                    scroll: ui.get_page_scroll(),
                };
                state.back.push(current);
                state.forward.clear();
                // A new page opens at the top, whatever Back left unshown.
                state.restore_scroll = None;
            }
            let from_search = matches!(state.route, Route::Search(..));
            state.route = route.clone();
            state.page_generation += 1;
            state.section_scroll_rows.clear();
            state.section_scroll_rows.shrink_to_fit();
            state.letter_index.clear();
            state.letter_index.shrink_to_fit();
            if !matches!(route, Route::Replay(_)) {
                state.replay_story = None;
            }
            let online = state.account_history();
            state.history_shown =
                (route == Route::History).then_some((state.page_generation, online));
            (state.page_generation, from_search, hides_podcasts)
        };
        // Its rows go without a leave, and selection belongs only to the old page.
        self.clear_page_selection();
        // Pickers close now rather than once the next page has loaded.
        if !matches!(route, Route::Replay(_)) {
            self.dismiss_replay_range();
        }
        self.close_cast_picker();
        self.forget_guess();
        // The failed page it waited to reload is gone, so stop listening.
        if let Some(wait) = self.page_online_wait.take() {
            wait.abort();
        }
        if route != Route::Home {
            self.cancel_home_art_prefetch();
        }
        if push {
            self.prefetch_card_header(&route);
        }
        self.update_nav(&ui);
        ui.invoke_close_search();
        let signed_in = self.state.borrow().signed_in;
        ui.set_page_shape(
            match route {
                Route::Album(_) => "album",
                // Song lists with a header, as a playlist's.
                Route::Playlist(_)
                | Route::Podcast(_)
                | Route::LibrarySongs
                | Route::LocalPlaylist(_)
                | Route::History
                | Route::LocalFiles
                | Route::Downloads
                | Route::Uploads(UploadList::Songs)
                | Route::Replay(_) => "playlist",
                Route::Artist(ref id) if api::is_upload_page(id) => "playlist",
                Route::Artist(_) => "artist",
                Route::Genre(_) => "genre",
                Route::Home if signed_in => "home",
                Route::Home => "trending",
                Route::HomeMood(_) => "home",
                Route::Explore => "chips",
                Route::Library
                | Route::LibraryPlaylists
                | Route::LibraryAlbums
                | Route::LibraryArtists
                | Route::LibraryPodcasts
                | Route::Folder(_)
                | Route::ReleaseRadar
                | Route::Uploads(_) => "grid",
                Route::Search(_, None) => "search",
                Route::Search(_, Some(kind)) if kind.scoped() => "search",
                Route::Search(_, Some(kind)) if kind.songs() => "songs",
                Route::Search(..) => "cards",
            }
            .into(),
        );
        ui.set_page_loading(true);
        let global = ui.global::<ApiGlobal>();
        global.set_history_shown(route == Route::History);
        global.set_local_playlist(matches!(route, Route::LocalPlaylist(_)));
        global.set_letter_scroller(false);
        // Until the page loads and says whether it is one.
        global.set_uploads_shown(false);
        global.set_upload_album(false);
        global.set_own_playlist(false);
        global.set_can_reorder(false);
        global.set_more_paused(false);
        ui.set_page_error(SharedString::new());
        ui.global::<PageFind>().set_available(false);
        self.close_find();
        match &route {
            Route::Search(query, kind) => {
                ui.set_search_text(query.into());
                let labels = || api::SearchKind::filter_labels(hides_podcasts, signed_in);
                // Kept from the search before unless podcasts or the sign-in changed.
                if !from_search || global.get_page_filters().row_count() != labels().count() {
                    let filters: Vec<SharedString> = labels().map(Into::into).collect();
                    global.set_page_filters(ModelRc::new(VecModel::from(filters)));
                }
                global.set_page_filter(api::SearchKind::filter(*kind, hides_podcasts, signed_in));
            }
            Route::Replay(period) => {
                ui.set_search_text(SharedString::new());
                // Kept while the period picked loads.
                self.show_replay_periods(*period);
            }
            Route::Home | Route::HomeMood(_) => {
                ui.set_search_text(SharedString::new());
                // Kept while the chip picked loads.
                self.show_home_chips();
            }
            _ => {
                ui.set_search_text(SharedString::new());
                global.set_page_filter(-1);
            }
        }

        if route == Route::Library && !signed_in {
            let page =
                library::local_library::local_library_page(&self.state.borrow().local_library);
            ui.set_page_loading(false);
            match page {
                Some(page) => self.show_page(Rc::new(page)),
                None => self
                    .show_error(tr!("Sign in to see your playlists, albums and artists.").into()),
            }
            return;
        }
        if matches!(
            route,
            Route::LibraryPlaylists
                | Route::LibraryAlbums
                | Route::LibraryArtists
                | Route::LibrarySongs
                | Route::LibraryPodcasts
        ) && !signed_in
        {
            ui.set_page_loading(false);
            self.show_error(tr!("Sign in to see your library.").into());
            return;
        }
        // Signed in, the History page is the account's own, fetched fresh
        // each visit; the local one stands in when plays aren't sent there.
        let online_history = self.state.borrow().account_history();
        match route {
            Route::Folder(id) => {
                self.show_folder_page(&id);
                return;
            }
            Route::LocalPlaylist(id) => {
                self.show_local_playlist(&id);
                return;
            }
            Route::History if !online_history => {
                self.show_local_history();
                return;
            }
            Route::History if !reload => {
                if let Some(page) = self.cached_history() {
                    self.show_loaded(page);
                    return;
                }
            }
            Route::Downloads => {
                self.show_downloads();
                return;
            }
            Route::LocalFiles => {
                self.load_local_files(generation);
                return;
            }
            Route::ReleaseRadar => {
                self.show_release_radar(generation, reload);
                return;
            }
            Route::Replay(period) => {
                self.show_replay(period, generation);
                return;
            }
            _ => {}
        }

        // An expired copy shows while a fresh one loads behind it.
        if let Some((page, fresh, cached_version)) = self.cached_page(&route) {
            self.show_loaded(page);
            if !fresh {
                // YouTube's copy would bring back what an edit, held or sending, took.
                if !self.undo_touches(&route) {
                    self.refresh_page(route, signed_in, generation, cached_version);
                }
            } else if route == Route::Home && signed_in {
                self.refresh_account(false);
            }
            return;
        }

        if route == Route::Home && signed_in {
            self.load_personal_home(generation, reload);
            return;
        }
        if route == Route::Home && !signed_in && !reload {
            self.load_public_home(generation);
            return;
        }

        // First, so the page leaves out what an edit just took off it.
        self.commit_undo_for(route, move |app, route| {
            if app.state.borrow().page_generation != generation {
                return;
            }
            if settings::keeps_page(&route) {
                app.load_kept_page(route, signed_in, generation);
            } else {
                app.fetch_page(route, signed_in, generation, reload);
            }
        });
    }

    /// Shows `Route::Folder(id)`, refreshing playlist metadata from Library caches when present.
    pub(in crate::app) fn show_folder_page(self: &Rc<Self>, id: &str) {
        let page = {
            let state = self.state.borrow();
            state
                .settings
                .folders
                .iter()
                .find(|f| f.id == id)
                .map(|folder| {
                    let mut fresh: HashMap<(u8, &str), &Card> = HashMap::new();
                    if !folder.playlists.is_empty() {
                        for card in [Route::Library, Route::LibraryPlaylists]
                            .iter()
                            .filter_map(|r| state.page_cache.get(r))
                            .flat_map(|(p, _)| p.sections.iter())
                            .flat_map(Section::cards)
                            .chain(&state.library)
                        {
                            fresh
                                .entry((card.kind as u8, card.id.as_str()))
                                .or_insert(card);
                        }
                    }
                    let cards: Vec<Card> = folder
                        .playlists
                        .iter()
                        .map(|card| {
                            fresh
                                .get(&(card.kind as u8, card.id.as_str()))
                                .copied()
                                .unwrap_or(card)
                                .clone()
                        })
                        .collect();
                    let count = cards.len() as u64;
                    let header = Header {
                        label: tr!("Folder").to_owned(),
                        title: folder.name.clone(),
                        meta: trn!("{n} playlist", "{n} playlists", count),
                        ..Default::default()
                    };
                    let sections = if cards.is_empty() {
                        Vec::new()
                    } else {
                        vec![Section::Cards {
                            title: String::new(),
                            cards,
                            layout: CardLayout::Grid,
                        }]
                    };
                    Page {
                        header: Some(header),
                        sections,
                        ..Default::default()
                    }
                })
        };
        self.show_or_empty(page, tr!("This folder doesn't exist."));
    }

    /// Refreshes the sidebar and redraws Library, Library subpages, Folder or LocalPlaylist.
    pub(in crate::app) fn refresh_library_view(self: &Rc<Self>) {
        self.list_library();
        let ui = self.ui();
        let (route, signed_in, loading, more, paused) = {
            let state = self.state.borrow();
            (
                state.route.clone(),
                state.signed_in,
                ui.get_page_loading(),
                state.page.more.is_some(),
                state.more_paused == Some(state.page_generation),
            )
        };
        match route {
            Route::Library if !signed_in => {
                let page =
                    library::local_library::local_library_page(&self.state.borrow().local_library);
                self.prepare_reshow();
                ui.set_page_loading(false);
                match page {
                    Some(page) => {
                        ui.set_page_error(SharedString::new());
                        self.show_page(Rc::new(page));
                    }
                    None => self.show_error(
                        tr!("Sign in to see your playlists, albums and artists.").into(),
                    ),
                }
            }
            Route::Folder(id) => {
                self.prepare_reshow();
                self.show_folder_page(&id);
            }
            Route::LocalPlaylist(id) => {
                self.prepare_reshow();
                self.show_local_playlist(&id);
            }
            Route::Library
            | Route::LibraryPlaylists
            | Route::LibraryAlbums
            | Route::LibraryArtists
            | Route::LibrarySongs
            | Route::LibraryPodcasts
                if !loading && (!more || paused) =>
            {
                let cached = self
                    .state
                    .borrow()
                    .page_cache
                    .get(&route)
                    .map(|(page, _)| Rc::clone(page));
                self.prepare_reshow();
                match cached {
                    Some(page) => self.show_page(page),
                    None => self.navigate(route, false),
                }
            }
            _ => {}
        }
    }

    /// Opens a section's "More" destination, an import, or the failed downloads' retry.
    pub(in crate::app) fn open_section_more(self: &Rc<Self>, route: &str) {
        match parse_section_more(route) {
            Some(SectionMore::Navigate(dest)) => self.navigate(dest, true),
            Some(SectionMore::ImportFile) => self.import_from_file(),
            Some(SectionMore::ImportSpotify) => self.import_from_spotify(),
            Some(SectionMore::RetryDownloads) => self.retry_failed(),
            None => {}
        }
    }

    /// Drops cached Explore "Your artists" data so the next visit reloads for the new locale.
    pub(in crate::app) fn invalidate_explore_artists(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.library_artists_ids.clear();
            state.library_artists_names.clear();
            state.library_artists_rev = None;
            state.liked_artist_ids.clear();
            state.liked_artist_names.clear();
            state.liked_artists_rev = None;
        }
        self.explore_artists_ticket
            .set(self.explore_artists_ticket.get().wrapping_add(1));
        self.explore_artists_queued.set(false);
        EXPLORE_ARTISTS_ACTIVE.with(|active| active.set(false));
        self.drop_library_artists_disk();
        super::page::clear_explore_radar();
    }

    /// Loads Library's Artists, liked songs' credited artists and cached Radar releases for Explore,
    /// reusing the 24-hour disk cache when revisions are untouched and serialising concurrent runs.
    pub(in crate::app) fn ensure_explore_artists(self: &Rc<Self>, generation: u64) {
        let (
            account,
            artists_rev,
            songs_rev,
            need_artists,
            need_liked,
            need_radar,
            try_disk_artists,
            try_disk_liked,
            hl,
        ) = {
            let state = self.state.borrow();
            if state.route != Route::Explore
                || !state.signed_in
                || state.settings.new_releases != settings::NewReleases::YourArtists
            {
                return;
            }
            let need_artists =
                state.library_artists_rev != Some((state.account, state.artists_revision));
            let need_liked = state.liked_artists_rev != Some((state.account, state.songs_revision));
            let need_radar = !super::page::explore_radar_fresh(state.account);
            if !need_artists && !need_liked && !need_radar {
                return;
            }
            let try_disk_artists =
                need_artists && state.artists_revision == 0 && state.library_artists_rev.is_none();
            let try_disk_liked =
                need_liked && state.songs_revision == 0 && state.liked_artists_rev.is_none();
            let (hl, _) = state.settings.effective_locale();
            (
                state.account,
                state.artists_revision,
                state.songs_revision,
                need_artists,
                need_liked,
                need_radar,
                try_disk_artists,
                try_disk_liked,
                hl,
            )
        };
        if EXPLORE_ARTISTS_ACTIVE.with(Cell::get) {
            self.explore_artists_queued.set(true);
            return;
        }
        EXPLORE_ARTISTS_ACTIVE.with(|active| active.set(true));
        let ticket = self.explore_artists_ticket.get().wrapping_add(1);
        self.explore_artists_ticket.set(ticket);
        self.explore_artists_queued.set(false);

        let api = self.api.clone();
        let rt = self.rt.clone();
        self.spawn(
            async move {
                let disk = if need_artists || need_liked {
                    rt.spawn_blocking(settings::LibraryArtistsDisk::load)
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let disk_artists = try_disk_artists
                    .then(|| {
                        disk.as_ref().filter(|d| d.artists_fresh_for(&hl)).map(|d| {
                            (
                                d.library_ids.iter().cloned().collect::<HashSet<_>>(),
                                d.library_names.iter().cloned().collect::<HashSet<_>>(),
                            )
                        })
                    })
                    .flatten();
                let disk_liked = try_disk_liked
                    .then(|| {
                        disk.as_ref().filter(|d| d.liked_fresh_for(&hl)).map(|d| {
                            (
                                d.liked_ids.iter().cloned().collect::<HashSet<_>>(),
                                d.liked_names.iter().cloned().collect::<HashSet<_>>(),
                            )
                        })
                    })
                    .flatten();
                let fetch_artists = need_artists && disk_artists.is_none();
                let fetch_liked = need_liked && disk_liked.is_none();

                let artists_fut = async {
                    if fetch_artists {
                        Some(fetch_whole_library_list(&api, LibraryList::Artists).await)
                    } else {
                        None
                    }
                };
                let liked_fut = async {
                    if fetch_liked {
                        Some(api.library_song_artists().await)
                    } else {
                        None
                    }
                };
                let radar_fut = async {
                    if need_radar {
                        let now = PageStamp::unix_now();
                        rt.spawn_blocking(move || settings::Radar::load(now).releases_cards())
                            .await
                            .ok()
                    } else {
                        None
                    }
                };
                let (artists_res, liked_res, radar_cards) =
                    tokio::join!(artists_fut, liked_fut, radar_fut);
                Some((
                    hl,
                    (disk, disk_artists, disk_liked),
                    (artists_res, liked_res),
                    radar_cards,
                ))
            },
            move |app, result| {
                if app.explore_artists_ticket.get() != ticket {
                    return;
                }
                EXPLORE_ARTISTS_ACTIVE.with(|active| active.set(false));
                let Some((
                    hl,
                    (disk, disk_artists, disk_liked),
                    (artists_res, liked_res),
                    radar_cards,
                )) = result
                else {
                    return;
                };
                let loading = app.ui().get_page_loading();
                let (reshow, save_disk, rerun) = {
                    let mut state = app.state.borrow_mut();
                    if state.account != account {
                        return;
                    }
                    if let Some(cards) = radar_cards {
                        super::page::store_explore_radar(account, cards);
                    }
                    let mut fetched_liked = false;
                    if let Some((ids, names)) = disk_liked
                        && state
                            .liked_artists_rev
                            .is_none_or(|(acc, r)| acc != account || r <= songs_rev)
                    {
                        state.liked_artist_ids = ids;
                        state.liked_artist_names = names;
                        state.liked_artists_rev = Some((account, songs_rev));
                    } else if let Some(Ok((ids, raw_names))) = liked_res
                        && state
                            .liked_artists_rev
                            .is_none_or(|(acc, r)| acc != account || r <= songs_rev)
                    {
                        let names = raw_names
                            .into_iter()
                            .map(|name| super::page::fold_artist_name(&name))
                            .filter(|folded| !folded.is_empty())
                            .collect();
                        state.liked_artist_ids = ids;
                        state.liked_artist_names = names;
                        state.liked_artists_rev = Some((account, songs_rev));
                        fetched_liked = true;
                    }
                    let mut fetched_artists = false;
                    if let Some((ids, names)) = disk_artists
                        && state
                            .library_artists_rev
                            .is_none_or(|(acc, r)| acc != account || r <= artists_rev)
                    {
                        state.library_artists_ids = ids;
                        state.library_artists_names = names;
                        state.library_artists_rev = Some((account, artists_rev));
                    } else if let Some(Ok(page)) = artists_res
                        && state
                            .library_artists_rev
                            .is_none_or(|(acc, r)| acc != account || r <= artists_rev)
                    {
                        let mut ids = HashSet::new();
                        let mut names = HashSet::new();
                        for section in &page.sections {
                            for card in section.cards() {
                                if !card.id.is_empty() {
                                    ids.insert(card.id.clone());
                                }
                                let folded = super::page::fold_artist_name(&card.title);
                                if !folded.is_empty() {
                                    names.insert(folded);
                                }
                            }
                        }
                        state.library_artists_ids = ids;
                        state.library_artists_names = names;
                        state.library_artists_rev = Some((account, artists_rev));
                        fetched_artists = true;
                    }
                    let save_disk = (fetched_artists || fetched_liked).then(|| {
                        merge_explore_artists_disk(
                            disk,
                            hl,
                            PageStamp::unix_now(),
                            fetched_artists.then_some((
                                &state.library_artists_ids,
                                &state.library_artists_names,
                            )),
                            fetched_liked
                                .then_some((&state.liked_artist_ids, &state.liked_artist_names)),
                        )
                    });
                    let same_explore = state.route == Route::Explore
                        && state.page_generation >= generation
                        && !loading
                        && state.settings.new_releases == settings::NewReleases::YourArtists;
                    let reshow = same_explore
                        .then(|| {
                            state
                                .page_cache
                                .get(&Route::Explore)
                                .map(|(p, _)| Rc::clone(p))
                        })
                        .flatten();
                    let rerun = app.explore_artists_queued.replace(false)
                        || state.artists_revision != artists_rev
                        || state.songs_revision != songs_rev;
                    (reshow, save_disk, rerun)
                };
                if let Some(updated) = save_disk {
                    let save_ticket = settings::LIBRARY_ARTISTS_SAVES.ticket();
                    app.rt.spawn_blocking(move || {
                        updated.save(save_ticket);
                    });
                }
                if let Some(page) = reshow {
                    app.prepare_reshow();
                    app.show_page(page);
                }
                if rerun {
                    let current_gen = app.state.borrow().page_generation;
                    app.ensure_explore_artists(current_gen);
                }
            },
        );
    }

    /// Shows the disk copy at once; skips revalidation while still within its per-route TTL,
    /// and refreshes behind it when expired or stripped.
    fn load_kept_page(self: &Rc<Self>, route: Route, signed_in: bool, generation: u64) {
        let asked = route.clone();
        let (account, revision, edits, (hl, gl)) = {
            let state = self.state.borrow();
            let edits = state.page_edits.get(&route).copied();
            (
                state.account,
                state.library_revision,
                edits,
                state.settings.effective_locale(),
            )
        };
        let shown = move |app: &Rc<Self>, kept: Option<(Page, Option<u64>)>| {
            let stands = {
                let state = app.state.borrow();
                if state.page_generation != generation {
                    return;
                }
                // Anything changed meanwhile is newer than the disk's copy.
                state.account == account
                    && state.library_revision == revision
                    && state.page_edits.get(&route).copied() == edits
                    && !state.page_cache.contains_key(&route)
            };
            let Some((page, disk_fetched_at)) = kept.filter(|_| stands) else {
                return app.fetch_page(route, signed_in, generation, false);
            };
            let stripped = is_stripped_own_playlist(&route, &page, signed_in);
            let fetched_at = if stripped {
                0
            } else {
                disk_fetched_at.unwrap_or(0)
            };
            let page = Rc::new(page);
            let stamp = app.admit_page(route.clone(), Rc::clone(&page), fetched_at);
            let fresh = settings::page_is_fresh(&route, Some(fetched_at), PageStamp::unix_now());
            app.ui().set_page_loading(false);
            app.show_loaded(page);
            if !fresh {
                app.refresh_page(route, signed_in, generation, stamp.version);
            }
        };
        let load = self
            .rt
            .spawn_blocking(move || settings::load_page_with_age(&asked, &hl, gl.as_deref()));
        self.spawn(load, move |app, kept| shown(app, kept.ok().flatten()));
    }

    /// Short-lived cached History page when unedited and within its 60 s window.
    fn cached_history(&self) -> Option<Rc<Page>> {
        let pending_undo = self.undo_touches(&Route::History);
        let state = self.state.borrow();
        let cached = state.history_cache.as_ref()?;
        let edits = state.page_edits.get(&Route::History).copied().unwrap_or(0);
        history_cache_valid(
            cached,
            state.history_plays,
            edits,
            pending_undo,
            Instant::now(),
        )
        .then(|| Rc::clone(&cached.page))
    }

    /// Serves signed-out public Home from disk while within its TTL, else fetches live.
    fn load_public_home(self: &Rc<Self>, generation: u64) {
        let (account, (hl, gl)) = {
            let state = self.state.borrow();
            (state.account, state.settings.effective_locale())
        };
        let path = public_home_path(&settings::pages_dir(), i18n::code(), &hl, gl.as_deref());
        let load = self
            .rt
            .spawn_blocking(move || load_public_home_at(&path, PageStamp::unix_now()));
        self.spawn(load, move |app, kept| {
            let stands = {
                let state = app.state.borrow();
                if state.page_generation != generation {
                    return;
                }
                !state.signed_in
                    && state.account == account
                    && !state.page_cache.contains_key(&Route::Home)
            };
            let Some((page, fetched_at)) = kept.ok().flatten().filter(|_| stands) else {
                return app.fetch_page(Route::Home, false, generation, false);
            };
            let page = Rc::new(page);
            app.admit_page(Route::Home, Rc::clone(&page), fetched_at);
            app.ui().set_page_loading(false);
            app.show_loaded(page);
        });
    }

    /// Fetches `route`, coalescing concurrent callers for the same route and account.
    pub(super) fn fetch_page_shared(
        self: &Rc<Self>,
        route: Route,
        signed_in: bool,
        reload: bool,
        on_done: impl FnOnce(&Rc<Self>, api::Result<Rc<Page>>) + 'static,
    ) {
        let pending_undo = self.undo_touches(&route);
        if !reload && !pending_undo {
            let mut state = self.state.borrow_mut();
            let account = state.account;
            if let Some(in_flight) = state
                .page_loads
                .get_mut(&route)
                .filter(|load| load.account == account)
            {
                in_flight.waiters.push(Box::new(on_done));
                return;
            }
        }
        let api = self.api.clone();
        let asked = route.clone();
        let ticket = next_in_flight_ticket();
        let (account, plays, edits, sorts, include_podcasts) = {
            let state = self.state.borrow();
            (
                state.account,
                state.history_plays,
                state.page_edits.get(&route).copied(),
                state.settings.library_sorts.clone(),
                !state.settings.hides_podcasts,
            )
        };
        let route_key = route.clone();
        let abort = self.spawn(
            async move { fetch_route(&api, &asked, signed_in, &sorts, include_podcasts).await },
            move |app, result| {
                let waiters = {
                    let mut state = app.state.borrow_mut();
                    if state
                        .page_loads
                        .get(&route)
                        .is_some_and(|load| load.ticket == ticket)
                    {
                        state
                            .page_loads
                            .remove(&route)
                            .map(|load| load.waiters)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                };
                let outcome: api::Result<Rc<Page>> = match result {
                    Ok(page) => {
                        let rc = Rc::new(page);
                        let (same_account, unedited, replacement) = {
                            let state = app.state.borrow();
                            let same = state.account == account;
                            let unedited = state.page_edits.get(&route).copied() == edits;
                            let replacement = (same && !unedited)
                                .then(|| {
                                    state
                                        .page_cache
                                        .get(&route)
                                        .map(|(cached, _)| Rc::clone(cached))
                                })
                                .flatten();
                            (same, unedited, replacement)
                        };
                        if let Some(edited_copy) = replacement {
                            Ok(edited_copy)
                        } else {
                            if same_account && unedited {
                                if route == Route::History {
                                    let mut state = app.state.borrow_mut();
                                    if state.history_plays == plays {
                                        state.history_cache = Some(HistoryCache {
                                            page: Rc::clone(&rc),
                                            plays,
                                            edits: edits.unwrap_or(0),
                                            fetched_at: Instant::now(),
                                        });
                                    }
                                } else {
                                    app.cache_page(route.clone(), Rc::clone(&rc));
                                    if route == Route::Home && !signed_in && rc.more.is_none() {
                                        app.save_home(&rc);
                                    }
                                }
                            }
                            Ok(rc)
                        }
                    }
                    Err(e) => Err(e),
                };
                for waiter in waiters {
                    waiter(app, outcome.clone());
                }
            },
        );
        let mut waiters: Vec<crate::app::state::PageWaiter> = vec![Box::new(on_done)];
        let mut state = self.state.borrow_mut();
        if let Some(old) = state.page_loads.remove(&route_key) {
            old.abort.abort();
            if old.account == account {
                waiters.extend(old.waiters);
            }
        }
        state.page_loads.insert(
            route_key,
            InFlightPage {
                account,
                ticket,
                abort,
                waiters,
            },
        );
    }

    fn fetch_page(self: &Rc<Self>, route: Route, signed_in: bool, generation: u64, reload: bool) {
        self.fetch_page_shared(route, signed_in, reload, move |app, result| {
            app.page_loaded_rc(generation, result);
        });
    }

    /// The cached copy of `route`, whether it is fresh, and its stamp version.
    pub(in crate::app) fn cached_page(&self, route: &Route) -> Option<(Rc<Page>, bool, u64)> {
        let now = PageStamp::unix_now();
        let mut state = self.state.borrow_mut();
        let (page, stamp) = state.page_cache.get(route)?;
        let fresh = settings::page_is_fresh(route, Some(stamp.fetched_at), now);
        if !fresh && !shows_expired(page) {
            return None;
        }
        let found = (Rc::clone(page), fresh, stamp.version);
        state.touch_page_stamp(route);
        Some(found)
    }

    fn page_loaded_rc(self: &Rc<Self>, generation: u64, result: api::Result<Rc<Page>>) {
        if self.state.borrow().page_generation != generation {
            return;
        }
        self.ui().set_page_loading(false);
        match result {
            Ok(page) => self.show_loaded(page),
            Err(e) => {
                let empty = matches!(
                    &self.state.borrow().route,
                    Route::Search(query, _) if e == api::no_results(query)
                );
                if !empty {
                    log::warn!("page failed: {e}");
                    self.reload_when_online(generation);
                }
                self.show_error(i18n::text(&e).into());
            }
        }
    }

    fn page_loaded(
        self: &Rc<Self>,
        generation: u64,
        result: api::Result<Page>,
        cache_as: Option<Route>,
    ) {
        if self.state.borrow().page_generation != generation {
            return;
        }
        let result = result.map(|page| {
            let page = Rc::new(page);
            if let Some(route) = cache_as {
                self.cache_page(route, Rc::clone(&page));
            }
            page
        });
        self.page_loaded_rc(generation, result);
    }

    /// Tries a failed page again once Windows says the internet is back.
    fn reload_when_online(self: &Rc<Self>, generation: u64) {
        let Some(online) = Online::watch() else {
            return;
        };
        let wait = self.spawn(online.back(), move |app, ()| {
            // Still the failed page, not one the user reloaded or left for.
            if app.state.borrow().page_generation != generation {
                return;
            }
            app.page_online_wait.take();
            if !app.ui().get_page_error().is_empty() {
                app.reload();
            }
        });
        if let Some(old) = self.page_online_wait.replace(Some(wait)) {
            old.abort();
        }
    }

    /// Refreshes the expired page on screen (matching `cached_version`) and swaps it in where the
    /// user has scrolled should it differ, or takes it without redrawing when unchanged.
    fn refresh_page(
        self: &Rc<Self>,
        route: Route,
        signed_in: bool,
        generation: u64,
        cached_version: u64,
    ) {
        let (account, revision, edits, was_whole, wanted, sorts, include_podcasts) = {
            let state = self.state.borrow();
            if state
                .page_refreshes
                .get(&route)
                .is_some_and(|r| r.account == state.account)
            {
                return;
            }
            let was_whole = state
                .page_cache
                .get(&route)
                .is_some_and(|(p, _)| p.more.is_none());
            (
                state.account,
                state.library_revision,
                state.page_edits.get(&route).copied(),
                was_whole,
                super::page::wants_local_order(&route, &state.settings),
                state.settings.library_sorts.clone(),
                !state.settings.hides_podcasts,
            )
        };
        let home = route == Route::Home && signed_in;
        // A mood feed shuffles like Home's, so neither swaps in under the user.
        let stays = home || matches!(route, Route::HomeMood(_));
        if home {
            // Checked at most once per 24 h unless forced on sign-in.
            self.refresh_account(false);
        }
        let ticket = next_in_flight_ticket();
        let api = self.api.clone();
        let asked = route.clone();
        let route_key = route.clone();
        let abort = self.spawn(
            async move {
                let page = fetch_route(&api, &asked, signed_in, &sorts, include_podcasts).await?;
                if should_complete_refresh(&asked, &page, was_whole, wanted) {
                    match complete_all(&api, page).await {
                        (page, true) => Ok(page),
                        (_, false) => Err("part of it failed".to_owned()),
                    }
                } else {
                    Ok(page)
                }
            },
            move |app, result: api::Result<Page>| {
                let waiters = {
                    let mut state = app.state.borrow_mut();
                    if state
                        .page_refreshes
                        .get(&route)
                        .is_some_and(|r| r.ticket == ticket)
                    {
                        state
                            .page_refreshes
                            .remove(&route)
                            .map(|r| r.waiters)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                };
                let mut page = match result {
                    Ok(page) => page,
                    Err(e) => {
                        log::warn!("could not refresh the page: {e}");
                        for waiter in waiters {
                            waiter(app, Err(e.clone()));
                        }
                        return;
                    }
                };
                let (ours, swap, adopt) = {
                    let state = app.state.borrow();
                    // Gone, as after a like or signing out, it is to load afresh.
                    let Some((cached, stamp)) = state.page_cache.get(&route) else {
                        drop(state);
                        if !waiters.is_empty() && app.state.borrow().account == account {
                            let rc = Rc::new(page);
                            for waiter in waiters {
                                waiter(app, Ok(Rc::clone(&rc)));
                            }
                        }
                        return;
                    };
                    if state.page_edits.get(&route).copied() != edits {
                        return;
                    }
                    // Saved or subscribed to since it was asked, it may predate that.
                    if state.library_revision != revision {
                        super::page::keep_library_state(&mut page, Some(cached.as_ref()));
                    }
                    let ours = stamp.version == cached_version;
                    let current =
                        state.page_generation == generation || (ours && state.route == route);
                    if !ours && !current {
                        return;
                    }
                    // Home's shelves differ on every load and Home never moves
                    // what is shown, so its fresh feed waits for the next visit.
                    let (swap, adopt) = if current && !stays {
                        let same = cached.header == page.header && cached.sections == page.sections;
                        let adopt = !same
                            && page.header.as_ref().is_some_and(|h| h.editable)
                            && settings::kept_alike(
                                (&cached.header, &cached.sections),
                                (&page.header, &page.sections),
                            );
                        (!same && !adopt, adopt)
                    } else {
                        (false, false)
                    };
                    (ours, swap, adopt)
                };
                if ours && route == Route::Home && page.more.is_none() {
                    app.save_home(&page);
                }
                log::debug!(
                    "refreshed an expired page: {}",
                    if swap {
                        "swapped in"
                    } else if adopt {
                        "taken in place"
                    } else if ours {
                        "cached for the next visit"
                    } else {
                        "dropped"
                    }
                );
                let page = Rc::new(page);
                if ours {
                    app.cache_page(route, Rc::clone(&page));
                }
                if adopt {
                    app.state.borrow_mut().page = Rc::clone(&page);
                    app.offer_edits();
                } else if swap {
                    app.prepare_reshow();
                    app.show_loaded(Rc::clone(&page));
                }
                for waiter in waiters {
                    waiter(app, Ok(Rc::clone(&page)));
                }
            },
        );
        let mut state = self.state.borrow_mut();
        if let Some(old) = state.page_refreshes.insert(
            route_key,
            InFlightPage {
                account,
                ticket,
                abort,
                waiters: Vec::new(),
            },
        ) {
            old.abort.abort();
        }
    }

    /// Before the page on screen shows again where it is scrolled. Rows move,
    /// so art still on its way to their old places is dropped.
    pub(in crate::app) fn prepare_reshow(&self) {
        let scroll = self.ui().get_page_scroll();
        let mut state = self.state.borrow_mut();
        state.restore_scroll = Some(scroll);
        state.page_generation += 1;
    }

    /// Should the feed fail before any of it shows, the last whole one stands
    /// in, or the charts: rather that than a fresh one missing shelves.
    fn load_personal_home(self: &Rc<Self>, generation: u64, reload: bool) {
        enum PersonalHome {
            FreshDisk(Page, u64),
            Fetched(Page),
            Fallback(Page),
        }
        fn saved((sections, chips): settings::SavedFeed) -> Page {
            Page {
                sections: api::arrange_home(sections),
                chips,
                ..Page::default()
            }
        }

        // Checked at most once per 24 h unless forced on sign-in.
        self.refresh_account(false);
        let api = self.api.clone();
        let ahead = self.home_ahead.take();
        let ahead = if reload {
            if let Some(ahead) = ahead {
                ahead.abort();
            }
            None
        } else {
            ahead
        };
        let (account, (hl, gl)) = {
            let state = self.state.borrow();
            (state.account, state.settings.effective_locale())
        };
        let ttl = settings::page_ttl(&Route::Home);
        self.spawn(
            async move {
                let outcome = match ahead {
                    Some(ahead) => ahead
                        .await
                        .unwrap_or_else(|e| HomeAheadOutcome::Fetched(Err(e.to_string()))),
                    None => {
                        // A fresh saved feed spares a request; a reload always asks YouTube.
                        let disk = if !reload {
                            let disk_hl = hl.clone();
                            let disk_gl = gl.clone();
                            tokio::task::spawn_blocking(move || {
                                settings::fresh_saved_home(&disk_hl, disk_gl.as_deref(), ttl)
                            })
                            .await
                            .ok()
                            .flatten()
                        } else {
                            None
                        };
                        match disk {
                            Some((feed, fetched_at)) => {
                                HomeAheadOutcome::FreshDisk(feed, fetched_at)
                            }
                            None => HomeAheadOutcome::Fetched(
                                api.page(&Route::Home, true).await.map(Box::new),
                            ),
                        }
                    }
                };
                match outcome {
                    HomeAheadOutcome::FreshDisk(feed, fetched_at) => {
                        Some(PersonalHome::FreshDisk(saved(feed), fetched_at))
                    }
                    HomeAheadOutcome::Fetched(Ok(page)) => Some(PersonalHome::Fetched(*page)),
                    HomeAheadOutcome::Fetched(Err(e)) => {
                        log::warn!("could not load the personal home feed: {e}");
                        tokio::task::spawn_blocking(move || {
                            settings::load_home_for(&hl, gl.as_deref()).map(saved)
                        })
                        .await
                        .ok()
                        .flatten()
                        .map(PersonalHome::Fallback)
                    }
                }
            },
            move |app, outcome| match outcome {
                Some(PersonalHome::FreshDisk(page, fetched_at)) => {
                    app.show_disk_home(generation, account, page, fetched_at);
                }
                Some(PersonalHome::Fetched(page)) => {
                    let same_account = app.state.borrow().account == account;
                    // A feed still arriving is saved once whole.
                    if same_account
                        && page.more.is_none()
                        && app.state.borrow().page_generation == generation
                    {
                        app.save_home(&page);
                    }
                    app.page_loaded(generation, Ok(page), same_account.then_some(Route::Home));
                }
                Some(PersonalHome::Fallback(page)) => {
                    app.show_disk_home(generation, account, page, 0);
                }
                None => {
                    if app.state.borrow().page_generation == generation {
                        app.show_public_home(generation);
                    }
                }
            },
        );
    }

    /// Cached too, so a reshow starts from the raw shelves; `fetched_at` 0 refreshes next visit.
    fn show_disk_home(self: &Rc<Self>, generation: u64, account: u64, page: Page, fetched_at: u64) {
        if self.state.borrow().page_generation != generation {
            return;
        }
        let page = Rc::new(page);
        if self.state.borrow().account == account {
            self.admit_page(Route::Home, Rc::clone(&page), fetched_at);
        }
        self.ui().set_page_loading(false);
        self.show_loaded(page);
    }

    /// Not cached, so Home asks for the personal feed again next time.
    fn show_public_home(self: &Rc<Self>, generation: u64) {
        let api = self.api.clone();
        self.spawn(
            async move { api.page(&Route::Home, false).await },
            move |app, result| app.page_loaded(generation, result, None),
        );
    }

    pub(in crate::app) fn save_home(self: &Rc<Self>, page: &Page) {
        let (signed_in, (hl, gl)) = {
            let state = self.state.borrow();
            (state.signed_in, state.settings.effective_locale())
        };
        if !signed_in {
            if page.more.is_some() || page.sections.is_empty() {
                return;
            }
            let path = public_home_path(&settings::pages_dir(), i18n::code(), &hl, gl.as_deref());
            let sections = page.sections.clone();
            let fetched_at = PageStamp::unix_now();
            self.rt.spawn_blocking(move || {
                save_public_home_at(&path, sections, fetched_at);
            });
            return;
        }
        let feed = (page.sections.clone(), page.chips.clone());
        let save = self.rt.spawn_blocking(move || {
            settings::save_home_for(feed, &hl, gl.as_deref());
        });
        self.spawn(save, |_, _| {});
    }

    pub(in crate::app) fn cache_page(&self, route: Route, page: Rc<Page>) {
        self.admit_page(route.clone(), page, PageStamp::unix_now());
        self.keep_on_disk(&route);
    }

    /// Into the memory cache alone, stamped with `fetched_at` (`0` = expired / forced refresh).
    pub(super) fn admit_page(&self, route: Route, page: Rc<Page>, fetched_at: u64) -> PageStamp {
        let now = PageStamp::unix_now();
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let current = state.route.clone();
        prune_page_cache(&mut state.page_cache, &route, &current, now);
        let stamp = state.next_page_stamp(fetched_at);
        state.page_cache.insert(route, (page, stamp));
        stamp
    }

    /// Saves the cached copy to disk off the UI thread, else removes the
    /// disk's, so it never shows what an edit since changed.
    pub(in crate::app) fn keep_on_disk(&self, route: &Route) {
        if !settings::keeps_page(route) {
            return;
        }
        let (page, fetched_at, (hl, gl)) = {
            let state = self.state.borrow();
            let (page, fetched_at) = disk_entry_for(&state.page_cache, route);
            (page, fetched_at, state.settings.effective_locale())
        };
        let ticket = settings::page_ticket(route);
        let route = route.clone();
        self.rt.spawn_blocking(move || {
            settings::save_page(&route, page, ticket, fetched_at, &hl, gl.as_deref());
        });
    }

    /// Out of the cache and off the disk, so it next loads afresh.
    pub(in crate::app) fn forget_page(&self, route: &Route) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        state.page_cache.remove(route);
        if *route == Route::History {
            state.history_cache = None;
        }
        // So a copy on its way from the disk, or a step from YouTube, is dropped.
        *state.page_edits.entry(route.clone()).or_default() += 1;
        if is_library_list(route) {
            forget_library_searches(&mut state.page_cache, &mut state.page_edits);
        }
        drop(guard);
        self.keep_on_disk(route);
    }

    /// A page built on this PC, or the message in its place.
    pub(in crate::app) fn show_or_empty(self: &Rc<Self>, page: Option<Page>, empty: &str) {
        self.show_or_empty_rc(page.map(Rc::new), empty);
    }

    fn show_or_empty_rc(self: &Rc<Self>, page: Option<Rc<Page>>, empty: &str) {
        let ui = self.ui();
        ui.set_page_loading(false);
        match page {
            Some(page) => {
                // Shown again with songs, the page may have been empty.
                ui.set_page_error(SharedString::new());
                self.show_page(page)
            }
            None => {
                self.show_error(empty.into());
                // Nothing failed, so nothing to try again.
                ui.set_page_empty(true);
            }
        }
    }

    /// A page from YouTube, or for an empty uploaded album or artist, the
    /// message in its place.
    fn show_loaded(self: &Rc<Self>, page: Rc<Page>) {
        let (none, home, explore_gen) = {
            let state = self.state.borrow();
            let none = page.sections.is_empty()
                && state.route.is_upload()
                && !matches!(state.route, Route::Uploads(_));
            let home = state.route == Route::Home;
            let explore_gen = (state.route == Route::Explore).then_some(state.page_generation);
            (none, home, explore_gen)
        };
        if let Some(generation) = explore_gen {
            self.ensure_explore_artists(generation);
        }
        if home {
            self.prefetch_home_art(&page);
            let changed = {
                let mut state = self.state.borrow_mut();
                let changed = !page.chips.is_empty() && state.home_chips != page.chips;
                if changed {
                    state.home_chips.clone_from(&page.chips);
                }
                changed
            };
            if changed {
                self.show_home_chips();
            }
        }
        self.show_or_empty_rc(
            (!none).then_some(page),
            tr!("Music you upload to YouTube Music shows up here."),
        );
    }

    /// A message in place of the page, dropping the last page's scroll and tint.
    pub(in crate::app) fn show_error(&self, error: SharedString) {
        let tint = {
            let mut state = self.state.borrow_mut();
            // No page takes it, so it would scroll the next one.
            state.restore_scroll = None;
            super::page::route_tint(&state.route)
        };
        let ui = self.ui();
        ui.global::<PageFind>().set_available(false);
        self.close_find();
        super::page::clear_page_header(&ui);
        ui.set_accent(tint);
        ui.set_page_error(error);
        ui.set_page_empty(false);
    }

    /// Toggles showing Albums first on artist pages and redraws in place if on one.
    pub(in crate::app) fn set_albums_by_artist(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.albums_by_artist = on);
        let on_artist = matches!(self.state.borrow().route, Route::Artist(_));
        if on_artist {
            self.reshow_page();
        }
    }

    pub(in crate::app) fn reload(self: &Rc<Self>) {
        let route = self.state.borrow().route.clone();
        if route == Route::Home {
            let joining = {
                let mut state = self.state.borrow_mut();
                let account = state.account;
                if state
                    .page_refreshes
                    .get(&Route::Home)
                    .is_some_and(|r| r.account == account)
                {
                    state.page_generation += 1;
                    Some(state.page_generation)
                } else {
                    None
                }
            };
            if let Some(generation) = joining {
                self.ui().set_page_loading(true);
                self.ui().set_page_error(SharedString::new());
                if let Some(refresh) = self.state.borrow_mut().page_refreshes.get_mut(&Route::Home)
                {
                    refresh.waiters.push(Box::new(move |app, result| {
                        app.page_loaded_rc(generation, result);
                    }));
                    return;
                }
            }
        }
        self.forget_page(&route);
        self.navigate_inner(route, false, true);
    }

    /// For signing in or out; navigating to the page already shown would do nothing.
    pub(in crate::app) fn show_fresh(self: &Rc<Self>, route: Route) {
        if self.state.borrow().route == route {
            self.reload();
        } else {
            self.navigate(route, true);
        }
    }

    pub(in crate::app) fn go_back(self: &Rc<Self>) {
        self.step_history(false);
    }

    pub(in crate::app) fn go_forward(self: &Rc<Self>) {
        self.step_history(true);
    }

    fn step_history(self: &Rc<Self>, forward: bool) {
        let scroll = self.ui().get_page_scroll();
        let entry = {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            let (from, to) = if forward {
                (&mut state.forward, &mut state.back)
            } else {
                (&mut state.back, &mut state.forward)
            };
            let Some(entry) = from.pop() else {
                return;
            };
            to.push(HistoryEntry {
                route: state.route.clone(),
                scroll,
            });
            state.restore_scroll = Some(entry.scroll);
            entry
        };
        self.navigate(entry.route, false);
    }

    pub(in crate::app) fn update_nav(&self, ui: &AppWindow) {
        let state = self.state.borrow();
        let nav = match state.route {
            Route::LibraryPlaylists
            | Route::LibraryAlbums
            | Route::LibraryArtists
            | Route::LibrarySongs
            | Route::LibraryPodcasts
            | Route::Folder(_)
            | Route::LocalPlaylist(_) => "library",
            _ => state.route.nav_name(),
        };
        ui.set_nav_current(nav.into());
        ui.set_can_back(!state.back.is_empty());
        ui.set_can_forward(!state.forward.is_empty());
    }

    pub(in crate::app) fn search(self: &Rc<Self>, query: &str) {
        self.drop_suggestions();
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        // A pasted link plays or opens, and isn't kept as a search.
        if let Some(link) = Link::parse(query) {
            return self.open_link(link);
        }
        let recorded = self.state.borrow_mut().searches.record(query);
        // Each new search starts on All.
        self.navigate(Route::Search(query.to_owned(), None), true);
        if recorded {
            self.recent_searches_changed();
        }
    }

    /// Home's mood chips as pills after All, the one shown picked; none signed
    /// out or before Home first lists them.
    pub(in crate::app) fn show_home_chips(&self) {
        let ui = self.ui();
        let global = ui.global::<ApiGlobal>();
        let state = self.state.borrow();
        let chips = &state.home_chips;
        if !state.signed_in || !state.settings.shows_home_chips || chips.is_empty() {
            global.set_page_filter(-1);
            return;
        }
        let picked = picked_chip(&state.route, chips);
        let labels: Vec<SharedString> = std::iter::once(tr!("All"))
            .chain(chips.iter().map(|c| c.title.as_str()))
            .map(Into::into)
            .collect();
        global.set_page_filters(ModelRc::new(VecModel::from(labels)));
        global.set_page_filter(picked);
    }

    /// Swaps the page for its search filter, Replay period or Home mood at `index`,
    /// so Back leaves the page rather than stepping through its filters.
    pub(in crate::app) fn pick_filter(self: &Rc<Self>, index: i32) {
        let route = {
            let state = self.state.borrow();
            match &state.route {
                Route::Search(query, shown) => {
                    let hides_podcasts = state.settings.hides_podcasts;
                    let Some(kind) =
                        api::SearchKind::from_filter(index, hides_podcasts, state.signed_in)
                    else {
                        return;
                    };
                    if *shown == kind {
                        return;
                    }
                    Route::Search(query.clone(), kind)
                }
                Route::Replay(shown) => {
                    let picked = usize::try_from(index).ok();
                    match picked.and_then(|i| state.replay_periods.get(i)) {
                        Some(&period) if period != *shown => Route::Replay(period),
                        _ => return,
                    }
                }
                shown @ (Route::Home | Route::HomeMood(_)) => {
                    match chip_route(shown, &state.home_chips, index) {
                        Some(route) => route,
                        None => return,
                    }
                }
                _ => return,
            }
        };
        // Back's scroll for a page still loading isn't this one's.
        self.state.borrow_mut().restore_scroll = None;
        self.navigate(route, false);
    }

    /// Drops a recent search here and, signed in, from the account's
    /// YouTube search history too.
    pub(in crate::app) fn forget_search(self: &Rc<Self>, query: &str) {
        let (removed, account) = {
            let mut state = self.state.borrow_mut();
            let removed = state.searches.remove(query);
            (removed, state.signed_in.then_some(state.account))
        };
        if !removed {
            return;
        }
        self.recent_searches_changed();
        let Some(account) = account else {
            return;
        };
        let api = self.edit_api.borrow().pinned();
        let query = query.to_owned();
        self.spawn(
            async move { api.forget_search(&query).await },
            move |app, result| {
                // Signed in or out meanwhile, it was another account's.
                if let Err(e) = result
                    && app.state.borrow().account == account
                {
                    app.toast(tr!(
                        "Couldn't remove it from your YouTube search history: {}",
                        e
                    ));
                }
            },
        );
    }

    /// Saves the recent searches at once rather than through
    /// `persist_soon`, which would rewrite the whole queue too.
    fn recent_searches_changed(&self) {
        self.state.borrow_mut().searches.save();
        self.show_recent_searches();
    }

    pub(in crate::app) fn show_recent_searches(&self) {
        let recent: VecModel<SharedString> =
            self.state.borrow().searches.queries().map(s).collect();
        self.ui()
            .set_recent_searches(ModelRc::from(Rc::new(recent)));
    }

    fn drop_suggestions(&self) {
        self.suggest_timer.stop();
        self.state.borrow_mut().suggest_generation += 1;
        self.ui().set_suggestions(ModelRc::default());
    }

    pub(in crate::app) fn suggest(self: &Rc<Self>, query: String) {
        // A link never goes to YouTube's suggestions.
        if query.trim().chars().count() < 2 || Link::parse(&query).is_some() {
            self.drop_suggestions();
            return;
        }
        let generation = {
            let mut state = self.state.borrow_mut();
            state.suggest_generation += 1;
            state.suggest_generation
        };
        if let Some(terms) = self.api.peek_suggestions(&query) {
            self.suggest_timer.stop();
            let terms: Vec<SharedString> = terms.iter().take(8).map(s).collect();
            self.ui()
                .set_suggestions(ModelRc::from(Rc::new(VecModel::from(terms))));
            return;
        }
        // Restarting the timer drops the previous keystroke's request.
        self.after(&self.suggest_timer, SUGGEST_DELAY, move |app| {
            let api = app.api.clone();
            let query = query.clone();
            app.spawn(
                async move { api.suggestions(&query).await },
                move |app, terms| {
                    if app.state.borrow().suggest_generation != generation {
                        return;
                    }
                    let terms: Vec<SharedString> = terms.iter().take(8).map(s).collect();
                    app.ui()
                        .set_suggestions(ModelRc::from(Rc::new(VecModel::from(terms))));
                },
            );
        });
    }
}

/// The Home pill picked: a shown chip's, else All, so a chip Home no longer
/// lists still leaves the pills there to go back with.
fn picked_chip(shown: &Route, chips: &[HomeChip]) -> i32 {
    let Route::HomeMood(params) = shown else {
        return 0;
    };
    chips
        .iter()
        .position(|c| c.params == *params)
        .map_or(0, |i| i as i32 + 1)
}

/// A list of the account's own saves or uploads, which a Library or Uploads search reads.
fn is_library_list(route: &Route) -> bool {
    matches!(
        route,
        Route::Library
            | Route::LibraryPlaylists
            | Route::LibraryAlbums
            | Route::LibraryArtists
            | Route::LibrarySongs
            | Route::LibraryPodcasts
    ) || route.is_upload()
}

/// Library-scoped searches hold the old membership, so they go (they're never on disk),
/// bumping their edits so a copy in flight is dropped too.
fn forget_library_searches<V>(cache: &mut HashMap<Route, V>, edits: &mut HashMap<Route, u64>) {
    cache.retain(|route, _| {
        let scoped = matches!(route, Route::Search(_, Some(k)) if k.scoped());
        if scoped {
            *edits.entry(route.clone()).or_default() += 1;
        }
        !scoped
    });
}

/// Where Home's pill `index` leads from `shown`: All first, then each chip,
/// and a chip picked again goes back to Home. `None` stays put.
fn chip_route(shown: &Route, chips: &[HomeChip], index: i32) -> Option<Route> {
    let chip = match usize::try_from(index).ok()? {
        0 => None,
        i => Some(&chips.get(i - 1)?.params),
    }
    .filter(|&params| !matches!(shown, Route::HomeMood(p) if p == params));
    match chip {
        Some(params) => Some(Route::HomeMood(params.clone())),
        None => (*shown != Route::Home).then_some(Route::Home),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_lists_drop_library_searches() {
        for route in [
            Route::Library,
            Route::LibraryAlbums,
            Route::LibraryArtists,
            Route::LibrarySongs,
            Route::Uploads(UploadList::Songs),
            Route::Album("FEmusic_library_privately_owned_release_detailx".into()),
        ] {
            assert!(is_library_list(&route), "{route:?}");
        }
        for route in [
            Route::Search("q".into(), Some(api::SearchKind::Library)),
            Route::Playlist("PLx".into()),
            Route::Album("MPREbx".into()),
        ] {
            assert!(!is_library_list(&route), "{route:?}");
        }

        let library = Route::Search("q".into(), Some(api::SearchKind::Library));
        let uploads = Route::Search("q".into(), Some(api::SearchKind::Uploads));
        let songs = Route::Search("q".into(), Some(api::SearchKind::Songs));
        let mut cache: HashMap<Route, ()> = [&library, &uploads, &songs, &Route::Library]
            .into_iter()
            .map(|r| (r.clone(), ()))
            .collect();
        let mut edits = HashMap::from([(library.clone(), 1)]);
        forget_library_searches(&mut cache, &mut edits);
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&songs) && cache.contains_key(&Route::Library));
        assert_eq!(edits.get(&library), Some(&2));
        assert_eq!(edits.get(&uploads), Some(&1));
        assert_eq!(edits.get(&songs), None);
    }

    #[test]
    fn home_pills_pick_and_lead_to_the_right_feed() {
        let chips = ["a", "b"].map(|p| HomeChip {
            title: p.to_uppercase(),
            params: p.to_owned(),
        });
        let mood = |p: &str| Route::HomeMood(p.to_owned());
        assert_eq!(picked_chip(&Route::Home, &chips), 0);
        assert_eq!(picked_chip(&mood("b"), &chips), 2);
        assert_eq!(picked_chip(&mood("gone"), &chips), 0, "All, not hidden");

        assert_eq!(chip_route(&Route::Home, &chips, 1), Some(mood("a")));
        assert_eq!(chip_route(&mood("a"), &chips, 2), Some(mood("b")));
        assert_eq!(chip_route(&mood("a"), &chips, 1), Some(Route::Home));
        assert_eq!(chip_route(&mood("gone"), &chips, 0), Some(Route::Home));
        assert_eq!(chip_route(&Route::Home, &chips, 0), None);
        assert_eq!(chip_route(&Route::Home, &chips, 3), None);
        assert_eq!(chip_route(&Route::Home, &chips, -1), None);
    }

    #[test]
    fn access_lru_evicts_least_recently_touched_and_spares_current_route() {
        let now = 1_750_000_000;
        let mut cache = HashMap::new();
        for i in 0..PAGE_CACHE_SIZE {
            let route = Route::Album(format!("MPREb_{i}"));
            cache.insert(
                route,
                (
                    Rc::new(Page::default()),
                    PageStamp {
                        fetched_at: now,
                        touched: i as u64 + 1,
                        version: i as u64 + 1,
                        first_version: i as u64 + 1,
                    },
                ),
            );
        }
        // Touch the earliest-fetched album so album 1 becomes least recently accessed.
        cache
            .get_mut(&Route::Album("MPREb_0".into()))
            .unwrap()
            .1
            .touched = 1_000;
        let current = Route::Album("MPREb_1".into());
        let incoming = Route::Album("MPREb_new".into());
        prune_page_cache(&mut cache, &incoming, &current, now);
        assert_eq!(cache.len(), PAGE_CACHE_SIZE - 1);
        assert!(cache.contains_key(&Route::Album("MPREb_0".into())));
        assert!(
            cache.contains_key(&current),
            "never evicts the route on screen"
        );
        assert!(
            !cache.contains_key(&Route::Album("MPREb_2".into())),
            "evicts lowest access sequence among non-current pages"
        );

        // Expired partial and disk-backed pages drop; non-disk expired pages and current stay.
        let partial_route = Route::Playlist("PLpartial".into());
        let disk_route = Route::Playlist("PLwhole".into());
        let ram_only_route = Route::Library;
        let partial = Page {
            more: Some(api::More::Search(String::new())),
            ..Page::default()
        };
        cache.insert(
            partial_route.clone(),
            (
                Rc::new(partial),
                PageStamp {
                    fetched_at: 0,
                    touched: 2_000,
                    version: 2_000,
                    first_version: 2_000,
                },
            ),
        );
        cache.insert(
            disk_route.clone(),
            (
                Rc::new(Page::default()),
                PageStamp {
                    fetched_at: 0,
                    touched: 2_001,
                    version: 2_001,
                    first_version: 2_001,
                },
            ),
        );
        cache.insert(
            Route::Home,
            (
                Rc::new(Page::default()),
                PageStamp {
                    fetched_at: 0,
                    touched: 2_002,
                    version: 2_002,
                    first_version: 2_002,
                },
            ),
        );
        cache.insert(
            ram_only_route.clone(),
            (
                Rc::new(Page::default()),
                PageStamp {
                    fetched_at: 0,
                    touched: 2_003,
                    version: 2_003,
                    first_version: 2_003,
                },
            ),
        );
        cache.get_mut(&current).unwrap().1.fetched_at = 0;
        prune_page_cache(&mut cache, &Route::Explore, &current, now);
        assert!(!cache.contains_key(&partial_route));
        assert!(!cache.contains_key(&disk_route));
        assert!(!cache.contains_key(&Route::Home));
        assert!(cache.contains_key(&ram_only_route));
        assert!(cache.contains_key(&current));
    }

    #[test]
    fn detects_stripped_own_playlist_copies_on_disk() {
        let own_disk = Page {
            header: Some(Header {
                title: "My Mix".into(),
                editable: false,
                saved: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let other_disk = Page {
            header: Some(Header {
                title: "Theirs".into(),
                editable: false,
                saved: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let persisted_own = Page {
            header: Some(Header {
                title: "My Mix".into(),
                editable: true,
                saved: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let pl = Route::Playlist("PL123".into());
        assert!(is_stripped_own_playlist(&pl, &own_disk, true));
        assert!(
            !is_stripped_own_playlist(&pl, &persisted_own, true),
            "persisted editable own playlists honour TTL"
        );
        assert!(!is_stripped_own_playlist(&pl, &own_disk, false));
        assert!(!is_stripped_own_playlist(&pl, &other_disk, true));
        assert!(!is_stripped_own_playlist(
            &Route::Album("MPREb_1".into()),
            &own_disk,
            true
        ));
    }

    #[test]
    fn section_more_dispatches_every_destination_and_retry_downloads() {
        assert_eq!(
            parse_section_more("playlist:PL123"),
            Some(SectionMore::Navigate(Route::Playlist("PL123".into())))
        );
        assert_eq!(parse_section_more("playlist:"), None);
        assert_eq!(
            parse_section_more("library-playlists"),
            Some(SectionMore::Navigate(Route::LibraryPlaylists))
        );
        assert_eq!(
            parse_section_more("library-albums"),
            Some(SectionMore::Navigate(Route::LibraryAlbums))
        );
        assert_eq!(
            parse_section_more("library-artists"),
            Some(SectionMore::Navigate(Route::LibraryArtists))
        );
        assert_eq!(
            parse_section_more("library-songs"),
            Some(SectionMore::Navigate(Route::LibrarySongs))
        );
        assert_eq!(
            parse_section_more("library-podcasts"),
            Some(SectionMore::Navigate(Route::LibraryPodcasts))
        );
        assert_eq!(
            parse_section_more("import-file"),
            Some(SectionMore::ImportFile)
        );
        assert_eq!(
            parse_section_more("import-spotify"),
            Some(SectionMore::ImportSpotify)
        );
        assert_eq!(
            parse_section_more("release-radar"),
            Some(SectionMore::Navigate(Route::ReleaseRadar))
        );
        assert_eq!(
            parse_section_more("replay"),
            Some(SectionMore::Navigate(Route::Replay(ReplayPeriod::Month(
                library::replay::this_month()
            ))))
        );
        assert_eq!(
            parse_section_more("uploads"),
            Some(SectionMore::Navigate(Route::Uploads(UploadList::Songs)))
        );
        assert_eq!(
            parse_section_more("uploaded-albums"),
            Some(SectionMore::Navigate(Route::Uploads(UploadList::Albums)))
        );
        assert_eq!(
            parse_section_more("uploaded-artists"),
            Some(SectionMore::Navigate(Route::Uploads(UploadList::Artists)))
        );
        assert_eq!(
            parse_section_more("retry-downloads"),
            Some(SectionMore::RetryDownloads)
        );
        assert_eq!(parse_section_more(""), None);
        assert_eq!(parse_section_more("unknown"), None);
    }

    #[test]
    fn disk_entry_for_preserves_fetched_at_and_skips_partial_or_missing() {
        let mut cache = HashMap::new();
        let whole_route = Route::Playlist("PLwhole".into());
        let partial_route = Route::Playlist("PLpart".into());
        cache.insert(
            whole_route.clone(),
            (
                Rc::new(Page::default()),
                PageStamp {
                    fetched_at: 1_700_000_123,
                    touched: 1,
                    version: 1,
                    first_version: 1,
                },
            ),
        );
        cache.insert(
            partial_route.clone(),
            (
                Rc::new(Page {
                    more: Some(api::More::Search(String::new())),
                    ..Page::default()
                }),
                PageStamp {
                    fetched_at: 1_700_000_456,
                    touched: 2,
                    version: 2,
                    first_version: 2,
                },
            ),
        );
        let (saved, fetched_at) = disk_entry_for(&cache, &whole_route);
        assert!(saved.is_some());
        assert_eq!(fetched_at, 1_700_000_123);
        let (partial, partial_at) = disk_entry_for(&cache, &partial_route);
        assert!(partial.is_none());
        assert_eq!(partial_at, 0);
        let (missing, missing_at) = disk_entry_for(&cache, &Route::Album("MPREb_missing".into()));
        assert!(missing.is_none());
        assert_eq!(missing_at, 0);
    }

    #[test]
    fn merge_explore_artists_disk_tags_hl_and_drops_other_locale_half() {
        let ids = HashSet::from(["UC1".to_owned()]);
        let names = HashSet::from(["artist".to_owned()]);

        let same_locale = settings::LibraryArtistsDisk {
            artists_fetched_at: 100,
            liked_fetched_at: 500,
            language: Some("en".into()),
            library_ids: vec!["old".into()],
            library_names: vec!["old".into()],
            liked_ids: vec!["UC2".into()],
            liked_names: vec!["liked".into()],
        };
        let merged = merge_explore_artists_disk(
            Some(same_locale),
            "en".into(),
            900,
            Some((&ids, &names)),
            None,
        );
        assert_eq!(merged.language.as_deref(), Some("en"));
        assert_eq!(merged.artists_fetched_at, 900);
        assert_eq!(merged.library_ids, vec!["UC1"]);
        assert_eq!(merged.liked_fetched_at, 500);
        assert_eq!(merged.liked_ids, vec!["UC2"]);

        let other_locale = settings::LibraryArtistsDisk {
            artists_fetched_at: 100,
            liked_fetched_at: 500,
            language: Some("ja".into()),
            library_ids: vec!["old".into()],
            library_names: vec!["old".into()],
            liked_ids: vec!["UC2".into()],
            liked_names: vec!["liked".into()],
        };
        let replaced = merge_explore_artists_disk(
            Some(other_locale),
            "en".into(),
            900,
            Some((&ids, &names)),
            None,
        );
        assert_eq!(replaced.language.as_deref(), Some("en"));
        assert_eq!(replaced.artists_fetched_at, 900);
        assert_eq!(replaced.liked_fetched_at, 0);
        assert!(replaced.liked_ids.is_empty());

        let legacy = settings::LibraryArtistsDisk {
            liked_fetched_at: 500,
            liked_ids: vec!["UC2".into()],
            ..settings::LibraryArtistsDisk::default()
        };
        let upgraded =
            merge_explore_artists_disk(Some(legacy), "en".into(), 900, Some((&ids, &names)), None);
        assert_eq!(upgraded.language.as_deref(), Some("en"));
        assert_eq!(upgraded.liked_fetched_at, 0);
        assert!(upgraded.liked_ids.is_empty());
    }

    #[test]
    fn history_cache_validates_ttl_plays_edits_and_pending_undo() {
        let start = Instant::now();
        let entry = HistoryCache {
            page: Rc::new(Page::default()),
            plays: 5,
            edits: 2,
            fetched_at: start,
        };
        assert!(history_cache_valid(
            &entry,
            5,
            2,
            false,
            start + Duration::from_secs(59)
        ));
        assert!(!history_cache_valid(
            &entry,
            5,
            2,
            false,
            start + HISTORY_CACHE_TTL
        ));
        assert!(!history_cache_valid(
            &entry,
            6,
            2,
            false,
            start + Duration::from_secs(1)
        ));
        assert!(!history_cache_valid(
            &entry,
            5,
            3,
            false,
            start + Duration::from_secs(1)
        ));
        assert!(!history_cache_valid(
            &entry,
            5,
            2,
            true,
            start + Duration::from_secs(1)
        ));
    }

    #[test]
    fn public_home_cache_round_trips_locale_paths_and_honours_ttl() {
        let dir =
            std::env::temp_dir().join(format!("lily-public-home-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = public_home_path(&dir, "en", "es-419", Some("US"));
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("public-home-en-es-419-US.json")
        );
        let auto_path = public_home_path(&dir, "ja", "ja", None);
        assert_eq!(
            auto_path.file_name().and_then(|n| n.to_str()),
            Some("public-home-ja-ja-auto.json")
        );

        let now = 1_800_000_000;
        let sections = vec![Section::Cards {
            title: "Quick picks".into(),
            cards: vec![Card::bare(api::CardKind::Album, "MPREb1", "Album")],
            layout: CardLayout::Carousel,
        }];
        save_public_home_at(&path, sections.clone(), now);
        let (loaded, fetched_at) = load_public_home_at(&path, now + 60).unwrap();
        assert_eq!(fetched_at, now);
        assert_eq!(loaded.sections, sections);
        // Expired beyond Home TTL returns None.
        let expired = now + settings::page_ttl(&Route::Home).as_secs() + 1;
        assert!(load_public_home_at(&path, expired).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_completion_gates_deferred_search_shelves_and_scroll_pages() {
        let search_route = Route::Search("daft punk".into(), None);
        let deferred = Page {
            more: Some(More::SearchShelves("tok".into())),
            ..Page::default()
        };
        assert!(!should_complete_refresh(
            &search_route,
            &deferred,
            true,
            true
        ));

        let playlist_route = Route::Playlist("PL1".into());
        let partial_playlist = Page {
            more: Some(More::Tracks(api::MoreTracks::test_step("tok", &[]))),
            ..Page::default()
        };
        assert!(should_complete_refresh(
            &playlist_route,
            &partial_playlist,
            true,
            false
        ));
        assert!(!should_complete_refresh(
            &playlist_route,
            &partial_playlist,
            false,
            false
        ));
        assert!(should_complete_refresh(
            &playlist_route,
            &partial_playlist,
            false,
            true
        ));
        assert!(should_complete_refresh(
            &Route::Album("MPREb1".into()),
            &Page::default(),
            false,
            false
        ));
    }
}
