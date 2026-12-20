use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    time::{Duration, Instant},
};

use icu_normalizer::{
    DecomposingNormalizerBorrowed, properties::CanonicalCombiningClassMapBorrowed,
};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::app::{
    App, State,
    browse::items::{
        bare_card, card_item, folder_card_item, local_playlist_card_item, local_playlist_thumb,
        track_item_for, track_row_for, track_select_key,
    },
    library::{
        local_library::local_library_page,
        offline::{download_progress, page_download_incomplete},
        pins::{PINNED, pinned_cards},
    },
    opaque, s,
    state::PageStamp,
};
use crate::{
    Api as ApiGlobal, AppWindow, CardItem, PageHeaderState, PageJump, PageSelection, RowItem,
    RowKind, Rows, Theme,
    api::{
        self, CARD_SORTS, Card, CardKind, CardLayout, Header, LIST_SORTS, LibraryList, LibrarySort,
        More, Page, QueueMode, ReplayPeriod, Route, Section, Track, UploadList,
    },
    i18n::{self, tr},
    images,
    settings::{self, LibraryLayout, NewReleases},
};

/// Synthetic row sections outside `page.sections`.
pub(super) const FOLDERS: i32 = -2;
pub(super) const LOCAL_PLAYLISTS: i32 = -3;
const NAV_CHIPS: i32 = -4;

/// Preview caps on Library when using Compact or List layouts.
const PREVIEW_COMPACT: usize = 12;
const PREVIEW_LIST: usize = 8;
/// Cap on Explore's "New music videos" after "Your artists" filtering.
const EXPLORE_VIDEOS: usize = 20;
/// Minimum sorted items in a single-section list before enabling the letter HUD.
const LETTER_SCROLLER_MIN: usize = 60;
/// Threshold above which local sorts move off the UI thread onto Tokio's blocking pool.
const OFF_MAIN_SORT_THRESHOLD: usize = 150;
/// The sort menu's target for a playlist's, album's or local list's items.
const LIST_TARGET: &str = "list";
/// How long cached Release Radar cards stay fresh for Explore filtering.
const RADAR_FRESH_FOR: Duration = Duration::from_secs(5 * 60);

struct ExploreRadarCache {
    account: u64,
    loaded_at: Instant,
    cards: Vec<Card>,
}

thread_local! {
    /// Non-blocking cache of Release Radar's 60-day cards for Explore's "Your artists" filter.
    static EXPLORE_RADAR: RefCell<Option<ExploreRadarCache>> = const { RefCell::new(None) };
}

pub(super) fn explore_radar_fresh(account: u64) -> bool {
    EXPLORE_RADAR.with_borrow(|slot| {
        slot.as_ref()
            .is_some_and(|c| c.account == account && c.loaded_at.elapsed() < RADAR_FRESH_FOR)
    })
}

pub(super) fn store_explore_radar(account: u64, cards: Vec<Card>) {
    EXPLORE_RADAR.with_borrow_mut(|slot| {
        *slot = Some(ExploreRadarCache {
            account,
            loaded_at: Instant::now(),
            cards,
        });
    });
}

pub(super) fn clear_explore_radar() {
    EXPLORE_RADAR.with_borrow_mut(|slot| *slot = None);
}

fn explore_radar_cards(account: u64) -> Vec<Card> {
    EXPLORE_RADAR.with_borrow(|slot| {
        slot.as_ref()
            .filter(|c| c.account == account)
            .map(|c| c.cards.clone())
            .unwrap_or_default()
    })
}

/// Carries `live`'s saved and subscribed flags onto `page`, fetched from an
/// older copy and so maybe stale.
pub(in crate::app) fn keep_library_state(page: &mut Page, live: Option<&Page>) {
    if let (Some(header), Some(live)) = (page.header.as_mut(), live.and_then(|p| p.header.as_ref()))
    {
        header.saved = live.saved;
        header.subscribed = live.subscribed;
    }
}

/// A page of `tracks` built on this PC, or `None` without any.
pub(in crate::app) fn track_list_page(
    label: &str,
    title: &str,
    tracks: Vec<Track>,
) -> Option<Page> {
    (!tracks.is_empty()).then(|| Page {
        header: Some(Header {
            label: label.to_owned(),
            title: title.to_owned(),
            meta: api::songs(tracks.len() as u64),
            ..Default::default()
        }),
        sections: vec![Section::Tracks {
            title: String::new(),
            tracks,
            mode: QueueMode::Section,
            numbered: false,
        }],
        ..Default::default()
    })
}

// Sentinel row passed over Api.grid-lines by visible sidebar LibraryRow items.
const SIDEBAR_ROW: i32 = -1;

// Keeps a small buffer past the visible range, or nothing when scrolled off screen.
fn grid_keeps(first: usize, end: usize) -> std::ops::Range<usize> {
    if first >= end {
        return 0..0;
    }
    let margin = ((end - first) / 8).max(4);
    first.saturating_sub(margin)..end + margin
}

// Maps a row index across a splice of `old` rows into `new` rows starting at `start`.
fn remap_row_index(row: usize, start: usize, old: usize, new: usize) -> Option<usize> {
    if (start..start + old).contains(&row) {
        None
    } else if row >= start + old {
        Some((row + new).saturating_sub(old))
    } else {
        Some(row)
    }
}

enum LazySlot {
    Loading {
        ticket: u64,
        // Allocate a channel only for a sleeping retry. Dropping the slot cancels it.
        cancel_retry: Option<tokio::sync::oneshot::Sender<()>>,
    },
    Loaded,
}

struct LazyEntry {
    index: usize,
    ticket: u64,
    id: SharedString,
    url: String,
}

type LazyRow = HashMap<usize, LazySlot>;

fn loaded_indices(row: LazyRow) -> impl Iterator<Item = usize> {
    row.into_iter()
        .filter_map(|(i, slot)| matches!(slot, LazySlot::Loaded).then_some(i))
}

#[derive(Default)]
struct LazyArtState {
    // Appending Home shelves can close Find without replacing any displayed rows.
    generation: u64,
    next_ticket: u64,
    rows: HashMap<usize, LazyRow>,
    order: VecDeque<usize>,
}

impl LazyArtState {
    fn clear_all(&mut self) -> HashMap<usize, LazyRow> {
        self.generation += 1;
        self.order.clear();
        std::mem::take(&mut self.rows)
    }

    fn clear_requested_all(&mut self) {
        self.rows.retain(|_, slots| {
            slots.retain(|_, slot| matches!(slot, LazySlot::Loaded));
            !slots.is_empty()
        });
    }

    fn clear_row_tracking(&mut self, row: usize) {
        self.rows.remove(&row);
    }

    fn has_row(&self, row: usize) -> bool {
        self.rows.contains_key(&row)
    }

    fn drop_row(&mut self, row: usize) -> Vec<usize> {
        self.order.retain(|&r| r != row);
        self.rows
            .remove(&row)
            .into_iter()
            .flat_map(loaded_indices)
            .collect()
    }

    fn prune_row(&mut self, row: usize, keeps: &std::ops::Range<usize>, len: usize) -> Vec<usize> {
        let mut cleared = Vec::new();
        if let Some(slots) = self.rows.get_mut(&row) {
            slots.retain(|&i, slot| {
                let keep = i < len && keeps.contains(&i);
                if !keep && matches!(slot, LazySlot::Loaded) {
                    cleared.push(i);
                }
                keep
            });
            if slots.is_empty() {
                self.rows.remove(&row);
            }
        }
        cleared
    }

    fn touch_and_evict(
        &mut self,
        row: usize,
        cap: usize,
        keep: impl Fn(usize) -> bool,
    ) -> Vec<(usize, Vec<usize>)> {
        self.order.retain(|&r| r != row);
        self.order.push_back(row);
        let mut evicted = Vec::new();
        while self.order.len() > cap {
            let Some(pos) = self.order.iter().position(|&old| old != row && !keep(old)) else {
                break;
            };
            let old = self.order[pos];
            evicted.push((old, self.drop_row(old)));
        }
        evicted
    }

    fn requests(
        &mut self,
        row: usize,
        visible: std::ops::Range<usize>,
        mut lookup: impl FnMut(usize) -> Option<(SharedString, String)>,
    ) -> Vec<LazyEntry> {
        let slots = self.rows.entry(row).or_default();
        let mut wanted = Vec::new();
        for index in visible {
            let std::collections::hash_map::Entry::Vacant(slot) = slots.entry(index) else {
                continue;
            };
            let Some((id, url)) = lookup(index) else {
                continue;
            };
            self.next_ticket += 1;
            let ticket = self.next_ticket;
            slot.insert(LazySlot::Loading {
                ticket,
                cancel_retry: None,
            });
            wanted.push(LazyEntry {
                index,
                ticket,
                id,
                url,
            });
        }
        if slots.is_empty() {
            self.rows.remove(&row);
        }
        wanted
    }

    fn shelf_requests(
        &mut self,
        state: &State,
        row: usize,
        item: &RowItem,
        visible: std::ops::Range<usize>,
    ) -> Option<(u32, Vec<LazyEntry>)> {
        let section = usize::try_from(item.section)
            .ok()
            .and_then(|s| state.page.sections.get(s));
        let mut index = None;
        if item.kind == RowKind::Songs {
            let Section::Tracks { tracks, .. } = section? else {
                return None;
            };
            let wanted = self.requests(row, visible, |i| {
                let track = item
                    .tracks
                    .row_data(i)
                    .filter(|t| t.art.size().width == 0)?;
                let source = item_by_id(
                    tracks,
                    i,
                    &track.id,
                    |t| t.id.as_str(),
                    |_| true,
                    &mut index,
                )?;
                Some((track.id, source.thumb.clone()?))
            });
            return Some((images::ROW, wanted));
        }

        let card_at = |i| item.cards.row_data(i).filter(|c| c.art.size().width == 0);
        if item.section == LOCAL_PLAYLISTS {
            let playlists = state.local_library.playlists();
            let wanted = self.requests(row, visible, |i| {
                let card = card_at(i)?;
                let source = item_by_id(
                    playlists,
                    i,
                    &card.id,
                    |p| p.id.as_str(),
                    |_| true,
                    &mut index,
                )?;
                Some((card.id, local_playlist_thumb(source)?))
            });
            return Some((
                row_card_edge(item.kind, item.compact_grid, &CardLayout::Grid),
                wanted,
            ));
        }

        let pinned;
        let (cards, edge) = if item.section == PINNED {
            pinned = visible_pinned_cards(state);
            (pinned.as_slice(), images::CARD)
        } else {
            let Section::Cards { cards, layout, .. } = section? else {
                return None;
            };
            (
                cards.as_slice(),
                row_card_edge(item.kind, item.compact_grid, layout),
            )
        };
        let wanted = self.requests(row, visible, |i| {
            let card = card_at(i)?;
            let source = item_by_id(
                cards,
                i,
                &card.id,
                |c| c.id.as_str(),
                |c| {
                    c.kind.as_str() == card.kind.as_str()
                        || (item.section != PINNED && card.kind == "local-playlist")
                },
                &mut index,
            )?;
            Some((card.id, source.thumb.clone()?))
        });
        Some((edge, wanted))
    }

    fn current(&self, row: usize, index: usize, ticket: u64) -> bool {
        matches!(self.rows.get(&row).and_then(|slots| slots.get(&index)),
            Some(LazySlot::Loading { ticket: active, .. }) if *active == ticket)
    }

    fn arm_retry(
        &mut self,
        row: usize,
        index: usize,
        ticket: u64,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let LazySlot::Loading {
            ticket: active,
            cancel_retry,
        } = self.rows.get_mut(&row)?.get_mut(&index)?
        else {
            return None;
        };
        if *active != ticket {
            return None;
        }
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        *cancel_retry = Some(cancel);
        Some(cancelled)
    }

    fn clear_requested(&mut self, row: usize, index: usize) {
        if let Some(slots) = self.rows.get_mut(&row) {
            slots.remove(&index);
            if slots.is_empty() {
                self.rows.remove(&row);
            }
        }
    }

    fn mark_populated(&mut self, row: usize, index: usize) {
        self.rows
            .entry(row)
            .or_default()
            .insert(index, LazySlot::Loaded);
    }

    fn remap_rows(&mut self, start: usize, old: usize, new: usize) {
        let shift = |row: usize| remap_row_index(row, start, old, new);
        self.rows = self
            .rows
            .drain()
            .filter_map(|(row, mut slots)| {
                let moved = shift(row)?;
                // Pending callbacks still point to the old row number.
                if moved != row {
                    slots.retain(|_, slot| matches!(slot, LazySlot::Loaded));
                }
                (!slots.is_empty()).then_some((moved, slots))
            })
            .collect();
        self.order = self.order.drain(..).filter_map(shift).collect();
    }
}

thread_local! {
    // Tracks exact populated and requested lazy-row artwork indices on the UI thread.
    static LAZY_ART: RefCell<LazyArtState> = RefCell::default();
}

fn page_viewport(ui: &AppWindow) -> (f32, f32) {
    let scale = ui.window().scale_factor().max(1.0);
    let size = ui.window().size();
    let logical_w = (size.width as f32 / scale).max(320.0);
    let logical_h = size.height as f32 / scale;
    let view_h = (logical_h - 140.0).max(300.0);
    (logical_w, view_h)
}

// Scales the lazy-row eviction cap with viewport height; active on-screen rows are spared.
fn max_lazy_rows(view_h: f32) -> usize {
    ((view_h * 1.5 / 240.0).ceil() as usize).clamp(4, 12)
}

fn set_lazy_art(item: &RowItem, i: usize, id: &SharedString, image: Image) -> bool {
    if item.kind == RowKind::Songs {
        let Some(mut track) = item
            .tracks
            .row_data(i)
            .filter(|t| t.id == *id && t.art.size().width == 0)
        else {
            return false;
        };
        track.art = image;
        item.tracks.set_row_data(i, track);
    } else {
        let Some(mut card) = item
            .cards
            .row_data(i)
            .filter(|c| c.id == *id && c.art.size().width == 0)
        else {
            return false;
        };
        card.art = image;
        item.cards.set_row_data(i, card);
    }
    true
}

fn clear_row_indices(item: &RowItem, indices: impl IntoIterator<Item = usize>) {
    if item.kind == RowKind::Songs {
        for i in indices {
            if let Some(mut track) = item.tracks.row_data(i).filter(|t| t.art.size().width > 0) {
                track.art = Image::default();
                item.tracks.set_row_data(i, track);
            }
        }
    } else {
        for i in indices {
            if let Some(mut card) = item.cards.row_data(i).filter(|c| c.art.size().width > 0) {
                card.art = Image::default();
                item.cards.set_row_data(i, card);
            }
        }
    }
}

/// Where Library scrolls to as its Pinned rows change by `added` (0 as they
/// go); none once its first row is off screen, as Slint keeps it still then.
fn pins_scroll(first_shown: bool, scroll: f32, added: f32) -> Option<f32> {
    if !first_shown || scroll >= 0.0 {
        // At the very top, rows added show where they go.
        None
    } else if added > 0.0 {
        Some(scroll - added)
    } else {
        // What was below can't sit lower than the top.
        Some(0.0)
    }
}

/// About a page of search results: rows this near a paused list's end ask
/// for its next.
const MORE_AHEAD: usize = 20;

/// Long enough for a frame or two to lay out a page's first rows.
const RESEEK_AFTER: Duration = Duration::from_millis(60);

/// A model's items' artwork URLs, in its order, at an edge.
type ModelArt<T> = (ModelRc<T>, Vec<Option<String>>, u32);

/// Skip artwork work once the page changes or the window is hidden.
fn on_page(generation: u64) -> impl Fn(&Rc<App>) -> bool + Copy {
    move |app| app.state.borrow().page_generation == generation && !app.art_hidden.get()
}

fn card_edge(layout: &CardLayout) -> u32 {
    match layout {
        CardLayout::Top => images::TOP,
        _ => images::CARD,
    }
}

// Picks the right artwork edge for list rows, compact grids, and standard cards.
pub(super) fn row_card_edge(row_kind: RowKind, compact_grid: bool, layout: &CardLayout) -> u32 {
    match row_kind {
        RowKind::CardList => images::ROW,
        RowKind::Grid if compact_grid => images::COMPACT_CARD,
        _ => card_edge(layout),
    }
}

pub(super) fn card_row_layout(
    layout: &CardLayout,
    use_library_layout: bool,
    library_layout: LibraryLayout,
) -> (RowKind, bool) {
    if use_library_layout && *layout == CardLayout::Grid {
        match library_layout {
            LibraryLayout::Grid => (RowKind::Grid, false),
            LibraryLayout::Compact => (RowKind::Grid, true),
            LibraryLayout::List => (RowKind::CardList, false),
        }
    } else {
        (
            match layout {
                CardLayout::Carousel => RowKind::Carousel,
                CardLayout::Grid => RowKind::Grid,
                CardLayout::Chips => RowKind::Chips,
                CardLayout::Tiles => RowKind::Tiles,
                CardLayout::Top => RowKind::Top,
            },
            false,
        )
    }
}

/// Routes whose card grids follow Settings' Library layout.
pub(super) fn uses_library_card_layout(route: &Route) -> bool {
    matches!(
        route,
        Route::Library
            | Route::LibraryPlaylists
            | Route::LibraryAlbums
            | Route::LibraryArtists
            | Route::LibraryPodcasts
            | Route::Folder(_)
    )
}

pub(super) fn visible_pinned_cards(state: &State) -> Vec<Card> {
    let mut cards = pinned_cards(&state.settings.pinned, &state.page.sections);
    if state.settings.hides_podcasts {
        cards.retain(|c| !c.is_podcast());
    }
    cards
}

// All card grids, carousels, card lists, and song shelves load artwork lazily from the viewport.
pub(super) fn is_lazy(row_kind: RowKind) -> bool {
    matches!(
        row_kind,
        RowKind::Grid | RowKind::Carousel | RowKind::CardList | RowKind::Songs
    )
}

// Cards in lazy or text-only sections skip cached art lookups until near the screen.
fn section_card(card: &Card, edge: u32, bare: bool, local_playlist: bool) -> CardItem {
    let mut item = if bare {
        bare_card(card)
    } else {
        card_item(card, edge)
    };
    if local_playlist {
        item.kind = s("local-playlist");
    }
    item
}

