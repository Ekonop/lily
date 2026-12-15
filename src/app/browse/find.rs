//! Page find over tracks, cards and Library's own sections, matched off the UI thread.

use std::{
    cell::RefCell,
    collections::HashSet,
    rc::{Rc, Weak},
    sync::{Arc, PoisonError, atomic::Ordering},
};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{
    actions::{keep_shown, row_track},
    items::{
        apply_download_status, folder_card_item, local_playlist_card_item, track_row_with,
        track_select_key,
    },
    page::{
        FOLDERS, LOCAL_PLAYLISTS, card_model, card_row_layout, is_failed_downloads, is_lazy,
        is_local_playlists, is_saved_while_playing, row_card_edge, uses_library_card_layout,
        visible_pinned_cards,
    },
    row_search::{RowQuery, filter_sections},
};
use crate::app::{App, State, library::pins::PINNED, s};
use crate::{
    Api as ApiGlobal, CardItem, PageFind, RowItem, RowKind,
    api::{Card, CardLayout, Page, Route, Section, Track},
    downloads::Downloads,
    i18n::tr,
    images,
    settings::{Episodes, LibraryLayout, LocalPlaylist, PlaylistFolder},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FindSource {
    Pinned,
    Folders,
    Page(usize),
    LocalPlaylists,
}

/// Each searchable page section's index and row texts.
type PageTexts = Vec<(usize, Arc<[String]>)>;

/// The shown page's row texts and the rows find last showed, so typing neither
/// formats every row again nor rebuilds rows, and their art, that still match.
#[derive(Default)]
struct FindCache {
    page: Weak<Page>,
    signed_in: bool,
    texts: PageTexts,
    shown: Option<Shown>,
}

/// The sources and matches find last showed, with how many rows matched.
type Shown = (Vec<FindSource>, Vec<Vec<usize>>, usize);

/// How many rows matched when the last shown match stands; never for no match,
/// as that row names the query.
fn kept_match(
    last: Option<&Shown>,
    sources: &[FindSource],
    matches: &[Vec<usize>],
) -> Option<usize> {
    last.filter(|(s, m, shown)| *shown > 0 && s == sources && m == matches)
        .map(|&(_, _, shown)| shown)
}

thread_local! {
    static FIND: RefCell<FindCache> = RefCell::default();
}

struct FindSnapshot {
    sources: Vec<FindSource>,
    inputs: Vec<Arc<[String]>>,
    total: usize,
}

enum FindOutcome {
    EmptyQuery,
    Cancelled,
    Matched(Vec<Vec<usize>>),
}

// borrowed page and library data shared by find input extraction and row building
struct FindContext<'a> {
    route: &'a Route,
    page: &'a Page,
    signed_in: bool,
    library_layout: LibraryLayout,
    pinned: &'a [Card],
    folders: &'a [PlaylistFolder],
    local_playlists: &'a [LocalPlaylist],
    downloads: &'a Downloads,
    episodes: &'a Episodes,
    selected: &'a HashSet<String>,
}

impl<'a> FindContext<'a> {
    fn from_state(state: &'a State, pinned: &'a [Card]) -> Self {
        Self {
            route: &state.route,
            page: &state.page,
            signed_in: state.signed_in,
            library_layout: state.settings.library_layout,
            pinned,
            folders: &state.settings.folders,
            local_playlists: state.local_library.playlists(),
            downloads: &state.downloads,
            episodes: &state.episodes,
            selected: &state.page_selected,
        }
    }
}

fn track_search_text(track: &Track) -> String {
    let album = track
        .episode
        .as_deref()
        .map_or(track.album_name(), |e| e.date.as_str());
    format!("{}\n{}\n{}", track.title, track.artist_names(), album)
}

fn card_search_text(card: &Card) -> String {
    format!("{}\n{}", card.title, card.subtitle)
}

/// Only signed-in Library shows a Pinned section, so other routes skip scanning pins.
fn find_pinned_cards(state: &State) -> Vec<Card> {
    if state.route == Route::Library && state.signed_in {
        visible_pinned_cards(state)
    } else {
        Vec::new()
    }
}

