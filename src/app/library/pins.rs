//! Pinning songs, albums, playlists and artists to Library from their menus:
//! Library's Pinned row, the mark on its other cards, and the sidebar's
//! pinned playlists. Pins are kept on this PC only.

use std::{collections::HashMap, rc::Rc};

use slint::{Model, ModelRc, SharedString, VecModel};

use crate::api::{Card, CardKind, Route, Section};
use crate::app::{
    App, State,
    browse::actions::{card_kind, find_song},
};
use crate::i18n::tr;
use crate::settings::Pins;
use crate::{CardItem, RowItem};

/// Library's Pinned row's `section`, as its cards are the pins, not the page's.
pub(in crate::app) const PINNED: i32 = -1;

/// The page's cards, and the pins, which Library shows as cards too.
pub(in crate::app) fn shown_cards(state: &State) -> impl Iterator<Item = &Card> {
    (state.page.sections.iter())
        .flat_map(Section::cards)
        .chain(state.settings.pinned.cards())
}

/// A card by kind and ID: on the page, pinned, or in the sidebar.
pub(in crate::app) fn find_card<'a>(
    state: &'a State,
    kind: CardKind,
    id: &str,
) -> Option<&'a Card> {
    (shown_cards(state).chain(&state.library)).find(|c| c.kind == kind && c.id == id)
}

/// Library's Pinned row, first pinned first, with Library's own card where it
/// lists one; an older version's untitled pin shows only there.
pub(in crate::app) fn pinned_cards(pins: &Pins, sections: &[Section]) -> Vec<Card> {
    let pin_cards = pins.cards();
    if pin_cards.is_empty() {
        return Vec::new();
    }
    let card_count: usize = sections.iter().map(|s| s.cards().len()).sum();
    let mut by_key: HashMap<(u8, &str), &Card> = HashMap::with_capacity(card_count);
    for card in sections.iter().flat_map(Section::cards) {
        by_key
            .entry((card.kind as u8, card.id.as_str()))
            .or_insert(card);
    }
    pin_cards
        .iter()
        .filter_map(|pin| {
            by_key
                .get(&(pin.kind as u8, pin.id.as_str()))
                .copied()
                .or((!pin.title.is_empty()).then_some(pin))
        })
        .cloned()
        .collect()
}

// walks both base and filtered rows, skipping Library's own Pinned shelf
fn pin_models<'a>(
    rows: &'a VecModel<RowItem>,
    find_rows: Option<&'a VecModel<RowItem>>,
) -> impl Iterator<Item = (ModelRc<CardItem>, usize)> + 'a {
    rows.iter()
        .chain(find_rows.into_iter().flat_map(|r| r.iter()))
        .filter(|r| r.section != PINNED)
        .map(|r| (r.cards, 0))
}

// collects pinned flag flips before mutating models so the state borrow drops first
fn collect_pin_marks(
    pins: &Pins,
    models: impl Iterator<Item = (ModelRc<CardItem>, usize)>,
) -> Vec<(ModelRc<CardItem>, usize, CardItem)> {
    let mut marks = Vec::new();
    for (cards, from) in models {
        for i in from..cards.row_count() {
            let Some(mut card) = cards.row_data(i) else {
                continue;
            };
            let pinned = card_kind(&card.kind).is_some_and(|kind| pins.has(kind, &card.id));
            if card.pinned != pinned {
                card.pinned = pinned;
                marks.push((cards.clone(), i, card));
            }
        }
    }
    marks
}

impl App {
    /// The page's own card, by the route shown, as `state.route` moves on
    /// while the next page loads.
    fn header_card(&self, state: &State) -> Option<Card> {
        Card::pinning(
            self.rows_route.borrow().as_ref()?,
            state.page.header.as_ref()?,
        )
    }

    /// What a menu's pin acts on: the page's own from `"header"`, a song
    /// from wherever it shows, or a card on the page, in the sidebar or pinned.
    fn card_of(&self, kind: &str, id: &str) -> Option<Card> {
        let state = self.state.borrow();
        if kind == "header" {
            let mut card = self.header_card(&state)?;
            // An artist's own picture, should a card of theirs be at hand,
            // rather than its banner's centre.
            let cached = (state.page_cache.values()).flat_map(|(page, _)| &page.sections);
            if card.kind == CardKind::Artist
                && let Some(thumb) = (state.page.sections.iter().chain(cached))
                    .flat_map(Section::cards)
                    .find(|c| c.kind == CardKind::Artist && c.id == card.id)
                    .and_then(|c| c.thumb.clone())
            {
                card.thumb = Some(thumb);
            }
            return Some(card);
        }
        match card_kind(kind)? {
            CardKind::Song => find_song(&state, id)
                .filter(|t| !t.is_local())
                .map(Card::song),
            kind => find_card(&state, kind, id).cloned(),
        }
    }

    /// The menu entry pinning what a menu acts on; none signed out, as
    /// Library, where pins show, is then only a sign-in prompt.
    pub(in crate::app) fn pin_label(&self, kind: &str, id: &str) -> SharedString {
        let state = self.state.borrow();
        if !state.signed_in {
            return SharedString::new();
        }
        // Without `card_of`'s look for an artist's picture.
        let header = (kind == "header")
            .then(|| self.header_card(&state))
            .flatten();
        let target = match &header {
            Some(card) => Some((card.kind, card.id.as_str())),
            None => card_kind(kind).map(|k| (k, id)),
        };
        let Some((kind, id)) = target else {
            return SharedString::new();
        };
        if state.settings.pinned.has(kind, id) {
            tr!("Unpin from library").into()
        } else {
            tr!("Pin to library").into()
        }
    }