pub(super) fn card_model(
    cards: &[Card],
    edge: u32,
    bare: bool,
    local_playlist: bool,
) -> ModelRc<CardItem> {
    let items: Vec<_> = cards
        .iter()
        .map(|c| section_card(c, edge, bare, local_playlist))
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn card_thumbs(cards: &[Card]) -> Vec<Option<String>> {
    cards.iter().map(|c| c.thumb.clone()).collect()
}

fn header_edge(header: Option<&Header>) -> u32 {
    match header {
        Some(h) if h.banner => images::BANNER,
        _ => images::HEADER,
    }
}

/// Lowercased and accent-stripped artist name for case/diacritic-insensitive matching.
pub(super) fn fold_artist_name(text: &str) -> String {
    api::lyrics::matching::folded_plain(text.trim())
}

/// Whether `known` holds the folded credit whole or any contiguous run of it.
fn matches_artist_credit(artists: &str, known: &HashSet<String>) -> bool {
    if known.is_empty() {
        return false;
    }
    let folded = fold_artist_name(artists);
    !folded.is_empty()
        && (known.contains(&folded) || any_credit_run(&folded, |run| known.contains(run)))
}

/// Tests every contiguous run of credits split at `", "`, `", & "` and `" & "`, bar the
/// whole, so names like `"Tyler, The Creator"` and `"Simon & Garfunkel"` still match.
pub(in crate::app) fn any_credit_run(credits: &str, mut test: impl FnMut(&str) -> bool) -> bool {
    let mut starts = vec![0usize];
    let mut ends = Vec::new();
    let mut i = 0;
    while i < credits.len() {
        if credits[i..].starts_with(", ") {
            ends.push(i);
            i += 2;
            if credits[i..].starts_with("& ") {
                i += 2;
            }
            starts.push(i);
        } else if credits[i..].starts_with(" & ") {
            ends.push(i);
            i += 3;
            starts.push(i);
        } else {
            i += credits[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    ends.push(credits.len());
    starts.iter().any(|&start| {
        ends.iter().any(|&end| {
            start < end && (start > 0 || end < credits.len()) && {
                let run = credits[start..end].trim();
                !run.is_empty() && test(run)
            }
        })
    })
}

/// Initial letter shown in the fast scrollbar HUD: uppercase Latin A-Z, non-Latin letter, or `#`.
fn letter_for(text: &str) -> char {
    let Some(first) = text.trim_start().chars().next() else {
        return '#';
    };
    if first.is_ascii_alphabetic() {
        return first.to_ascii_uppercase();
    }
    if !first.is_alphabetic() {
        return '#';
    }
    let marks = CanonicalCombiningClassMapBorrowed::new();
    let base = DecomposingNormalizerBorrowed::new_nfkd()
        .normalize_iter(std::iter::once(first))
        .find(|&c| marks.get_u8(c) == 0)
        .unwrap_or(first);
    if base.is_ascii_alphabetic() {
        base.to_ascii_uppercase()
    } else if base.is_alphabetic() {
        base.to_uppercase().next().unwrap_or(base)
    } else {
        '#'
    }
}

/// Sorts dated episodes ascending while keeping undated episodes in their original slots.
fn sort_episodes_oldest_first(tracks: &mut [Track]) {
    let mut dated: Vec<(usize, i64)> = tracks
        .iter()
        .enumerate()
        .filter_map(|(i, track)| {
            track
                .episode
                .as_deref()
                .and_then(|e| e.published)
                .map(|published| (i, published))
        })
        .collect();
    if dated.len() < 2 {
        return;
    }
    let slots: Vec<usize> = dated.iter().map(|&(i, _)| i).collect();
    dated.sort_by_key(|&(orig, published)| (published, orig));
    let moved: Vec<Track> = dated
        .into_iter()
        .map(|(orig, _)| std::mem::take(&mut tracks[orig]))
        .collect();
    for (slot, track) in slots.into_iter().zip(moved) {
        tracks[slot] = track;
    }
}

fn sort_label(sort: LibrarySort) -> &'static str {
    match sort {
        LibrarySort::Added => tr!("Recently added"),
        LibrarySort::Title => tr!("Title"),
        LibrarySort::Artist => tr!("Artist"),
        LibrarySort::Year => tr!("Year"),
        LibrarySort::Album => tr!("Album"),
        LibrarySort::Duration => tr!("Duration"),
    }
}

/// Pages whose order is kept by ID, using fixed prefixes so local ones never clash with YouTube's.
fn list_id(route: &Route) -> Option<Cow<'_, str>> {
    match route {
        Route::Playlist(id) | Route::Album(id) => Some(Cow::Borrowed(id.as_str())),
        Route::Uploads(UploadList::Songs) => Some(Cow::Borrowed("uploads")),
        Route::Uploads(UploadList::Artists) => Some(Cow::Borrowed("uploadedArtists")),
        Route::Downloads => Some(Cow::Borrowed("downloads")),
        Route::LocalFiles => Some(Cow::Borrowed("yourFiles")),
        Route::LocalPlaylist(id) => Some(Cow::Owned(format!("local:{id}"))),
        Route::Folder(id) => Some(Cow::Owned(format!("folder:{id}"))),
        _ => None,
    }
}

/// Allowed sort keys for a list-sorted route.
fn list_sorts_for(route: &Route) -> &'static [LibrarySort] {
    match route {
        Route::Folder(_) | Route::Uploads(UploadList::Artists) => &CARD_SORTS,
        _ => &LIST_SORTS,
    }
}

/// Whether the default sort reads "Default" rather than "Recently added".
fn uses_default_label(route: &Route) -> bool {
    !matches!(
        route,
        Route::Uploads(_) | Route::Downloads | Route::LocalFiles
    )
}

/// True when section 0 of a list-sorted route has items eligible for sorting.
fn sortable_list_section(route: &Route, section: &Section) -> bool {
    if *route == Route::Downloads {
        return matches!(
            section,
            Section::Tracks { title, tracks, .. } if title.is_empty() && tracks.len() > 1
        );
    }
    section.item_count() > 1
}

/// The open list's clamped order, or `None` when in its default unreversed order.
fn list_order(route: &Route, settings: &crate::settings::Settings) -> Option<(LibrarySort, bool)> {
    let id = list_id(route)?;
    crate::settings::clamp_list_sort(settings.list_sort(id.as_ref()), list_sorts_for(route))
}

/// Whether the open list shows in a local order or direction, which requires every batch.
pub(in crate::app) fn sorted_here(route: &Route, settings: &crate::settings::Settings) -> bool {
    if let Some(list) = library_sort_list(route) {
        let sort = settings.library_sort(list);
        return settings.library_reversed(list)
            || (sort != LibrarySort::Added && !list.sorted_by_youtube(sort));
    }
    list_order(route, settings).is_some()
}

/// Shared sort menu labels; appends "Reverse order" on whole Library subpages and lists.
fn sort_menu_labels(
    sorts: &[LibrarySort],
    current: LibrarySort,
    reversed: bool,
    uses_default: bool,
    can_reverse: bool,
) -> Vec<SharedString> {
    let label = |sort: LibrarySort| match sort {
        LibrarySort::Added if uses_default => tr!("Default"),
        sort => sort_label(sort),
    };
    let mut labels: Vec<SharedString> = sorts
        .iter()
        .map(|&sort| {
            if can_reverse && sort == current && reversed {
                s(tr!("{} (reversed)", label(sort)))
            } else {
                s(label(sort))
            }
        })
        .collect();
    if can_reverse {
        labels.push(s(tr!("Reverse order")));
    }
    labels
}

fn library_list_target(list: LibraryList) -> &'static str {
    match list {
        LibraryList::Playlists => "playlists",
        LibraryList::Albums => "albums",
        LibraryList::Artists => "artists",
        LibraryList::Songs => "songs",
        LibraryList::Podcasts => "podcasts",
    }
}

fn library_list_from_target(target: &str) -> Option<LibraryList> {
    match target {
        "playlists" => Some(LibraryList::Playlists),
        "albums" => Some(LibraryList::Albums),
        "artists" => Some(LibraryList::Artists),
        "songs" => Some(LibraryList::Songs),
        "podcasts" => Some(LibraryList::Podcasts),
        _ => None,
    }
}

fn library_more_route(list: LibraryList) -> &'static str {
    match list {
        LibraryList::Playlists => "library-playlists",
        LibraryList::Albums => "library-albums",
        LibraryList::Artists => "library-artists",
        LibraryList::Songs => "library-songs",
        LibraryList::Podcasts => "library-podcasts",
    }
}

/// The Library list whose order `route` follows, uploaded albums sharing Albums.
fn library_sort_list(route: &Route) -> Option<LibraryList> {
    match route {
        Route::LibraryPlaylists => Some(LibraryList::Playlists),
        Route::LibraryAlbums | Route::Uploads(UploadList::Albums) => Some(LibraryList::Albums),
        Route::LibraryArtists => Some(LibraryList::Artists),
        Route::LibrarySongs => Some(LibraryList::Songs),
        Route::LibraryPodcasts => Some(LibraryList::Podcasts),
        _ => None,
    }
}

fn section_library_list(route: &Route, section: &Section) -> Option<LibraryList> {
    if let Some(list) = library_sort_list(route) {
        return match (list, section) {
            (LibraryList::Podcasts, Section::Tracks { .. }) => None,
            _ => Some(list),
        };
    }
    if *route != Route::Library {
        return None;
    }
    match section {
        Section::Cards { title, cards, .. } => match cards.first().map(|c| c.kind) {
            Some(CardKind::Playlist) => Some(LibraryList::Playlists),
            Some(CardKind::Album) => Some(LibraryList::Albums),
            Some(CardKind::Artist) => Some(LibraryList::Artists),
            Some(CardKind::Podcast) => Some(LibraryList::Podcasts),
            _ if title == tr!("Playlists") => Some(LibraryList::Playlists),
            _ if title == tr!("Albums") => Some(LibraryList::Albums),
            _ if title == tr!("Artists") => Some(LibraryList::Artists),
            _ if title == tr!("Podcasts") => Some(LibraryList::Podcasts),
            _ => None,
        },
        Section::Tracks { .. } => None,
    }
}

/// True when `kind`'s list (or the whole page when `kind` is `None`) has no pending continuations.
fn more_complete(more: Option<&More>, kind: Option<CardKind>) -> bool {
    match (more, kind) {
        (None, _) => true,
        (Some(More::Library(rest)), Some(k)) => !rest.iter().any(|(rk, _)| *rk == k),
        _ => false,
    }
}

fn section_complete(page: &Page, kind: Option<CardKind>) -> bool {
    more_complete(page.more.as_ref(), kind)
}

/// Sorts cards in place, keeping Liked Music pinned at index 0 across every sort and direction.
fn sort_cards(cards: &mut [Card], sort: LibrarySort, reversed: bool) {
    if cards.len() <= 1 || (sort == LibrarySort::Added && !reversed) {
        return;
    }
    let lm_pos = cards.iter().position(|c| c.id == "LM");
    if let Some(pos) = lm_pos
        && pos > 0
    {
        cards[..=pos].rotate_right(1);
    }
    let lead = usize::from(lm_pos.is_some());
    let rest = &mut cards[lead..];
    if rest.len() <= 1 {
        return;
    }
    match sort {
        LibrarySort::Added | LibrarySort::Album | LibrarySort::Duration => {
            if reversed {
                rest.reverse();
            }
        }
        LibrarySort::Title => {
            rest.sort_by_cached_key(|c| Directed(api::sort_key(&c.title), reversed));
        }
        LibrarySort::Artist => {
            rest.sort_by_cached_key(|c| {
                let artist = api::album_artist(&c.subtitle);
                let names = (api::sort_key(artist), api::sort_key(&c.title));
                (artist.is_empty(), Directed(names, reversed))
            });
        }
        LibrarySort::Year => {
            rest.sort_by_cached_key(|c| {
                let year = c.year();
                let artist = api::album_artist(&c.subtitle);
                let names = (api::sort_key(artist), api::sort_key(&c.title));
                (
                    year.is_none(),
                    Directed(Reverse(year), reversed),
                    artist.is_empty(),
                    Directed(names, reversed),
                )
            });
        }
    }
}

/// Stable track sort; missing keys stay last and ties keep added order in either direction.
fn sort_tracks(tracks: &mut [Track], sort: LibrarySort, reversed: bool) {
    if tracks.len() <= 1 || (sort == LibrarySort::Added && !reversed) {
        return;
    }
    match sort {
        LibrarySort::Added | LibrarySort::Year => {
            if reversed {
                tracks.reverse();
            }
        }
        LibrarySort::Title => {
            tracks.sort_by_cached_key(|t| Directed(api::sort_key(&t.title), reversed));
        }
        LibrarySort::Artist => {
            tracks.sort_by_cached_key(|t| {
                let artist = t.artist_names();
                let names = (api::sort_key(&artist), api::sort_key(&t.title));
                (artist.is_empty(), Directed(names, reversed))
            });
        }
        LibrarySort::Album => {
            tracks.sort_by_cached_key(|t| {
                let album = t.album_name();
                (
                    album.is_empty(),
                    Directed(api::sort_key(album), reversed),
                    t.track_nr.is_none(),
                    Directed(t.track_nr, reversed),
                )
            });
        }
        LibrarySort::Duration => {
            tracks.sort_by_key(|t| (t.duration.is_none(), Directed(t.duration, reversed)));
        }
    }
}

/// A sort key, descending when its flag is set; missing-value flags stay outside it so
/// they sort last either way.
#[derive(PartialEq, Eq)]
struct Directed<K>(K, bool);

impl<K: Ord> Ord for Directed<K> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let order = self.0.cmp(&other.0);
        if self.1 { order.reverse() } else { order }
    }
}

impl<K: Ord> PartialOrd for Directed<K> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn section_display_order(
    route: &Route,
    sections: &[Section],
    albums_first: bool,
    led: bool,
) -> Vec<usize> {
    let mut order: Vec<usize> = (usize::from(led)..sections.len()).collect();
    if matches!(route, Route::Artist(_)) && albums_first {
        let albums_title = tr!("Albums");
        if let Some(pos) = order.iter().position(|&idx| {
            matches!(
                sections.get(idx),
                Some(Section::Cards { title, .. }) if title == albums_title
            )
        }) && pos > 0
        {
            let albums_idx = order.remove(pos);
            order.insert(0, albums_idx);
        }
    }
    order
}

/// Builds signed-in Library's top `NavChips` items and the row index each jump chip targets.
fn build_nav_chips<R: std::borrow::Borrow<RowItem>>(
    rows: impl Iterator<Item = (usize, R)>,
) -> (Vec<CardItem>, Vec<usize>) {
    let mut chips = Vec::new();
    let mut scroll_rows = Vec::new();
    chips.push(CardItem {
        kind: s("playlist"),
        id: s("LM"),
        title: s(tr!("Liked music")),
        icon: s("heart"),
        ..Default::default()
    });
    scroll_rows.push(0);
    for (row_index, row) in rows {
        let row = row.borrow();
        if row.kind == RowKind::Title && !row.title.is_empty() {
            chips.push(CardItem {
                kind: s("jump"),
                title: row.title.clone(),
                ..Default::default()
            });
            scroll_rows.push(row_index);
        }
    }
    for (kind, label, icon) in [
        ("release-radar", tr!("Release Radar"), "sparkle"),
        ("replay", tr!("Replay"), "trending-up"),
        ("uploads", tr!("Uploads"), "cloud-upload"),
    ] {
        chips.push(CardItem {
            kind: s(kind),
            title: s(label),
            icon: s(icon),
            ..Default::default()
        });
        scroll_rows.push(0);
    }
    (chips, scroll_rows)
}

/// Podcast shows under 500 episodes support oldest-first sorting.
fn podcast_can_sort_oldest(page: &Page) -> bool {
    let raw_count = match page.sections.first() {
        Some(Section::Tracks { tracks, .. }) => tracks.len() as u64,
        _ => 0,
    };
    page.header
        .as_ref()
        .and_then(|h| h.count)
        .unwrap_or(0)
        .max(raw_count)
        < 500
}

/// Whether the settings ask `route` for an order of this PC's; split from the page so a
/// worker can check a fetched page without the settings.
pub(super) fn wants_local_order(route: &Route, settings: &crate::settings::Settings) -> bool {
    match route {
        Route::Podcast(id) => settings.oldest_first_shows.contains(id),
        _ => sorted_here(route, settings),
    }
}

/// Whether this route orders its tracks on this PC rather than as YouTube does, `wanted`
/// being `wants_local_order`'s answer.
pub(super) fn sorts_locally(route: &Route, page: &Page, wanted: bool) -> bool {
    wanted && (!matches!(route, Route::Podcast(_)) || podcast_can_sort_oldest(page))
}

/// True when a scroll-paged route must still drain all batches up front: own
/// playlists need every entry's `set_video_id` to edit, and local sorts need it all.
pub(super) fn needs_full_page_for(route: &Route, page: &Page, wanted: bool) -> bool {
    let editable_playlist =
        matches!(route, Route::Playlist(_)) && page.header.as_ref().is_some_and(|h| h.editable);
    editable_playlist || sorts_locally(route, page, wanted)
}

/// True when `route` scroll-pages a track list rather than a card grid.
fn scroll_pages_tracks(route: &Route) -> bool {
    match route {
        Route::Playlist(_) | Route::LibrarySongs | Route::Podcast(_) => true,
        Route::Search(_, Some(kind)) => kind.songs(),
        _ => false,
    }
}

fn visible_track_count(page: &Page) -> usize {
    page.sections
        .iter()
        .map(|s| match s {
            Section::Tracks { tracks, .. } => tracks.len(),
            Section::Cards { .. } => 0,
        })
        .sum()
}

/// Whether `follow_more` waits for scroll rather than fetching the next batch at once.
fn should_pause_more(
    route: &Route,
    page: &Page,
    settings: &crate::settings::Settings,
    more: bool,
    auto_fill: bool,
) -> bool {
    let track_shortfall =
        auto_fill && scroll_pages_tracks(route) && visible_track_count(page) < MORE_AHEAD;
    more && route.pages_on_scroll()
        && !needs_full_page_for(route, page, wants_local_order(route, settings))
        && !track_shortfall
}

/// First-letter index for any whole single-section alphabetically sorted list.
fn section_letters(route: &Route, page: &Page, settings: &crate::settings::Settings) -> Vec<char> {
    if matches!(route, Route::Library) || page.more.is_some() || page.sections.len() != 1 {
        return Vec::new();
    }
    let Some(section) = page.sections.first() else {
        return Vec::new();
    };
    let sort = if let Some((by, _)) = list_order(route, settings) {
        Some(by)
    } else if let Some(list) = library_sort_list(route) {
        Some(settings.library_sort(list))
    } else if *route == Route::LocalFiles {
        // Local files arrive sorted by artist by default.
        Some(LibrarySort::Artist)
    } else {
        None
    };
    let Some(sort) = sort else {
        return Vec::new();
    };
    match (section, sort) {
        (Section::Tracks { tracks, .. }, LibrarySort::Title) => {
            tracks.iter().map(|t| letter_for(&t.title)).collect()
        }
        (Section::Tracks { tracks, .. }, LibrarySort::Artist) => tracks
            .iter()
            .map(|t| letter_for(t.artists.first().map_or("", |a| a.name.as_str())))
            .collect(),
        (Section::Tracks { tracks, .. }, LibrarySort::Album) => {
            tracks.iter().map(|t| letter_for(t.album_name())).collect()
        }
        (Section::Cards { cards, .. }, LibrarySort::Title) => {
            cards.iter().map(|c| letter_for(&c.title)).collect()
        }
        (Section::Cards { cards, .. }, LibrarySort::Artist) => cards
            .iter()
            .map(|c| letter_for(api::album_artist(&c.subtitle)))
            .collect(),
        _ => Vec::new(),
    }
}

/// Computes the alphabetical HUD index when a single-section page is loaded whole and long.
fn compute_letter_index(route: &Route, page: &Page, state: &State) -> Vec<char> {
    let letters = section_letters(route, page, &state.settings);
    if letters.len() > LETTER_SCROLLER_MIN {
        letters
    } else {
        Vec::new()
    }
}

/// How one section sorts: a podcast's episodes oldest first, or by a list order and direction.
#[derive(Clone, Copy)]
enum SectionSort {
    Oldest,
    By(LibrarySort, bool),
}

/// Deferred local sorts by ascending section index, run off the UI thread on big pages.
type SortPlan = Vec<(usize, SectionSort)>;

fn sort_section(section: &mut Section, how: SectionSort) {
    match (section, how) {
        (Section::Tracks { tracks, .. }, SectionSort::Oldest) => sort_episodes_oldest_first(tracks),
        (Section::Tracks { tracks, .. }, SectionSort::By(sort, reversed)) => {
            sort_tracks(tracks, sort, reversed);
        }
        (Section::Cards { cards, .. }, SectionSort::By(sort, reversed)) => {
            sort_cards(cards, sort, reversed);
        }
        (Section::Cards { .. }, SectionSort::Oldest) => {}
    }
}

fn apply_sort_plan(page: &mut Page, plan: &[(usize, SectionSort)]) {
    for &(idx, how) in plan {
        if let Some(section) = page.sections.get_mut(idx) {
            sort_section(section, how);
        }
    }
}

/// `page` with `sorted`'s sections, by ascending index, in place of its own; clones only the rest.
fn with_sections(page: &Page, sorted: Vec<(usize, SectionSort, Section)>) -> Page {
    let mut sorted = sorted.into_iter().peekable();
    let sections = page
        .sections
        .iter()
        .enumerate()
        .map(|(i, section)| match sorted.next_if(|&(idx, ..)| idx == i) {
            Some((.., done)) => done,
            None => section.clone(),
        })
        .collect();
    Page {
        header: page.header.clone(),
        sections,
        more: page.more.clone(),
        albums_cut_short: page.albums_cut_short,
        chips: page.chips.clone(),
    }
}

struct Transformed {
    page: Rc<Page>,
    can_sort_oldest: bool,
    podcasts_new_episodes: Option<usize>,
    explore_empty_note: Option<&'static str>,
    podcast_all_listened: bool,
}