fn has_searchable_items(state: &State) -> bool {
    if !state.route.searches_rows() {
        return false;
    }
    if state.page.sections.iter().any(|s| !s.is_empty()) {
        return true;
    }
    if state.route == Route::Library && state.signed_in {
        return !state.settings.folders.is_empty()
            || !state.local_library.playlists().is_empty()
            || !visible_pinned_cards(state).is_empty();
    }
    false
}

/// Home updates the header for every batch. While Find stays unavailable
/// there is no search to cancel or cache to clear.
pub(super) fn availability_update(state: &State, was_available: bool) -> Option<bool> {
    let available = has_searchable_items(state);
    (available || was_available).then_some(available)
}

/// Signed out, Library's own playlists show bare titles, so only those are searched.
fn local_playlist_cards(ctx: &FindContext<'_>, title: &str) -> bool {
    *ctx.route == Route::Library && !ctx.signed_in && is_local_playlists(title)
}

fn page_texts(ctx: &FindContext<'_>) -> PageTexts {
    let mut texts = Vec::new();
    for (sec_idx, section) in ctx.page.sections.iter().enumerate() {
        match section {
            Section::Tracks { tracks, .. } if !tracks.is_empty() => {
                texts.push((sec_idx, tracks.iter().map(track_search_text).collect()));
            }
            Section::Cards { title, cards, .. } if !cards.is_empty() => {
                let title_only = local_playlist_cards(ctx, title);
                let text = |c: &Card| {
                    if title_only {
                        c.title.clone()
                    } else {
                        card_search_text(c)
                    }
                };
                texts.push((sec_idx, cards.iter().map(text).collect()));
            }
            _ => {}
        }
    }
    texts
}

/// Library's own sections around the page's `texts`, in the order find shows them.
fn collect_find_inputs(ctx: &FindContext<'_>, texts: &[(usize, Arc<[String]>)]) -> FindSnapshot {
    let mut sources = Vec::new();
    let mut inputs: Vec<Arc<[String]>> = Vec::new();
    let signed_in_library = *ctx.route == Route::Library && ctx.signed_in;

    if signed_in_library {
        if !ctx.pinned.is_empty() {
            sources.push(FindSource::Pinned);
            inputs.push(ctx.pinned.iter().map(card_search_text).collect());
        }
        if !ctx.folders.is_empty() {
            sources.push(FindSource::Folders);
            inputs.push(ctx.folders.iter().map(|f| f.name.clone()).collect());
        }
    }
    for (sec_idx, section) in texts {
        sources.push(FindSource::Page(*sec_idx));
        inputs.push(Arc::clone(section));
    }
    if signed_in_library && !ctx.local_playlists.is_empty() {
        sources.push(FindSource::LocalPlaylists);
        inputs.push(
            ctx.local_playlists
                .iter()
                .map(|p| p.title.clone())
                .collect(),
        );
    }

    let total = inputs.iter().map(|section| section.len()).sum();
    FindSnapshot {
        sources,
        inputs,
        total,
    }
}

