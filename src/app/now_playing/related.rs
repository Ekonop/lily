//! The side panel's Related tab: songs, playlists and artists like the one
//! playing, asked for only while the tab is open, once per song.

use std::{rc::Rc, time::Duration};

use slint::{ComponentHandle, Image, Model};
use tokio::task::AbortHandle;

use super::super::{App, s, window};
use crate::{
    Api as ApiGlobal, AppWindow, RelatedItem,
    api::{CardKind, Section, Track},
    i18n::{self, tr},
    lru::LruCache,
    settings::Settings,
};

/// Recent songs' answers kept in RAM so revisiting a track asks nothing.
const CACHE_LIMIT: usize = 64;
/// Settle delay before hitting YouTube for Related so rapid skips waste nothing.
const RELATED_SETTLE: Duration = Duration::from_millis(500);

/// What the tab shows, for the song it was asked for.
pub(in crate::app) struct Related {
    /// The song shown or on its way, and its ask, so a late answer is dropped.
    for_id: Option<String>,
    ask: u64,
    rows: Vec<Row>,
    cache: LruCache<Key, Shown>,
    /// Active remote fetch, aborted on leave or track change so skipped songs aren't downloaded.
    in_flight: Option<AbortHandle>,
}

impl Default for Related {
    fn default() -> Self {
        Self {
            for_id: None,
            ask: 0,
            rows: Vec::new(),
            cache: LruCache::new(CACHE_LIMIT),
            in_flight: None,
        }
    }
}