#[derive(Default)]
struct HeaderData {
    label: SharedString,
    title: SharedString,
    subtitle: SharedString,
    meta: SharedString,
    art: Image,
    backdrop: Image,
    round: bool,
    banner: bool,
    opens_artist: bool,
    icon: SharedString,
    can_play: bool,
    can_shuffle: bool,
    can_radio: bool,
    can_story: bool,
    can_choose_dates: bool,
    can_clear: bool,
    can_remove_downloads: bool,
    can_download: bool,
    can_share: bool,
    downloaded: bool,
    download_incomplete: bool,
    download_progress: SharedString,
    can_save: bool,
    saved: bool,
    can_subscribe: bool,
    subscribed: bool,
    description: SharedString,
    can_dedup: bool,
    can_export: bool,
    can_upload: bool,
    can_create_playlist: bool,
    can_save_to_youtube: bool,
    can_manage_local: bool,
    can_manage_folder: bool,
    is_podcast_show: bool,
    oldest_first: bool,
    hides_listened: bool,
    can_sort_oldest: bool,
}

// Writes all singleton header fields to the UI global in one place.
fn apply_header_data(ui: &AppWindow, data: HeaderData) {
    let hdr = ui.global::<PageHeaderState>();
    hdr.set_label(data.label);
    hdr.set_title(data.title);
    hdr.set_subtitle(data.subtitle);
    hdr.set_meta(data.meta);
    hdr.set_art(data.art);
    hdr.set_backdrop(data.backdrop);
    hdr.set_round(data.round);
    hdr.set_banner(data.banner);
    hdr.set_opens_artist(data.opens_artist);
    hdr.set_icon(data.icon);
    hdr.set_can_play(data.can_play);
    hdr.set_can_shuffle(data.can_shuffle);
    hdr.set_can_radio(data.can_radio);
    hdr.set_can_story(data.can_story);
    hdr.set_can_choose_dates(data.can_choose_dates);
    hdr.set_can_clear(data.can_clear);
    hdr.set_can_remove_downloads(data.can_remove_downloads);
    hdr.set_can_download(data.can_download);
    hdr.set_can_share(data.can_share);
    hdr.set_downloaded(data.downloaded);
    hdr.set_download_incomplete(data.download_incomplete);
    hdr.set_download_progress(data.download_progress);
    hdr.set_can_save(data.can_save);
    hdr.set_saved(data.saved);
    hdr.set_can_subscribe(data.can_subscribe);
    hdr.set_subscribed(data.subscribed);
    hdr.set_description(data.description);
    hdr.set_can_dedup(data.can_dedup);
    hdr.set_can_export(data.can_export);
    hdr.set_can_upload(data.can_upload);
    hdr.set_can_create_playlist(data.can_create_playlist);
    hdr.set_can_save_to_youtube(data.can_save_to_youtube);
    hdr.set_can_manage_local(data.can_manage_local);
    hdr.set_can_manage_folder(data.can_manage_folder);
    hdr.set_is_podcast_show(data.is_podcast_show);
    hdr.set_oldest_first(data.oldest_first);
    hdr.set_hides_listened(data.hides_listened);
    hdr.set_can_sort_oldest(data.can_sort_oldest);
}

fn header_playable_tracks(route: &Route, page: &Page) -> bool {
    !super::actions::header_tracks_for(route, page).is_empty()
}

// Clears the singleton page header so stale art and flags drop on error or headerless pages.
pub(super) fn clear_page_header(ui: &AppWindow) {
    apply_header_data(ui, HeaderData::default());
}

/// Drops explicit tracks and cards; Explore keeps its emptied sections.
fn hide_explicit(sections: &mut Vec<Section>, keep_emptied: bool) {
    for section in sections.iter_mut() {
        match section {
            Section::Tracks { tracks, .. } => tracks.retain(|t| !t.explicit),
            Section::Cards { cards, .. } => {
                cards.retain(|c| !c.track.as_deref().is_some_and(|t| t.explicit));
            }
        }
    }
    if !keep_emptied {
        sections.retain(|s| !s.is_empty());
    }
}

/// Never on an own playlist or a local one, which show what the user put there.
pub(super) fn hides_explicit_on(
    route: &Route,
    page: &Page,
    settings: &crate::settings::Settings,
) -> bool {
    let editable_own = page.header.as_ref().is_some_and(|h| h.editable);
    settings.explicit_filter.hides_explicit()
        && !editable_own
        && !matches!(route, Route::LocalPlaylist(_))
}

pub(super) fn hides_listened_on(route: &Route, settings: &crate::settings::Settings) -> bool {
    matches!(route, Route::Podcast(_)) && settings.hides_listened
}

// These sections use translated titles until Section carries a kind.
/// Downloads' section of songs that failed to download.
pub(super) fn is_failed_downloads(route: &Route, title: &str) -> bool {
    *route == Route::Downloads && title == tr!("Couldn't download")
}

/// Downloads' section of songs cached while playing.
pub(super) fn is_saved_while_playing(route: &Route, title: &str) -> bool {
    *route == Route::Downloads && title == tr!("Saved while playing")
}

/// Signed-out Library's section of playlists kept on this PC.
pub(super) fn is_local_playlists(title: &str) -> bool {
    title == tr!("Playlists on this PC")
}

// Applies display-only filters via copy-on-write and plans any local sorting.
fn prepare_page(state: &State, mut page: Rc<Page>) -> (Transformed, SortPlan) {
    let route = &state.route;
    let hides_podcasts = state.settings.hides_podcasts;
    let hides_explicit = state.settings.explicit_filter.hides_explicit();

    // A reshow's page may still hold the Replay section added last time.
    if matches!(route, Route::Artist(_)) {
        crate::app::library::replay::strip_artist_replay_section(&mut page);
    }

    // Recent plays mix in at display time so cached Home stays YouTube's copy.
    if *route == Route::Home && state.signed_in {
        let mut recent = state
            .history
            .heard()
            .filter(|t| {
                !t.is_local()
                    && !(hides_podcasts && t.is_episode())
                    && !(hides_explicit && t.explicit)
            })
            .peekable();
        let hidden = state.settings.hidden_from_listen_again.ids();
        let has_empty_listen_again = page.sections.iter().any(|s| {
            matches!(
                s,
                Section::Cards { title, cards, .. }
                    if title == api::LISTEN_AGAIN && cards.is_empty()
            )
        });
        if recent.peek().is_some() || !hidden.is_empty() || has_empty_listen_again {
            api::add_recent(&mut Rc::make_mut(&mut page).sections, recent, hidden);
        }
    }

    if hides_podcasts
        && matches!(
            route,
            Route::Home | Route::HomeMood(_) | Route::Library | Route::Search(..)
        )
        && page.sections.iter().any(|s| match s {
            Section::Cards { cards, .. } => cards.is_empty() || cards.iter().any(Card::is_podcast),
            Section::Tracks { tracks, .. } => {
                tracks.is_empty() || tracks.iter().any(Track::is_episode)
            }
        })
    {
        let page_mut = Rc::make_mut(&mut page);
        for section in &mut page_mut.sections {
            match section {
                Section::Cards { cards, .. } => cards.retain(|c| !c.is_podcast()),
                Section::Tracks { tracks, .. } => tracks.retain(|t| !t.is_episode()),
            }
        }
        page_mut.sections.retain(|s| !s.is_empty());
    }

    if hides_explicit_on(route, &page, &state.settings) {
        let keep_emptied = *route == Route::Explore;
        let needs_hide = page.sections.iter().any(|s| {
            (!keep_emptied && s.is_empty())
                || match s {
                    Section::Tracks { tracks, .. } => tracks.iter().any(|t| t.explicit),
                    Section::Cards { cards, .. } => cards
                        .iter()
                        .any(|c| c.track.as_deref().is_some_and(|t| t.explicit)),
                }
        });
        if needs_hide {
            hide_explicit(&mut Rc::make_mut(&mut page).sections, keep_emptied);
        }
    }

    let mut sort_plan = SortPlan::new();
    let mut can_sort_oldest = false;
    let mut podcast_all_listened = false;
    if let Route::Podcast(id) = route {
        can_sort_oldest = podcast_can_sort_oldest(&page);
        let oldest_first = state.settings.oldest_first_shows.contains(id);
        let do_sort = oldest_first && page.more.is_none() && can_sort_oldest;
        let do_hide = state.settings.hides_listened;
        let has_listened = do_hide
            && matches!(
                page.sections.first(),
                Some(Section::Tracks { tracks, .. })
                    if tracks.iter().any(|t| state.episodes.is_listened(&t.id))
            );
        if has_listened {
            let page_mut = Rc::make_mut(&mut page);
            if let Some(Section::Tracks { tracks, .. }) = page_mut.sections.first_mut() {
                let had = !tracks.is_empty();
                tracks.retain(|t| !state.episodes.is_listened(&t.id));
                podcast_all_listened = had && tracks.is_empty() && page_mut.more.is_none();
            }
            page_mut.sections.retain(|s| !s.is_empty());
        } else if page.sections.iter().any(Section::is_empty) {
            Rc::make_mut(&mut page).sections.retain(|s| !s.is_empty());
        }
        if do_sort
            && matches!(
                page.sections.first(),
                Some(Section::Tracks { tracks, .. }) if tracks.len() > 1
            )
        {
            sort_plan = vec![(0, SectionSort::Oldest)];
        }
    }

    if page.more.is_none()
        && let Some((sort, reversed)) = list_order(route, &state.settings)
        && page
            .sections
            .first()
            .is_some_and(|s| sortable_list_section(route, s))
    {
        sort_plan = vec![(0, SectionSort::By(sort, reversed))];
    }

    let mut podcasts_new_episodes = None;
    if *route == Route::LibraryPodcasts {
        let continue_title = tr!("Continue listening");
        let new_ep_title = tr!("New episodes");
        let mut continue_ids = HashSet::new();
        let continue_tracks: Vec<Track> = state
            .history
            .heard()
            .filter(|t| {
                t.is_episode()
                    && state.episodes.place(&t.id).is_some()
                    && !state.episodes.is_listened(&t.id)
                    && !(hides_explicit && t.explicit)
                    && continue_ids.insert(t.id.clone())
            })
            .take(10)
            .cloned()
            .collect();
        let is_whole = page.more.is_none();
        let podcast_sort = state.settings.library_sort(LibraryList::Podcasts);
        let podcast_reversed = state.settings.library_reversed(LibraryList::Podcasts);
        let needs_mut = !continue_tracks.is_empty()
            || page.sections.iter().any(|s| match s {
                Section::Tracks { title, tracks, .. } => {
                    tracks.is_empty()
                        || title == continue_title
                        || (title == new_ep_title
                            && (tracks.len() > 10
                                || tracks.iter().any(|t| {
                                    continue_ids.contains(&t.id)
                                        || state.episodes.is_listened(&t.id)
                                })))
                }
                Section::Cards { cards, .. } => {
                    cards.is_empty() || cards.iter().any(|c| matches!(c.id.as_str(), "RDPN" | "SE"))
                }
            });
        if needs_mut {
            let page_mut = Rc::make_mut(&mut page);
            page_mut
                .sections
                .retain(|s| !matches!(s, Section::Tracks { title, .. } if title == continue_title));
            for section in &mut page_mut.sections {
                match section {
                    Section::Tracks { title, tracks, .. } if title == new_ep_title => {
                        tracks.retain(|t| {
                            !continue_ids.contains(&t.id) && !state.episodes.is_listened(&t.id)
                        });
                        tracks.truncate(10);
                    }
                    Section::Cards { cards, .. } => {
                        cards.retain(|c| !matches!(c.id.as_str(), "RDPN" | "SE"));
                    }
                    _ => {}
                }
            }
            page_mut.sections.retain(|s| !s.is_empty());
            if !continue_tracks.is_empty() {
                page_mut.sections.insert(
                    0,
                    Section::Tracks {
                        title: continue_title.to_owned(),
                        tracks: continue_tracks,
                        mode: QueueMode::Section,
                        numbered: false,
                    },
                );
            }
        }
        if is_whole && (podcast_sort != LibrarySort::Added || podcast_reversed) {
            let how = SectionSort::By(podcast_sort, podcast_reversed);
            let jobs: SortPlan = page
                .sections
                .iter()
                .enumerate()
                .filter_map(|(idx, s)| {
                    matches!(s, Section::Cards { cards, .. } if cards.len() > 1)
                        .then_some((idx, how))
                })
                .collect();
            if !jobs.is_empty() {
                sort_plan = jobs;
            }
        }
        podcasts_new_episodes = page
            .sections
            .iter()
            .position(|s| matches!(s, Section::Tracks { title, .. } if title == new_ep_title));
    }

    if (*route == Route::Library && state.signed_in)
        || matches!(
            route,
            Route::LibraryPlaylists
                | Route::LibraryAlbums
                | Route::LibraryArtists
                | Route::LibrarySongs
                | Route::Uploads(UploadList::Albums)
        )
    {
        let filed: HashSet<&str> = state
            .settings
            .folders
            .iter()
            .flat_map(|f| &f.playlists)
            .filter(|c| c.kind == CardKind::Playlist)
            .map(|c| c.id.as_str())
            .collect();
        let playlists_title = tr!("Playlists");
        let needs_mut = page.sections.iter().any(|section| {
            let removable_empty = section.is_empty()
                && !(*route == Route::Library
                    && matches!(section, Section::Cards { title, .. } if title == playlists_title));
            if removable_empty {
                return true;
            }
            let Some(list) = section_library_list(route, section) else {
                return false;
            };
            matches!(section, Section::Cards { cards, .. }
            if list == LibraryList::Playlists
                && cards.iter().any(|c| {
                    filed.contains(c.id.as_str())
                        || (*route == Route::Library && c.id == "LM")
                }))
        });
        if needs_mut {
            let Page { sections, .. } = Rc::make_mut(&mut page);
            for section in sections.iter_mut() {
                if section_library_list(route, section) == Some(LibraryList::Playlists)
                    && let Section::Cards { cards, .. } = section
                {
                    cards.retain(|c| {
                        !filed.contains(c.id.as_str())
                            && !(*route == Route::Library && c.id == "LM")
                    });
                }
            }
            // Keep Playlists title row on signed-in Library so its action bar stays reachable.
            sections.retain(|s| {
                !s.is_empty()
                    || (*route == Route::Library
                        && matches!(s, Section::Cards { title, .. } if title == playlists_title))
            });
        }
        let allow_reverse = *route != Route::Library;
        let more_ref = page.more.as_ref();
        let mut jobs = Vec::new();
        for (idx, section) in page.sections.iter().enumerate() {
            let Some(list) = section_library_list(route, section) else {
                continue;
            };
            let sort = state.settings.library_sort(list);
            let reversed = allow_reverse && state.settings.library_reversed(list);
            let complete = more_complete(more_ref, list.card_kind());
            if complete && section.item_count() > 1 && (sort != LibrarySort::Added || reversed) {
                jobs.push((idx, SectionSort::By(sort, reversed)));
            }
        }
        if !jobs.is_empty() {
            sort_plan = jobs;
        }
    }

    let mut explore_empty_note = None;
    if *route == Route::Explore {
        let filter_artists =
            state.signed_in && state.settings.new_releases == NewReleases::YourArtists;
        let albums_title = tr!("New albums & singles");
        let videos_title = tr!("New music videos");
        if filter_artists {
            explore_empty_note = Some(if super::navigation::explore_artists_loading() {
                tr!("Loading releases from your artists\u{2026}")
            } else {
                tr!("No new releases from your artists yet.")
            });
            let has_release_section = page.sections.iter().any(|s| match s {
                Section::Cards { title, .. } => title == albums_title,
                Section::Tracks { title, .. } => title == videos_title,
            });
            if has_release_section {
                let page_mut = Rc::make_mut(&mut page);
                let has_lib = state
                    .library_artists_rev
                    .is_none_or(|(acc, _)| acc == state.account);
                let has_liked = state
                    .liked_artists_rev
                    .is_none_or(|(acc, _)| acc == state.account);
                let known_name = |name: &str| {
                    (has_lib && matches_artist_credit(name, &state.library_artists_names))
                        || (has_liked && matches_artist_credit(name, &state.liked_artist_names))
                };
                let known_id = |id: &str| {
                    (has_lib && state.library_artists_ids.contains(id))
                        || (has_liked && state.liked_artist_ids.contains(id))
                };
                let radar_cards = explore_radar_cards(state.account);
                for section in &mut page_mut.sections {
                    match section {
                        Section::Cards { title, cards, .. } if title == albums_title => {
                            let mut seen = HashSet::new();
                            let mut merged = Vec::new();
                            for card in &radar_cards {
                                if seen.insert(card.id.clone()) {
                                    merged.push(card.clone());
                                }
                            }
                            for card in cards.drain(..) {
                                if known_name(api::album_artist(&card.subtitle))
                                    && seen.insert(card.id.clone())
                                {
                                    merged.push(card);
                                }
                            }
                            *cards = merged;
                        }
                        Section::Tracks { title, tracks, .. } if title == videos_title => {
                            tracks.retain(|t| {
                                t.artists.iter().any(|a| {
                                    a.id.as_deref().is_some_and(known_id) || known_name(&a.name)
                                })
                            });
                            tracks.truncate(EXPLORE_VIDEOS);
                        }
                        _ => {}
                    }
                }
            }
        } else {
            let needs_mut = page.sections.iter().any(|s| {
                s.is_empty()
                    || matches!(
                        s,
                        Section::Tracks { title, tracks, .. }
                            if title == videos_title && tracks.len() > EXPLORE_VIDEOS
                    )
            });
            if needs_mut {
                let page_mut = Rc::make_mut(&mut page);
                for section in &mut page_mut.sections {
                    if let Section::Tracks { title, tracks, .. } = section
                        && title == videos_title
                    {
                        tracks.truncate(EXPLORE_VIDEOS);
                    }
                }
                page_mut.sections.retain(|s| !s.is_empty());
            }
        }
    }

    (
        Transformed {
            page,
            can_sort_oldest,
            podcasts_new_episodes,
            explore_empty_note,
            podcast_all_listened,
        },
        sort_plan,
    )
}

fn transform_page(state: &State, page: Rc<Page>) -> Transformed {
    let (mut transformed, plan) = prepare_page(state, page);
    if !plan.is_empty() {
        apply_sort_plan(Rc::make_mut(&mut transformed.page), &plan);
    }
    transformed
}

struct TitleMeta {
    title: String,
    sort_labels: Vec<SharedString>,
    sort_index: i32,
    sort_target: &'static str,
    more_route: String,
    action_bar: bool,
    can_create_playlist: bool,
    can_hide: bool,
    retry_downloads: bool,
    saved_cache: bool,
    empty_note: Option<&'static str>,
    card_limit: Option<usize>,
    use_library_layout: bool,
    local_playlist_cards: bool,
}

