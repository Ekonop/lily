//! Loading artwork, and the rows of long lists asking for theirs only once
//! on screen, so a fast scroll or a long list doesn't download or hold every one.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque, hash_map::Entry},
    rc::Rc,
    time::Duration,
};

use slint::{ComponentHandle, Image, Model, ModelRc, Timer, TimerMode};
use tokio::task::AbortHandle;

use super::App;
use crate::{
    AppWindow, LyricShare, ReplayStory, StoryRow,
    api::{self, Page, Section, Track},
    images,
};

/// Least span of rows around the last ask kept on screen, and of newer asks
/// a waiting download outlives; tall windows widen it to their row count.
const RECENT_ASKS: usize = 24;
/// Row thumbnails kept per list model before dropping the oldest off-screen ones.
const KEEP_ROW_ART: usize = 48;
/// Shortest list row (nav chips in `layout.slint`'s `Rows`), so no screen holds more.
const ART_ROW_HEIGHT: f32 = 48.0;
/// First-viewport Home artwork prefetch bounds.
const HOME_CARD_SHELVES: usize = 2;
const HOME_CARDS_PER_SHELF: usize = 6;
const HOME_TRACKS_LIMIT: usize = 9;

thread_local! {
    /// Active Home artwork prefetch handles aborted on navigation or hide.
    static HOME_PREFETCH: RefCell<Vec<AbortHandle>> = RefCell::default();
}

fn should_prefetch_home(skips_prefetch: bool, art_hidden: bool) -> bool {
    !skips_prefetch && !art_hidden
}

fn clear_story_row_art(rows: &ModelRc<StoryRow>) {
    for i in 0..rows.row_count() {
        if let Some(mut row) = rows.row_data(i).filter(|r| has(&r.art)) {
            row.art = Image::default();
            rows.set_row_data(i, row);
        }
    }
}

fn story_rows_missing_art(rows: &ModelRc<StoryRow>) -> bool {
    (0..rows.row_count()).any(|i| rows.row_data(i).is_some_and(|r| !has(&r.art)))
}

fn story_missing_art(story: &ReplayStory<'_>) -> bool {
    !has(&story.get_cover())
        || !has(&story.get_backdrop())
        || story_rows_missing_art(&story.get_songs())
        || story_rows_missing_art(&story.get_albums())
}

/// Collects bounded first-viewport artwork URLs and logical edges from Home sections,
/// each cover once at the largest edge it's shown at.
fn home_prefetch_urls(page: &Page) -> Vec<(&str, u32)> {
    let mut urls: Vec<(&str, u32)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut add = |url, edge| match seen.entry(api::canonical_key(url)) {
        Entry::Occupied(at) => {
            let slot = &mut urls[*at.get()];
            if edge > slot.1 {
                *slot = (url, edge);
            }
        }
        Entry::Vacant(at) => {
            at.insert(urls.len());
            urls.push((url, edge));
        }
    };
    let mut card_shelves = 0usize;
    let mut saw_tracks = false;
    for section in &page.sections {
        match section {
            Section::Cards { cards, .. } if card_shelves < HOME_CARD_SHELVES => {
                let mut added = 0usize;
                for url in cards
                    .iter()
                    .filter_map(|c| c.thumb.as_deref())
                    .take(HOME_CARDS_PER_SHELF)
                {
                    add(url, images::CARD);
                    added += 1;
                }
                if added > 0 {
                    card_shelves += 1;
                }
            }
            Section::Tracks { tracks, .. } if !saw_tracks => {
                let mut added = 0usize;
                for url in tracks
                    .iter()
                    .filter_map(|t| t.thumb.as_deref())
                    .take(HOME_TRACKS_LIMIT)
                {
                    add(url, images::ROW);
                    added += 1;
                }
                if added > 0 {
                    saw_tracks = true;
                }
            }
            _ => {}
        }
        if card_shelves >= HOME_CARD_SHELVES && saw_tracks {
            break;
        }
    }
    urls
}

/// A list's rows asking for their artwork.
type PendingRow = (fn(&Rc<App>, usize), usize);

