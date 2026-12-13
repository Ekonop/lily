use std::collections::HashSet;

use slint::{Image, SharedString};

use crate::app::{State, s};
use crate::{
    CardItem, RowItem, RowKind, TrackItem,
    api::{self, Card, CardKind, Track},
    downloads::Downloads,
    i18n::trn,
    images,
    settings::{Episodes, LocalPlaylist, PlaylistFolder},
};

/// Multi-select key for a track row: its playlist entry ID when present, else its track ID.
pub(in crate::app) fn track_select_key(track: &Track) -> &str {
    track.set_video_id.as_deref().unwrap_or(&track.id)
}

/// An episode shows its show as the artist, leading to it, and its date as the album;
/// fills episode progress, listened mark and multi-select state.
pub(in crate::app) fn track_item_with(
    track: &Track,
    number: usize,
    downloads: &Downloads,
    episodes: &Episodes,
    selected_keys: &HashSet<String>,
) -> TrackItem {
    let episode = track.episode.as_deref();
    let is_episode = track.is_episode();
    let episode_progress = if is_episode {
        episodes
            .progress_with_duration(&track.id, track.duration)
            .unwrap_or(-1.0)
    } else {
        -1.0
    };
    TrackItem {
        id: s(&track.id),
        title: s(&track.title),
        artists: s(track.artist_names()),
        album: s(episode.map_or(track.album_name(), |e| e.date.as_str())),
        duration: s(track.duration.map(api::format_duration).unwrap_or_default()),
        // Start track rows bare so RowArt and lazy shelves track every decoded image.
        art: Image::default(),
        number: s(number.to_string()),
        has_artist: track.artist_page().is_some(),
        has_album: track.album_id().is_some(),
        downloaded: downloads.contains(&track.id),
        download_failed: false,
        download_error: SharedString::new(),
        saved_cache: false,
        local: track.is_local(),
        episode: episode.is_some(),
        radio: track.seeds_radio(),
        explicit: track.explicit,
        episode_progress,
        listened: is_episode && episodes.is_listened(&track.id),
        selected: selected_keys.contains(track_select_key(track)),
        rating: track.rating.index(),
    }
}

pub(super) fn apply_download_status(
    item: &mut TrackItem,
    download_failed: bool,
    download_error: Option<&str>,
    saved_cache: bool,
) {
    item.download_failed = download_failed;
    item.download_error = download_error.map_or_else(SharedString::new, s);
    item.saved_cache = saved_cache;
}

/// Whether `id`'s download failed, and why when `show_error` (only Downloads' failed list says).
pub(in crate::app) fn download_status(
    state: &State,
    id: &str,
    show_error: bool,
) -> (bool, Option<&'static str>) {
    let reason = state.download_failed_reason(id);
    (reason.is_some(), reason.filter(|_| show_error))
}

fn apply_state_download_status(
    item: &mut TrackItem,
    id: &str,
    state: &State,
    show_error: bool,
    saved_cache: bool,
) {
    let (failed, error) = download_status(state, id, show_error);
    apply_download_status(item, failed, error, saved_cache);
}

/// `track_item_with` plus this run's download failures and the saved-cache flag.
pub(super) fn track_item_for(
    track: &Track,
    number: usize,
    state: &State,
    show_error: bool,
    saved_cache: bool,
) -> TrackItem {
    let mut item = track_item_with(
        track,
        number,
        &state.downloads,
        &state.episodes,
        &state.page_selected,
    );
    apply_state_download_status(&mut item, &track.id, state, show_error, saved_cache);
    item
}

fn track_number(track: &Track, index: usize, numbered: bool) -> usize {
    if numbered {
        track.track_nr.map_or(index + 1, usize::from)
    } else {
        index + 1
    }
}

pub(in crate::app) fn track_row_with(
    track: &Track,
    index: usize,
    numbered: bool,
    section: usize,
    downloads: &Downloads,
    episodes: &Episodes,
    selected_keys: &HashSet<String>,
) -> RowItem {
    let number = track_number(track, index, numbered);
    RowItem {
        kind: RowKind::Track,
        track: track_item_with(track, number, downloads, episodes, selected_keys),
        numbered,
        show_album: !numbered,
        section: section as i32,
        index: index as i32,
        ..Default::default()
    }
}

/// `track_row_with` plus this run's download failures and the saved-cache flag.
pub(in crate::app) fn track_row_for(
    track: &Track,
    index: usize,
    numbered: bool,
    section: usize,
    state: &State,
    show_error: bool,
    saved_cache: bool,
) -> RowItem {
    let mut row = track_row_with(
        track,
        index,
        numbered,
        section,
        &state.downloads,
        &state.episodes,
        &state.page_selected,
    );
    apply_state_download_status(&mut row.track, &track.id, state, show_error, saved_cache);
    row
}

pub(in crate::app) fn card_item(card: &Card, edge: u32) -> CardItem {
    CardItem {
        art: images::cached_or_empty(card.thumb.as_deref(), edge),
        ..bare_card(card)
    }
}

/// `card_item` without its art, for a lazy grid to load once near the screen.
pub(in crate::app) fn bare_card(card: &Card) -> CardItem {
    CardItem {
        kind: s(card.kind.as_str()),
        id: s(&card.id),
        title: s(&card.title),
        subtitle: s(&card.subtitle),
        round: card.kind == CardKind::Artist,
        icon: SharedString::new(),
        ..Default::default()
    }
}