fn title_meta_for(
    route: &Route,
    state: &State,
    transformed: &Transformed,
    section_index: usize,
    section: &Section,
) -> TitleMeta {
    let translate = route.is_home() || matches!(route, Route::Genre(_));
    let mut meta = TitleMeta {
        title: if translate {
            api::shelf_title(section.title()).to_owned()
        } else {
            section.title().to_owned()
        },
        sort_labels: Vec::new(),
        sort_index: -1,
        sort_target: "",
        more_route: String::new(),
        action_bar: false,
        can_create_playlist: false,
        can_hide: *route == Route::Home && state.signed_in && section.title() == api::LISTEN_AGAIN,
        retry_downloads: is_failed_downloads(route, section.title()),
        saved_cache: is_saved_while_playing(route, section.title()),
        empty_note: None,
        card_limit: None,
        use_library_layout: false,
        local_playlist_cards: false,
    };

    let fill_library_sort = |meta: &mut TitleMeta, list: LibraryList, can_reverse: bool| {
        let sorts = list.sorts();
        let current = state.settings.library_sort(list);
        let reversed = can_reverse && state.settings.library_reversed(list);
        meta.sort_labels = sort_menu_labels(sorts, current, reversed, false, can_reverse);
        meta.sort_index = sorts.iter().position(|&opt| opt == current).unwrap_or(0) as i32;
        meta.sort_target = library_list_target(list);
    };

    match route {
        Route::Explore => {
            let is_release = section.title() == tr!("New albums & singles")
                || section.title() == tr!("New music videos");
            if state.signed_in && is_release {
                meta.sort_labels = vec![tr!("Everyone").into(), tr!("Your artists").into()];
                meta.sort_index = state.settings.new_releases.index();
                meta.sort_target = "explore-releases";
                meta.empty_note = transformed.explore_empty_note;
            }
        }
        Route::Library if state.signed_in => {
            if let Some(list) = section_library_list(route, section) {
                fill_library_sort(&mut meta, list, false);
                meta.use_library_layout = true;
                meta.card_limit = match state.settings.library_layout {
                    LibraryLayout::Compact => Some(PREVIEW_COMPACT),
                    LibraryLayout::List => Some(PREVIEW_LIST),
                    LibraryLayout::Grid => None,
                };
                let len = section.cards().len();
                let truncated = meta.card_limit.is_some_and(|cap| len > cap);
                let complete = section_complete(&transformed.page, list.card_kind());
                if list == LibraryList::Podcasts || truncated || !complete || len > PREVIEW_COMPACT
                {
                    meta.more_route = library_more_route(list).to_owned();
                }
                if list == LibraryList::Playlists {
                    meta.action_bar = true;
                    meta.can_create_playlist = true;
                }
            }
        }
        Route::Library => {
            meta.use_library_layout = true;
            if is_local_playlists(section.title()) {
                meta.can_create_playlist = true;
                meta.local_playlist_cards = true;
            } else if section_index == 0 && state.local_library.playlists().is_empty() {
                meta.can_create_playlist = true;
            }
        }
        Route::LibraryPlaylists
        | Route::LibraryAlbums
        | Route::LibraryArtists
        | Route::LibrarySongs
        | Route::Uploads(UploadList::Albums) => {
            if let Some(list) = library_sort_list(route) {
                fill_library_sort(&mut meta, list, true);
                meta.use_library_layout = uses_library_card_layout(route);
                if *route == Route::LibraryPlaylists
                    && !state.settings.folders.is_empty()
                    && meta.title.is_empty()
                {
                    meta.title = tr!("Playlists").to_owned();
                }
            }
        }
        Route::LibraryPodcasts => {
            if transformed.podcasts_new_episodes == Some(section_index) {
                meta.more_route = "playlist:RDPN".to_owned();
            } else if matches!(section, Section::Cards { .. }) {
                fill_library_sort(&mut meta, LibraryList::Podcasts, true);
                meta.use_library_layout = true;
            }
        }
        _ => {
            if matches!(route, Route::Folder(_)) {
                meta.use_library_layout = true;
            }
            if section_index == 0
                && list_id(route).is_some()
                && sortable_list_section(route, section)
            {
                let sorts = list_sorts_for(route);
                let (by, reversed) = list_order(route, &state.settings).unwrap_or_default();
                meta.sort_labels =
                    sort_menu_labels(sorts, by, reversed, uses_default_label(route), true);
                meta.sort_index = sorts.iter().position(|&o| o == by).unwrap_or(0) as i32;
                meta.sort_target = LIST_TARGET;
            }
        }
    }

    meta
}

#[derive(Default)]
struct Built {
    rows: Vec<RowItem>,
    card_art: Vec<ModelArt<CardItem>>,
    /// Home's titled song sections become shelves that scroll sideways.
    shelves: bool,
}

impl Built {
    fn new(route: &Route) -> Self {
        Self {
            shelves: route.is_home(),
            ..Default::default()
        }
    }

    fn appended_sections(route: &Route, state: &State, page: &Rc<Page>, shown: usize) -> Self {
        let mut built = Self::new(route);
        let stub = Transformed {
            page: Rc::clone(page),
            can_sort_oldest: false,
            podcasts_new_episodes: None,
            explore_empty_note: None,
            podcast_all_listened: false,
        };
        for (index, section) in page.sections.iter().enumerate().skip(shown) {
            let meta = title_meta_for(route, state, &stub, index, section);
            built.section(index, section, meta, state);
        }
        built
    }

    fn section(&mut self, section_index: usize, section: &Section, meta: TitleMeta, state: &State) {
        let has_title_row = !meta.title.is_empty()
            || !meta.sort_labels.is_empty()
            || !meta.more_route.is_empty()
            || meta.action_bar
            || meta.can_create_playlist
            || meta.retry_downloads;
        if has_title_row {
            let sort_index = if meta.sort_labels.is_empty() {
                -1
            } else {
                meta.sort_index
            };
            self.rows.push(RowItem {
                kind: RowKind::Title,
                title: s(&meta.title),
                sort_labels: ModelRc::new(VecModel::from(meta.sort_labels)),
                sort_index,
                sort_target: s(meta.sort_target),
                more_route: s(&meta.more_route),
                action_bar: meta.action_bar,
                can_create_playlist: meta.can_create_playlist,
                retry_downloads: meta.retry_downloads,
                ..Default::default()
            });
        }
        if section.is_empty() {
            if let Some(note) = meta.empty_note {
                self.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(note),
                    section: section_index as i32,
                    ..Default::default()
                });
            }
            return;
        }
        match section {
            // Song shelves load only the columns near the viewport via grid-lines.
            Section::Tracks { tracks, .. } if self.shelves && !meta.title.is_empty() => {
                let model = ModelRc::new(VecModel::from(
                    tracks
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            track_item_for(t, i + 1, state, meta.retry_downloads, meta.saved_cache)
                        })
                        .collect::<Vec<_>>(),
                ));
                self.rows.push(RowItem {
                    kind: RowKind::Songs,
                    tracks: model,
                    lazy_art: true,
                    section: section_index as i32,
                    ..Default::default()
                });
            }
            Section::Tracks {
                tracks, numbered, ..
            } => {
                // Album, playlist and Library Songs track lists get column labels.
                if section.title().is_empty() {
                    self.rows.push(RowItem {
                        kind: RowKind::Columns,
                        show_album: !*numbered,
                        ..Default::default()
                    });
                }
                for (i, track) in tracks.iter().enumerate() {
                    self.rows.push(track_row_for(
                        track,
                        i,
                        *numbered,
                        section_index,
                        state,
                        meta.retry_downloads,
                        meta.saved_cache,
                    ));
                }
            }
            Section::Cards { cards, layout, .. } => {
                let shown = match meta.card_limit {
                    Some(cap) if cards.len() > cap => &cards[..cap],
                    _ => cards.as_slice(),
                };
                let (row_kind, compact_grid) = card_row_layout(
                    layout,
                    meta.use_library_layout,
                    state.settings.library_layout,
                );
                let lazy = is_lazy(row_kind);
                let edge = row_card_edge(row_kind, compact_grid, layout);
                let needs_art = !matches!(row_kind, RowKind::Chips | RowKind::Tiles);
                let model = card_model(shown, edge, lazy || !needs_art, meta.local_playlist_cards);
                if !lazy && needs_art {
                    self.card_art
                        .push((model.clone(), card_thumbs(shown), edge));
                }
                self.rows.push(RowItem {
                    kind: row_kind,
                    cards: model,
                    lazy_art: lazy,
                    compact_grid,
                    can_hide: meta.can_hide,
                    section: section_index as i32,
                    ..Default::default()
                });
            }
        }
    }

    /// Library's Pinned row, kept out of the page so the cache never holds it.
    fn pins(&mut self, state: &State, sections: &[Section]) {
        let mut cards = pinned_cards(&state.settings.pinned, sections);
        if state.settings.hides_podcasts {
            cards.retain(|c| !c.is_podcast());
        }
        if cards.is_empty() {
            return;
        }
        let pinned = Section::Cards {
            title: tr!("Pinned").to_owned(),
            cards,
            layout: CardLayout::Carousel,
        };
        let meta = TitleMeta {
            title: tr!("Pinned").to_owned(),
            sort_labels: Vec::new(),
            sort_index: -1,
            sort_target: "",
            more_route: String::new(),
            action_bar: false,
            can_create_playlist: false,
            can_hide: false,
            retry_downloads: false,
            saved_cache: false,
            empty_note: None,
            card_limit: None,
            use_library_layout: false,
            local_playlist_cards: false,
        };
        let start = self.rows.len();
        self.section(0, &pinned, meta, state);
        for row in &mut self.rows[start..] {
            row.section = PINNED;
        }
    }

    /// Local playlist folders carousel shown below Pinned on Library and Playlists.
    fn folders(&mut self, state: &State) {
        if state.settings.folders.is_empty() {
            return;
        }
        self.rows.push(RowItem {
            kind: RowKind::Title,
            title: s(tr!("Folders")),
            sort_index: -1,
            section: FOLDERS,
            ..Default::default()
        });
        let items: Vec<CardItem> = state
            .settings
            .folders
            .iter()
            .map(folder_card_item)
            .collect();
        self.rows.push(RowItem {
            kind: RowKind::Carousel,
            cards: ModelRc::new(VecModel::from(items)),
            section: FOLDERS,
            ..Default::default()
        });
    }

    /// On-device playlists section appended to signed-in Library when any exist.
    fn local_playlists(&mut self, state: &State) {
        let playlists = state.local_library.playlists();
        if playlists.is_empty() {
            return;
        }
        self.rows.push(RowItem {
            kind: RowKind::Title,
            title: s(tr!("Playlists on this PC")),
            sort_index: -1,
            section: LOCAL_PLAYLISTS,
            ..Default::default()
        });
        let items: Vec<CardItem> = playlists.iter().map(local_playlist_card_item).collect();
        let model = ModelRc::new(VecModel::from(items));
        let (kind, compact_grid) = match state.settings.library_layout {
            LibraryLayout::Grid => (RowKind::Grid, false),
            LibraryLayout::Compact => (RowKind::Grid, true),
            LibraryLayout::List => (RowKind::CardList, false),
        };
        self.rows.push(RowItem {
            kind,
            cards: model,
            lazy_art: true,
            compact_grid,
            section: LOCAL_PLAYLISTS,
            ..Default::default()
        });
    }
}

/// Content width inside `PageView` matching `PageRow.inner` for row height calculations.
fn page_inner_width(ui: &AppWindow) -> f32 {
    let theme = ui.global::<Theme>();
    let gap = theme.get_gap();
    let sidebar = if ui.get_sidebar_collapsed() {
        theme.get_sidebar_narrow()
    } else {
        theme.get_sidebar_wide()
    };
    let panel = if ui.get_panel_open() {
        theme.get_right_panel() + gap
    } else {
        0.0
    };
    let scale = ui.window().scale_factor().max(1.0);
    let logical = ui.window().size().width as f32 / scale;
    let page_width = logical - 2.0 * gap - sidebar - gap - panel;
    (page_width - 2.0 * theme.get_page_padding()).max(200.0)
}

/// `items[at]` when it is `id`'s and `fits`, else the first such entry. A find shifts rows
/// off their index, so the first miss indexes `items` once rather than scanning per row.
fn item_by_id<'a, T>(
    items: &'a [T],
    at: usize,
    id: &str,
    key: impl Fn(&'a T) -> &'a str,
    fits: impl Fn(&T) -> bool,
    index: &mut Option<HashMap<&'a str, usize>>,
) -> Option<&'a T> {
    let wanted = |t: &'a T| key(t) == id && fits(t);
    if let Some(item) = items.get(at).filter(|&t| wanted(t)) {
        return Some(item);
    }
    let index = index.get_or_insert_with(|| {
        let mut map = HashMap::with_capacity(items.len());
        for (i, t) in items.iter().enumerate() {
            map.entry(key(t)).or_insert(i);
        }
        map
    });
    let first = &items[*index.get(id)?];
    // Only an id shared by two kinds of card gets this far.
    if fits(first) {
        Some(first)
    } else {
        items.iter().find(|&t| wanted(t))
    }
}

/// The canonical artist ID and name when an artist page should append Replay stats.
fn artist_replay_target(route: &Route, page: &Page) -> Option<(String, String)> {
    let Route::Artist(route_id) = route else {
        return None;
    };
    if api::is_upload_page(route_id) || page.sections.is_empty() {
        return None;
    }
    let header = page.header.as_ref()?;
    if header.title.is_empty() {
        return None;
    }
    let artist_id = header
        .artist_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(route_id.as_str())
        .to_owned();
    Some((artist_id, header.title.clone()))
}

/// Returns a cached copy of `route` already ahead of `more` in the same fetch lineage.
pub(super) fn cached_ahead(
    state: &State,
    route: &Route,
    first_version: Option<u64>,
    more: Option<&More>,
    on_screen: bool,
) -> Option<Rc<Page>> {
    let (cached, stamp) = state.page_cache.get(route)?;
    if Some(stamp.first_version) != first_version {
        return on_screen.then(|| Rc::clone(cached));
    }
    let Some(More::Tracks(asked)) = more else {
        return None;
    };
    if !settings::page_is_fresh(route, Some(stamp.fetched_at), PageStamp::unix_now()) {
        return None;
    }
    match cached.more.as_ref() {
        None => Some(Rc::clone(cached)),
        Some(More::Tracks(later)) if asked.followed_by(later) => Some(Rc::clone(cached)),
        _ => None,
    }
}

fn same_more(a: Option<&More>, b: Option<&More>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_step(b),
        _ => false,
    }
}

impl App {
    pub(in crate::app) fn show_page(self: &Rc<Self>, page: Rc<Page>) {
        let (mut transformed, plan, generations) = {
            let mut state = self.state.borrow_mut();
            state.sort_generation = state.sort_generation.wrapping_add(1);
            let (transformed, plan) = prepare_page(&state, page);
            (
                transformed,
                plan,
                (state.page_generation, state.sort_generation),
            )
        };
        let sections = &transformed.page.sections;
        let items: usize = plan
            .iter()
            .filter_map(|&(idx, _)| sections.get(idx))
            .map(Section::item_count)
            .sum();
        if items <= OFF_MAIN_SORT_THRESHOLD {
            if !plan.is_empty() {
                apply_sort_plan(Rc::make_mut(&mut transformed.page), &plan);
            }
            self.show_transformed(transformed);
            return;
        }
        // Keep current rows visible while large sorts run off the UI thread. Only the sorted
        // sections cross, as the page is usually shared with the cache.
        let mut sorting: Vec<(usize, SectionSort, Section)> = plan
            .into_iter()
            .filter_map(|(idx, how)| Some((idx, how, sections.get(idx)?.clone())))
            .collect();
        // Only a page shown for this route changes meanwhile, so a change means a newer copy.
        let shown = Rc::downgrade(&self.state.borrow().page);
        let handle = self.rt.spawn_blocking(move || {
            for (_, how, section) in &mut sorting {
                sort_section(section, *how);
            }
            sorting
        });
        self.spawn(handle, move |app, result| {
            let replaced = {
                let state = app.state.borrow();
                if (state.page_generation, state.sort_generation) != generations {
                    return;
                }
                !std::ptr::eq(shown.as_ptr(), Rc::as_ptr(&state.page))
            };
            // An edit, append or adopted refresh landed meanwhile: sort its newer cached copy.
            if replaced {
                app.reshow_page();
                return;
            }
            // A panicked sort still shows the page, unsorted.
            if let Ok(sorted) = result {
                if let Some(page) = Rc::get_mut(&mut transformed.page) {
                    for (idx, _, section) in sorted {
                        page.sections[idx] = section;
                    }
                } else {
                    transformed.page = Rc::new(with_sections(&transformed.page, sorted));
                }
            }
            app.show_transformed(transformed);
        });
    }

    /// Redraws the open page in place from its raw cached copy (or local source) after a toggle.
    pub(in crate::app) fn reshow_page(self: &Rc<Self>) {
        if self.ui().get_page_loading() {
            return;
        }
        let (route, signed_in, cached) = {
            let state = self.state.borrow();
            let cached = state
                .page_cache
                .get(&state.route)
                .map(|(page, _)| Rc::clone(page));
            (state.route.clone(), state.signed_in, cached)
        };
        match route {
            Route::Library if !signed_in => {
                let page = local_library_page(&self.state.borrow().local_library);
                self.prepare_reshow();
                self.show_or_empty(
                    page,
                    tr!("Sign in to see your playlists, albums and artists."),
                );
            }
            Route::Folder(id) => {
                self.prepare_reshow();
                self.show_folder_page(&id);
            }
            Route::LocalPlaylist(id) => {
                self.prepare_reshow();
                self.show_local_playlist(&id);
            }
            Route::Downloads => {
                self.prepare_reshow();
                self.show_downloads();
            }
            Route::LocalFiles => {
                self.prepare_reshow();
                let generation = self.state.borrow().page_generation;
                self.load_local_files(generation);
            }
            _ => {
                // Cloned, not taken: a sort off the UI thread leaves the shown page in place.
                let page = cached.or_else(|| {
                    let state = self.state.borrow();
                    state.page.more.is_none().then(|| Rc::clone(&state.page))
                });
                if let Some(page) = page {
                    self.prepare_reshow();
                    self.show_page(page);
                }
            }
        }
    }