#[derive(Default)]
pub(super) struct RowArt {
    /// How many have asked, so a download left waiting by a fast scroll is skipped.
    asks: Cell<u64>,
    /// The last to ask, which is on screen.
    last: Cell<usize>,
    /// Rows given art, oldest first.
    kept: RefCell<VecDeque<usize>>,
    /// Rows that asked while the window was hidden, to load once shown, as a
    /// row asks only as its art goes.
    held: RefCell<Vec<usize>>,
    /// Coalesced `(loader, row)` asks waiting for the current Slint layout pass to end.
    pending_rows: RefCell<Vec<PendingRow>>,
    /// Single reusable 0 ms timer flushing `pending_rows`.
    flush_timer: Timer,
    /// Whether `flush_timer` has already been started with its callback.
    flush_armed: Cell<bool>,
}

impl RowArt {
    /// Forgets the rows given art, as their model was rebuilt. Held rows
    /// stay, as their loaders look again at what each row holds.
    pub(super) fn reset(&self) {
        self.kept.borrow_mut().clear();
    }

    fn hold(&self, row: usize) {
        let mut held = self.held.borrow_mut();
        if !held.contains(&row) {
            held.push(row);
        }
    }

    /// Notes `row` given art (deduped to the back) and returns rows whose art to drop.
    fn keep(&self, row: usize, span: usize) -> Vec<usize> {
        let mut kept = self.kept.borrow_mut();
        if let Some(pos) = kept.iter().position(|&r| r == row) {
            kept.remove(pos);
        }
        kept.push_back(row);
        overflow(&mut kept, self.last.get(), span)
    }
}

/// Rows of `row_height` the window is tall enough to show, plus one partly
/// shown at each end.
pub(super) fn visible_rows(ui: &AppWindow, row_height: f32) -> usize {
    let scale = ui.window().scale_factor().max(1.0);
    let logical_height = ui.window().size().height as f32 / scale;
    ((logical_height / row_height).ceil() as usize).saturating_add(2)
}

/// Takes the oldest of `kept` past the cap, skipping those within `span`
/// rows of `last`, which may be on screen and keep theirs. `span` must cover
/// the screen's rows, or its ends release each other's art forever.
fn overflow(kept: &mut VecDeque<usize>, last: usize, span: usize) -> Vec<usize> {
    let cap = KEEP_ROW_ART.max(span * 2);
    let mut released = Vec::new();
    let mut near = 0;
    while kept.len() > cap && near < kept.len() {
        let Some(row) = kept.pop_front() else { break };
        if row.abs_diff(last) <= span {
            kept.push_back(row);
            near += 1;
        } else {
            released.push(row);
        }
    }
    released
}

impl App {
    pub(super) fn load_image(
        self: &Rc<Self>,
        url: Option<String>,
        edge: u32,
        apply: impl FnOnce(&Rc<Self>, Image) + 'static,
    ) {
        self.load_image_while(url, edge, |_| true, apply);
    }

    /// `load_image` for an image skipped if, once its turn to download
    /// comes, it is no longer `wanted`.
    pub(super) fn load_image_while(
        self: &Rc<Self>,
        url: Option<String>,
        edge: u32,
        wanted: impl FnOnce(&Rc<Self>) -> bool + 'static,
        apply: impl FnOnce(&Rc<Self>, Image) + 'static,
    ) {
        self.load_image_or(url, edge, wanted, apply, |_| {});
    }

    /// Like `load_image_while`, running `fallback` if `url` is missing or fails to load.
    pub(super) fn load_image_or(
        self: &Rc<Self>,
        url: Option<String>,
        edge: u32,
        wanted: impl FnOnce(&Rc<Self>) -> bool + 'static,
        apply: impl FnOnce(&Rc<Self>, Image) + 'static,
        fallback: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        let Some(url) = url else {
            fallback(self);
            return;
        };
        if let Some(image) = images::cached(&url, edge) {
            apply(self, image);
            return;
        }
        let app = Rc::clone(self);
        let rt = self.rt.clone();
        let _ = slint::spawn_local(async move {
            match images::load(&rt, &url, edge, || wanted(&app)).await {
                Some(image) => apply(&app, image),
                None => fallback(&app),
            }
        });
    }