// builds filtered Slint rows preserving original track indices and uncapping Library previews
fn build_find_rows(
    ctx: &FindContext<'_>,
    sources: &[FindSource],
    matches: &[Vec<usize>],
    query: &str,
    failed_reason: impl Fn(&str) -> Option<&'static str>,
) -> (Vec<RowItem>, usize) {
    let mut rows = Vec::new();
    let mut shown = 0usize;

    for (source, indices) in sources.iter().zip(matches) {
        if indices.is_empty() {
            continue;
        }
        match source {
            FindSource::Pinned => {
                let cards: Vec<Card> = indices
                    .iter()
                    .filter_map(|&i| ctx.pinned.get(i).cloned())
                    .collect();
                if cards.is_empty() {
                    continue;
                }
                shown += cards.len();
                rows.push(RowItem {
                    kind: RowKind::Title,
                    title: s(tr!("Pinned")),
                    sort_index: -1,
                    section: PINNED,
                    ..Default::default()
                });
                rows.push(RowItem {
                    kind: RowKind::Carousel,
                    cards: card_model(&cards, images::CARD, true, false),
                    lazy_art: true,
                    section: PINNED,
                    ..Default::default()
                });
            }
            FindSource::Folders => {
                let items: Vec<CardItem> = indices
                    .iter()
                    .filter_map(|&i| ctx.folders.get(i))
                    .map(folder_card_item)
                    .collect();
                if items.is_empty() {
                    continue;
                }
                shown += items.len();
                rows.push(RowItem {
                    kind: RowKind::Title,
                    title: s(tr!("Folders")),
                    sort_index: -1,
                    section: FOLDERS,
                    ..Default::default()
                });
                rows.push(RowItem {
                    kind: RowKind::Carousel,
                    cards: ModelRc::new(VecModel::from(items)),
                    section: FOLDERS,
                    ..Default::default()
                });
            }
            FindSource::LocalPlaylists => {
                let items: Vec<CardItem> = indices
                    .iter()
                    .filter_map(|&i| ctx.local_playlists.get(i))
                    .map(local_playlist_card_item)
                    .collect();
                if items.is_empty() {
                    continue;
                }
                shown += items.len();
                let (kind, compact_grid) =
                    card_row_layout(&CardLayout::Grid, true, ctx.library_layout);
                rows.push(RowItem {
                    kind: RowKind::Title,
                    title: s(tr!("Playlists on this PC")),
                    sort_index: -1,
                    section: LOCAL_PLAYLISTS,
                    ..Default::default()
                });
                rows.push(RowItem {
                    kind,
                    cards: ModelRc::new(VecModel::from(items)),
                    lazy_art: true,
                    compact_grid,
                    section: LOCAL_PLAYLISTS,
                    ..Default::default()
                });
            }
            FindSource::Page(sec_idx) => {
                let Some(section) = ctx.page.sections.get(*sec_idx) else {
                    continue;
                };
                match section {
                    Section::Tracks {
                        title,
                        tracks,
                        numbered,
                        ..
                    } => {
                        let matched: Vec<(usize, &Track)> = indices
                            .iter()
                            .filter_map(|&i| Some((i, tracks.get(i)?)))
                            .collect();
                        if matched.is_empty() {
                            continue;
                        }
                        shown += matched.len();
                        let saved_cache = is_saved_while_playing(ctx.route, title);
                        let retry_downloads = is_failed_downloads(ctx.route, title);
                        if !title.is_empty() {
                            rows.push(RowItem {
                                kind: RowKind::Title,
                                title: s(title),
                                sort_index: -1,
                                retry_downloads,
                                section: *sec_idx as i32,
                                ..Default::default()
                            });
                        } else {
                            rows.push(RowItem {
                                kind: RowKind::Columns,
                                show_album: !*numbered,
                                ..Default::default()
                            });
                        }
                        for (orig_idx, track) in matched {
                            let mut row = track_row_with(
                                track,
                                orig_idx,
                                *numbered,
                                *sec_idx,
                                ctx.downloads,
                                ctx.episodes,
                                ctx.selected,
                            );
                            let reason = failed_reason(&track.id);
                            apply_download_status(
                                &mut row.track,
                                reason.is_some(),
                                retry_downloads.then_some(reason).flatten(),
                                saved_cache,
                            );
                            rows.push(row);
                        }
                    }
                    Section::Cards {
                        title,
                        cards,
                        layout,
                    } => {
                        let matched: Vec<Card> = indices
                            .iter()
                            .filter_map(|&i| cards.get(i).cloned())
                            .collect();
                        if matched.is_empty() {
                            continue;
                        }
                        shown += matched.len();
                        if !title.is_empty() {
                            rows.push(RowItem {
                                kind: RowKind::Title,
                                title: s(title),
                                sort_index: -1,
                                section: *sec_idx as i32,
                                ..Default::default()
                            });
                        }
                        let use_library_layout = uses_library_card_layout(ctx.route);
                        let (row_kind, compact_grid) =
                            card_row_layout(layout, use_library_layout, ctx.library_layout);
                        let lazy = is_lazy(row_kind);
                        let edge = row_card_edge(row_kind, compact_grid, layout);
                        let needs_art = !matches!(row_kind, RowKind::Chips | RowKind::Tiles);
                        let model = card_model(
                            &matched,
                            edge,
                            lazy || !needs_art,
                            local_playlist_cards(ctx, title),
                        );
                        rows.push(RowItem {
                            kind: row_kind,
                            cards: model,
                            lazy_art: lazy,
                            compact_grid,
                            section: *sec_idx as i32,
                            ..Default::default()
                        });
                    }
                }
            }
        }
    }

    if shown == 0 && ctx.page.more.is_none() {
        rows.push(RowItem {
            kind: RowKind::EmptyNote,
            title: s(tr!("No results for \u{201c}{}\u{201d}", query.trim())),
            section: -1,
            ..Default::default()
        });
    }

    (rows, shown)
}