    /// Shows `transformed` after display-only filtering and sorting.
    fn show_transformed(self: &Rc<Self>, transformed: Transformed) {
        let (generation, route, signed_in) = {
            let state = self.state.borrow();
            (state.page_generation, state.route.clone(), state.signed_in)
        };
        let mut built = Built::new(&route);

        if route.is_home() {
            let (date, greeting) = greeting();
            built.rows.push(RowItem {
                kind: RowKind::Greeting,
                label: s(&date),
                title: s(greeting),
                ..Default::default()
            });
        }

        let page = &transformed.page;
        let header_edge = header_edge(page.header.as_ref());
        let (header_data, section_scroll_rows, letter_index) = {
            let state = self.state.borrow();
            let has_nav_chips = route == Route::Library && signed_in;
            if has_nav_chips {
                built.rows.push(RowItem {
                    kind: RowKind::NavChips,
                    section: NAV_CHIPS,
                    ..Default::default()
                });
                built.pins(&state, &page.sections);
                built.folders(&state);
            }
            let downloads = &state.downloads;
            // A search's header is its top artist's banner, standing for its card.
            let led = matches!(route, Route::Search(..)) && page.header.is_some();
            let mut header_data = HeaderData::default();
            if let Some(header) = &page.header {
                let tracks = page.header_tracks();
                let has_tracks = !tracks.is_empty();
                let playable_tracks = header_playable_tracks(&route, page);
                let local_save = (!state.signed_in)
                    .then(|| match &route {
                        Route::Album(id) if !api::is_upload_page(id) => {
                            Some((CardKind::Album, id.as_str()))
                        }
                        Route::Playlist(id) if !api::is_upload_page(id) => {
                            Some((CardKind::Playlist, id.as_str()))
                        }
                        _ => None,
                    })
                    .flatten();
                let can_save = local_save.is_some()
                    || (header.saved.is_some() && header.save_id.is_some() && !header.editable);
                let saved = match local_save {
                    Some((kind, id)) => state.local_library.is_saved(kind, id),
                    None => header.saved == Some(true),
                };
                let oldest_first = matches!(
                    &route,
                    Route::Podcast(id) if state.settings.oldest_first_shows.contains(id)
                );
                let is_podcast_show = matches!(route, Route::Podcast(_));
                header_data = HeaderData {
                    label: s(&header.label),
                    title: s(&header.title),
                    subtitle: s(&header.subtitle),
                    meta: s(&header.meta),
                    description: s(header.description.as_deref().unwrap_or("")),
                    art: images::cached_or_empty(header.thumb.as_deref(), header_edge),
                    backdrop: Image::default(),
                    round: header.round,
                    banner: header.banner,
                    icon: s(match route {
                        Route::History => "history",
                        Route::Downloads => "downloads",
                        Route::Replay(_) => "replay",
                        _ => "",
                    }),
                    // The artist's songs load on Play or Shuffle.
                    can_play: playable_tracks || led,
                    can_shuffle: playable_tracks || led || header.shuffle_playlist.is_some(),
                    can_radio: header.radio_id.is_some(),
                    can_story: has_tracks && matches!(route, Route::Replay(ReplayPeriod::Year(_))),
                    can_choose_dates: matches!(route, Route::Replay(_)),
                    can_clear: matches!(route, Route::Replay(_)),
                    can_remove_downloads: route == Route::Downloads && downloads.removable(),
                    // Never a whole show at a click; its episodes download one by one.
                    can_download: has_tracks
                        && matches!(route, Route::Album(_) | Route::Playlist(_)),
                    can_share: header.link(&route).is_some(),
                    opens_artist: led,
                    downloaded: has_tracks && tracks.iter().all(|t| downloads.contains(&t.id)),
                    download_incomplete: page_download_incomplete(&state, &route, tracks),
                    download_progress: download_progress(&state, &route),
                    can_save,
                    saved,
                    can_subscribe: header.subscribed.is_some() && header.channel_id.is_some(),
                    subscribed: header.subscribed == Some(true),
                    can_dedup: state.signed_in
                        && matches!(route, Route::Playlist(_))
                        && header.editable
                        && page.more.is_none(),
                    can_export: has_tracks
                        && matches!(route, Route::Playlist(_) | Route::LocalPlaylist(_)),
                    can_upload: matches!(route, Route::Uploads(_)),
                    can_create_playlist: route == Route::LibraryPlaylists,
                    can_save_to_youtube: matches!(route, Route::LocalPlaylist(_))
                        && state.signed_in,
                    can_manage_local: matches!(route, Route::LocalPlaylist(_)),
                    can_manage_folder: matches!(route, Route::Folder(_)),
                    is_podcast_show,
                    oldest_first,
                    hides_listened: hides_listened_on(&route, &state.settings),
                    can_sort_oldest: is_podcast_show && transformed.can_sort_oldest,
                };
                built.rows.push(RowItem {
                    kind: RowKind::Header,
                    ..Default::default()
                });
            }

            if route == Route::LibraryPlaylists {
                built.folders(&state);
            }

            let order =
                section_display_order(&route, &page.sections, state.settings.albums_by_artist, led);
            for &section_index in &order {
                let section = &page.sections[section_index];
                let meta = title_meta_for(&route, &state, &transformed, section_index, section);
                built.section(section_index, section, meta, &state);
            }

            if matches!(route, Route::Folder(_)) && page.sections.is_empty() {
                built.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(tr!("No playlists in this folder yet.")),
                    ..Default::default()
                });
            } else if matches!(route, Route::Uploads(_)) && page.sections.is_empty() {
                built.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(tr!("Music you upload to YouTube Music shows up here.")),
                    ..Default::default()
                });
            } else if transformed.podcast_all_listened {
                built.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(tr!("All episodes listened.")),
                    ..Default::default()
                });
            }

            if has_nav_chips {
                built.local_playlists(&state);
            }

            let scroll_rows = if has_nav_chips {
                let (chips, scroll_rows) = build_nav_chips(built.rows.iter().enumerate().skip(1));
                built.rows[0].cards = ModelRc::new(VecModel::from(chips));
                scroll_rows
            } else {
                Vec::new()
            };
            let letters = compute_letter_index(&route, page, &state);
            (header_data, scroll_rows, letters)
        };

        let mut page = transformed.page;
        let ui = self.ui();
        apply_header_data(&ui, header_data);
        let header_thumb = page.header.as_ref().and_then(|h| h.thumb.clone());
        ui.set_page_title(s(page.header.as_ref().map_or("", |h| h.title.as_str())));
        ui.set_page_can_play(header_playable_tracks(&route, &page));
        let tint = header_thumb
            .as_deref()
            .and_then(|url| images::accent(url, header_edge))
            .unwrap_or_else(|| route_tint(&route));
        ui.set_accent(tint);
        let has_letters = !letter_index.is_empty();

        let more = page.more.is_some();
        let artist_target = artist_replay_target(&route, &page);
        let restore = self.state.borrow_mut().restore_scroll.take();
        // Shown again in place, the rows keep their model; any other page gets a new one,
        // as Slint's ListView keeps the old scroll through a reset.
        let in_place = restore.is_some() && self.rows_route.borrow().as_ref() == Some(&route);
        if !matches!(route, Route::Replay(_)) {
            self.dismiss_replay_range();
        }
        if !in_place {
            self.close_cast_picker();
        }
        if !in_place || artist_target.is_none() {
            crate::app::library::replay::clear_artist_replay_cache();
        }
        let cached_artist = if in_place && let Some((artist_id, artist_name)) = &artist_target {
            crate::app::library::replay::cached_artist_replay(&route, artist_id, artist_name)
        } else {
            None
        };
        let need_artist_replay = match (artist_target, cached_artist) {
            (Some(_), Some(Some(found))) => {
                let state = self.state.borrow();
                let extra = crate::app::library::replay::append_artist_replay_to_page(
                    &mut page,
                    &found,
                    &state.downloads,
                    &state.episodes,
                    &state.page_selected,
                    |id| state.download_failed_contains(id),
                );
                built.rows.extend(extra);
                None
            }
            (Some(_), Some(None)) => None,
            (Some((artist_id, artist_name)), None) => Some((route.clone(), artist_id, artist_name)),
            (None, _) => None,
        };
        {
            let mut state = self.state.borrow_mut();
            state.page = page;
            state.section_scroll_rows = section_scroll_rows;
            state.letter_index = letter_index;
        }
        let Built { rows, card_art, .. } = built;
        // A find over these rows filters them again; another page's ends it.
        if in_place {
            if !self.finding() {
                self.reset_row_art_state();
            }
            self.rows().set_vec(rows);
        } else {
            self.close_find();
            self.reset_row_art_state();
            let model = Rc::new(VecModel::from(rows));
            *self.rows.borrow_mut() = Rc::clone(&model);
            ui.set_rows(ModelRc::from(model));
        }
        ui.global::<ApiGlobal>()
            .set_letter_scroller(!self.finding() && has_letters);
        self.offer_edits();
        self.offer_find();
        ui.set_page_scroll(restore.unwrap_or(0.0));
        *self.rows_route.borrow_mut() = Some(route.clone());
        self.mark_pins();
        // A find's rows are the old page's until it runs again, and refreshes then.
        if !self.finding() {
            self.refresh_selection_on_show();
        }
        // A new model's first layout measures only its first row, the header,
        // and seeks by it; once real rows are measured, the same seek lands.
        if let Some(scroll) = restore.filter(|&s| !in_place && s != 0.0) {
            let weak = Rc::downgrade(self);
            slint::Timer::single_shot(RESEEK_AFTER, move || {
                if let Some(app) = weak.upgrade()
                    && app.state.borrow().page_generation == generation
                {
                    app.ui().set_page_scroll(scroll);
                }
            });
        }

        self.load_header_art(header_thumb, header_edge, generation);
        self.load_art(card_art, generation);
        let is_home = route.is_home();
        self.follow_more(route, generation, more, true);
        if let Some((artist_route, artist_id, artist_name)) = need_artist_replay {
            self.load_artist_replay(artist_route, artist_id, artist_name, generation);
        }
        if is_home {
            self.preload_home_shelves(generation, 0);
        }
    }

    /// Saves a Library section sort or Explore's "Your artists" toggle, skipping refetch when possible.
    pub(in crate::app) fn set_section_sort(self: &Rc<Self>, target: &str, index: usize) {
        if target == "explore-releases" {
            let choice = NewReleases::from_index(index as i32);
            if self.state.borrow().settings.new_releases == choice {
                return;
            }
            self.update_settings(|s| s.new_releases = choice);
            if choice == NewReleases::YourArtists {
                let generation = self.state.borrow().page_generation;
                self.ensure_explore_artists(generation);
            }
            self.reshow_page();
            return;
        }
        if target == LIST_TARGET {
            return self.set_list_sort(index);
        }
        let Some(list) = library_list_from_target(target) else {
            return;
        };
        let sorts = list.sorts();
        if index == sorts.len() {
            if self.state.borrow().route == Route::Library {
                return;
            }
            self.update_settings(|s| {
                if !s.library_reversed.remove(&list) {
                    s.library_reversed.insert(list);
                }
            });
            self.reshow_page();
            self.drain_if_needed();
            return;
        }
        let Some(&new_sort) = sorts.get(index) else {
            return;
        };
        let (old_sort, route, whole) = {
            let state = self.state.borrow();
            let old = state.settings.library_sort(list);
            let was_reversed = state.settings.library_reversed(list);
            if old == new_sort && !was_reversed {
                return;
            }
            let whole = state
                .page_cache
                .get(&state.route)
                .is_some_and(|(p, _)| section_complete(p, list.card_kind()));
            (old, state.route.clone(), whole)
        };
        self.update_settings(|s| {
            s.library_sorts.insert(list, new_sort);
            s.library_reversed.remove(&list);
        });
        // Switching to Title on a list already loaded whole sorts identically on this PC.
        let on_uploads = matches!(route, Route::Uploads(_));
        let server_changed = list.sorted_by_youtube(old_sort) != list.sorted_by_youtube(new_sort);
        let needs_refetch =
            !on_uploads && server_changed && (new_sort != LibrarySort::Title || !whole);
        if server_changed {
            let affected: &[Route] = if on_uploads {
                &[Route::Library, list.route()]
            } else if route == Route::Library {
                &[list.route()]
            } else {
                &[Route::Library]
            };
            for other in affected {
                let drop_other = new_sort != LibrarySort::Title
                    || self
                        .state
                        .borrow()
                        .page_cache
                        .get(other)
                        .is_some_and(|(p, _)| !section_complete(p, list.card_kind()));
                if drop_other {
                    self.forget_page(other);
                }
            }
        }
        if needs_refetch {
            self.forget_page(&route);
            self.navigate(route, false);
            return;
        }
        self.reshow_page();
        self.drain_if_needed();
    }

    /// Orders the open list by its allowed sorts, or past them reverses the current order.
    fn set_list_sort(self: &Rc<Self>, index: usize) {
        let (id, sorts, (by, reversed)) = {
            let state = self.state.borrow();
            let Some(id) = list_id(&state.route) else {
                return;
            };
            let sorts = list_sorts_for(&state.route);
            let order = list_order(&state.route, &state.settings).unwrap_or_default();
            (id.into_owned(), sorts, order)
        };
        let order = match sorts.get(index) {
            Some(&new) if new == by && !reversed => return,
            Some(&new) => (new, false),
            None if index == sorts.len() => (by, !reversed),
            None => return,
        };
        self.update_settings(|s| s.set_list_sort(&id, order.0, order.1));
        self.reshow_page();
        self.drain_if_needed();
    }

    /// Toggles oldest-first ordering for the open podcast show.
    pub(in crate::app) fn toggle_podcast_order(self: &Rc<Self>) {
        let id = match &self.state.borrow().route {
            Route::Podcast(id) => id.clone(),
            _ => return,
        };
        self.update_settings(|s| {
            if !s.oldest_first_shows.remove(&id) {
                s.oldest_first_shows.insert(id);
            }
        });
        self.reshow_page();
        self.drain_if_needed();
    }

    /// Toggles hiding listened episodes on podcast show pages.
    pub(in crate::app) fn toggle_hide_listened(self: &Rc<Self>) {
        self.update_settings(|s| s.hides_listened = !s.hides_listened);
        self.reshow_page();
    }

    /// Smoothly scrolls `PageView` to the Library section targeted by nav chip `chip_index`.
    pub(in crate::app) fn jump_to_section(&self, chip_index: usize) {
        let target_row = {
            let state = self.state.borrow();
            let Some(&row) = state.section_scroll_rows.get(chip_index) else {
                return;
            };
            row
        };
        let ui = self.ui();
        let inner = page_inner_width(&ui);
        let rows_global = ui.global::<Rows>();
        let rows = self.rows();
        let mut y = 0.0f32;
        for i in 0..target_row.min(rows.row_count()) {
            if let Some(row) = rows.row_data(i) {
                y += rows_global.invoke_height(row, inner);
            }
        }
        let jump = ui.global::<PageJump>();
        jump.set_target_y(-y);
        jump.set_seq(jump.get_seq().wrapping_add(1));
    }

    /// Maps scrollbar drag `fraction` (0..=1) to the active letter HUD character.
    pub(in crate::app) fn scroll_letter_at(&self, fraction: f32) -> SharedString {
        let state = self.state.borrow();
        let len = state.letter_index.len();
        if len == 0 {
            return SharedString::new();
        }
        let clamped = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let idx = ((clamped * (len - 1) as f32).round() as usize).min(len - 1);
        let mut buf = [0u8; 4];
        SharedString::from(state.letter_index[idx].encode_utf8(&mut buf) as &str)
    }

    /// Clears page multi-select state and hides the selection action bar.
    pub(in crate::app) fn clear_page_selection(&self) {
        let had = {
            let mut state = self.state.borrow_mut();
            let had = !state.page_selected.is_empty();
            state.page_selected.clear();
            state.page_select_anchor = None;
            had
        };
        if had {
            self.refresh_page_selection_ui();
        } else {
            let ui = self.ui();
            let sel = ui.global::<PageSelection>();
            sel.set_active(false);
            sel.set_count(0);
            sel.set_can_remove(false);
            sel.set_can_download(false);
            sel.set_can_save(false);
            sel.set_all_downloaded(false);
            sel.set_all_selected(false);
        }
    }

    /// Syncs `TrackItem.selected` across the page's and a find's rows and updates the
    /// `PageSelection` action bar.
    pub(in crate::app) fn refresh_page_selection_ui(&self) {
        let mut models = Vec::with_capacity(2);
        models.push(self.rows());
        if let Some(found) = self.find_rows.borrow().clone() {
            models.push(found);
        }
        let (
            row_updates,
            shelf_updates,
            active,
            count,
            can_remove,
            can_download,
            can_save,
            all_downloaded,
            all_selected,
        ) = {
            let state = self.state.borrow();
            let mut row_updates = Vec::new();
            let mut shelf_updates = Vec::new();
            // Over what's on show (a find's rows while finding), as Select all takes.
            let (mut any_shown, mut all_selected) = (false, true);

            for (m, rows) in models.iter().enumerate() {
                let shown = m == models.len() - 1;
                for i in 0..rows.row_count() {
                    let Some(mut row) = rows.row_data(i) else {
                        continue;
                    };
                    if row.section < 0 {
                        continue;
                    }
                    match row.kind {
                        RowKind::Track => {
                            let track = match state.page.sections.get(row.section as usize) {
                                Some(Section::Tracks { tracks, .. }) => {
                                    tracks.get(row.index as usize)
                                }
                                _ => None,
                            };
                            let selected = track
                                .is_some_and(|t| state.page_selected.contains(track_select_key(t)));
                            if shown && track.is_some() {
                                any_shown = true;
                                all_selected &= selected;
                            }
                            if row.track.selected != selected {
                                row.track.selected = selected;
                                row_updates.push((Rc::clone(rows), i, row));
                            }
                        }
                        RowKind::Songs => {
                            if let Some(Section::Tracks { tracks, .. }) =
                                state.page.sections.get(row.section as usize)
                            {
                                for j in 0..row.tracks.row_count() {
                                    let Some(mut item) = row.tracks.row_data(j) else {
                                        continue;
                                    };
                                    let track = tracks.get(j);
                                    let selected = track.is_some_and(|t| {
                                        state.page_selected.contains(track_select_key(t))
                                    });
                                    if shown && track.is_some() {
                                        any_shown = true;
                                        all_selected &= selected;
                                    }
                                    if item.selected != selected {
                                        item.selected = selected;
                                        shelf_updates.push((row.tracks.clone(), j, item));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            let mut count = 0usize;
            let mut downloadable = 0usize;
            let mut downloaded = 0usize;
            let mut can_save = false;
            let mut in_section_zero = false;
            if !state.page_selected.is_empty() {
                let mut seen: HashSet<&str> = HashSet::with_capacity(state.page_selected.len());
                for (sec_idx, section) in state.page.sections.iter().enumerate() {
                    if let Section::Tracks { tracks, .. } = section {
                        for track in tracks {
                            let key = track_select_key(track);
                            if state.page_selected.contains(key) && seen.insert(key) {
                                count += 1;
                                if sec_idx == 0 {
                                    in_section_zero = true;
                                }
                                if api::is_video_id(&track.id) {
                                    downloadable += 1;
                                    if state.downloads.contains(&track.id) {
                                        downloaded += 1;
                                    }
                                }
                                let saveable = if state.signed_in {
                                    api::is_video_id(&track.id)
                                } else {
                                    !track.id.is_empty() && !track.is_episode()
                                };
                                can_save |= saveable;
                            }
                        }
                    }
                }
            }
            let own_playlist = state.signed_in
                && state.page.more.is_none()
                && state.page.header.as_ref().is_some_and(|h| h.editable);
            let local_playlist = matches!(state.route, Route::LocalPlaylist(_));
            let active = count > 0;
            let can_remove = active && in_section_zero && (own_playlist || local_playlist);
            let can_download = downloadable > 0;
            let all_downloaded = can_download && downloaded == downloadable;
            (
                row_updates,
                shelf_updates,
                active,
                count as i32,
                can_remove,
                can_download,
                can_save,
                all_downloaded,
                any_shown && all_selected,
            )
        };

        for (rows, i, row) in row_updates {
            rows.set_row_data(i, row);
        }
        for (model, j, item) in shelf_updates {
            model.set_row_data(j, item);
        }
        let ui = self.ui();
        let sel = ui.global::<PageSelection>();
        sel.set_active(active);
        sel.set_count(count);
        sel.set_can_remove(can_remove);
        sel.set_can_download(can_download);
        sel.set_can_save(can_save);
        sel.set_all_downloaded(all_downloaded);
        sel.set_all_selected(all_selected);
    }

    fn load_header_art(self: &Rc<Self>, thumb: Option<String>, edge: u32, generation: u64) {
        // Only called with an image, so with a URL.
        let url = thumb.clone().unwrap_or_default();
        self.load_image_while(thumb, edge, on_page(generation), move |app, image| {
            // Shown again while the next page loads, the old one's header is
            // reloaded under the new page's generation.
            let shown = app
                .state
                .borrow()
                .page
                .header
                .as_ref()
                .and_then(|h| h.thumb.clone());
            let ui = app.ui();
            if !on_page(generation)(app)
                || ui.get_page_loading()
                || !ui.get_page_error().is_empty()
                || shown.as_deref() != Some(url.as_str())
            {
                return;
            }
            if let Some(color) = images::accent(&url, edge) {
                ui.set_accent(color);
            }
            if app.find_row(RowKind::Header).is_some() {
                let hdr = ui.global::<PageHeaderState>();
                hdr.set_art(image);
                hdr.set_backdrop(images::backdrop(&url, edge).unwrap_or_default());
            }
        });
    }

    // Resumes any missing header, eager top-card, and visible lazy artwork once a hidden window returns.
    pub(in crate::app) fn load_page_art(self: &Rc<Self>) {
        let ui = self.ui();
        if ui.get_page_loading() || !ui.get_page_error().is_empty() {
            return;
        }
        let (generation, thumb, edge) = {
            let state = self.state.borrow();
            let header = state.page.header.as_ref();
            let thumb = header.and_then(|h| h.thumb.clone());
            (state.page_generation, thumb, header_edge(header))
        };
        LAZY_ART.with_borrow_mut(LazyArtState::clear_requested_all);
        let mut card_art = Vec::new();
        {
            let state = self.state.borrow();
            for row in self.displayed_rows().iter() {
                if row.section < 0
                    || row.lazy_art
                    || row.cards.row_count() == 0
                    || matches!(row.kind, RowKind::Chips | RowKind::Tiles)
                {
                    continue;
                }
                if let Some(Section::Cards { cards, layout, .. }) =
                    state.page.sections.get(row.section as usize)
                {
                    let n = row.cards.row_count().min(cards.len());
                    let urls: Vec<Option<String>> = card_thumbs(&cards[..n])
                        .into_iter()
                        .enumerate()
                        .map(|(i, url)| {
                            row.cards
                                .row_data(i)
                                .is_none_or(|c| c.art.size().width == 0)
                                .then_some(url)
                                .flatten()
                        })
                        .collect();
                    if urls.iter().any(Option::is_some) {
                        card_art.push((
                            row.cards,
                            urls,
                            row_card_edge(row.kind, row.compact_grid, layout),
                        ));
                    }
                }
            }
        }
        let hdr = ui.global::<PageHeaderState>();
        let needs_header = thumb.is_some()
            && (hdr.get_art().size().width == 0
                || (edge == images::HEADER && hdr.get_backdrop().size().width == 0));
        if needs_header {
            self.load_header_art(thumb, edge, generation);
        }
        self.load_art(card_art, generation);
        self.load_grids();
    }

    /// Shows Library's Pinned row as the pins now are, in place, so the rest
    /// of the page keeps its rows and where it is scrolled.
    pub(in crate::app) fn show_pins(self: &Rc<Self>) {
        if self.rows_route.borrow().as_ref() != Some(&Route::Library)
            || !self.state.borrow().signed_in
        {
            return;
        }
        let mut built = Built::new(&Route::Library);
        {
            let state = self.state.borrow();
            built.pins(&state, &state.page.sections);
        }
        let rows = self.rows();
        let start = usize::from(
            rows.row_data(0)
                .is_some_and(|r| r.kind == RowKind::NavChips),
        );
        let old = (start..rows.row_count())
            .take_while(|&i| rows.row_data(i).is_some_and(|r| r.section == PINNED))
            .count();
        let new = built.rows.len();
        let finding = self.finding();
        if old == new && new > 0 {
            // The same title and a carousel, so nothing moves.
            if let Some(carousel) = built.rows.pop() {
                let pin_row = start + new - 1;
                rows.set_row_data(pin_row, carousel);
                if finding {
                    self.offer_find();
                } else {
                    LAZY_ART.with_borrow_mut(|lazy| lazy.clear_row_tracking(pin_row));
                    self.load_grid(pin_row);
                }
            }
        } else if old != new {
            // Slint keeps rows on screen still through rows changed above them, so only
            // while the page's first row shows, and no find filters it, does the page scroll.
            let ui = self.ui();
            let scroll = ui.get_page_scroll();
            let height = |row: RowItem| ui.global::<Rows>().invoke_height(row, 0.0);
            let first_shown = !finding && rows.row_data(0).is_some_and(|r| -scroll < height(r));
            let added: f32 = built.rows.iter().cloned().map(height).sum();
            for _ in 0..old {
                rows.remove(start);
            }
            for (i, row) in built.rows.into_iter().enumerate() {
                rows.insert(start + i, row);
            }
            if start == 1
                && let Some(mut nav_row) = rows.row_data(0)
            {
                let (chips, scroll_rows) = build_nav_chips(
                    (1..rows.row_count()).filter_map(|i| Some((i, rows.row_data(i)?))),
                );
                nav_row.cards = ModelRc::new(VecModel::from(chips));
                rows.set_row_data(0, nav_row);
                self.state.borrow_mut().section_scroll_rows = scroll_rows;
            }
            if finding {
                self.offer_find();
                return;
            }
            if let Some(scroll) = pins_scroll(first_shown, scroll, added) {
                ui.set_page_scroll(scroll);
            }
            // Drop removed pin-row ranges and shift rows below them to their new indices.
            let moved = (self.grid_lines.take().into_iter())
                .filter_map(|(row, lines)| Some((remap_row_index(row, start, old, new)?, lines)))
                .collect();
            *self.grid_lines.borrow_mut() = moved;
            LAZY_ART.with_borrow_mut(|lazy| lazy.remap_rows(start, old, new));
            self.load_grids();
        }
    }

    pub(in crate::app) fn find_row(&self, kind: RowKind) -> Option<usize> {
        (0..self.rows().row_count())
            .find(|&i| self.rows().row_data(i).is_some_and(|r| r.kind == kind))
    }

    // Loads eager non-lazy card artwork (such as search's single TopResult card).
    fn load_art(self: &Rc<Self>, cards: Vec<ModelArt<CardItem>>, generation: u64) {
        for (model, urls, edge) in cards {
            for (i, url) in urls.into_iter().enumerate() {
                let model = model.clone();
                self.load_image_while(url, edge, on_page(generation), move |app, image| {
                    if on_page(generation)(app)
                        && let Some(mut item) = model.row_data(i)
                    {
                        item.art = image;
                        model.set_row_data(i, item);
                    }
                });
            }
        }
    }

    /// Before the rows shown are swapped, so no bitmap stays tracked for a row that went.
    pub(super) fn reset_row_art_state(&self) {
        let rows = self.displayed_rows();
        for (row, slots) in LAZY_ART.with_borrow_mut(LazyArtState::clear_all) {
            if let Some(item) = rows.row_data(row) {
                clear_row_indices(&item, loaded_indices(slots));
            }
        }
        self.row_art.reset();
        self.grid_lines.borrow_mut().clear();
    }

    /// Loads the artwork of track row `row`, asked for by the row once on
    /// screen, and the page's next step should the row near its end.
    pub(in crate::app) fn load_row_art(self: &Rc<Self>, row: usize) {
        self.more_near(row);
        let rows = self.displayed_rows();
        let Some(item) = rows
            .row_data(row)
            .filter(|r| r.kind == RowKind::Track && r.track.art.size().width == 0)
        else {
            return;
        };
        let (url, on_page) = {
            let state = self.state.borrow();
            let url = match state.page.sections.get(item.section as usize) {
                Some(Section::Tracks { tracks, .. }) => tracks
                    .get(item.index as usize)
                    .and_then(|t| t.thumb.clone()),
                _ => None,
            };
            (url, on_page(state.page_generation))
        };
        let id = item.track.id;
        let expected_rows = Rc::clone(&rows);
        let apply_rows = Rc::clone(&rows);
        self.load_row_image(
            url,
            row,
            |app| &app.row_art,
            move |app| {
                on_page(app)
                    && Rc::ptr_eq(&app.displayed_rows(), &expected_rows)
                    && expected_rows
                        .row_data(row)
                        .is_some_and(|r| r.track.id == id && r.track.art.size().width == 0)
            },
            move |_, image| {
                if let Some(mut item) = apply_rows.row_data(row) {
                    item.track.art = image;
                    apply_rows.set_row_data(row, item);
                }
            },
            |app, row| {
                let rows = app.displayed_rows();
                if let Some(mut item) = rows
                    .row_data(row)
                    .filter(|r| r.kind == RowKind::Track && r.track.art.size().width > 0)
                {
                    item.track.art = Image::default();
                    rows.set_row_data(row, item);
                }
            },
        );
    }

    fn grid_generation(&self) -> (u64, u64) {
        (
            self.state.borrow().page_generation,
            LAZY_ART.with_borrow(|lazy| lazy.generation),
        )
    }

    pub(in crate::app) fn on_grid_lines(self: &Rc<Self>, row: i32, first: i32, end: i32) {
        if row == SIDEBAR_ROW {
            if let Ok(index) = usize::try_from(first) {
                self.on_sidebar_art(index);
            }
            return;
        }
        let [row, first, end] = [row, first, end].map(|n| usize::try_from(n).unwrap_or(0));
        if first >= end {
            let had = self.grid_lines.borrow_mut().remove(&row).is_some();
            if !had && !LAZY_ART.with_borrow(|lazy| lazy.has_row(row)) {
                return;
            }
            let generation = self.grid_generation();
            let app = Rc::clone(self);
            slint::Timer::single_shot(Duration::ZERO, move || {
                if app.grid_generation() != generation {
                    return;
                }
                if !app.grid_lines.borrow().contains_key(&row) {
                    app.clear_lazy_row(row);
                }
            });
            return;
        }
        let was = self.grid_lines.borrow_mut().insert(row, (first, end));
        // `first` and `end` often say the same change twice.
        if was == Some((first, end)) {
            return;
        }
        // Said during Slint's layout pass, so the model is changed once it ends.
        let generation = self.grid_generation();
        let app = Rc::clone(self);
        slint::Timer::single_shot(Duration::ZERO, move || {
            if app.grid_generation() != generation {
                return;
            }
            app.load_grid(row);
            app.more_near_grid(row, end);
        });
    }

    fn clear_lazy_row(&self, row: usize) {
        let cleared = LAZY_ART.with_borrow_mut(|lazy| lazy.drop_row(row));
        if !cleared.is_empty()
            && let Some(item) = self.displayed_rows().row_data(row)
        {
            clear_row_indices(&item, cleared);
        }
    }

    fn load_grids(self: &Rc<Self>) {
        let rows: Vec<usize> = self.grid_lines.borrow().keys().copied().collect();
        for row in rows {
            self.load_grid(row);
        }
    }

    fn load_lazy_entries(self: &Rc<Self>, row: usize, edge: u32, wanted: Vec<LazyEntry>) {
        let generation = self.state.borrow().page_generation;
        for LazyEntry {
            index: i,
            ticket,
            id,
            url,
        } in wanted
        {
            // Tickets are never reused, even across row resets on the same page.
            let current = move |app: &Rc<Self>| {
                app.state.borrow().page_generation == generation
                    && LAZY_ART.with_borrow(|lazy| lazy.current(row, i, ticket))
            };
            let in_range = move |app: &Rc<Self>| {
                !app.art_hidden.get()
                    && app
                        .grid_lines
                        .borrow()
                        .get(&row)
                        .is_some_and(|&(first, end)| grid_keeps(first, end).contains(&i))
            };
            let finish = move |app: &Rc<Self>, image: Option<Image>| {
                if !current(app) {
                    return;
                }
                if let Some(image) = image
                    && in_range(app)
                    && let Some(item) = app.displayed_rows().row_data(row)
                    && set_lazy_art(&item, i, &id, image)
                {
                    LAZY_ART.with_borrow_mut(|lazy| lazy.mark_populated(row, i));
                } else {
                    LAZY_ART.with_borrow_mut(|lazy| lazy.clear_requested(row, i));
                }
            };
            if let Some(image) = images::cached(&url, edge) {
                finish(self, Some(image));
                continue;
            }
            let weak = Rc::downgrade(self);
            let rt = self.rt.clone();
            let _ = slint::spawn_local(async move {
                let image = images::load_lazy(
                    &rt,
                    &url,
                    edge,
                    || {
                        weak.upgrade()
                            .is_some_and(|app| current(&app) && in_range(&app))
                    },
                    || LAZY_ART.with_borrow_mut(|lazy| lazy.arm_retry(row, i, ticket)),
                )
                .await;
                if let Some(app) = weak.upgrade() {
                    finish(&app, image);
                }
            });
        }
    }

    // Loads visible art for a lazy row, releases off-range items, and evicts off-screen rows.
    fn load_grid(self: &Rc<Self>, row: usize) {
        if self.art_hidden.get() {
            return;
        }
        let Some((first, end)) = self.grid_lines.borrow().get(&row).copied() else {
            return;
        };
        let rows_model = self.displayed_rows();
        let Some(item) = rows_model.row_data(row).filter(|r| r.lazy_art) else {
            return;
        };
        let keeps = grid_keeps(first, end);
        let is_songs = item.kind == RowKind::Songs;
        let count = if is_songs {
            item.tracks.row_count()
        } else {
            item.cards.row_count()
        };
        let stale = LAZY_ART.with_borrow_mut(|lazy| lazy.prune_row(row, &keeps, count));
        clear_row_indices(&item, stale);
        if keeps.is_empty() {
            self.grid_lines.borrow_mut().remove(&row);
            self.clear_lazy_row(row);
            return;
        }
        let ui = self.ui();
        let (_, view_h) = page_viewport(&ui);
        let cap = max_lazy_rows(view_h);
        let evicted = {
            let lines = self.grid_lines.borrow();
            LAZY_ART.with_borrow_mut(|lazy| {
                lazy.touch_and_evict(row, cap, |old| {
                    lines.contains_key(&old) && old.abs_diff(row) <= cap * 2
                })
            })
        };
        if !evicted.is_empty() {
            {
                let mut lines = self.grid_lines.borrow_mut();
                for (old_row, _) in &evicted {
                    lines.remove(old_row);
                }
            }
            for (old_row, indices) in evicted {
                if let Some(old_item) = rows_model.row_data(old_row) {
                    clear_row_indices(&old_item, indices);
                }
            }
        }
        let requests = LAZY_ART.with_borrow_mut(|lazy| {
            lazy.shelf_requests(&self.state.borrow(), row, &item, first..end.min(count))
        });
        if let Some((edge, wanted)) = requests {
            self.load_lazy_entries(row, edge, wanted);
        }
    }

    // Gently pre-warms Home shelves' visible covers before scrolling so first scroll stays smooth.
    fn preload_home_shelves(self: &Rc<Self>, generation: u64, from_row: usize) {
        if !on_page(generation)(self) {
            return;
        }
        let weak = Rc::downgrade(self);
        let delay = if from_row == 0 {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(30)
        };
        slint::Timer::single_shot(delay, move || {
            let Some(app) = weak.upgrade() else { return };
            if !on_page(generation)(&app) || !app.state.borrow().route.is_home() {
                return;
            }
            let ui = app.ui();
            let (_, view_h) = page_viewport(&ui);
            let cap = max_lazy_rows(view_h);
            let loaded_rows = LAZY_ART.with_borrow(|lazy| lazy.order.len());
            if loaded_rows >= cap {
                return;
            }
            let inner = page_inner_width(&ui);
            let rows = app.rows();
            let total = rows.row_count();
            for r in from_row..total {
                let Some(item) = rows.row_data(r).filter(|row| row.lazy_art) else {
                    continue;
                };
                let end = match item.kind {
                    RowKind::Carousel => {
                        let count = item.cards.row_count();
                        (((inner / 192.0).ceil() as usize) + 2).min(count)
                    }
                    RowKind::Songs => {
                        let count = item.tracks.row_count();
                        let shown = ((inner + 16.0) / 356.0).floor().max(1.0) as usize;
                        ((shown + 1) * 4).min(count)
                    }
                    _ => continue,
                };
                if end == 0 {
                    continue;
                }
                let inserted = {
                    let mut lines = app.grid_lines.borrow_mut();
                    if let std::collections::hash_map::Entry::Vacant(e) = lines.entry(r) {
                        e.insert((0, end));
                        true
                    } else {
                        false
                    }
                };
                if inserted {
                    app.load_grid(r);
                    if r + 1 < total {
                        app.preload_home_shelves(generation, r + 1);
                    }
                    return;
                }
            }
        });
    }

    /// Unpauses and drains remaining batches when a sort or find requires the full list.
    pub(super) fn drain_if_needed(self: &Rc<Self>) {
        let finding = self.finding();
        let next = {
            let mut state = self.state.borrow_mut();
            if state.page.more.is_some()
                && state.more_paused == Some(state.page_generation)
                && (finding || {
                    let wanted = wants_local_order(&state.route, &state.settings);
                    needs_full_page_for(&state.route, &state.page, wanted)
                })
            {
                state.more_paused = None;
                Some((state.route.clone(), state.page_generation))
            } else {
                None
            }
        };
        if let Some((route, generation)) = next {
            self.ui().global::<ApiGlobal>().set_more_paused(false);
            self.complete_page(route, generation);
        }
    }

    /// Fetches the page's next step if it has one, or waits for its rows to
    /// near the end should it page on scroll.
    fn follow_more(self: &Rc<Self>, route: Route, generation: u64, more: bool, auto_fill: bool) {
        // A find drains the list, but a failed step still waits for the next ask.
        let paused = !(auto_fill && self.finding()) && {
            let state = self.state.borrow();
            should_pause_more(&route, &state.page, &state.settings, more, auto_fill)
        };
        // Kept through each step, so a failed one waits for the next ask.
        self.ui().global::<ApiGlobal>().set_more_paused(paused);
        self.state.borrow_mut().more_paused = paused.then_some(generation);
        if more && !paused {
            self.complete_page(route, generation);
        }
    }

    /// Fetches the paused page's next step once row `row`, on screen, is
    /// within `MORE_AHEAD` of its end; hidden, the row is held and asks again.
    fn more_near(self: &Rc<Self>, row: usize) {
        if self.art_hidden.get() {
            return;
        }
        let (route, generation) = {
            let mut state = self.state.borrow_mut();
            if state.more_paused != Some(state.page_generation)
                || row + MORE_AHEAD < self.displayed_rows().row_count()
            {
                return;
            }
            state.more_paused = None;
            (state.route.clone(), state.page_generation)
        };
        self.complete_page(route, generation);
    }

    /// Fetches the paused card grid's next step once `end` reaches the loaded card count.
    fn more_near_grid(self: &Rc<Self>, row: usize, end: usize) {
        if self.art_hidden.get() {
            return;
        }
        let Some(count) = self
            .displayed_rows()
            .row_data(row)
            .filter(|r| matches!(r.kind, RowKind::Grid | RowKind::CardList))
            .map(|r| r.cards.row_count())
        else {
            return;
        };
        if count == 0 || end < count {
            return;
        }
        let (route, generation) = {
            let mut state = self.state.borrow_mut();
            if state.more_paused != Some(state.page_generation) {
                return;
            }
            state.more_paused = None;
            (state.route.clone(), state.page_generation)
        };
        self.complete_page(route, generation);
    }

    /// Fetches one step of `Page.more`; the next follows once it is on screen.
    fn complete_page(self: &Rc<Self>, route: Route, generation: u64) {
        let (ahead, page, account, edits, taken_version, first_version) = {
            let state = self.state.borrow();
            let edits = state.page_edits.get(&route).copied();
            let cached = state.page_cache.get(&route);
            let first_version = cached.map(|(_, s)| s.first_version);
            let ahead = cached_ahead(
                &state,
                &route,
                first_version,
                state.page.more.as_ref(),
                true,
            );
            // Step from the raw cached copy so display filters/sorts never leak into continuations.
            let page = if ahead.is_some() {
                Page::default()
            } else {
                match cached {
                    Some((page, _)) => (**page).clone(),
                    None => {
                        let mut page = (*state.page).clone();
                        if matches!(state.route, Route::Artist(_)) {
                            crate::app::library::replay::strip_artist_replay_sections(
                                &mut page.sections,
                            );
                        }
                        page
                    }
                }
            };
            (
                ahead,
                page,
                state.account,
                edits,
                cached.map(|(_, s)| s.version),
                first_version,
            )
        };
        if let Some(latest) = ahead {
            self.extend_page(latest, route, generation, true);
            return;
        }
        let asked_more = page.more.clone();
        let shown = page.sections.len();
        let api = self.api.clone();
        self.spawn(
            // A `Result`, so a step that panics still reaches `done`.
            async move { Ok(api.complete(page).await) },
            move |app, result: api::Result<(Page, bool)>| {
                let Ok((mut page, whole)) = result else {
                    // Paused for the step, the list asks again as it next nears its end.
                    let mut state = app.state.borrow_mut();
                    if route.pages_on_scroll() && state.page_generation == generation {
                        state.more_paused = Some(generation);
                    }
                    return;
                };
                // Signed in or out meanwhile: the page belongs to the last account.
                if app.state.borrow().account != account {
                    return;
                }
                let current = app.state.borrow().page_generation == generation;
                {
                    let state = app.state.borrow();
                    let live = if current {
                        Some(state.page.as_ref())
                    } else {
                        state
                            .page_cache
                            .get(&route)
                            .map(|(cached, _)| cached.as_ref())
                    };
                    keep_library_state(&mut page, live);
                }
                let mut page = Rc::new(page);
                let mut whole = whole;
                if route == Route::Home {
                    if current {
                        app.complete_home(&page, shown, whole);
                    }
                } else {
                    // Another reader or the queue may already have advanced the cache past this step.
                    let mut state = app.state.borrow_mut();
                    let edited = state.page_edits.get(&route).copied() != edits;
                    let matches = !edited
                        && state.page_cache.get(&route).is_some_and(|(cached, stamp)| {
                            Some(stamp.first_version) == first_version
                                && Some(stamp.version) == taken_version
                                && same_more(cached.more.as_ref(), asked_more.as_ref())
                        });
                    if matches {
                        if !whole && page.more.is_none() {
                            drop(state);
                            // Cut short, it would play and show as whole; the next visit asks again.
                            app.forget_page(&route);
                        } else if whole {
                            let next_version = state.page_stamp_seq + 1;
                            if let Some((cached, stamp)) = state.page_cache.get_mut(&route) {
                                *cached = Rc::clone(&page);
                                stamp.version = next_version;
                                state.page_stamp_seq = next_version;
                            }
                            drop(state);
                            if page.more.is_none() {
                                app.keep_on_disk(&route);
                            }
                        } else {
                            drop(state);
                        }
                    } else {
                        let latest =
                            cached_ahead(&state, &route, first_version, asked_more.as_ref(), true);
                        drop(state);
                        if let Some(latest) = latest {
                            page = latest;
                            whole = true;
                        } else if !whole && page.more.is_none() && !edited {
                            app.forget_page(&route);
                        }
                    }
                }
                if current {
                    app.extend_page(page, route, generation, whole);
                }
            },
        );
    }

    /// Cache the original Listen again order and leave failed requests uncached for the next visit.
    fn complete_home(self: &Rc<Self>, page: &Page, shown: usize, whole: bool) {
        let saved = {
            let mut state = self.state.borrow_mut();
            if !whole {
                state.page_cache.remove(&Route::Home);
                return;
            }
            let Some((cached, _)) = state.page_cache.get_mut(&Route::Home) else {
                return;
            };
            let home = Rc::make_mut(cached);
            home.sections
                .extend(page.sections.iter().skip(shown).cloned());
            home.more.clone_from(&page.more);
            home.more.is_none().then(|| Rc::clone(cached))
        };
        if let Some(saved) = saved {
            self.save_home(&saved);
        }
    }

    /// Shows tracks or cards added to the shown sections, re-applying whole-list sorts and
    /// HUD indices cleanly once a page finishes loading.
    fn extend_page(
        self: &Rc<Self>,
        raw_page: Rc<Page>,
        route: Route,
        generation: u64,
        whole: bool,
    ) {
        // Whole-list sorting needs a redraw. Unsorted playlists can append without losing artwork.
        let redraw_when_whole = raw_page.more.is_none() && {
            let state = self.state.borrow();
            let shown_items = state.page.sections.first().map_or(0, Section::item_count);
            let sorts = || {
                sorts_locally(
                    &route,
                    &raw_page,
                    wants_local_order(&route, &state.settings),
                )
            };
            match route {
                Route::Library
                | Route::LibraryPlaylists
                | Route::LibraryAlbums
                | Route::LibraryArtists
                | Route::LibrarySongs
                | Route::LibraryPodcasts
                | Route::Uploads(UploadList::Albums) => true,
                Route::Podcast(_) => {
                    sorts()
                        || state.settings.hides_listened
                        || shown_items == 0
                        || podcast_can_sort_oldest(&state.page)
                            != podcast_can_sort_oldest(&raw_page)
                }
                _ if list_id(&route).is_some() => sorts() || shown_items <= 1,
                _ => false,
            }
        };
        if redraw_when_whole {
            self.prepare_reshow();
            self.show_page(raw_page);
            return;
        }

        let transformed = transform_page(&self.state.borrow(), raw_page);
        let page = transformed.page;

        let (shown_tracks, shown_sections, grown) = {
            let state = self.state.borrow();
            let tracks = match state.page.sections.first() {
                Some(Section::Tracks { tracks, .. }) => tracks.len(),
                _ => 0,
            };
            // Each card list that changed, with how many it showed, or none if
            // its cards moved (sorted, or unsorted again).
            let grown: Vec<(usize, Option<usize>)> = state
                .page
                .sections
                .iter()
                .zip(&page.sections)
                .enumerate()
                .filter_map(|(i, sections)| match sections {
                    (Section::Cards { cards: old, .. }, Section::Cards { cards: new, .. })
                        if old != new =>
                    {
                        Some((i, new.starts_with(old).then_some(old.len())))
                    }
                    _ => None,
                })
                .collect();
            (tracks, state.page.sections.len(), grown)
        };

        let (lazy_rows, mut added) = self.grow_cards(&route, &page.sections, grown, generation);

        if let Some(Section::Tracks {
            tracks, numbered, ..
        }) = page.sections.first()
            && tracks.len() > shown_tracks
            && shown_sections > 0
            && let Some(last_row) = (0..self.rows().row_count()).rev().find(|&i| {
                self.rows()
                    .row_data(i)
                    .is_some_and(|r| r.kind == RowKind::Track && r.section == 0)
            })
        {
            let new_rows: Vec<RowItem> = {
                let state = self.state.borrow();
                tracks
                    .iter()
                    .enumerate()
                    .skip(shown_tracks)
                    .map(|(index, track)| {
                        track_row_for(track, index, *numbered, 0, &state, false, false)
                    })
                    .collect()
            };
            let model = self.rows();
            let at = last_row + 1;
            // Usually the list's end, where one extend beats a shift and notify per row.
            if at == model.row_count() {
                model.extend(new_rows);
            } else {
                for (offset, row) in new_rows.into_iter().enumerate() {
                    model.insert(at + offset, row);
                }
            }
        }

        if page.sections.len() > shown_sections {
            let Built { rows, card_art, .. } =
                Built::appended_sections(&route, &self.state.borrow(), &page, shown_sections);
            added.extend(rows.iter().map(|r| (r.cards.clone(), 0)));
            self.rows().extend(rows);
            self.load_art(card_art, generation);
        }

        let is_home = route.is_home();
        let more_sections = page.sections.len() > shown_sections;
        let more = page.more.is_some();
        self.state.borrow_mut().page = page;
        self.refresh_selection_on_show();
        let finding = self.finding();
        // Once the page holds their cards' artwork; a find shows other rows meanwhile.
        if !finding {
            for &row in &lazy_rows {
                self.load_grid(row);
            }
        }
        self.mark_cards(added.into_iter());
        self.header_changed();
        self.follow_more(route, generation, more, whole);
        if is_home && more_sections {
            self.preload_home_shelves(generation, 0);
        }
        if more && !finding {
            for row in lazy_rows {
                let line = self.grid_lines.borrow().get(&row).copied();
                if let Some((_, end)) = line {
                    self.more_near_grid(row, end);
                }
            }
        }
    }

    /// Shows `grown`'s sections' cards past how many each showed (none: afresh);
    /// returns the lazy grids' rows and each model's first new card.
    fn grow_cards(
        self: &Rc<Self>,
        route: &Route,
        sections: &[Section],
        grown: Vec<(usize, Option<usize>)>,
        generation: u64,
    ) -> (Vec<usize>, Vec<(ModelRc<CardItem>, usize)>) {
        let preview_cap = if *route == Route::Library {
            match self.state.borrow().settings.library_layout {
                LibraryLayout::Compact => Some(PREVIEW_COMPACT),
                LibraryLayout::List => Some(PREVIEW_LIST),
                LibraryLayout::Grid => None,
            }
        } else {
            None
        };
        let (mut lazy_rows, mut added) = (Vec::new(), Vec::new());
        for (i, shown) in grown {
            let Section::Cards { cards, layout, .. } = &sections[i] else {
                continue;
            };
            let slice = match preview_cap {
                Some(cap) if cards.len() > cap => &cards[..cap],
                _ => cards.as_slice(),
            };
            let Some((at, mut row)) = (0..self.rows().row_count()).find_map(|r| {
                let row = self.rows().row_data(r)?;
                (row.section == i as i32 && row.cards.row_count() > 0).then_some((r, row))
            }) else {
                continue;
            };
            let lazy = is_lazy(row.kind);
            let edge = row_card_edge(row.kind, row.compact_grid, layout);
            let needs_art = !matches!(row.kind, RowKind::Chips | RowKind::Tiles);
            let mut changed = row.lazy_art != lazy;
            row.lazy_art = lazy;
            // Grown in place, so the cards shown and what lies below stay put.
            let mut from = 0;
            if !changed
                && let Some(shown) = shown.filter(|&shown| shown <= slice.len())
                && let Some(model) = row.cards.as_any().downcast_ref::<VecModel<CardItem>>()
            {
                model.extend(
                    slice[shown..]
                        .iter()
                        .map(|c| section_card(c, edge, lazy || !needs_art, false)),
                );
                from = shown;
            } else {
                row.cards = card_model(slice, edge, lazy || !needs_art, false);
                changed = true;
            }
            let model = row.cards.clone();
            added.push((model.clone(), from));
            if changed {
                self.rows().set_row_data(at, row);
                if lazy {
                    LAZY_ART.with_borrow_mut(|lazy| lazy.clear_row_tracking(at));
                }
            }
            if lazy {
                lazy_rows.push(at);
            } else if needs_art {
                // Those shown have theirs.
                let mut urls = vec![None; from];
                urls.extend(slice[from..].iter().map(|c| c.thumb.clone()));
                self.load_art(vec![(model, urls, edge)], generation);
            }
        }
        (lazy_rows, added)
    }

    /// Shows the page's header as it now is, its song count for one.
    pub(in crate::app) fn refresh_header(&self) {
        let state = self.state.borrow();
        let Some(header) = &state.page.header else {
            return;
        };
        let title = s(&header.title);
        let meta = s(&header.meta);
        let description = s(header.description.as_deref().unwrap_or(""));
        let tracks = state.page.header_tracks();
        let downloaded =
            !tracks.is_empty() && tracks.iter().all(|t| state.downloads.contains(&t.id));
        let download_incomplete = page_download_incomplete(&state, &state.route, tracks);
        let can_dedup = state.signed_in
            && matches!(state.route, Route::Playlist(_))
            && header.editable
            && state.page.more.is_none();
        drop(state);

        let ui = self.ui();
        ui.set_page_title(title.clone());
        if self.find_row(RowKind::Header).is_some() {
            let hdr = ui.global::<PageHeaderState>();
            hdr.set_title(title);
            hdr.set_meta(meta);
            hdr.set_description(description);
            hdr.set_downloaded(downloaded);
            hdr.set_download_incomplete(download_incomplete);
            hdr.set_can_dedup(can_dedup);
        }
    }
}

/// The date, as "Tuesday 24 November", and the hour's greeting.
fn greeting() -> (String, &'static str) {
    let now = crate::app::local_now();
    (i18n::weekday_date(now.date()), greeting_for(now.hour()))
}

fn greeting_for(hour: u8) -> &'static str {
    match hour {
        4..12 => tr!("Good morning"),
        12..18 => tr!("Good afternoon"),
        18..23 => tr!("Good evening"),
        _ => tr!("Good night"),
    }
}

pub(super) fn route_tint(route: &Route) -> slint::Color {
    let rgb = match route {
        // Transparent, for the page to follow the theme's accent.
        Route::Home
        | Route::HomeMood(_)
        | Route::Explore
        | Route::Search(..)
        | Route::History
        | Route::Downloads
        | Route::Replay(_) => {
            return slint::Color::default();
        }
        Route::Library
        | Route::LibraryPlaylists
        | Route::LibraryAlbums
        | Route::LibraryArtists
        | Route::LibrarySongs
        | Route::LibraryPodcasts
        | Route::Folder(_)
        | Route::LocalPlaylist(_) => 0x3d1f5c,
        _ => 0x333333,
    };
    opaque(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Episode;

    impl LazyArtState {
        fn mark_requested(&mut self, row: usize, index: usize) -> Option<u64> {
            self.requests(row, index..index + 1, |_| Some(Default::default()))
                .pop()
                .map(|entry| entry.ticket)
        }
    }

    #[test]
    fn greets_by_hour() {
        assert_eq!(greeting_for(4), "Good morning");
        assert_eq!(greeting_for(11), "Good morning");
        assert_eq!(greeting_for(12), "Good afternoon");
        assert_eq!(greeting_for(18), "Good evening");
        assert_eq!(greeting_for(23), "Good night");
        assert_eq!(greeting_for(2), "Good night");
    }

    #[test]
    fn lazy_grids_keep_art_a_little_past_the_screen() {
        assert_eq!(grid_keeps(80, 160), 70..170);
        assert_eq!(grid_keeps(0, 40), 0..45, "none before the first");
        assert_eq!(grid_keeps(10, 16), 6..20, "at least 4 cards either side");
        assert_eq!(grid_keeps(0, 0), 0..0, "empty range keeps nothing");
        assert_eq!(grid_keeps(20, 12), 0..0, "inverted range keeps nothing");
    }

    #[test]
    fn pending_shelf_art_survives_appends_but_not_a_model_reset() {
        use crate::app::browse::find::availability_update;
        let mut state = State::new(
            Default::default(),
            crate::queue::Queue::with_seed(1),
            Default::default(),
        );
        state.signed_in = true;
        let mut page = Rc::new(Page::default());
        Rc::make_mut(&mut page).sections.push(Section::Cards {
            title: "Listen again".into(),
            cards: vec![Card {
                thumb: Some("cover-a".into()),
                ..Card::bare(CardKind::Song, "a", "A")
            }],
            layout: CardLayout::Carousel,
        });
        let rows = VecModel::from(Built::appended_sections(&Route::Home, &state, &page, 0).rows);
        state.page = Rc::clone(&page);
        let first = rows.row_data(1).unwrap();
        assert!(first.lazy_art);
        let mut lazy = LazyArtState::default();
        let original = lazy.generation;
        let (_, mut requests) = lazy.shelf_requests(&state, 1, &first, 0..1).unwrap();
        let request = requests.pop().unwrap();
        assert_eq!(request.url, "cover-a");
        let original_request = request.ticket;

        Rc::make_mut(&mut page).sections.push(Section::Tracks {
            title: "Song mixes".into(),
            tracks: vec![Track {
                id: "b".into(),
                ..Default::default()
            }],
            mode: QueueMode::Section,
            numbered: false,
        });
        let batch =
            Built::appended_sections(&Route::Home, &state, &page, state.page.sections.len());
        rows.extend(batch.rows);
        state.page = page;
        assert_eq!(
            availability_update(&state, false),
            None,
            "no Find reset on continuation"
        );
        assert_eq!(
            availability_update(&state, true),
            Some(false),
            "close Find when leaving a searchable page"
        );
        assert!(rows.row_data(1).unwrap().cards == first.cards);
        assert!(rows.row_data(3).unwrap().lazy_art);
        assert_eq!(lazy.generation, original);
        assert!(lazy.current(1, 0, original_request));
        let cover = Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1));
        let shelf = rows.row_data(1).unwrap();
        assert!(set_lazy_art(&shelf, request.index, &request.id, cover));
        assert_eq!(first.cards.row_data(0).unwrap().art.size().width, 1);

        lazy.clear_all();
        assert_ne!(lazy.generation, original);
        assert!(
            lazy.mark_requested(1, 0).is_some(),
            "the new model needs its own art"
        );
        assert!(!lazy.current(1, 0, original_request));
    }

    #[test]
    fn removing_or_replacing_a_shelf_cancels_only_its_old_retry() {
        use tokio::sync::oneshot::error::TryRecvError;
        let mut state = LazyArtState::default();
        let first = state.mark_requested(1, 0).unwrap();
        let second = state.mark_requested(3, 0).unwrap();
        let mut old = state.arm_retry(1, 0, first).unwrap();
        let mut kept = state.arm_retry(3, 0, second).unwrap();
        state.clear_row_tracking(1);
        let replacement = state.mark_requested(1, 0).unwrap();
        assert_eq!(old.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(kept.try_recv(), Err(TryRecvError::Empty));
        assert!(!state.current(1, 0, first));
        assert!(state.arm_retry(1, 0, first).is_none());
        assert!(state.current(1, 0, replacement));
        let mut pruned = state.arm_retry(1, 0, replacement).unwrap();
        state.prune_row(1, &(10..20), 30);
        assert_eq!(pruned.try_recv(), Err(TryRecvError::Closed));
        state.clear_all();
        assert_eq!(kept.try_recv(), Err(TryRecvError::Closed));
    }

    #[test]
    fn lazy_art_state_prunes_rapid_scrolls_evicts_old_rows_and_remaps() {
        let mut state = LazyArtState::default();
        for i in 0..12 {
            assert!(state.mark_requested(2, i).is_some());
            state.mark_populated(2, i);
        }
        state.mark_requested(2, 12).unwrap();
        assert!(
            state
                .requests(2, 0..13, |_| panic!("duplicate lookup"))
                .is_empty()
        );
        let mut pruned = state.prune_row(2, &grid_keeps(40, 56), 100);
        pruned.sort_unstable();
        assert_eq!(pruned, (0..12).collect::<Vec<_>>());
        assert!(!state.has_row(2));

        state.mark_populated(1, 0);
        state.touch_and_evict(1, 3, |_| false);
        state.mark_populated(2, 0);
        state.touch_and_evict(2, 3, |_| false);
        state.mark_populated(3, 0);
        state.touch_and_evict(3, 3, |_| false);
        state.mark_populated(4, 0);
        // Active rows stay pinned even past `cap`; only inactive rows are evicted.
        assert!(state.touch_and_evict(4, 3, |_| true).is_empty());
        assert!(state.has_row(1));
        let evicted = state.touch_and_evict(4, 3, |r| r == 1);
        assert_eq!(evicted, vec![(2, vec![0])]);
        assert!(state.has_row(1) && !state.has_row(2));

        assert!(state.mark_requested(4, 9).is_some());
        assert!(state.mark_requested(4, 9).is_none());
        state.clear_requested(4, 9);
        assert!(state.mark_requested(4, 9).is_some());

        assert_eq!(remap_row_index(0, 1, 2, 0), Some(0));
        assert_eq!(remap_row_index(1, 1, 2, 0), None);
        assert_eq!(remap_row_index(3, 1, 2, 0), Some(1));

        let pending = state.mark_requested(0, 0).unwrap();
        let moved = state.mark_requested(3, 1).unwrap();
        state.remap_rows(1, 2, 0);
        assert!(state.current(0, 0, pending));
        assert!(!state.current(1, 1, moved));
        assert!(!state.has_row(3));
        assert!(!state.has_row(4));
        assert_eq!(state.order, VecDeque::from([1, 2]));

        state.clear_requested_all();
        assert!(!state.has_row(0));
        assert_eq!(state.drop_row(1), vec![0]);
        assert_eq!(state.drop_row(2), vec![0]);
    }

    #[test]
    fn row_card_edge_matches_list_compact_and_regular_cards() {
        assert_eq!(
            row_card_edge(RowKind::CardList, false, &CardLayout::Grid),
            images::ROW
        );
        assert_eq!(
            row_card_edge(RowKind::Grid, true, &CardLayout::Grid),
            images::COMPACT_CARD
        );
        assert_eq!(
            row_card_edge(RowKind::Grid, false, &CardLayout::Grid),
            images::CARD
        );
        assert_eq!(
            row_card_edge(RowKind::Carousel, false, &CardLayout::Carousel),
            images::CARD
        );
        assert_eq!(
            row_card_edge(RowKind::Top, false, &CardLayout::Top),
            images::TOP
        );
    }

    #[test]
    fn pins_keep_library_still_where_slint_does_not() {
        assert_eq!(pins_scroll(true, 0.0, 300.0), None, "at the top they show");
        assert_eq!(pins_scroll(true, -20.0, 300.0), Some(-320.0));
        assert_eq!(
            pins_scroll(true, -20.0, 0.0),
            Some(0.0),
            "gone, back to the top"
        );
        assert_eq!(pins_scroll(true, 0.0, 0.0), None);
        assert_eq!(pins_scroll(false, -900.0, 300.0), None, "Slint keeps it");
        assert_eq!(pins_scroll(false, -900.0, 0.0), None);
    }

    #[test]
    fn artist_credit_matching_preserves_commas_and_ampersands_in_names() {
        let known: HashSet<String> = [
            "Tyler, The Creator",
            "Simon & Garfunkel",
            "Beyoncé",
            "Kali Uchis",
        ]
        .into_iter()
        .map(fold_artist_name)
        .collect();

        assert!(matches_artist_credit(
            "Tyler, The Creator & Pharrell",
            &known
        ));
        assert!(matches_artist_credit(
            "Paul Simon, Simon & Garfunkel",
            &known
        ));
        assert!(matches_artist_credit("BEYONCE", &known));
        assert!(matches_artist_credit("A, B, & Kali Uchis", &known));
        assert!(!matches_artist_credit("The Creator", &known));
        assert!(!matches_artist_credit("Someone Else", &known));
        assert_eq!(
            api::album_artist("Single \u{2022} Tyler, The Creator & Kali Uchis \u{2022} 2026"),
            "Tyler, The Creator & Kali Uchis"
        );
        assert_eq!(api::album_artist("Album \u{2022} 2026"), "");
    }

    #[test]
    fn sorts_podcast_episodes_oldest_first_keeping_undated_slots() {
        let ep = |id: &str, published: Option<i64>| Track {
            id: id.into(),
            episode: Some(Box::new(Episode {
                published,
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut tracks = vec![
            ep("trailer", None),
            ep("ep3", Some(300)),
            ep("ep2_a", Some(200)),
            ep("ep2_b", Some(200)),
            ep("bonus", None),
            ep("ep1", Some(100)),
        ];
        sort_episodes_oldest_first(&mut tracks);
        let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["trailer", "ep1", "ep2_a", "ep2_b", "bonus", "ep3"]);
    }

    #[test]
    fn sorts_library_cards_keeping_liked_music_first_and_undated_last() {
        let mut playlists = vec![
            Card::bare(CardKind::Playlist, "PLz", "Zed"),
            Card::bare(CardKind::Playlist, "LM", "Liked music"),
            Card::bare(CardKind::Playlist, "PLa", "Alpha"),
        ];
        sort_cards(&mut playlists, LibrarySort::Title, false);
        let ids: Vec<&str> = playlists.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["LM", "PLa", "PLz"]);

        // Reversing keeps Liked music pinned first across every sort and direction.
        sort_cards(&mut playlists, LibrarySort::Title, true);
        let ids: Vec<&str> = playlists.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["LM", "PLz", "PLa"]);

        let mut added_rev = vec![
            Card::bare(CardKind::Playlist, "PL1", "First"),
            Card::bare(CardKind::Playlist, "LM", "Liked music"),
            Card::bare(CardKind::Playlist, "PL2", "Second"),
        ];
        sort_cards(&mut added_rev, LibrarySort::Added, true);
        let ids: Vec<&str> = added_rev.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["LM", "PL2", "PL1"]);

        let album = |id: &str, title: &str, subtitle: &str| Card {
            subtitle: subtitle.to_owned(),
            ..Card::bare(CardKind::Album, id, title)
        };
        let mut albums = vec![
            album("old", "Old", "Album \u{2022} A \u{2022} 2015"),
            album("none", "Undated", "Album \u{2022} A"),
            album("new_b", "Bravo", "Album \u{2022} B \u{2022} 2024"),
            album("new_a", "Alpha", "Album \u{2022} A \u{2022} 2024"),
            album("new_a2", "Beta", "Album \u{2022} A \u{2022} 2024"),
        ];
        sort_cards(&mut albums, LibrarySort::Year, false);
        let ids: Vec<&str> = albums.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["new_a", "new_a2", "new_b", "old", "none"]);
        sort_cards(&mut albums, LibrarySort::Year, true);
        let ids: Vec<&str> = albums.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["old", "new_b", "new_a2", "new_a", "none"]);
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn sorts_albums_by_artist_then_title() {
        let card = |kind, id: &str, title: &str, subtitle: &str| Card {
            subtitle: subtitle.to_owned(),
            ..Card::bare(kind, id, title)
        };
        let album =
            |id: &str, subtitle: &str| card(CardKind::Album, id, &format!("Album {id}"), subtitle);
        let mut albums = vec![
            album("c", "Album • 2015"),
            album("d", "EP • Tame Impala • 2019"),
            album("a", "Single • Beck"),
            card(CardKind::Album, "j", "Vol 10", "Album • Beck"),
            card(CardKind::Album, "i", "Vol 2", "Album • Beck"),
            album("b", "Album • Tame Impala • 2015"),
            album("e", "Album • air • 1998"),
            card(CardKind::Playlist, "p", "Mix", "Playlist • Zed"),
            card(CardKind::Album, "g", "lemonade", "Album • BEYONCE"),
            card(CardKind::Album, "f", "Lemonade", "Album • Beyoncé • 2016"),
            album("h", "Album • Tyler, The Creator & Kali Uchis • 2017"),
        ];
        sort_cards(&mut albums, LibrarySort::Artist, false);
        let ids: Vec<&str> = albums.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["e", "a", "i", "j", "g", "f", "b", "d", "h", "p", "c"],
            "by artist whatever the case or accents, then title with numbers by value, ties as \
             they came, a stray card too, and no artist last"
        );
    }

    #[test]
    fn list_sorts_keep_missing_values_last_either_way() {
        let track = |id: &str, album: Option<(&str, u16)>, duration: Option<u32>| Track {
            id: id.into(),
            album: album.map(|(name, _)| (String::new(), name.into())),
            track_nr: album.map(|(_, nr)| nr),
            duration,
            ..Default::default()
        };
        let tracks = [
            track("a", Some(("Beta", 2)), Some(200)),
            track("b", None, None),
            track("c", Some(("alpha", 1)), Some(100)),
            track("d", Some(("Beta", 1)), Some(200)),
            Track {
                track_nr: None,
                ..track("e", Some(("Beta", 0)), Some(300))
            },
        ];
        let order = |sort, reversed| {
            let mut tracks = tracks.to_vec();
            sort_tracks(&mut tracks, sort, reversed);
            tracks.iter().map(|t| t.id.as_str()).collect::<String>()
        };
        assert_eq!(order(LibrarySort::Added, false), "abcde");
        assert_eq!(order(LibrarySort::Added, true), "edcba");
        assert_eq!(
            order(LibrarySort::Album, false),
            "cdaeb",
            "no track number goes after the album's numbered songs"
        );
        assert_eq!(
            order(LibrarySort::Album, true),
            "adecb",
            "reversed, a missing track number or album still goes last"
        );
        assert_eq!(
            order(LibrarySort::Duration, false),
            "cadeb",
            "ties keep the list's order"
        );
        assert_eq!(
            order(LibrarySort::Duration, true),
            "eadcb",
            "reversed, ties still keep the list's order and no duration stays last"
        );
    }

    #[test]
    fn list_ids_menus_downloads_guard_and_letter_index_cover_all_sortable_routes() {
        assert_eq!(
            list_id(&Route::Playlist("PL1".into())).as_deref(),
            Some("PL1")
        );
        assert_eq!(
            list_id(&Route::Album("MPREb1".into())).as_deref(),
            Some("MPREb1")
        );
        assert_eq!(
            list_id(&Route::Uploads(UploadList::Songs)).as_deref(),
            Some("uploads")
        );
        assert_eq!(
            list_id(&Route::Uploads(UploadList::Artists)).as_deref(),
            Some("uploadedArtists")
        );
        assert_eq!(list_id(&Route::Downloads).as_deref(), Some("downloads"));
        assert_eq!(list_id(&Route::LocalFiles).as_deref(), Some("yourFiles"));
        assert_eq!(
            list_id(&Route::LocalPlaylist("lp1".into())).as_deref(),
            Some("local:lp1")
        );
        assert_eq!(
            list_id(&Route::Folder("f1".into())).as_deref(),
            Some("folder:f1")
        );
        assert_eq!(list_id(&Route::Uploads(UploadList::Albums)), None);
        assert_eq!(
            library_sort_list(&Route::Uploads(UploadList::Albums)),
            Some(LibraryList::Albums)
        );
        assert_eq!(list_sorts_for(&Route::Folder("f1".into())), &CARD_SORTS);
        assert_eq!(
            list_sorts_for(&Route::Uploads(UploadList::Artists)),
            &CARD_SORTS
        );
        assert_eq!(list_sorts_for(&Route::Downloads), &LIST_SORTS);

        // Downloads only sorts the untitled primary downloaded-songs section with >1 track.
        let dl_primary = Section::Tracks {
            title: String::new(),
            tracks: vec![Track::default(), Track::default()],
            mode: QueueMode::Section,
            numbered: false,
        };
        let dl_failed = Section::Tracks {
            title: tr!("Couldn't download").to_owned(),
            tracks: vec![Track::default(), Track::default()],
            mode: QueueMode::Section,
            numbered: false,
        };
        assert!(sortable_list_section(&Route::Downloads, &dl_primary));
        assert!(!sortable_list_section(&Route::Downloads, &dl_failed));

        // Sort menu appends Reverse order when allowed and labels reversed selection cleanly.
        let labels = sort_menu_labels(&CARD_SORTS, LibrarySort::Title, true, true, true);
        assert_eq!(labels.len(), 3);
        assert_eq!(labels[0].as_str(), tr!("Default"));
        assert_eq!(
            labels[1].as_str(),
            tr!("{} (reversed)", sort_label(LibrarySort::Title))
        );
        assert_eq!(labels[2].as_str(), tr!("Reverse order"));
        let no_rev = sort_menu_labels(&CARD_SORTS, LibrarySort::Added, false, false, false);
        assert_eq!(no_rev.len(), 2);
        assert_eq!(no_rev[0].as_str(), sort_label(LibrarySort::Added));

        // Letter index covers list-sorted tracks, album-sorted LibrarySongs, and Uploads(Albums).
        let mut settings = crate::settings::Settings::default();
        settings.set_list_sort("PL1", LibrarySort::Album, false);
        let pl_page = Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![
                    Track {
                        album: Some(("id1".into(), "Abbey Road".into())),
                        ..Default::default()
                    },
                    Track {
                        album: Some(("id2".into(), "Back in Black".into())),
                        ..Default::default()
                    },
                ],
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        };
        assert_eq!(
            section_letters(&Route::Playlist("PL1".into()), &pl_page, &settings),
            vec!['A', 'B']
        );
        settings
            .library_sorts
            .insert(LibraryList::Songs, LibrarySort::Album);
        assert_eq!(
            section_letters(&Route::LibrarySongs, &pl_page, &settings),
            vec!['A', 'B']
        );
        settings.library_reversed.insert(LibraryList::Songs);
        assert!(sorted_here(&Route::LibrarySongs, &settings));
    }

    #[test]
    fn cached_ahead_shares_batches_within_same_lineage_only() {
        let mut state = State::new(
            Default::default(),
            crate::queue::Queue::with_seed(1),
            Default::default(),
        );
        let route = Route::Playlist("PLshared".into());
        let first_more = More::Tracks(api::MoreTracks::test_step("tok1", &[]));
        let second_page = Rc::new(Page {
            more: Some(More::Tracks(api::MoreTracks::test_step("tok2", &["tok1"]))),
            ..Default::default()
        });
        let stamp = state.next_page_stamp(PageStamp::unix_now());
        state
            .page_cache
            .insert(route.clone(), (Rc::clone(&second_page), stamp));

        // Same lineage and followed token -> cache hit for both screen and queue.
        let hit = cached_ahead(
            &state,
            &route,
            Some(stamp.first_version),
            Some(&first_more),
            false,
        );
        assert!(hit.is_some_and(|p| Rc::ptr_eq(&p, &second_page)));

        // Different lineage -> screen adopts newer copy, queue refuses to mix snapshots.
        assert!(
            cached_ahead(
                &state,
                &route,
                Some(stamp.first_version + 99),
                Some(&first_more),
                true
            )
            .is_some()
        );
        assert!(
            cached_ahead(
                &state,
                &route,
                Some(stamp.first_version + 99),
                Some(&first_more),
                false
            )
            .is_none()
        );
    }

    #[test]
    fn hide_explicit_drops_explicit_tracks_and_cards_and_their_emptied_sections() {
        let track = |id: &str, explicit: bool| Track {
            id: id.into(),
            explicit,
            ..Default::default()
        };
        let sections = vec![
            Section::Tracks {
                title: "Songs".into(),
                tracks: vec![track("clean", false), track("rude", true)],
                mode: QueueMode::Section,
                numbered: false,
            },
            Section::Cards {
                title: "Videos".into(),
                cards: vec![Card {
                    track: Some(Box::new(track("rude", true))),
                    ..Card::bare(CardKind::Song, "rude", "Rude")
                }],
                layout: CardLayout::Carousel,
            },
        ];
        let mut kept = sections.clone();
        hide_explicit(&mut kept, true);
        assert_eq!(kept.len(), 2, "Explore keeps emptied sections");
        assert!(kept[1].is_empty());
        let mut pruned = sections;
        hide_explicit(&mut pruned, false);
        let [Section::Tracks { tracks, .. }] = pruned.as_slice() else {
            panic!("only the songs section is left");
        };
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "clean");
    }

    #[test]
    fn letter_for_maps_accents_symbols_and_non_latin() {
        assert_eq!(letter_for("abbey road"), 'A');
        assert_eq!(letter_for("Édith Piaf"), 'E');
        assert_eq!(letter_for("1989"), '#');
        assert_eq!(letter_for(" (Intro)"), '#');
        assert_eq!(letter_for(""), '#');
        assert_eq!(letter_for("東京"), '東');
    }

    #[test]
    fn section_order_puts_artist_albums_first_without_mutating_sections() {
        let sections = vec![
            Section::Tracks {
                title: tr!("Songs").to_owned(),
                tracks: Vec::new(),
                mode: QueueMode::Section,
                numbered: false,
            },
            Section::Cards {
                title: tr!("Albums").to_owned(),
                cards: Vec::new(),
                layout: CardLayout::Carousel,
            },
            Section::Cards {
                title: tr!("Singles & EPs").to_owned(),
                cards: Vec::new(),
                layout: CardLayout::Carousel,
            },
        ];
        assert_eq!(
            section_display_order(&Route::Artist("UC1".into()), &sections, true, false),
            vec![1, 0, 2]
        );
        assert_eq!(
            section_display_order(&Route::Artist("UC1".into()), &sections, false, false),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn needs_full_page_covers_editable_playlists_oldest_podcasts_and_artist_songs() {
        let mut settings = crate::settings::Settings::default();
        let editable_pl = Page {
            header: Some(Header {
                editable: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let plain_pl = Page {
            header: Some(Header {
                editable: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let full = |route: &Route, page: &Page, settings: &crate::settings::Settings| {
            needs_full_page_for(route, page, wants_local_order(route, settings))
        };
        let pl_route = Route::Playlist("PL1".into());
        assert!(full(&pl_route, &editable_pl, &settings));
        assert!(!full(&pl_route, &plain_pl, &settings));

        let show_route = Route::Podcast("PLshow".into());
        assert!(!full(&show_route, &plain_pl, &settings));
        settings.oldest_first_shows.insert("PLshow".into());
        assert!(full(&show_route, &plain_pl, &settings));
        let giant_show = Page {
            header: Some(Header {
                count: Some(600),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!full(&show_route, &giant_show, &settings));

        assert!(!full(&Route::LibrarySongs, &plain_pl, &settings));
        settings
            .library_sorts
            .insert(LibraryList::Songs, LibrarySort::Title);
        assert!(!full(&Route::LibrarySongs, &plain_pl, &settings));
        settings
            .library_sorts
            .insert(LibraryList::Songs, LibrarySort::Artist);
        assert!(full(&Route::LibrarySongs, &plain_pl, &settings));

        // Grids, carousels, card lists, and song shelves all load artwork lazily.
        assert!(is_lazy(RowKind::Grid));
        assert!(is_lazy(RowKind::Carousel));
        assert!(is_lazy(RowKind::CardList));
        assert!(is_lazy(RowKind::Songs));
        assert!(!is_lazy(RowKind::Top));
        assert!(!is_lazy(RowKind::Chips));
        assert!(!is_lazy(RowKind::Tiles));

        // Filtered track lists keep loading until enough visible rows land, without retry loops.
        let empty_tracks = Page::default();
        let full_tracks = Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![Track::default(); MORE_AHEAD],
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        };
        let default_settings = crate::settings::Settings::default();
        assert!(!should_pause_more(
            &show_route,
            &empty_tracks,
            &default_settings,
            true,
            true
        ));
        assert!(should_pause_more(
            &show_route,
            &full_tracks,
            &default_settings,
            true,
            true
        ));
        assert!(should_pause_more(
            &show_route,
            &empty_tracks,
            &default_settings,
            true,
            false
        ));
        assert!(should_pause_more(
            &Route::Search("q".into(), Some(api::SearchKind::Albums)),
            &empty_tracks,
            &default_settings,
            true,
            true
        ));
    }

    #[test]
    fn item_by_id_takes_the_index_then_falls_back_to_the_first_match() {
        let ids = ["a", "b", "a", "c"];
        let mut index = None;
        let any = |_: &&str| true;
        assert_eq!(
            item_by_id(&ids, 2, "a", |s| *s, any, &mut index),
            Some(&"a")
        );
        assert!(index.is_none(), "a hit never builds the index");
        assert!(std::ptr::eq(
            item_by_id(&ids, 0, "c", |s| *s, any, &mut index).unwrap(),
            &ids[3]
        ));
        assert!(std::ptr::eq(
            item_by_id(&ids, 1, "a", |s| *s, any, &mut index).unwrap(),
            &ids[0]
        ));
        assert_eq!(item_by_id(&ids, 9, "z", |s| *s, any, &mut index), None);

        // an id shared by two kinds still finds the second kind
        let cards = [("x", "album"), ("x", "playlist"), ("y", "album")];
        let mut index = None;
        let found = item_by_id(&cards, 2, "x", |c| c.0, |c| c.1 == "playlist", &mut index);
        assert!(std::ptr::eq(found.unwrap(), &cards[1]));
        let none = item_by_id(&cards, 0, "x", |c| c.0, |c| c.1 == "artist", &mut index);
        assert_eq!(none, None);
    }

    #[test]
    fn artist_replay_target_filters_uploads_empty_pages_and_resolves_canonical_id() {
        let non_empty_sections = vec![Section::Tracks {
            title: "Songs".into(),
            tracks: vec![Track::default()],
            mode: QueueMode::Section,
            numbered: false,
        }];
        let artist_page = Page {
            header: Some(Header {
                title: "Daft Punk".into(),
                artist_id: Some("UCcanonical".into()),
                ..Default::default()
            }),
            sections: non_empty_sections.clone(),
            ..Default::default()
        };
        assert_eq!(
            artist_replay_target(&Route::Artist("UCalias".into()), &artist_page),
            Some(("UCcanonical".into(), "Daft Punk".into()))
        );

        // missing or empty canonical artist_id falls back to the route ID
        let fallback_page = Page {
            header: Some(Header {
                title: "Daft Punk".into(),
                artist_id: Some(String::new()),
                ..Default::default()
            }),
            sections: non_empty_sections.clone(),
            ..Default::default()
        };
        assert_eq!(
            artist_replay_target(&Route::Artist("UCroute".into()), &fallback_page),
            Some(("UCroute".into(), "Daft Punk".into()))
        );

        // upload artist pages, empty sections, blank titles, and other routes are skipped
        assert_eq!(
            artist_replay_target(
                &Route::Artist("FEmusic_library_privately_owned_artist_detaila_1".into()),
                &artist_page,
            ),
            None
        );
        let empty_sections = Page {
            sections: Vec::new(),
            ..artist_page.clone()
        };
        assert_eq!(
            artist_replay_target(&Route::Artist("UC1".into()), &empty_sections),
            None
        );
        let blank_title = Page {
            header: Some(Header::default()),
            sections: non_empty_sections,
            ..Default::default()
        };
        assert_eq!(
            artist_replay_target(&Route::Artist("UC1".into()), &blank_title),
            None
        );
        assert_eq!(
            artist_replay_target(&Route::Album("MPREb_1".into()), &artist_page),
            None
        );
    }

    #[test]
    fn sorts_locally_distinguishes_editable_playlists_sorted_lists_and_oldest_podcasts() {
        let mut settings = crate::settings::Settings::default();
        let editable_pl = Page {
            header: Some(Header {
                editable: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let sorts = |route: &Route, page: &Page, settings: &crate::settings::Settings| {
            sorts_locally(route, page, wants_local_order(route, settings))
        };
        let pl_route = Route::Playlist("PL1".into());
        // editable playlists drain for editing but do not reorder tracks locally by default
        assert!(!sorts(&pl_route, &editable_pl, &settings));
        assert!(needs_full_page_for(&pl_route, &editable_pl, false));

        settings.set_list_sort("PL1", LibrarySort::Title, false);
        assert!(sorts(&pl_route, &editable_pl, &settings));
        settings.set_list_sort("PL1", LibrarySort::Added, true);
        assert!(sorts(&pl_route, &editable_pl, &settings));

        let show_route = Route::Podcast("PLshow".into());
        assert!(!sorts(&show_route, &Page::default(), &settings));
        settings.oldest_first_shows.insert("PLshow".into());
        assert!(sorts(&show_route, &Page::default(), &settings));
        let giant_show = Page {
            header: Some(Header {
                count: Some(600),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!sorts(&show_route, &giant_show, &settings));

        assert!(!sorts(&Route::LibrarySongs, &Page::default(), &settings));
        settings
            .library_sorts
            .insert(LibraryList::Songs, LibrarySort::Artist);
        assert!(sorts(&Route::LibrarySongs, &Page::default(), &settings));
    }

    #[test]
    fn header_playable_tracks_guards_failed_only_downloads() {
        let track = Track {
            id: "vid12345678".into(),
            ..Default::default()
        };
        let section = |title: &str| Section::Tracks {
            title: title.to_owned(),
            tracks: vec![track.clone()],
            mode: QueueMode::Section,
            numbered: false,
        };
        let dl_page = |sections| Page {
            header: Some(Header::default()),
            sections,
            ..Default::default()
        };

        assert!(!header_playable_tracks(
            &Route::Downloads,
            &dl_page(vec![section(tr!("Couldn't download"))])
        ));
        assert!(header_playable_tracks(
            &Route::Downloads,
            &dl_page(vec![
                section(tr!("Couldn't download")),
                section(tr!("Saved while playing")),
            ])
        ));
        assert!(header_playable_tracks(
            &Route::Downloads,
            &dl_page(vec![section("")])
        ));
        assert!(!header_playable_tracks(
            &Route::Downloads,
            &dl_page(Vec::new())
        ));
        assert!(header_playable_tracks(
            &Route::Playlist("PL1".into()),
            &dl_page(vec![section("")])
        ));
    }
}