    /// Rows ask during Slint's layout pass, so the model is changed once it ends.
    pub(super) fn on_row_art(self: &Rc<Self>, load: fn(&Rc<Self>, usize), row: i32) {
        let Ok(row) = usize::try_from(row) else {
            return;
        };
        {
            let mut pending = self.row_art.pending_rows.borrow_mut();
            if !pending
                .iter()
                .any(|&(f, r)| r == row && std::ptr::fn_addr_eq(f, load))
            {
                pending.push((load, row));
            }
        }
        if !self.row_art.flush_timer.running() {
            if self.row_art.flush_armed.get() {
                self.row_art.flush_timer.restart();
            } else {
                self.row_art.flush_armed.set(true);
                let weak = Rc::downgrade(self);
                self.row_art
                    .flush_timer
                    .start(TimerMode::SingleShot, Duration::ZERO, move || {
                        if let Some(app) = weak.upgrade() {
                            app.flush_row_art();
                        }
                    });
            }
        }
    }

    fn flush_row_art(self: &Rc<Self>) {
        for (load, row) in self.row_art.pending_rows.take() {
            load(self, row);
        }
    }

    /// A list row's artwork, asked for by `row` once on screen, put in by
    /// `apply` while the row still `wants` it. Skipped should a screenful
    /// more rows of the `list` ask before its download's turn comes. Rows
    /// past the cap lose theirs to `release`, to ask again if shown.
    pub(super) fn load_row_image(
        self: &Rc<Self>,
        url: Option<String>,
        row: usize,
        list: fn(&Self) -> &RowArt,
        wants: impl Fn(&Rc<Self>) -> bool + Clone + 'static,
        apply: impl FnOnce(&Rc<Self>, Image) + 'static,
        release: fn(&Rc<Self>, usize),
    ) {
        // Hidden, the row is held, and loaded once shown.
        let shown = move |app: &Rc<Self>| {
            if app.art_hidden.get() {
                list(app).hold(row);
            }
            !app.art_hidden.get()
        };
        if !shown(self) {
            return;
        }
        let span = RECENT_ASKS.max(visible_rows(&self.ui(), ART_ROW_HEIGHT));
        let ask = list(self).asks.get() + 1;
        list(self).asks.set(ask);
        list(self).last.set(row);
        let still = wants.clone();
        self.load_image_while(
            url,
            images::ROW,
            move |app| list(app).asks.get() - ask < span as u64 && shown(app) && still(app),
            move |app, image| {
                if shown(app) && wants(app) {
                    apply(app, image);
                    for old in list(app).keep(row, span) {
                        release(app, old);
                    }
                }
            },
        );
    }

    /// Cancels any queued Home artwork prefetch when leaving Home or hiding the window.
    pub(super) fn cancel_home_art_prefetch(&self) {
        HOME_PREFETCH.with_borrow_mut(|handles| {
            for handle in handles.drain(..) {
                handle.abort();
            }
        });
    }

    /// Prefetches bounded first-viewport Home artwork in the low-priority lane.
    pub(super) fn prefetch_home_art(&self, page: &Page) {
        self.cancel_home_art_prefetch();
        if !should_prefetch_home(self.skips_prefetch(), self.art_hidden.get()) {
            return;
        }
        let handles: Vec<AbortHandle> = home_prefetch_urls(page)
            .into_iter()
            .filter_map(|(url, edge)| images::prefetch(&self.rt, url, edge))
            .collect();
        HOME_PREFETCH.with_borrow_mut(|slot| *slot = handles);
    }

