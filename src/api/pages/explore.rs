//! Explore's pages, the same for every account, so asked signed out.

use std::{
    collections::HashSet,
    io::Read,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::api::{
    Card, CardKind, CardLayout, Header, Page, Result, Track,
    convert::card_section,
    err,
    home_feed::shelf_title,
    innertube::{ContentLocale, Query, masks},
    parse::{Browsed, List, Navigation, Runs, Shelf, UNEXPECTED, each},
};

const MOODS_TTL_SECS: u64 = 7 * 86_400;
const MOODS_SKEW_SECS: u64 = 3600;
const MOODS_CAP: usize = 4;
const MOODS_MAX_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Genre {
    pub card: Card,
    pub mood: bool,
}

#[derive(Serialize, Deserialize)]
struct CachedMoods {
    fetched_at: u64,
    genres: Vec<Genre>,
}

/// 7-day locale-keyed disk cache for Moods & genres, capped at `MOODS_CAP` files.
pub(in crate::api) struct MoodsCache {
    dir: PathBuf,
}

impl MoodsCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn load(&self, locale: &ContentLocale) -> Option<Vec<Genre>> {
        self.load_at(locale, unix_now())
    }

    fn load_at(&self, locale: &ContentLocale, now: u64) -> Option<Vec<Genre>> {
        let path = self.path_for(locale)?;
        let mut raw = Vec::new();
        std::fs::File::open(&path)
            .ok()?
            .take(MOODS_MAX_BYTES + 1)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() as u64 > MOODS_MAX_BYTES {
            return None;
        }
        let cached: CachedMoods = serde_json::from_slice(&raw).ok()?;
        let fresh = !cached.genres.is_empty()
            && cached.fetched_at <= now.saturating_add(MOODS_SKEW_SECS)
            && now.saturating_sub(cached.fetched_at) < MOODS_TTL_SECS;
        if !fresh {
            return None;
        }
        crate::settings::touch(&path);
        Some(cached.genres)
    }

    pub fn save(&self, locale: &ContentLocale, genres: &[Genre]) {
        self.save_at(locale, genres, unix_now());
    }

    fn save_at(&self, locale: &ContentLocale, genres: &[Genre], now: u64) {
        if genres.is_empty() {
            return;
        }
        let Some(path) = self.path_for(locale) else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&self.dir) {
            log::warn!("could not create moods cache dir: {e}");
            return;
        }
        let envelope = CachedMoods {
            fetched_at: now,
            genres: genres.to_vec(),
        };
        match serde_json::to_vec(&envelope) {
            Ok(bytes) => {
                if let Err(e) = crate::settings::write_atomic(&path, &bytes) {
                    log::warn!("could not save moods cache: {e}");
                    return;
                }
            }
            Err(e) => {
                log::warn!("could not encode moods cache: {e}");
                return;
            }
        }
        self.prune_excess();
    }

    fn path_for(&self, locale: &ContentLocale) -> Option<PathBuf> {
        Some(self.dir.join(moods_file_name(locale.hl(), locale.gl())?))
    }

    fn prune_excess(&self) {
        crate::settings::prune_count(&self.dir, MOODS_CAP, |path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("moods-") && n.ends_with(".json"))
        });
    }
}