impl App {
    /// Offers page find where the route has rows to search, running an active query again.
    pub(in crate::app) fn offer_find(self: &Rc<Self>) {
        let ui = self.ui();
        let find = ui.global::<PageFind>();
        let Some(available) = availability_update(&self.state.borrow(), find.get_available())
        else {
            return;
        };
        find.set_available(available);
        if available {
            let active = self.find_query.borrow().clone();
            if !active.trim().is_empty() {
                self.run_find(&active, false);
            }
        } else {
            self.close_find();
        }
    }

    pub(in crate::app) fn find_songs(self: &Rc<Self>, query: &str) {
        self.run_find(query, true);
    }

    fn run_find(self: &Rc<Self>, query: &str, reset_scroll: bool) {
        if query.trim().is_empty() {
            self.find_generation.fetch_add(1, Ordering::AcqRel);
            self.show_all_rows();
            return;
        }
        let was_finding = self.finding();
        *self.find_query.borrow_mut() = query.to_owned();
        let expected = self.find_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let (page_gen, snapshot) = {
            let state = self.state.borrow();
            let pinned = find_pinned_cards(&state);
            let ctx = FindContext::from_state(&state, &pinned);
            let texts = FIND.with_borrow_mut(|find| {
                let page = Rc::downgrade(&state.page);
                if !find.page.ptr_eq(&page) || find.signed_in != state.signed_in {
                    *find = FindCache {
                        page,
                        signed_in: state.signed_in,
                        texts: page_texts(&ctx),
                        shown: None,
                    };
                }
                find.texts.clone()
            });
            (state.page_generation, collect_find_inputs(&ctx, &texts))
        };
        if !was_finding {
            self.ui().global::<ApiGlobal>().set_letter_scroller(false);
            self.offer_edits();
        }
        if reset_scroll {
            self.drain_if_needed();
        }
        let FindSnapshot {
            sources,
            inputs,
            total,
        } = snapshot;
        let cache = Arc::clone(&self.row_search);
        let generation = Arc::clone(&self.find_generation);
        let query_text = query.to_owned();
        let query_for_ui = query.to_owned();
        let work = self.rt.spawn_blocking(move || {
            let Some(parsed) = RowQuery::new(&query_text) else {
                return FindOutcome::EmptyQuery;
            };
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            match filter_sections(&mut guard, &parsed, &inputs, &generation, expected) {
                Some(matches) => FindOutcome::Matched(matches),
                None => FindOutcome::Cancelled,
            }
        });
        self.spawn(work, move |app, result| {
            let Ok(outcome) = result else {
                return;
            };
            if app.find_generation.load(Ordering::Acquire) != expected
                || app.state.borrow().page_generation != page_gen
            {
                return;
            }
            match outcome {
                FindOutcome::Cancelled => {}
                FindOutcome::EmptyQuery => app.show_all_rows(),
                FindOutcome::Matched(matches) => {
                    app.apply_find_matches(sources, matches, total, &query_for_ui, reset_scroll);
                }
            }
        });
    }

    fn apply_find_matches(
        self: &Rc<Self>,
        sources: Vec<FindSource>,
        matches: Vec<Vec<usize>>,
        total: usize,
        query: &str,
        reset_scroll: bool,
    ) {
        let ui = self.ui();
        // Typing that keeps the same rows keeps them; other runs follow a change to show.
        let kept = (reset_scroll && self.find_rows.borrow().is_some())
            .then(|| {
                let page = Rc::downgrade(&self.state.borrow().page);
                FIND.with_borrow(|find| {
                    find.page
                        .ptr_eq(&page)
                        .then(|| kept_match(find.shown.as_ref(), &sources, &matches))
                        .flatten()
                })
            })
            .flatten();
        let shown = if let Some(shown) = kept {
            shown
        } else {
            let (rows, shown) = {
                let state = self.state.borrow();
                let pinned = find_pinned_cards(&state);
                let ctx = FindContext::from_state(&state, &pinned);
                build_find_rows(&ctx, &sources, &matches, query, |id| {
                    state.download_failed_reason(id)
                })
            };
            self.reset_row_art_state();
            let model = Rc::new(VecModel::from(rows));
            *self.find_rows.borrow_mut() = Some(Rc::clone(&model));
            ui.set_rows(ModelRc::from(model));
            self.refresh_selection_on_show();
            ui.global::<ApiGlobal>().set_letter_scroller(false);
            self.mark_pins();
            FIND.with_borrow_mut(|find| find.shown = Some((sources, matches, shown)));
            shown
        };
        ui.global::<PageFind>()
            .set_count(SharedString::from(format!("{shown} / {total}")));
        if reset_scroll {
            ui.set_page_scroll(0.0);
        }
    }