    /// Drops caches and closed overlays' artwork while hidden, keeping what's on show
    /// so restoring never flashes placeholders.
    pub(super) fn hide_art(self: &Rc<Self>, hidden: bool) {
        if self.art_hidden.replace(hidden) == hidden {
            return;
        }
        let ui = self.ui();
        if hidden {
            self.cancel_home_art_prefetch();
            self.hide_sidebar_art();
            if !ui.get_queue_shown() {
                self.queue_art.reset();
                self.queue_model.clear_art();
            }
            if !ui.get_related_shown() {
                self.related_art.reset();
                for i in 0..self.related_model.row_count() {
                    self.drop_related_art(i);
                }
            }
            self.stop_motion();
            ui.set_np_motion(Image::default());
            if !ui.get_full_player() {
                if has(&ui.get_np_cover()) {
                    ui.set_np_cover(Image::default());
                }
                if has(&ui.get_np_backdrop()) {
                    ui.set_np_backdrop(Image::default());
                }
            }
            if !self.accounts_tab_shown() {
                self.hide_accounts();
            }
            let share = ui.global::<LyricShare>();
            if !share.get_open() && has(&share.get_cover()) {
                share.set_cover(Image::default());
            }
            let story = ui.global::<ReplayStory>();
            if !story.get_open() {
                if has(&story.get_cover()) {
                    story.set_cover(Image::default());
                }
                if has(&story.get_backdrop()) {
                    story.set_backdrop(Image::default());
                }
                clear_story_row_art(&story.get_songs());
                clear_story_row_art(&story.get_albums());
            }
            images::set_hidden(true);
        } else {
            images::set_hidden(false);
            for row in self.row_art.held.take() {
                self.load_row_art(row);
            }
            for row in self.queue_art.held.take() {
                self.load_queue_art(row);
            }
            for row in self.related_art.held.take() {
                self.load_related_art(row);
            }
            self.load_page_art();
            self.restore_sidebar_art();
            let current = self.state.borrow().queue.current().cloned();
            if !has(&ui.get_account_photo())
                && let Some(url) = self.active_account_photo_url()
            {
                self.show_account_photo(url);
            }
            if self.accounts_tab_shown() {
                self.show_accounts();
            }
            let story = ui.global::<ReplayStory>();
            if story.get_open() && story_missing_art(&story) {
                self.load_replay_story_art();
            }
            if ui.get_full_player() {
                if !has(&ui.get_np_cover()) {
                    self.load_cover();
                }
                self.refresh_motion();
            }
            if let Some(track) = current {
                self.restore_hidden_track_art(&ui, track);
            }
        }
    }

    fn playing_track_is(&self, id: &str) -> bool {
        self.state
            .borrow()
            .queue
            .current()
            .is_some_and(|t| t.id == id)
    }

    fn restore_hidden_track_art(self: &Rc<Self>, ui: &AppWindow, track: Track) {
        let art = ui.get_np_art().size();
        // Uncached hidden skips leave row-size art and the last accent, so load it in place.
        if track.thumb.is_some()
            && art.width.min(art.height) < images::target_pixels(images::PLAYER)
        {
            self.load_np_art(&track, self.matched_local_file(&track));
        } else if !has(&ui.get_np_backdrop())
            && let Some(url) = track.thumb.clone()
        {
            if let Some(backdrop) = images::backdrop(&url, images::PLAYER) {
                ui.set_np_backdrop(backdrop);
            } else {
                let id = track.id.clone();
                let still =
                    move |app: &Rc<Self>| !app.art_hidden.get() && app.playing_track_is(&id);
                let check = still.clone();
                self.load_image_while(Some(url.clone()), images::PLAYER, still, move |app, _| {
                    if check(app) {
                        app.ui().set_np_backdrop(
                            images::backdrop(&url, images::PLAYER).unwrap_or_default(),
                        );
                    }
                });
            }
        }
        let share = ui.global::<LyricShare>();
        if !share.get_open() || has(&share.get_cover()) {
            return;
        }
        let np_cover = ui.get_np_cover();
        if has(&np_cover) {
            share.set_cover(np_cover);
            return;
        }
        if let Some(header) = track
            .thumb
            .as_deref()
            .and_then(|u| images::cached(u, images::HEADER))
        {
            share.set_cover(header);
            return;
        }
        let np_art = ui.get_np_art();
        if has(&np_art) {
            share.set_cover(np_art);
        }
        let Some(url) = track.thumb else {
            return;
        };
        let id = track.id;
        let still = move |app: &Rc<Self>| {
            !app.art_hidden.get()
                && app.ui().global::<LyricShare>().get_open()
                && app.playing_track_is(&id)
        };
        let check = still.clone();
        self.load_image_while(Some(url), images::HEADER, still, move |app, image| {
            if check(app) {
                app.ui().global::<LyricShare>().set_cover(image);
            }
        });
    }
}

