//! The account's library and history, asked signed in.

use std::{borrow::Cow, collections::HashSet};

use crate::api::{
    Card, CardKind, LibraryList, LibrarySort, Result, Track, err,
    innertube::{Query, masks},
    model::token_hash,
    of_account,
    parse::{Browsed, List, UNEXPECTED, continued},
    signed_in,
};

/// The first page of saved playlists and any continuation token.
pub(super) async fn saved_playlists(q: &Query) -> Result<(Vec<Card>, Option<String>)> {
    let token = LibraryList::Playlists.token(LibrarySort::Added);
    library_cards(q, &token, CardKind::Playlist).await
}

pub(super) async fn library_cards(
    q: &Query,
    token: &str,
    kind: CardKind,
) -> Result<(Vec<Card>, Option<String>)> {
    let q = signed_in(q)?
        .pinned()
        .field_mask(masks::LIBRARY_CARDS_SHELF);
    let lang = q.hl();
    let json = q.continuation("browse", token).await;
    read_cards(&of_account(json.map_err(err)?)?, kind, &lang)
}

/// First page of `FEmusic_liked_videos` (Library > Songs) and its continuation token.
pub(super) async fn library_songs(
    q: &Query,
    sort: LibrarySort,
) -> Result<(Vec<Track>, Option<String>)> {
    let q = signed_in(q)?
        .pinned()
        .field_mask(masks::LIBRARY_SONGS_SHELF);
    let lang = q.hl();
    let token = LibraryList::Songs.token(sort);
    let json = q.continuation("browse", &token).await;
    let body = of_account(json.map_err(err)?)?;
    let list = continued(&body)?.ok_or(UNEXPECTED)?;
    Ok(super::playlist::rows_in(&list, &lang))
}

/// Crawls all of `Library > Songs` with the stripped artist-only mask for Explore's
/// "Your artists" filter, skipping thumbnails, menus, overlays and durations.
pub(super) async fn library_song_artists(q: &Query) -> Result<(HashSet<String>, HashSet<String>)> {
    let q = signed_in(q)?
        .pinned()
        .field_mask(masks::LIBRARY_SONG_ARTISTS_SHELF);
    let lang = q.hl();
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut used = HashSet::new();
    let mut token = Some(LibraryList::Songs.token(LibrarySort::Added));
    while let Some(asked) = token {
        if !used.insert(token_hash(&asked)) {
            break;
        }
        let json = q.continuation("browse", &asked).await;
        let body = of_account(json.map_err(err)?)?;
        let list = continued(&body)?.ok_or(UNEXPECTED)?;
        let added = collect_song_artists(&list, &lang, &mut ids, &mut names);
        token = list.next().filter(|_| added > 0);
    }
    Ok((ids, names))
}

fn collect_song_artists(
    list: &List,
    language: &str,
    ids: &mut HashSet<String>,
    names: &mut HashSet<String>,
) -> usize {
    let mut rows = 0;
    for item in list.items() {
        let Some(track) = item.track_in(language) else {
            continue;
        };
        rows += 1;
        for artist in track.artists {
            if let Some(id) = artist.id
                && !id.is_empty()
            {
                ids.insert(id);
            }
            if !artist.name.is_empty() {
                names.insert(artist.name);
            }
        }
    }
    rows
}

/// An unknown shape is an error, not an empty library.
fn read_cards(json: &str, kind: CardKind, language: &str) -> Result<(Vec<Card>, Option<String>)> {
    let list = continued(json)?.ok_or(UNEXPECTED)?;
    let cards = list
        .items()
        .filter_map(|item| item.card_in(language))
        .filter(|c| c.kind == kind);
    Ok((cards.collect(), list.next()))
}

/// Newest first, the first page only, a shelf a day.
pub(super) async fn history(q: &Query) -> Result<Vec<Track>> {
    let q = signed_in(q)?.pinned().field_mask(masks::HISTORY);
    let lang = q.hl();
    let json = q.browse("FEmusic_history", Some("oggECgIIAQ%3D%3D")).await;
    read_history(&Browsed::read(&of_account(json.map_err(err)?)?)?, &lang)
}

fn read_history(page: &Browsed, language: &str) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    for day in page.sections()?.lists() {
        tracks.extend(day.items().filter_map(|item| {
            let token = item
                .music_responsive_list_item_renderer
                .as_deref()
                .and_then(|row| row.menu.history_removal_token())
                .and_then(checked_removal_token);
            let mut track = item.track_in(language)?;
            track.set_video_id = token;
            Some(track)
        }));
    }
    Ok(tracks)
}