    /// Closes the find bar, restores all rows, and frees what find kept for the page.
    pub(in crate::app) fn close_find(&self) {
        self.ui().global::<PageFind>().set_open(false);
        let clear_gen = self.find_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.show_all_rows();
        FIND.take();
        if let Ok(mut cache) = self.row_search.try_lock() {
            cache.clear();
        } else {
            let cache = Arc::clone(&self.row_search);
            let generation = Arc::clone(&self.find_generation);
            self.rt.spawn_blocking(move || {
                let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
                if generation.load(Ordering::Acquire) == clear_gen {
                    guard.clear();
                }
            });
        }
    }

    fn show_all_rows(&self) {
        let was_finding = !self.find_query.borrow().is_empty();
        self.find_query.borrow_mut().clear();
        let ui = self.ui();
        ui.global::<PageFind>().set_count(SharedString::new());
        let had_rows = self.find_rows.borrow().is_some();
        if had_rows {
            self.reset_row_art_state();
            self.find_rows.borrow_mut().take();
            FIND.with_borrow_mut(|find| find.shown = None);
            ui.set_rows(ModelRc::from(self.rows()));
            self.refresh_selection_on_show();
        }
        if had_rows || was_finding {
            ui.global::<ApiGlobal>()
                .set_letter_scroller(!self.state.borrow().letter_index.is_empty());
            self.offer_edits();
        }
    }

    /// The songs on show changed, so Select all's label and the rows' ticks may have too.
    /// A find keeps the selection to its matches, so no action takes a hidden song.
    pub(in crate::app) fn refresh_selection_on_show(&self) {
        if self.state.borrow().page_selected.is_empty() {
            return;
        }
        if self.finding() {
            let rows = self.displayed_rows();
            let state = &mut *self.state.borrow_mut();
            keep_shown(&mut state.page_selected, &state.page.sections, &*rows);
            // A hidden anchor would send a shift-click's range by page order, past the find.
            let anchor = (state.page_select_anchor).and_then(|(s, i)| row_track(state, s, i));
            if !anchor.is_some_and(|t| state.page_selected.contains(track_select_key(t))) {
                state.page_select_anchor = None;
            }
        }
        self.refresh_page_selection_ui();
    }

    pub(in crate::app) fn finding(&self) -> bool {
        !self.find_query.borrow().trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use slint::Model;

    use super::*;
    use crate::api::{ArtistRef, CardKind, More, QueueMode};
    use crate::app::browse::row_search::RowSearchCache;

    #[test]
    fn keeps_rows_only_for_the_same_nonempty_match() {
        let sources = vec![FindSource::Page(0)];
        let last = (sources.clone(), vec![vec![1, 2]], 2);
        assert_eq!(kept_match(Some(&last), &sources, &[vec![1, 2]]), Some(2));
        assert_eq!(kept_match(Some(&last), &sources, &[vec![1]]), None);
        assert_eq!(kept_match(None, &sources, &[vec![1, 2]]), None);
        // "No results for …" names the query, so it is rebuilt for every keystroke.
        let none = (sources.clone(), vec![Vec::new()], 0);
        assert_eq!(kept_match(Some(&none), &sources, &[Vec::new()]), None);
    }

    fn track(id: &str, title: &str, artist: &str, album: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec![ArtistRef {
                id: None,
                name: artist.into(),
            }],
            album: (!album.is_empty()).then(|| (String::new(), album.into())),
            ..Default::default()
        }
    }