impl Related {
    fn abort_in_flight(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

/// A row's artwork and, for a song, the song itself.
type Row = (Option<String>, Option<Track>);
type Shown = (Vec<RelatedItem>, Vec<Row>);
/// Content language, region and song, so a locale change never serves the old language.
type Key = (String, Option<String>, String);

fn cache_key(settings: &Settings, id: String) -> Key {
    let (hl, gl) = settings.effective_locale();
    (hl, gl, id)
}

/// The rows for `sections`, each shelf's first carrying its title.
fn rows(sections: Vec<Section>) -> Shown {
    let mut items = Vec::new();
    let mut rows = Vec::new();
    for section in sections {
        let mut header = s(section.title());
        let mut push = |item: RelatedItem, thumb: Option<String>, track: Option<Track>| {
            items.push(RelatedItem {
                header: std::mem::take(&mut header),
                ..item
            });
            rows.push((thumb, track));
        };
        match section {
            Section::Tracks { tracks, .. } => {
                for track in tracks {
                    let item = RelatedItem {
                        id: s(&track.id),
                        kind: s("song"),
                        title: s(&track.title),
                        subtitle: s(track.artist_names()),
                        ..Default::default()
                    };
                    push(item, track.thumb.clone(), Some(track));
                }
            }
            Section::Cards { cards, .. } => {
                for card in cards {
                    let item = RelatedItem {
                        id: s(&card.id),
                        kind: s(card.kind.as_str()),
                        title: s(&card.title),
                        subtitle: s(&card.subtitle),
                        round: card.kind == CardKind::Artist,
                        ..Default::default()
                    };
                    push(item, card.thumb, card.track.map(|t| *t));
                }
            }
        }
    }
    (items, rows)
}

impl App {
    fn related_visible(&self, ui: &AppWindow) -> bool {
        ui.get_related_shown() && window::is_shown(ui)
    }

    /// Asks for the playing song's Related tab while it is open, settling skips by 500 ms.
    pub(in crate::app) fn load_related(self: &Rc<Self>) {
        self.load_related_inner(false);
    }

    fn load_related_inner(self: &Rc<Self>, immediate: bool) {
        let ui = self.ui();
        if !self.related_visible(&ui) {
            return;
        }
        let (fetch, (items, cached_rows)) = {
            let state = self.state.borrow();
            let track = state.queue.current().filter(|t| t.seeds_radio());
            let mut related = self.related.borrow_mut();
            let id = track.map(|t| t.id.clone());
            if related.for_id == id {
                // Nothing to ask for, so the wait `leave_related` began ends.
                if id.is_none() {
                    ui.global::<ApiGlobal>().set_related_loading(false);
                }
                return;
            }
            self.related_timer.stop();
            related.abort_in_flight();
            related.for_id.clone_from(&id);
            related.ask += 1;
            match id.map(|id| cache_key(&state.settings, id)) {
                None => (None, Shown::default()),
                Some(key) => match related.cache.get(&key) {
                    Some(hit) => (None, hit.clone()),
                    None => (Some((key, related.ask, state.account)), Shown::default()),
                },
            }
        };
        self.show_related(items, cached_rows);
        ui.global::<ApiGlobal>()
            .set_related_loading(fetch.is_some());
        let Some((key, ask, account)) = fetch else {
            return;
        };
        if immediate {
            self.fetch_related(key, ask, account);
            return;
        }
        self.after(&self.related_timer, RELATED_SETTLE, move |app| {
            let visible = app.related_visible(&app.ui());
            let ready = {
                let mut related = app.related.borrow_mut();
                if related.ask != ask {
                    false
                } else if !visible || app.state.borrow().account != account {
                    // Hidden or switched account during settle; clear so reopen reloads cleanly.
                    related.for_id = None;
                    false
                } else {
                    true
                }
            };
            if ready {
                app.fetch_related(key.clone(), ask, account);
            } else if !visible {
                app.ui().global::<ApiGlobal>().set_related_loading(false);
            }
        });
    }

    fn fetch_related(self: &Rc<Self>, key: Key, ask: u64, account: u64) {
        let api = self.api.clone();
        let id = key.2.clone();
        let handle = self.spawn(async move { api.related(&id).await }, move |app, result| {
            // The account before's answer is never kept; a tab still waiting on it asks again.
            if app.state.borrow().account != account {
                if app.related.borrow().ask == ask {
                    app.retry_related();
                }
                return;
            }
            let shown = result.map(|sections| {
                let shown = rows(sections);
                // Kept even when the song has moved on, for going back to it.
                app.related.borrow_mut().cache.set(key, shown.clone());
                shown
            });
            if app.related.borrow().ask != ask {
                return;
            }
            app.related.borrow_mut().in_flight = None;
            app.ui().global::<ApiGlobal>().set_related_loading(false);
            match shown {
                Ok((items, rows)) => app.show_related(items, rows),
                // `for_id` stays, so only Try again or another song asks again.
                Err(e) => {
                    log::warn!("related failed: {e}");
                    app.ui()
                        .global::<ApiGlobal>()
                        .set_related_error(tr!("Couldn't load: {}", i18n::text(&e)).into());
                }
            }
        });
        self.related.borrow_mut().in_flight = Some(handle);
    }

    /// Cancels any pending Related settle timer when the window hides so restore reloads cleanly.
    pub(in crate::app) fn pause_related_hidden(&self) {
        let was_waiting = self.related_timer.running();
        self.related_timer.stop();
        let mut related = self.related.borrow_mut();
        let had_fetch = related.in_flight.is_some();
        related.abort_in_flight();
        if was_waiting || had_fetch {
            related.for_id = None;
            related.ask += 1;
            drop(related);
            self.ui().global::<ApiGlobal>().set_related_loading(false);
        }
    }

    /// Asks again for the playing song's Related tab after a failure.
    pub(in crate::app) fn retry_related(self: &Rc<Self>) {
        self.related_timer.stop();
        {
            let mut related = self.related.borrow_mut();
            related.abort_in_flight();
            related.for_id = None;
        }
        self.load_related_inner(true);
    }

    /// Drops the last account's rows, shown and kept; an open tab asks again.
    pub(in crate::app) fn forget_related(self: &Rc<Self>) {
        self.related.borrow_mut().cache.clear();
        self.leave_related();
        self.load_related();
    }

    /// Drops the song left's rows and aborts any unlanded fetch so rapid skips waste nothing.
    pub(in crate::app) fn leave_related(&self) {
        self.related_timer.stop();
        {
            let mut related = self.related.borrow_mut();
            related.abort_in_flight();
            related.for_id = None;
            related.ask += 1;
        }
        let ui = self.ui();
        ui.global::<ApiGlobal>()
            .set_related_loading(self.related_visible(&ui));
        self.show_related(Vec::new(), Vec::new());
    }

    fn show_related(&self, items: Vec<RelatedItem>, rows: Vec<Row>) {
        self.ui()
            .global::<ApiGlobal>()
            .set_related_error(Default::default());
        self.related.borrow_mut().rows = rows;
        self.related_model.set_vec(items);
        self.related_art.reset();
    }

    /// Plays the song at Related row `row`, with its radio after.
    pub(in crate::app) fn play_related(self: &Rc<Self>, row: usize) {
        let track = self
            .related
            .borrow()
            .rows
            .get(row)
            .and_then(|(_, t)| t.clone());
        if let Some(track) = track {
            self.play_with_radio(track);
        }
    }

    /// Loads the artwork of Related row `index`, asked for by the row once on screen.
    pub(in crate::app) fn load_related_art(self: &Rc<Self>, index: usize) {
        let (Some(item), Some(url)) = (
            self.related_model.row_data(index),
            (self.related.borrow().rows.get(index)).and_then(|(thumb, _)| thumb.clone()),
        ) else {
            return;
        };
        let id = item.id;
        self.load_row_image(
            Some(url),
            index,
            |app| &app.related_art,
            move |app| {
                (app.related_model.row_data(index))
                    .is_some_and(|item| item.id == id && item.art.size().width == 0)
            },
            move |app, image| {
                if let Some(mut item) = app.related_model.row_data(index) {
                    item.art = image;
                    app.related_model.set_row_data(index, item);
                }
            },
            |app, row| app.drop_related_art(row),
        );
    }

    /// Lets go of Related row `row`'s artwork, should it have any.
    pub(in crate::app) fn drop_related_art(&self, row: usize) {
        if let Some(mut item) =
            (self.related_model.row_data(row)).filter(|i| i.art.size().width > 0)
        {
            item.art = Image::default();
            self.related_model.set_row_data(row, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Card, CardLayout, QueueMode};

    #[test]
    fn each_shelf_titles_its_first_row_and_songs_keep_their_track() {
        let track = Track {
            id: "TjsfgUkT0eg".into(),
            title: "Plug Walk".into(),
            thumb: Some("https://lh3.googleusercontent.com/a".into()),
            ..Default::default()
        };
        let sections = vec![
            Section::Tracks {
                title: "You might also like".into(),
                tracks: vec![track.clone(), track],
                mode: QueueMode::Radio,
                numbered: false,
            },
            Section::Cards {
                title: "Similar artists".into(),
                cards: vec![Card::bare(CardKind::Artist, "UCu", "Lil Uzi Vert")],
                layout: CardLayout::Carousel,
            },
        ];
        let (items, rows) = rows(sections);
        let headers: Vec<&str> = items.iter().map(|i| i.header.as_str()).collect();
        assert_eq!(headers, ["You might also like", "", "Similar artists"]);
        assert_eq!(items[0].kind, "song");
        assert!(rows[0].1.is_some() && rows[0].0.is_some());
        assert_eq!(items[2].kind, "artist");
        assert!(items[2].round && rows[2].1.is_none());
    }

    #[test]
    fn cache_answers_per_locale_and_keeps_up_to_cache_limit() {
        let japanese = Settings {
            content_language: Some("ja".into()),
            content_region: Some("JP".into()),
            ..Default::default()
        };
        let english = Settings {
            content_language: Some("en".into()),
            ..Default::default()
        };
        let mut related = Related::default();
        related
            .cache
            .set(cache_key(&japanese, "song".into()), Shown::default());
        assert!(
            related
                .cache
                .get(&cache_key(&japanese, "song".into()))
                .is_some()
        );
        assert!(
            related
                .cache
                .get(&cache_key(&english, "song".into()))
                .is_none()
        );
        for i in 0..CACHE_LIMIT {
            related
                .cache
                .set(cache_key(&english, i.to_string()), Shown::default());
        }
        assert!(
            related
                .cache
                .get(&cache_key(&japanese, "song".into()))
                .is_none()
        );
        assert_eq!(related.cache.len(), CACHE_LIMIT);
    }

    #[tokio::test]
    async fn leaving_aborts_in_flight_fetch() {
        let task = tokio::spawn(std::future::pending::<()>());
        let mut related = Related {
            in_flight: Some(task.abort_handle()),
            ..Related::default()
        };

        related.abort_in_flight();
        assert!(related.in_flight.is_none());
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