/// Only sane base64, as it goes into an edit.
fn checked_removal_token(token: &str) -> Option<String> {
    let base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b);
    ((1..=1024).contains(&token.len()) && token.bytes().all(base64)).then(|| token.to_owned())
}

/// A list row's upload-delete menu alone, borrowed without building a JSON DOM.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadMenuRow<'a> {
    #[serde(borrow)]
    music_responsive_list_item_renderer: UploadRowMenu<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct UploadRowMenu<'a> {
    #[serde(borrow)]
    menu: UploadMenuWrap<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadMenuWrap<'a> {
    #[serde(borrow)]
    menu_renderer: UploadMenuRenderer<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct UploadMenuRenderer<'a> {
    #[serde(borrow)]
    items: Vec<UploadMenuItem<'a>>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadMenuItem<'a> {
    #[serde(borrow)]
    menu_navigation_item_renderer: Option<UploadNavItem<'a>>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadNavItem<'a> {
    #[serde(borrow)]
    navigation_endpoint: UploadNavEndpoint<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadNavEndpoint<'a> {
    #[serde(borrow)]
    confirm_dialog_endpoint: UploadConfirmEndpoint<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct UploadConfirmEndpoint<'a> {
    #[serde(borrow)]
    content: UploadConfirmContent<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadConfirmContent<'a> {
    #[serde(borrow)]
    confirm_dialog_renderer: UploadConfirmDialog<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadConfirmDialog<'a> {
    #[serde(borrow)]
    confirm_button: UploadConfirmButton<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadConfirmButton<'a> {
    #[serde(borrow)]
    button_renderer: UploadButtonRenderer<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct UploadButtonRenderer<'a> {
    #[serde(borrow)]
    command: UploadCommand<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadCommand<'a> {
    #[serde(borrow)]
    music_delete_privately_owned_entity_command: UploadDeleteCmd<'a>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UploadDeleteCmd<'a> {
    #[serde(borrow)]
    entity_id: Option<Cow<'a, str>>,
}

/// What deleting an uploaded song's row takes, from its Delete entry's
/// confirmation; a song's alone, as an album's would delete the whole album.
pub(super) fn row_upload_entity(row: &str) -> Option<String> {
    let row: UploadMenuRow<'_> = serde_json::from_str(row).ok()?;
    let entity = row
        .music_responsive_list_item_renderer
        .menu
        .menu_renderer
        .items
        .iter()
        .filter_map(|item| {
            item.menu_navigation_item_renderer
                .as_ref()?
                .navigation_endpoint
                .confirm_dialog_endpoint
                .content
                .confirm_dialog_renderer
                .confirm_button
                .button_renderer
                .command
                .music_delete_privately_owned_entity_command
                .entity_id
                .as_deref()
        })
        .find(|id| id.starts_with(crate::api::UPLOADED_SONG))?;
    crate::api::library::checked_entity(entity)
        .ok()
        .map(str::to_owned)
}

/// The row's Remove from history token, found by its icon as the entries
/// vary; only sane base64, as it goes into an edit.
#[cfg(test)]
fn removal_token(row: &str) -> Option<String> {
    let item: crate::api::parse::Item = serde_json::from_str(row).ok()?;
    let token = item
        .music_responsive_list_item_renderer
        .as_deref()?
        .menu
        .history_removal_token()?;
    checked_removal_token(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: &str, artist: &str) -> String {
        format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"Album {id}"}}]}},
            "subtitle":{{"runs":[{{"text":"Album"}},{{"text":" • "}},{{"text":"{artist}","navigationEndpoint":{{"browseEndpoint":{{"browseId":"UC{artist}"}}}}}},{{"text":" • "}},{{"text":"2019"}}]}},
            "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}",
            "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}}}}}}}}"#
        )
    }

    fn artist(id: &str, subtitle: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{"flexColumns":[
            {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Artist {id}"}}]}}}}}},
            {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{subtitle}"}}]}}}}}}],
            "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}",
            "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ARTIST"}}}}}}}}}}}}"#
        )
    }

    const NEXT: &str = r#"{"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"NEXT"}}}}"#;

    fn shown(page: &(Vec<Card>, Option<String>)) -> (Vec<(&str, &str)>, Option<&str>) {
        let cards = page.0.iter().map(|c| (c.id.as_str(), c.subtitle.as_str()));
        (cards.collect(), page.1.as_deref())
    }

    #[test]
    fn reads_the_first_page_of_saved_albums() {
        let json = format!(
            r#"{{"continuationContents":{{"sectionListContinuation":{{"contents":[{{"gridRenderer":{{
            "items":[{},{}],"continuations":[{{"reloadContinuationData":{{"continuation":"RELOAD"}}}},
            {{"nextContinuationData":{{"continuation":"NEXT"}}}}]}}}}],
            "continuations":[{{"reloadContinuationData":{{"continuation":"RELOAD"}}}}]}}}}}}"#,
            album("MPREb_1", "Beck"),
            artist("UCx", "1 song")
        );
        let page = read_cards(&json, CardKind::Album, "en").unwrap();
        assert_eq!(
            shown(&page),
            (vec![("MPREb_1", "Album • Beck • 2019")], Some("NEXT")),
            "albums alone, and the next page rather than a reload"
        );
    }

    #[test]
    fn reads_saved_shows_but_not_the_episode_lists_beside_them() {
        let tile = |id: &str, page: &str, subtitle: &str| {
            format!(
                r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{id}"}}]}},
                "subtitle":{{"runs":[{{"text":"{subtitle}"}}]}},
                "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}",
                "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page}"}}}}}}}}}}}}"#
            )
        };
        let json = format!(
            r#"{{"continuationContents":{{"gridContinuation":{{"items":[{},{}]}}}}}}"#,
            tile("VLSE", "PLAYLIST", "Auto playlist"),
            tile("MPSPPLquiet", "PODCAST_SHOW_DETAIL_PAGE", "Harbour Radio")
        );
        let page = read_cards(&json, CardKind::Podcast, "en").unwrap();
        assert_eq!(
            shown(&page),
            (vec![("PLquiet", "Podcast • Harbour Radio")], None)
        );
    }

    #[test]
    fn reads_later_pages_in_each_shape() {
        let grid = format!(
            r#"{{"continuationContents":{{"gridContinuation":{{"items":[{},{NEXT}]}}}}}}"#,
            album("MPREb_2", "Air")
        );
        let page = read_cards(&grid, CardKind::Album, "en").unwrap();
        let air = vec![("MPREb_2", "Album • Air • 2019")];
        assert_eq!(shown(&page), (air, Some("NEXT")));

        let shelf = format!(
            r#"{{"continuationContents":{{"musicShelfContinuation":{{"contents":[{},{}]}}}}}}"#,
            artist("UCa", "1.2M subscribers"),
            artist("UCb", "")
        );
        let page = read_cards(&shelf, CardKind::Artist, "en").unwrap();
        assert_eq!(
            shown(&page),
            (vec![("UCa", "1.2M subscribers"), ("UCb", "Artist")], None),
            "the last page"
        );

        let appended = format!(
            r#"{{"onResponseReceivedActions":[{{"appendContinuationItemsAction":{{"continuationItems":[{},{NEXT}]}}}}]}}"#,
            album("MPREb_3", "Zed")
        );
        let page = read_cards(&appended, CardKind::Album, "en").unwrap();
        let zed = vec![("MPREb_3", "Album • Zed • 2019")];
        assert_eq!(shown(&page), (zed, Some("NEXT")));
    }

    #[test]
    fn reads_saved_playlists() {
        let tile = |id: &str, subtitle: &str| {
            format!(
                r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{id}"}}]}},"subtitle":{{"runs":[{subtitle}]}},
                "navigationEndpoint":{{"browseEndpoint":{{"browseId":"VL{id}",
                "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}}}}}}}"#
            )
        };
        let auto = r#"{"text":"Auto playlist"}"#;
        let owned = r#"{"text":"Playlist"},{"text":" • "},{"text":"Maker","navigationEndpoint":{"browseEndpoint":{"browseId":"UCmaker"}}},{"text":" • "},{"text":"12 tracks"}"#;
        let new = r#"{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"New playlist"}]},"navigationEndpoint":{"createPlaylistEndpoint":{}}}}"#;
        let json = format!(
            r#"{{"continuationContents":{{"gridContinuation":{{"items":[{new},{},{},{}]}}}}}}"#,
            tile("LM", auto),
            tile("PLmine", owned),
            tile("SE", auto)
        );
        let page = read_cards(&json, CardKind::Playlist, "en").unwrap();
        let want = vec![
            ("LM", "Playlist"),
            ("PLmine", "Playlist • Maker • 12 songs"),
            ("SE", "Playlist"),
        ];
        assert_eq!(shown(&page), (want, None), "left for the caller to drop");
    }

    #[test]
    fn an_empty_library_has_nothing_more() {
        let json = r#"{"continuationContents":{"sectionListContinuation":{
            "contents":[{"itemSectionRenderer":{"contents":[{"messageRenderer":{"text":{"runs":[{"text":"No albums yet"}]}}}]}}],
            "continuations":[{"reloadContinuationData":{"continuation":"RELOAD"}}]}}}"#;
        let empty = read_cards(json, CardKind::Album, "en").unwrap();
        assert_eq!(empty, (Vec::new(), None));
        let unknown = read_cards("{}", CardKind::Album, "en");
        assert!(unknown.is_err(), "an unknown shape");
        assert!(read_cards("<html>", CardKind::Album, "en").is_err());
    }

    #[test]
    fn reads_history_across_its_days() {
        let row = |id: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{id}"}},
                "flexColumns":[{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Song"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[
                {{"text":"Lead","navigationEndpoint":{{"browseEndpoint":{{"browseId":"UCl"}}}}}},{{"text":" & "}},{{"text":"Guest"}},
                {{"text":" • "}},{{"text":"38K views"}}]}}}}}}],
                "fixedColumns":[{{"musicResponsiveListItemFixedColumnRenderer":{{"text":{{"runs":[{{"text":"3:21"}}]}}}}}}]}}}}"#
            )
        };
        let views = r#"{"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"ddddddddddd"},
            "overlay":{"musicItemThumbnailOverlayRenderer":{"content":{"musicPlayButtonRenderer":{"playNavigationEndpoint":
            {"watchEndpoint":{"videoId":"ddddddddddd","watchEndpointMusicSupportedConfigs":
            {"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_UGC"}}}}}}}},
            "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Clip"}]}}},
            {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"1.2M views"}]}}}]}}"#;
        let greyed = r#"{"musicResponsiveListItemRenderer":{"flexColumns":[]}}"#;
        let day = |title: &str, rows: &[&str]| {
            format!(
                r#"{{"musicShelfRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"contents":[{}]}}}}"#,
                rows.join(",")
            )
        };
        let json = format!(
            r#"{{"contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[{},{}]}}}}}}}}]}}}}}}"#,
            day("Today", &[&row("aaaaaaaaaaa"), greyed]),
            day("Yesterday", &[&row("bbbbbbbbbbb"), views])
        );
        let tracks = read_history(&Browsed::read(&json).unwrap(), "en").unwrap();
        let ids: Vec<_> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["aaaaaaaaaaa", "bbbbbbbbbbb", "ddddddddddd"],
            "newest first, greyed out left out"
        );
        assert_eq!(tracks[0].duration, Some(201));
        let guests = tracks[0].artist_names();
        assert_eq!(guests, "Lead, Guest", "never the view count");
        let views = &tracks[2].artists;
        assert!(views.is_empty(), "a view count alone names no one");
    }

    #[test]
    fn keeps_each_plays_removal_token() {
        let row = |token: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"aaaaaaaaaaa"}},
                "menu":{{"menuRenderer":{{"items":[
                {{"menuServiceItemRenderer":{{"icon":{{"iconType":"QUEUE_PLAY_NEXT"}},"serviceEndpoint":{{"queueAddEndpoint":{{}}}}}}}},
                {{"menuServiceItemRenderer":{{"icon":{{"iconType":"REMOVE_FROM_HISTORY"}},
                "serviceEndpoint":{{"feedbackEndpoint":{{"feedbackToken":"{token}"}}}}}}}}]}}}}}}}}"#
            )
        };
        assert_eq!(
            removal_token(&row("AB9zfp-_+/=")).as_deref(),
            Some("AB9zfp-_+/=")
        );
        assert_eq!(removal_token(&row(r#"A\"B"#)), None, "not base64");
        assert_eq!(removal_token(&row("")), None);
        assert_eq!(removal_token(&row(&"A".repeat(1025))), None, "too long");
        let no_menu = r#"{"musicResponsiveListItemRenderer":{}}"#;
        assert_eq!(removal_token(no_menu), None);
    }

    #[test]
    fn collects_song_artists_from_stripped_library_rows() {
        let json = r#"{"continuationContents":{"musicShelfContinuation":{"contents":[
            {"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"vid1"},
              "flexColumns":[
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Track 1"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[
                  {"text":"Lead","navigationEndpoint":{"browseEndpoint":{"browseId":"UClead"}}},
                  {"text":" & "},{"text":"Guest"},{"text":" • "},{"text":"Album","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}}
                ]}}}
              ]}}
        ]}}}"#;
        let list = continued(json).unwrap().unwrap();
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        let count = collect_song_artists(&list, "en", &mut ids, &mut names);
        assert_eq!(count, 1);
        assert_eq!(ids, HashSet::from(["UClead".to_owned()]));
        assert_eq!(
            names,
            HashSet::from(["Lead".to_owned(), "Guest".to_owned()])
        );
    }
}