    fn run_query(
        ctx: &FindContext<'_>,
        query: &str,
        failed_reason: impl Fn(&str) -> Option<&'static str>,
    ) -> (Vec<RowItem>, usize, usize) {
        let snap = collect_find_inputs(ctx, &page_texts(ctx));
        let parsed = RowQuery::new(query).unwrap();
        let mut cache = RowSearchCache::default();
        let generation = AtomicU64::new(1);
        let matched = filter_sections(&mut cache, &parsed, &snap.inputs, &generation, 1).unwrap();
        let (rows, shown) = build_find_rows(ctx, &snap.sources, &matched, query, failed_reason);
        (rows, shown, snap.total)
    }

    #[test]
    fn filters_tracks_preserving_original_indices_and_downloads_flags() {
        let page = Page {
            sections: vec![
                Section::Tracks {
                    title: String::new(),
                    tracks: vec![
                        track("t0", "Alpha", "One", "First"),
                        track("t1", "Café del Mar", "Energy 52", "Remixes"),
                    ],
                    mode: QueueMode::Section,
                    numbered: false,
                },
                Section::Tracks {
                    title: tr!("Couldn't download").to_owned(),
                    tracks: vec![track("t2", "Cafe Groove", "Two", "")],
                    mode: QueueMode::Section,
                    numbered: false,
                },
                Section::Tracks {
                    title: tr!("Saved while playing").to_owned(),
                    tracks: vec![track("t3", "Night Cafe", "Three", "")],
                    mode: QueueMode::Section,
                    numbered: false,
                },
            ],
            ..Default::default()
        };
        let downloads = Downloads::default();
        let episodes = Episodes::default();
        let selected = HashSet::new();
        let ctx = FindContext {
            route: &Route::Downloads,
            page: &page,
            signed_in: false,
            library_layout: LibraryLayout::Grid,
            pinned: &[],
            folders: &[],
            local_playlists: &[],
            downloads: &downloads,
            episodes: &episodes,
            selected: &selected,
        };

        let (rows, shown, total) = run_query(&ctx, "cafe", |id| {
            matches!(id, "t2" | "t3").then_some("Not available")
        });
        assert_eq!((shown, total), (3, 4));
        assert_eq!(rows[0].kind, RowKind::Columns);
        assert_eq!(rows[1].kind, RowKind::Track);
        assert_eq!((rows[1].section, rows[1].index), (0, 1));
        assert!(!rows[1].track.download_failed);
        assert!(rows[1].track.download_error.is_empty());
        assert!(!rows[1].track.saved_cache);
        assert_eq!(rows[2].kind, RowKind::Title);
        assert!(rows[2].retry_downloads);
        assert_eq!(rows[3].kind, RowKind::Track);
        assert_eq!((rows[3].section, rows[3].index), (1, 0));
        assert!(rows[3].track.download_failed);
        assert_eq!(rows[3].track.download_error.as_str(), "Not available");
        assert_eq!(rows[4].kind, RowKind::Title);
        assert_eq!(rows[5].kind, RowKind::Track);
        assert_eq!((rows[5].section, rows[5].index), (2, 0));
        assert!(rows[5].track.download_failed);
        assert!(rows[5].track.download_error.is_empty());
        assert!(rows[5].track.saved_cache);

        // non-Downloads routes set download_failed without leaking download_error
        let pl_ctx = FindContext {
            route: &Route::Playlist("PL1".into()),
            ..ctx
        };
        let (pl_rows, _, _) = run_query(&pl_ctx, "cafe", |id| {
            matches!(id, "t2" | "t3").then_some("Not available")
        });
        let failed_tracks: Vec<&RowItem> = pl_rows
            .iter()
            .filter(|r| r.kind == RowKind::Track && matches!(r.track.id.as_str(), "t2" | "t3"))
            .collect();
        assert_eq!(failed_tracks.len(), 2);
        assert!(
            failed_tracks
                .iter()
                .all(|r| r.track.download_failed && r.track.download_error.is_empty())
        );
    }