fn moods_file_name(hl: &str, gl: Option<&str>) -> Option<String> {
    let valid = |part: &str| {
        !part.is_empty()
            && part.len() <= 32
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if !valid(hl) {
        return None;
    }
    match gl {
        Some(region) if valid(region) => Some(format!("moods-{hl}-{region}.json")),
        Some(_) => None,
        None => Some(format!("moods-{hl}.json")),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ButtonItem {
    music_navigation_button_renderer: Option<GenreButton>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct GenreButton {
    button_text: Runs,
    click_command: Navigation,
}

async fn browse_with_mask(
    q: &Query,
    id: &str,
    params: Option<&str>,
    mask: &'static str,
) -> Result<Browsed> {
    let q = q.clone().field_mask(mask);
    Browsed::read(&q.browse(id, params).await.map_err(err)?)
}

/// Shelves `FEmusic_explore` holds for signed-out Home, matched by route and kind rather than titles.
#[derive(Default)]
pub struct ExploreFeed {
    pub trending: Vec<Track>,
    pub albums: Vec<Card>,
    pub genres: Vec<Card>,
}

pub(super) async fn explore_feed(q: &Query) -> Result<ExploreFeed> {
    let q = q.pinned();
    let page = browse_with_mask(&q, "FEmusic_explore", None, masks::EXPLORE_HOME).await?;
    read_explore_feed(&page, &q.hl())
}

fn read_explore_feed(page: &Browsed, language: &str) -> Result<ExploreFeed> {
    let mut feed = ExploreFeed::default();
    let mut fallback_trending = Vec::new();
    let mut fallback_albums = Vec::new();
    let mut fallback_genres = Vec::new();

    for list in page.sections()?.lists() {
        let more = list.more();
        let more_id = more.map(|b| b.browse_id.as_str());
        let more_is_playlist = more.is_some_and(|b| b.page_type() == "MUSIC_PAGE_TYPE_PLAYLIST");

        let genre_cards: Vec<Card> = each(&list.contents).filter_map(genre_card).collect();
        if !genre_cards.is_empty() {
            if more_id == Some("FEmusic_moods_and_genres") && feed.genres.is_empty() {
                feed.genres = genre_cards;
            } else if fallback_genres.is_empty() {
                fallback_genres = genre_cards;
            }
            continue;
        }

        let mut tracks = Vec::new();
        let mut albums = Vec::new();
        for item in list.items() {
            // Tiles are only ever cards, so New music videos never pass for Trending.
            if item.music_two_row_item_renderer.is_some() {
                albums.extend(item.card_in(language).filter(|c| c.kind == CardKind::Album));
            } else if let Some(track) = item.track_in(language) {
                tracks.push(track);
            }
        }

        if !albums.is_empty() {
            let new_releases = matches!(
                more_id,
                Some("FEmusic_new_releases" | "FEmusic_new_releases_albums")
            );
            if new_releases && feed.albums.is_empty() {
                feed.albums = albums;
            } else if fallback_albums.is_empty() {
                fallback_albums = albums;
            }
        }
        // Popular episodes arrives as a track shelf too, so skip episode-only shelves.
        if !tracks.is_empty() && !tracks.iter().all(Track::is_episode) {
            if more_is_playlist && feed.trending.is_empty() {
                feed.trending = tracks;
            } else if fallback_trending.is_empty() {
                fallback_trending = tracks;
            }
        }
    }

    if feed.trending.is_empty() {
        feed.trending = fallback_trending;
    }
    if feed.albums.is_empty() {
        feed.albums = fallback_albums;
    }
    if feed.genres.is_empty() {
        feed.genres = fallback_genres;
    }
    Ok(feed)
}

/// A Moods & genres chip; Explore's other buttons, like Charts, open no genre.
fn genre_card(item: ButtonItem) -> Option<Card> {
    let button = item.music_navigation_button_renderer?;
    let browse = button.click_command.browse_endpoint?;
    let title = button.button_text.text();
    let genre = browse.browse_id == "FEmusic_moods_and_genres_category"
        && !browse.params.is_empty()
        && !title.is_empty();
    genre.then(|| Card::bare(CardKind::Genre, browse.params, title))
}

pub(super) async fn genres(q: &Query) -> Result<Vec<Genre>> {
    let page =
        browse_with_mask(q, "FEmusic_moods_and_genres", None, masks::MOODS_AND_GENRES).await?;
    read_genres(&page)
}

/// The last two grids, moods first, as a third leading is the account's pick;
/// a lone grid is the moods.
fn read_genres(page: &Browsed) -> Result<Vec<Genre>> {
    let grids: Vec<Box<List>> = each::<Shelf>(&page.sections()?.contents)
        .filter_map(|s| s.grid_renderer)
        .collect();
    let last = &grids[grids.len().saturating_sub(2)..];
    let genres = last.iter().enumerate().flat_map(|(i, grid)| {
        (each(&grid.contents).filter_map(genre_card)).map(move |card| Genre { card, mood: i == 0 })
    });
    Ok(genres.collect())
}

/// `id` is the chip's `params`.
pub(super) async fn genre(q: &Query, id: &str) -> Result<Page> {
    let q = q.pinned();
    let lang = q.hl();
    let page = browse_with_mask(
        &q,
        "FEmusic_moods_and_genres_category",
        Some(id),
        masks::GENRE_PAGE,
    )
    .await?;
    read_genre(&page, &lang)
}

/// Its playlists alone.
fn read_genre(page: &Browsed, language: &str) -> Result<Page> {
    let shelves = page.sections()?.lists().filter_map(|list| {
        let cards = list.items().filter_map(|item| item.card_in(language));
        let playlists = cards.filter(|c| c.kind == CardKind::Playlist).collect();
        card_section(shelf_title(&list.title()), playlists, CardLayout::Carousel)
    });
    Ok(Page {
        sections: shelves.collect(),
        header: Some(Header {
            label: crate::i18n::tr!("Genre").to_owned(),
            title: page.title().unwrap_or_default(),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[derive(Clone, Default)]
pub struct Charts {
    /// Holds the tracks chart lists now lack.
    pub trending_playlist: Option<String>,
    pub trending: Vec<Track>,
    pub artists: Vec<Card>,
}

pub(super) async fn charts(q: &Query) -> Result<Charts> {
    let q = q.pinned().field_mask(masks::CHARTS_BROWSE);
    let locale = q.resolved_locale();
    let form = locale
        .gl()
        .map(|gl| serde_json::json!({ "selectedValues": [gl] }));
    let body = q
        .browse_with_form("FEmusic_charts", Some("sgYPRkVtdXNpY19leHBsb3Jl"), form)
        .await
        .map_err(err)?;
    read_charts(&Browsed::read(&body)?, locale.hl())
}

/// Shelves whose "More" opens a playlist are chart lists (top songs, then
/// trending); the rest hold chart playlists and top artists.
fn read_charts(page: &Browsed, language: &str) -> Result<Charts> {
    let mut charts = Charts::default();
    let mut chart_lists = 0;
    let mut title_trending = None;
    for list in page.sections()?.lists() {
        if list
            .more()
            .is_some_and(|b| b.page_type() == "MUSIC_PAGE_TYPE_PLAYLIST")
        {
            chart_lists += 1;
            if chart_lists == 2 {
                charts.trending = list
                    .items()
                    .filter_map(|item| item.track_in(language))
                    .collect();
            }
            continue;
        }
        for card in list.items().filter_map(|item| item.card_in(language)) {
            match card.kind {
                CardKind::Artist => charts.artists.push(card),
                CardKind::Playlist => {
                    // Prefer the language-independent `OLAK` playlist ID over the English title.
                    if charts.trending_playlist.is_none() && card.id.starts_with("OLAK") {
                        charts.trending_playlist = Some(card.id);
                    } else if title_trending.is_none() && card.title.starts_with("Trending") {
                        title_trending = Some(card.id);
                    }
                }
                _ => {}
            }
        }
    }
    if charts.trending_playlist.is_none() {
        charts.trending_playlist = title_trending;
    }
    Ok(charts)
}

/// Lightweight new-releases fallback (~24 albums, 74 KB masked) for signed-out Home.
pub(super) async fn new_release_albums(q: &Query, limit: usize) -> Result<Vec<Card>> {
    let q = q.pinned();
    let lang = q.hl();
    let page = browse_with_mask(&q, "FEmusic_new_releases", None, masks::RELEASE_TILES).await?;
    read_new_release_albums(&page, &lang, limit)
}

fn read_new_release_albums(page: &Browsed, language: &str, limit: usize) -> Result<Vec<Card>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut albums: Vec<Card> = Vec::with_capacity(limit);
    let mut seen = (limit > 16).then(|| HashSet::with_capacity(limit));
    // Shelves can share an album, so each shows once.
    for list in page.sections()?.lists() {
        for card in list.items().filter_map(|item| item.card_in(language)) {
            if albums.len() == limit {
                return Ok(albums);
            }
            if card.kind != CardKind::Album {
                continue;
            }
            let fresh = match &mut seen {
                Some(set) => {
                    if set.contains(&card.id) {
                        false
                    } else {
                        set.insert(card.id.clone());
                        true
                    }
                }
                None => !albums.iter().any(|a| a.id == card.id),
            };
            if fresh {
                albums.push(card);
            }
        }
    }
    Ok(albums)
}

pub(super) async fn new_albums(q: &Query) -> Result<Vec<Card>> {
    let q = q.pinned();
    let lang = q.hl();
    let page = browse_with_mask(
        &q,
        "FEmusic_new_releases_albums",
        None,
        masks::EXPLORE_GRID_ALBUMS,
    )
    .await?;
    let list = first_list(&page)?;
    let albums = list.items().filter_map(|item| item.card_in(&lang));
    Ok(albums.filter(|c| c.kind == CardKind::Album).collect())
}

/// The whole list, so filtering on the page never cuts it to a handful.
pub(super) async fn new_videos(q: &Query) -> Result<Vec<Track>> {
    let q = q.pinned();
    let lang = q.hl();
    let page = browse_with_mask(
        &q,
        "FEmusic_new_releases_videos",
        None,
        masks::EXPLORE_GRID_VIDEOS,
    )
    .await?;
    let list = first_list(&page)?;
    Ok(list
        .items()
        .filter_map(|item| item.track_in(&lang))
        .collect())
}

/// New releases are one grid.
fn first_list(page: &Browsed) -> Result<List> {
    (page.sections()?.lists().next()).ok_or_else(|| UNEXPECTED.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::parse::{DOT, Item};

    fn page(sections: &str) -> Browsed {
        Browsed::read(&format!(
            r#"{{"header":{{"musicHeaderRenderer":{{"title":{{"runs":[{{"text":"Chill"}}]}}}}}},
            "contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":
            {{"sectionListRenderer":{{"contents":[{sections}]}}}}}}}}]}}}}}}"#
        ))
        .unwrap()
    }

    fn button(name: &str, params: &str) -> String {
        format!(
            r#"{{"musicNavigationButtonRenderer":{{"buttonText":{{"runs":[{{"text":"{name}"}}]}},
            "clickCommand":{{"browseEndpoint":{{"browseId":"FEmusic_moods_and_genres_category","params":"{params}"}}}}}}}}"#
        )
    }

    fn grid(items: &[String]) -> String {
        format!(r#"{{"gridRenderer":{{"items":[{}]}}}}"#, items.join(","))
    }

    #[test]
    fn splits_moods_from_genres_past_the_accounts_pick() {
        let sections = [
            grid(&[button("For you", "pick")]),
            grid(&[button("Chill", "chill"), button("Odd", "")]),
            grid(&[button("Jazz", "jazz"), r#"{"somethingElse":{}}"#.into()]),
        ];
        let genres = read_genres(&page(&sections.join(","))).unwrap();
        let shown: Vec<_> = (genres.iter())
            .map(|g| (g.card.id.as_str(), g.mood))
            .collect();
        assert_eq!(
            shown,
            [("chill", true), ("jazz", false)],
            "the pick and a chip opening nothing are left out"
        );
        assert_eq!(genres[0].card.kind, CardKind::Genre);
        assert_eq!(genres[0].card.title, "Chill");

        let lone = page(&grid(&[button("Chill", "chill")]));
        assert!(read_genres(&lone).unwrap()[0].mood, "a lone grid is moods");
        assert!(read_genres(&Browsed::read("{}").unwrap()).is_err());
    }

    fn tile(title: &str, subtitle: &str, browse: &str, page_type: &str) -> String {
        format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"subtitle":{{"runs":[{subtitle}]}},
            "thumbnailRenderer":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://i.ytimg.com/{title}.jpg","width":226}}]}}}}}},
            "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{browse}",
            "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page_type}"}}}}}}}}}}}}"#
        )
    }

    fn run(text: &str) -> String {
        format!(r#"{{"text":"{text}"}}"#)
    }

    fn linked(text: &str, id: &str) -> String {
        let browse = format!(r#"{{"browseEndpoint":{{"browseId":"{id}"}}}}"#);
        format!(r#"{{"text":"{text}","navigationEndpoint":{browse}}}"#)
    }

    fn shelf(title: &str, items: &[String], more: &str) -> String {
        format!(
            r#"{{"musicCarouselShelfRenderer":{{"header":{{"musicCarouselShelfBasicHeaderRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}}{more}}}}},
            "contents":[{}]}}}}"#,
            items.join(",")
        )
    }

    #[test]
    fn keeps_a_genres_playlists_alone() {
        let dot = run(DOT);
        let youtube = [run("Playlist"), dot.clone(), run("YouTube Music")].join(",");
        let community = [
            run("Playlist"),
            dot.clone(),
            linked("Zara", "UCz"),
            dot.clone(),
            run("3.2K views"),
        ];
        let album = [run("Album"), dot, linked("Tems", "UCt")].join(",");
        let featured = [run("Wizkid"), run(", "), run("Davido")].join(",");
        let grid = format!(
            r#"{{"gridRenderer":{{"header":{{"gridHeaderRenderer":{{"title":{{"runs":[{{"text":"More"}}]}}}}}},"items":[{}]}}}}"#,
            tile("Featured", &featured, "VLRDCLAK2", "PLAYLIST")
        );
        let sections = [
            shelf(
                "Coffee shop blends",
                &[
                    tile("Blend", &youtube, "VLRDCLAK1", "PLAYLIST"),
                    tile("Mine", &community.join(","), "VLPLz", "PLAYLIST"),
                    tile("Album", &album, "MPREb_1", "ALBUM"),
                ],
                "",
            ),
            shelf("Albums", &[tile("Album", &album, "MPREb_2", "ALBUM")], ""),
            grid,
        ];
        let page = read_genre(&page(&sections.join(",")), "en").unwrap();
        assert_eq!(page.header.unwrap().title, "Chill");
        let shown: Vec<_> = (page.sections.iter())
            .map(|s| {
                let cards = s.cards().iter();
                let cards = cards.map(|c| (c.id.as_str(), c.subtitle.as_str()));
                (s.title(), cards.collect::<Vec<_>>())
            })
            .collect();
        let blends = vec![("RDCLAK1", "Playlist"), ("PLz", "Playlist • Zara")];
        assert_eq!(
            shown,
            [
                ("Coffee shop blends", blends),
                ("More", vec![("RDCLAK2", "Playlist")])
            ],
            "the album and the shelf with no playlists are left out"
        );
    }

    #[test]
    fn reads_the_charts() {
        let more = r#","moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"VLPLtop",
            "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}"#;
        let row = |id: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{id}"}},"flexColumns":[
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Song {id}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{},{},{}]}}}}}}]}}}}"#,
                linked("Lead", "UCl"),
                run(" & "),
                run("Guest")
            )
        };
        let artist = |name: &str, subtitle: &str, page_type: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"flexColumns":[
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{name}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{subtitle}"}}]}}}}}}],
                "navigationEndpoint":{{"browseEndpoint":{{"browseId":"UC{name}",
                "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page_type}"}}}}}}}}}}}}"#
            )
        };
        let chart = |title: &str, id: &str| tile(title, &run("Chart"), id, "PLAYLIST");
        let sections = [
            r#"{"musicShelfRenderer":{"subheaders":[]}}"#.to_owned(),
            shelf("Top songs", &[row("top_song_01")], more),
            shelf("Trending", &[row("trending_01"), row("trending_02")], more),
            shelf(
                "Video charts",
                &[
                    chart("Top 100", "VLPLa"),
                    chart("Trending 20 United Kingdom", "VLOLtrend"),
                    chart("Trending again", "VLOLlater"),
                ],
                "",
            ),
            shelf(
                "Top artists",
                &[
                    artist("Eminem", "67.6M subscribers", "ARTIST"),
                    artist("New", "", "ARTIST"),
                    artist("Someone", "12 subscribers", "USER_CHANNEL"),
                ],
                "",
            ),
        ];
        let charts = read_charts(&page(&sections.join(",")), "en").unwrap();
        let first = charts.trending_playlist.as_deref();
        assert_eq!(first, Some("OLtrend"), "the first, without VL");
        let trending: Vec<_> = charts.trending.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(trending, ["trending_01", "trending_02"], "the second list");
        let guests = charts.trending[0].artist_names();
        assert_eq!(guests, "Lead, Guest", "unlinked guests kept");
        let artists: Vec<_> = (charts.artists.iter())
            .map(|a| (a.id.as_str(), a.subtitle.as_str()))
            .collect();
        assert_eq!(
            artists,
            [("UCEminem", "67.6M subscribers"), ("UCNew", "Artist")],
            "a profile has no page"
        );

        // `OLAK` playlist ID wins over an earlier title-only match so non-English locales work.
        let non_english = shelf(
            "チャート",
            &[
                chart("Trending fallback", "VLPLtrend"),
                chart("急上昇 20", "VLOLAK5uy_jp"),
            ],
            "",
        );
        let charts = read_charts(&page(&non_english), "ja").unwrap();
        assert_eq!(charts.trending_playlist.as_deref(), Some("OLAK5uy_jp"));
    }

    #[test]
    fn explore_feed_matches_shelves_by_route_and_skips_episodes() {
        let ep = r#"{"musicMultiRowListItemRenderer":{"title":{"runs":[{"text":"Daily Ep"}]},"subtitle":{"runs":[{"text":"Nov 26"}]},"onTap":{"watchEndpoint":{"videoId":"ep1"}}}}"#.to_owned();
        let song = r#"{"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"tr1"},"flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Hit"}]}}}]}}"#.to_owned();
        let album = tile("New LP", &run("Album"), "MPREb_new", "ALBUM");
        let more_albums = r#","moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_new_releases_albums"}}}}"#;
        let more_genres = r#","moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_moods_and_genres"}}}}"#;
        let more_pl = r#","moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"VLPLtr","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}"#;
        let sections = [
            shelf("Popular episodes", &[ep], ""),
            shelf("New albums", &[album], more_albums),
            shelf("Moods", &[button("Chill", "chill")], more_genres),
            shelf("Trending", &[song], more_pl),
        ];
        let feed = read_explore_feed(&page(&sections.join(",")), "en").unwrap();
        assert_eq!(feed.trending.len(), 1);
        assert_eq!(feed.trending[0].id, "tr1");
        assert_eq!(feed.albums.len(), 1);
        assert_eq!(feed.albums[0].id, "MPREb_new");
        assert_eq!(feed.genres.len(), 1);
        assert_eq!(feed.genres[0].id, "chill");
    }

    #[test]
    fn explore_feed_ignores_charts_nav_button_and_two_row_video_tiles() {
        let charts_nav = r#"{"musicNavigationButtonRenderer":{"buttonText":{"runs":[{"text":"Charts"}]},"clickCommand":{"browseEndpoint":{"browseId":"FEmusic_charts","params":"sgYPRkVtdXNpY19leHBsb3Jl"}}}}"#.to_owned();
        let blank_genre = button("", "empty_title");
        let video_tile = r#"{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"New MV"}]},"subtitle":{"runs":[{"text":"Artist"}]},"navigationEndpoint":{"watchEndpoint":{"videoId":"vid_mv_0001","watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}}}"#.to_owned();
        let album = tile("LP", &run("Album"), "MPREb_nr", "ALBUM");
        let more_nr = r#","moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_new_releases"}}}}"#;
        let sections = [
            grid(&[charts_nav, blank_genre]),
            shelf("New music videos", &[video_tile], ""),
            shelf("New albums & singles", &[album], more_nr),
        ];
        let feed = read_explore_feed(&page(&sections.join(",")), "en").unwrap();
        assert!(
            feed.genres.is_empty(),
            "Charts nav button and blank chips are never genres"
        );
        assert!(
            feed.trending.is_empty(),
            "TwoRow video tiles must not hijack Trending"
        );
        assert_eq!(feed.albums.len(), 1);
        assert_eq!(feed.albums[0].id, "MPREb_nr");

        // `new_release_albums` deduplicates across shelves and honours `limit`.
        let dup_shelves = [
            shelf(
                "One",
                &[
                    tile("A", &run("Album"), "MPREb_a", "ALBUM"),
                    tile("B", &run("Album"), "MPREb_b", "ALBUM"),
                ],
                "",
            ),
            shelf(
                "Two",
                &[
                    tile("B", &run("Album"), "MPREb_b", "ALBUM"),
                    tile("C", &run("Album"), "MPREb_c", "ALBUM"),
                ],
                "",
            ),
        ];
        let deduped = read_new_release_albums(&page(&dup_shelves.join(",")), "en", 3).unwrap();
        let ids: Vec<&str> = deduped.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["MPREb_a", "MPREb_b", "MPREb_c"]);
    }

    #[test]
    fn reads_new_releases() {
        let video = format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"Mama!"}}]}},
            "subtitle":{{"runs":[{},{},{},{},{}]}},
            "navigationEndpoint":{{"watchEndpoint":{{"videoId":"H46cu415aR4",
            "watchEndpointMusicSupportedConfigs":{{"watchEndpointMusicConfig":{{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}}}}}}}}}"#,
            linked("Rema", "UCr"),
            run(" & "),
            run("Guest"),
            run(DOT),
            run("38K views")
        );
        let album = tile("Album", &run("Album"), "MPREb_1", "ALBUM");
        let json = page(&grid(&[video, album]));
        let list = first_list(&json).unwrap();
        let videos: Vec<Track> = list.items().filter_map(Item::track).collect();
        assert_eq!(videos.len(), 1, "the album is no song");
        assert_eq!(videos[0].id, "H46cu415aR4");
        assert_eq!(videos[0].artist_names(), "Rema, Guest");
        assert!(videos[0].video);
        let albums: Vec<Card> = (list.items().filter_map(Item::card))
            .filter(|c| c.kind == CardKind::Album)
            .collect();
        assert_eq!(albums.len(), 1, "the video is no album");
        assert_eq!(albums[0].subtitle, "Album");
    }

    #[test]
    fn moods_disk_cache_respects_7d_ttl_locale_key_and_cap_4() {
        let dir = std::env::temp_dir().join(format!("lily-moods-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = MoodsCache::new(dir.clone());
        let sample = vec![Genre {
            card: Card::bare(CardKind::Genre, "chill", "Chill"),
            mood: true,
        }];
        let en = ContentLocale::new(Some("en".into()), None);
        let ja_jp = ContentLocale::new(Some("ja".into()), Some("JP".into()));
        let now = 1_800_000_000u64;

        // Invalid path characters are rejected cleanly.
        assert_eq!(moods_file_name("../evil", None), None);
        assert_eq!(
            moods_file_name("ja", Some("JP")).as_deref(),
            Some("moods-ja-JP.json")
        );

        cache.save_at(&en, &sample, now);
        assert_eq!(
            cache.load_at(&en, now + MOODS_TTL_SECS - 1),
            Some(sample.clone())
        );
        assert_eq!(
            cache.load_at(&en, now + MOODS_TTL_SECS),
            None,
            "expired at 7 days"
        );
        assert_eq!(
            cache.load_at(&en, now.saturating_sub(MOODS_SKEW_SECS + 1)),
            None,
            "future clock skew past 1h forces refresh"
        );
        assert_eq!(cache.load_at(&ja_jp, now), None, "distinct locale key");

        // Saving more than 4 locales prunes down to 4 files.
        let locales = [
            ContentLocale::new(Some("en".into()), Some("US".into())),
            ContentLocale::new(Some("en".into()), Some("GB".into())),
            ContentLocale::new(Some("ja".into()), Some("JP".into())),
            ContentLocale::new(Some("fr".into()), Some("FR".into())),
            ContentLocale::new(Some("de".into()), Some("DE".into())),
        ];
        for loc in &locales {
            cache.save_at(loc, &sample, now);
        }
        let count = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("moods-") && n.ends_with(".json"))
            })
            .count();
        assert_eq!(count, MOODS_CAP);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