/// Card for a local playlist folder; the UI draws its folder icon when `kind == "folder"`.
pub(in crate::app) fn folder_card_item(folder: &PlaylistFolder) -> CardItem {
    let count = folder.playlists.len() as u64;
    CardItem {
        kind: s("folder"),
        id: s(&folder.id),
        title: s(&folder.name),
        subtitle: s(trn!("{n} playlist", "{n} playlists", count)),
        icon: SharedString::new(),
        ..Default::default()
    }
}

/// Card-sized artwork URL from a local playlist's first song, if any.
pub(in crate::app) fn local_playlist_thumb(playlist: &LocalPlaylist) -> Option<String> {
    playlist
        .tracks
        .first()
        .and_then(|t| t.thumb.as_deref())
        .map(|url| api::resize_thumb(url, api::CARD_THUMB))
}

// Start local playlist cards bare so sidebar and Library load them at the right size lazily.
pub(in crate::app) fn local_playlist_card_item(playlist: &LocalPlaylist) -> CardItem {
    CardItem {
        kind: s("local-playlist"),
        id: s(&playlist.id),
        title: s(&playlist.title),
        subtitle: s(api::songs(playlist.tracks.len() as u64)),
        icon: SharedString::new(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Episode;

    #[test]
    fn select_key_prefers_set_video_id() {
        let mut track = Track {
            id: "vid12345678".into(),
            ..Default::default()
        };
        assert_eq!(track_select_key(&track), "vid12345678");
        track.set_video_id = Some("entry-1".into());
        assert_eq!(track_select_key(&track), "entry-1");
    }

    #[test]
    fn track_item_with_fills_explicit_episode_and_selection_fields() {
        let downloads = Downloads::default();
        let mut episodes = Episodes::default();
        episodes.leave("ep1", 300.0, 600.0, true);
        episodes.set_listened("ep2", true);
        let selected = HashSet::from(["entry-ep1".to_owned()]);

        let ep1 = Track {
            id: "ep1".into(),
            title: "One".into(),
            duration: Some(600),
            explicit: true,
            episode: Some(Box::new(Episode::default())),
            set_video_id: Some("entry-ep1".into()),
            ..Default::default()
        };
        let item1 = track_item_with(&ep1, 1, &downloads, &episodes, &selected);
        assert!(item1.explicit);
        assert!(item1.episode);
        assert!((item1.episode_progress - 0.5).abs() < 1e-6);
        assert!(!item1.listened);
        assert!(item1.selected);

        let ep2 = Track {
            id: "ep2".into(),
            title: "Two".into(),
            episode: Some(Box::new(Episode::default())),
            ..Default::default()
        };
        let item2 = track_item_with(&ep2, 2, &downloads, &episodes, &selected);
        assert_eq!(item2.episode_progress, -1.0);
        assert!(item2.listened);
        assert!(!item2.selected);

        let song = Track {
            id: "ep1".into(),
            title: "Plain song".into(),
            explicit: true,
            ..Default::default()
        };
        let song_item = track_item_with(&song, 3, &downloads, &episodes, &selected);
        assert!(song_item.explicit);
        assert_eq!(song_item.episode_progress, -1.0);
        assert!(!song_item.listened);
        assert!(!song_item.download_failed);
        assert!(song_item.download_error.is_empty());
        assert!(!song_item.saved_cache);
    }

    #[test]
    fn apply_download_status_sets_failure_flags_reason_and_saved_cache() {
        let mut item = track_item_with(
            &Track {
                id: "vid12345678".into(),
                title: "Song".into(),
                ..Default::default()
            },
            1,
            &Downloads::default(),
            &Episodes::default(),
            &HashSet::new(),
        );
        apply_download_status(&mut item, true, Some("Not available"), false);
        assert!(item.download_failed);
        assert_eq!(item.download_error.as_str(), "Not available");
        assert!(!item.saved_cache);

        apply_download_status(&mut item, true, None, true);
        assert!(item.download_failed);
        assert!(item.download_error.is_empty());
        assert!(item.saved_cache);

        apply_download_status(&mut item, false, None, false);
        assert!(!item.download_failed);
        assert!(item.download_error.is_empty());
        assert!(!item.saved_cache);
    }

    #[test]
    fn folder_and_local_playlist_cards_set_kinds_and_counts() {
        let folder = PlaylistFolder {
            id: "f1".into(),
            name: "Workout".into(),
            playlists: vec![
                Card::bare(CardKind::Playlist, "PL1", "A"),
                Card::bare(CardKind::Playlist, "PL2", "B"),
            ],
        };
        let card = folder_card_item(&folder);
        assert_eq!(card.kind.as_str(), "folder");
        assert_eq!(card.id.as_str(), "f1");
        assert_eq!(card.title.as_str(), "Workout");
        assert_eq!(card.subtitle.as_str(), "2 playlists");

        let local = LocalPlaylist {
            id: "lp1".into(),
            title: "Late Night".into(),
            tracks: vec![Track {
                id: "aaaaaaaaaaa".into(),
                ..Default::default()
            }],
        };
        let local_card = local_playlist_card_item(&local);
        assert_eq!(local_card.kind.as_str(), "local-playlist");
        assert_eq!(local_card.id.as_str(), "lp1");
        assert_eq!(local_card.title.as_str(), "Late Night");
        assert_eq!(local_card.subtitle.as_str(), "1 song");
    }
}