fn has(image: &Image) -> bool {
    image.size().width > 0
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn lets_go_of_old_row_art_away_from_the_screen() {
        let near = RECENT_ASKS;
        // Rows 0.. given art in order, the screen now at the last of them.
        let mut kept: VecDeque<usize> = (0..=KEEP_ROW_ART).collect();
        assert_eq!(overflow(&mut kept, KEEP_ROW_ART, near), [0]);
        assert_eq!(kept.len(), KEEP_ROW_ART);
        // Scrolled back to the top: the oldest are near it, so the newest go.
        kept.push_back(1_000);
        let released = overflow(&mut kept, 1, near);
        assert_eq!(released, [near + 2], "the first one far from the screen");
        assert!(kept.contains(&1) && kept.contains(&1_000));
        // Every row near the screen: none go, and the loop ends.
        let mut all_near: VecDeque<usize> = (0..=KEEP_ROW_ART).map(|_| 5).collect();
        assert!(overflow(&mut all_near, 5, near).is_empty());
    }

    #[test]
    fn row_art_keep_deduplicates_and_refreshes_recency() {
        let art = RowArt::default();
        art.last.set(1_000);
        for row in 0..KEEP_ROW_ART {
            assert!(art.keep(row, RECENT_ASKS).is_empty());
        }
        // Re-keeping row 0 moves it to the back without adding a duplicate or evicting.
        assert!(art.keep(0, RECENT_ASKS).is_empty());
        assert_eq!(art.kept.borrow().len(), KEEP_ROW_ART);
        assert_eq!(art.kept.borrow().back().copied(), Some(0));
        // Next new row evicts row 1 (now oldest), not row 0.
        assert_eq!(art.keep(1_000, RECENT_ASKS), [1]);
    }

    #[test]
    fn tall_screens_never_release_their_own_rows() {
        // Rows on screen ask as they show or lose their art, as Slint's rows do.
        for shown in [26, 40, 60] {
            let span = RECENT_ASKS.max(shown + 2);
            let art = RowArt::default();
            let mut with_art = HashSet::new();
            let tops = (0..=120).chain((0..120).rev());
            for top in tops {
                let screen = top..top + shown;
                for row in screen.clone() {
                    if with_art.insert(row) {
                        art.last.set(row);
                        for old in art.keep(row, span) {
                            assert!(!screen.contains(&old), "{shown} rows: {old} went on screen");
                            with_art.remove(&old);
                        }
                    }
                }
            }
            assert!(art.kept.borrow().len() <= span * 2);
        }
    }

    #[test]
    fn home_prefetch_respects_viewport_caps_dedup_and_gating() {
        use crate::api::{Card, CardKind, CardLayout, QueueMode, Track};

        assert!(should_prefetch_home(false, false));
        assert!(!should_prefetch_home(true, false));
        assert!(!should_prefetch_home(false, true));
        assert!(!should_prefetch_home(true, true));

        let card = |name: &str| Card {
            thumb: Some(format!(
                "https://lh3.googleusercontent.com/{name}=w120-h120-l80-rj"
            )),
            ..Card::bare(CardKind::Album, name, name)
        };
        let track = |name: &str| Track {
            id: name.into(),
            thumb: Some(format!(
                "https://lh3.googleusercontent.com/{name}=w60-h60-l80-rj"
            )),
            ..Default::default()
        };

        let page = Page {
            sections: vec![
                // Text-only chips shelf does not consume a card shelf slot.
                Section::Cards {
                    title: "Moods".into(),
                    cards: vec![Card::bare(CardKind::Genre, "g1", "Chill")],
                    layout: CardLayout::Chips,
                },
                // Card shelf 1: 8 cards -> capped at 6 (duplicate canonical URL deduped).
                Section::Cards {
                    title: "Shelf 1".into(),
                    cards: (0..8)
                        .map(|i| {
                            if i == 1 {
                                Card {
                                    thumb: Some(
                                        "https://lh3.googleusercontent.com/c0=w544-h544-l90-rj"
                                            .into(),
                                    ),
                                    ..Card::bare(CardKind::Album, "dup", "dup")
                                }
                            } else {
                                card(&format!("c{i}"))
                            }
                        })
                        .collect(),
                    layout: CardLayout::Carousel,
                },
                // Track shelf 1: 12 tracks -> capped at 9 at images::ROW; `c0` and `s2_0` are also
                // on cards, before and after, so both are fetched once at the larger CARD edge.
                Section::Tracks {
                    title: "Quick picks".into(),
                    tracks: (0..12)
                        .map(|i| match i {
                            0 => track("c0"),
                            1 => track("s2_0"),
                            _ => track(&format!("t{i}")),
                        })
                        .collect(),
                    mode: QueueMode::Radio,
                    numbered: false,
                },
                // Card shelf 2: 7 cards -> capped at 6 at images::CARD.
                Section::Cards {
                    title: "Shelf 2".into(),
                    cards: (0..7).map(|i| card(&format!("s2_{i}"))).collect(),
                    layout: CardLayout::Carousel,
                },
                // Card shelf 3 & track shelf 2 -> skipped beyond viewport budget.
                Section::Cards {
                    title: "Shelf 3".into(),
                    cards: vec![card("skip_card")],
                    layout: CardLayout::Carousel,
                },
                Section::Tracks {
                    title: "More songs".into(),
                    tracks: vec![track("skip_track")],
                    mode: QueueMode::Radio,
                    numbered: false,
                },
            ],
            ..Default::default()
        };

        let picked = home_prefetch_urls(&page);
        let card_urls: Vec<&str> = picked
            .iter()
            .filter(|(_, edge)| *edge == images::CARD)
            .map(|(u, _)| *u)
            .collect();
        let track_urls: Vec<&str> = picked
            .iter()
            .filter(|(_, edge)| *edge == images::ROW)
            .map(|(u, _)| *u)
            .collect();
        // Shelf 1 took 6 thumbs (5 unique) + Shelf 2 took 6 unique = 11 unique CARD URLs.
        // Tracks 0 and 1 share covers with cards, so 7 unique ROW URLs remain.
        assert_eq!(card_urls.len(), 11);
        assert_eq!(track_urls.len(), HOME_TRACKS_LIMIT - 2);
        assert!(card_urls.iter().any(|u| u.contains("/s2_0=")));
        assert!(!card_urls.iter().any(|u| u.contains("skip_card")));
        assert!(!track_urls.iter().any(|u| u.contains("skip_track")));
    }

    #[test]
    fn clear_story_row_art_drops_bitmaps_and_keeps_labels() {
        use slint::{Rgba8Pixel, SharedPixelBuffer, VecModel};

        let bitmap = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(2, 2));
        let model = ModelRc::new(VecModel::from(vec![
            StoryRow {
                title: "Song A".into(),
                subtitle: "Artist A".into(),
                art: bitmap.clone(),
            },
            StoryRow {
                title: "Song B".into(),
                subtitle: "Artist B".into(),
                art: Image::default(),
            },
        ]));
        assert!(has(&model.row_data(0).unwrap().art));
        assert!(story_rows_missing_art(&model));
        clear_story_row_art(&model);
        let first = model.row_data(0).unwrap();
        let second = model.row_data(1).unwrap();
        assert!(!has(&first.art));
        assert_eq!(first.title, "Song A");
        assert_eq!(first.subtitle, "Artist A");
        assert!(!has(&second.art));
        assert_eq!(second.title, "Song B");

        let full = ModelRc::new(VecModel::from(vec![StoryRow {
            title: "Song A".into(),
            subtitle: "Artist A".into(),
            art: bitmap,
        }]));
        assert!(!story_rows_missing_art(&full));
    }
}