    #[test]
    fn filters_library_cards_uncaps_previews_omits_empty_and_keeps_synthetic_sections() {
        let albums: Vec<Card> = (0..16)
            .map(|i| Card {
                subtitle: "Album • Synthwave".into(),
                ..Card::bare(CardKind::Album, format!("AL{i}"), format!("Neon {i}"))
            })
            .collect();
        let page = Page {
            sections: vec![
                Section::Cards {
                    title: tr!("Playlists").to_owned(),
                    cards: vec![Card::bare(CardKind::Playlist, "PL1", "Acoustic")],
                    layout: CardLayout::Grid,
                },
                Section::Cards {
                    title: tr!("Albums").to_owned(),
                    cards: albums,
                    layout: CardLayout::Grid,
                },
            ],
            ..Default::default()
        };
        let pinned = vec![Card::bare(CardKind::Artist, "UC1", "Neon Trees")];
        let folders = vec![PlaylistFolder {
            id: "f1".into(),
            name: "Neon Mixes".into(),
            playlists: vec![Card::bare(CardKind::Playlist, "PL2", "Other")],
        }];
        let locals = vec![LocalPlaylist {
            id: "lp1".into(),
            title: "Neon Drive".into(),
            tracks: vec![track("v1", "Song", "Artist", "")],
        }];
        let downloads = Downloads::default();
        let episodes = Episodes::default();
        let selected = HashSet::new();
        let ctx = FindContext {
            route: &Route::Library,
            page: &page,
            signed_in: true,
            library_layout: LibraryLayout::Compact,
            pinned: &pinned,
            folders: &folders,
            local_playlists: &locals,
            downloads: &downloads,
            episodes: &episodes,
            selected: &selected,
        };

        let (rows, shown, total) = run_query(&ctx, "neon", |_| None);
        assert_eq!((shown, total), (19, 20));
        // empty Playlists section is omitted completely while Pinned, Folders, Albums, LocalPlaylists show
        let titles: Vec<String> = rows
            .iter()
            .filter(|r| r.kind == RowKind::Title)
            .map(|r| r.title.to_string())
            .collect();
        assert_eq!(
            titles,
            vec![
                tr!("Pinned"),
                tr!("Folders"),
                tr!("Albums"),
                tr!("Playlists on this PC"),
            ]
        );
        // Compact preview cap of 12 is lifted during search so all 16 matching albums show
        let albums_row = rows
            .iter()
            .find(|r| r.kind == RowKind::Grid && r.section == 1)
            .unwrap();
        assert_eq!(albums_row.cards.row_count(), 16);
        assert!(albums_row.compact_grid);

        // LibraryPlaylists omits synthetic Folders while searching
        let pl_ctx = FindContext {
            route: &Route::LibraryPlaylists,
            ..ctx
        };
        let (pl_rows, pl_shown, _) = run_query(&pl_ctx, "neon", |_| None);
        assert_eq!(pl_shown, 16);
        assert!(pl_rows.iter().all(|r| r.section != FOLDERS));
    }

    #[test]
    fn empty_note_only_shows_when_no_more_batches_remain() {
        let base_page = Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![track("t0", "Alpha", "Artist", "Album")],
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        };
        let downloads = Downloads::default();
        let episodes = Episodes::default();
        let selected = HashSet::new();
        let done_ctx = FindContext {
            route: &Route::Playlist("PL1".into()),
            page: &base_page,
            signed_in: true,
            library_layout: LibraryLayout::Grid,
            pinned: &[],
            folders: &[],
            local_playlists: &[],
            downloads: &downloads,
            episodes: &episodes,
            selected: &selected,
        };
        let (done_rows, done_shown, _) = run_query(&done_ctx, "  zzz  ", |_| None);
        assert_eq!(done_shown, 0);
        assert_eq!(done_rows.len(), 1);
        assert_eq!(done_rows[0].kind, RowKind::EmptyNote);
        assert_eq!(
            done_rows[0].title.as_str(),
            "No results for \u{201c}zzz\u{201d}"
        );

        let loading_page = Page {
            more: Some(More::Search("tok".into())),
            ..base_page.clone()
        };
        let loading_ctx = FindContext {
            page: &loading_page,
            ..done_ctx
        };
        let (loading_rows, loading_shown, _) = run_query(&loading_ctx, "zzz", |_| None);
        assert_eq!(loading_shown, 0);
        assert!(
            loading_rows.is_empty(),
            "must not show No results while more batches are still loading"
        );
    }
}