    /// Pins or unpins it, then shows the pins as they now are: the sidebar's
    /// order should a playlist's change, and Library's Pinned row and marks.
    pub(in crate::app) fn toggle_pin(self: &Rc<Self>, kind: &str, id: &str) {
        let Some(card) = self.card_of(kind, id) else {
            return;
        };
        let playlist = card.kind == CardKind::Playlist;
        let mut pinning = false;
        self.update_settings(|s| {
            pinning = !s.pinned.remove(card.kind, &card.id);
            if pinning {
                s.pinned.add(card);
            }
        });
        self.toast(if pinning {
            tr!("Pinned to your library")
        } else {
            tr!("Unpinned from your library")
        });
        if playlist {
            self.list_library();
        }
        self.show_pins();
        self.mark_pins();
    }

    // updates pinned flags on both base rows and any active find rows
    pub(in crate::app) fn mark_pins(&self) {
        let rows = self.rows();
        let find_rows = self.find_rows.borrow().clone();
        self.mark_cards(pin_models(&rows, find_rows.as_deref()));
    }

    /// Marks which of Library's cards are pinned, in each model from the index given.
    pub(in crate::app) fn mark_cards(
        &self,
        models: impl Iterator<Item = (ModelRc<CardItem>, usize)>,
    ) {
        if self.rows_route.borrow().as_ref() != Some(&Route::Library) {
            return;
        }
        let marks = collect_pin_marks(&self.state.borrow().settings.pinned, models);
        for (cards, i, card) in marks {
            cards.set_row_data(i, card);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardLayout;

    #[test]
    fn pins_lead_library_in_the_order_pinned() {
        let grid = |title: &str, cards| Section::Cards {
            title: title.into(),
            cards,
            layout: CardLayout::Grid,
        };
        let sections = [
            grid(
                "Playlists",
                vec![
                    Card::bare(CardKind::Playlist, "a", "Listed a"),
                    Card::bare(CardKind::Playlist, "b", "Listed b"),
                ],
            ),
            grid("Albums", vec![Card::bare(CardKind::Album, "b", "Album b")]),
        ];
        let pins: Pins = [
            Card::bare(CardKind::Song, "v", "Song"),
            Card::bare(CardKind::Album, "b", "Pinned b"),
            Card::bare(CardKind::Playlist, "b", "Pinned playlist b"),
            Card::bare(CardKind::Playlist, "a", "Old name"),
            Card::bare(CardKind::Playlist, "gone", ""),
            Card::bare(CardKind::Artist, "UC1", "Not in Library"),
        ]
        .into_iter()
        .collect();
        let titles: Vec<String> = (pinned_cards(&pins, &sections).into_iter())
            .map(|c| c.title)
            .collect();
        assert_eq!(
            titles,
            ["Song", "Album b", "Listed b", "Listed a", "Not in Library"],
            "Library's own card where it lists one, of the same kind, though IDs repeat across kinds"
        );
        let untitled: Pins = [Card::bare(CardKind::Playlist, "gone", "")]
            .into_iter()
            .collect();
        assert!(pinned_cards(&untitled, &sections).is_empty());
        assert!(pinned_cards(&Pins::default(), &sections).is_empty());
    }

    #[test]
    fn pin_models_updates_base_and_find_rows_without_touching_pinned_shelf() {
        let card = |id: &str, pinned: bool| CardItem {
            kind: "album".into(),
            id: id.into(),
            pinned,
            ..Default::default()
        };
        let make_rows = || {
            let pinned_shelf = ModelRc::new(VecModel::from(vec![card("a", false)]));
            let albums = ModelRc::new(VecModel::from(vec![card("a", false), card("b", true)]));
            let rows = VecModel::from(vec![
                RowItem {
                    section: PINNED,
                    cards: pinned_shelf.clone(),
                    ..Default::default()
                },
                RowItem {
                    section: 0,
                    cards: albums.clone(),
                    ..Default::default()
                },
            ]);
            (rows, pinned_shelf, albums)
        };

        let (base_rows, base_pinned, base_albums) = make_rows();
        let (find_rows, find_pinned, find_albums) = make_rows();
        let pins: Pins = [Card::bare(CardKind::Album, "a", "Album A")]
            .into_iter()
            .collect();

        for (cards, i, updated) in
            collect_pin_marks(&pins, pin_models(&base_rows, Some(&find_rows)))
        {
            cards.set_row_data(i, updated);
        }

        assert!(!base_pinned.row_data(0).unwrap().pinned);
        assert!(base_albums.row_data(0).unwrap().pinned);
        assert!(!base_albums.row_data(1).unwrap().pinned);
        assert!(!find_pinned.row_data(0).unwrap().pinned);
        assert!(find_albums.row_data(0).unwrap().pinned);
        assert!(!find_albums.row_data(1).unwrap().pinned);
    }
}
