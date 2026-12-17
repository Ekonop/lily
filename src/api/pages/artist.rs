//! An artist's page, with the whole discography asked for beside it.

use std::collections::HashSet;

use serde::Deserialize;

use crate::api::{
    ArtistRef, Card, CardKind, CardLayout, Header, Page, QueueMode, Result, Track,
    convert::{CARD_THUMB, allowed_portrait, best_thumb_url, card_section, track_section},
    err,
    format::{self, compact},
    id_chars,
    innertube::{Error as TubeError, Query, logged_in, masks},
    parse::{
        Browse, Browsed, Columns, DOT, Item, List, MoreButton, Run, Runs, Thumbnail,
        ThumbnailRenderer, TwoRow, continued, count_in, describe_in,
        locale::{self, AlbumType},
        parts,
        proto::text_field,
    },
};
use crate::http::FetchError;
use crate::i18n::{tr, tr_noop};

/// The discography's params: every kind of release, newest first.
const NEWEST_FIRST: &str = "ggMIegYQARoCAQI%3D";
/// Stable `moreContentButton` params identifying Singles & EPs vs Albums shelves in any language.
const SINGLES_PARAMS: &str = "ggMIegYIAhoCAQI%3D";
const ALBUMS_PARAMS: &str = "ggMIegYIARoCAQI%3D";

/// Resolves the artist page (following aliases) first, then asks `MPAD` only when
/// a release carousel actually has a "More" button.
pub(super) async fn artist(q: &Query, id: &str) -> Result<Page> {
    let q = q.pinned();
    let mut artist = q.as_user(|q| async move { fetch(&q, id).await }).await?;
    if artist.has_more_releases {
        match discography(&q, &artist.id).await {
            Ok(all) => artist.releases = merged_releases(all, artist.releases),
            Err(e) => log::warn!("could not load the artist's discography: {e}"),
        }
    }
    Ok(artist.into_page())
}

/// Discography releases in order, followed by any page releases missing from it.
fn merged_releases(discography: Vec<Release>, shown: Vec<Release>) -> Vec<Release> {
    let mut seen: HashSet<String> = HashSet::with_capacity(discography.len() + shown.len());
    let mut merged = Vec::with_capacity(discography.len() + shown.len());
    for release in discography.into_iter().chain(shown) {
        if seen.insert(release.card.id.clone()) {
            merged.push(release);
        }
    }
    merged
}

/// The page's songs alone, without the discography or non-song shelves.
pub(super) async fn top_songs(q: &Query, id: &str) -> Result<Vec<Track>> {
    let mask = masks::artist_top_songs(q.is_signed_in());
    Ok(fetch_with_mask(q, id, mask, true).await?.songs)
}

/// Lightweight unauthenticated portrait lookup, following at most one alias hop when empty.
pub(super) async fn fetch_artist_thumbnail(
    q: &Query,
    id: &str,
) -> std::result::Result<(String, Option<String>), TubeError> {
    let q = q.pinned().field_mask(masks::ARTIST_THUMBNAIL);
    let body = q.browse(id, None).await?;
    let (own_id, thumb) = parse_artist_thumbnail(&body, id)?;
    if thumb.is_some() || own_id == id || own_id.is_empty() || !id_chars(&own_id) {
        return Ok((own_id, thumb));
    }
    // Alias headers can omit artwork, so check the canonical artist once.
    let body = q.browse(&own_id, None).await?;
    let (_, alias_thumb) = parse_artist_thumbnail(&body, &own_id)?;
    Ok((own_id, alias_thumb))
}

/// The albums and singles the page shows, in one request: no discography,
/// nor an alias's page asked again.
pub(super) async fn releases(
    q: &Query,
    id: &str,
) -> std::result::Result<Vec<(Card, AlbumType)>, FetchError> {
    let q = q.pinned().field_mask(masks::ARTIST_RELEASES);
    let lang = q.hl();
    let artist = read(&q.browse(id, None).await?)?.artist(id.to_owned(), &lang);
    Ok(artist
        .releases
        .into_iter()
        .map(|r| (r.card, r.kind))
        .collect())
}

/// Asked again by the artist's own ID should `id` be an alias (a secondary channel).
async fn fetch(q: &Query, id: &str) -> Result<Artist> {
    fetch_with_mask(q, id, masks::artist(q.is_signed_in()), false).await
}

async fn fetch_with_mask(
    q: &Query,
    id: &str,
    mask: &'static str,
    songs_only: bool,
) -> Result<Artist> {
    let q = q.pinned();
    let lang = q.hl();
    let answer = ask(&q, id, mask).await?;
    let Some(own) = answer.own_id().filter(|own| own != id) else {
        return Ok(answer.artist(id.to_owned(), &lang));
    };
    // An alias can already carry playable rows; full pages still need the owner's header.
    if songs_only {
        let alias = answer.artist(own.clone(), &lang);
        if !alias.songs.is_empty() {
            return Ok(alias);
        }
    }
    Ok(ask(&q, &own, mask).await?.artist(own, &lang))
}

async fn ask(q: &Query, id: &str, mask: &'static str) -> Result<ArtistAnswer> {
    let q = q.clone().field_mask(mask);
    read(&q.browse(id, None).await.map_err(err)?)
}

fn read(body: &str) -> Result<ArtistAnswer> {
    let mut answer: ArtistAnswer = serde_json::from_str(body).map_err(err)?;
    if answer
        .header
        .music_immersive_header_renderer
        .title
        .runs
        .is_empty()
    {
        return Err(tr_noop!("YouTube sent no artist").into());
    }
    answer.signed_in = logged_in(body);
    Ok(answer)
}

/// Every album and single, a page at a time.
async fn discography(q: &Query, id: &str) -> Result<Vec<Release>> {
    let q = q.pinned();
    let lang = q.hl();
    let body = q
        .clone()
        .field_mask(masks::ARTIST_DISCOGRAPHY)
        .browse(&format!("MPAD{id}"), Some(NEWEST_FIRST))
        .await
        .map_err(err)?;
    let answer = Browsed::read(&body)?;
    let artist = answer.title().ok_or("YouTube sent no discography")?;
    let mut releases = Vec::new();
    let mut token = None;
    for grid in answer.sections()?.lists() {
        add_releases(&mut releases, &grid, &artist, &lang);
        token = token.or_else(|| grid.next());
    }
    let next_q = q.clone().field_mask(masks::ARTIST_DISCOGRAPHY_CONT);
    while let Some(asked) = token {
        let body = next_q.continuation("browse", &asked).await.map_err(err)?;
        let grid = continued(&body)?.unwrap_or_default();
        let before = releases.len();
        add_releases(&mut releases, &grid, &artist, &lang);
        // A page adding nothing or pointing back at itself would ask for ever.
        token = grid
            .next()
            .filter(|next| releases.len() > before && *next != asked);
    }
    Ok(releases)
}

fn add_releases(releases: &mut Vec<Release>, grid: &List, artist: &str, language: &str) {
    let tiles = grid
        .items()
        .filter_map(|item| tile_card(*item.music_two_row_item_renderer?, language));
    let albums = tiles.filter(|(card, _)| card.kind == CardKind::Album);
    // A tile without a label is a single.
    releases.extend(
        albums.map(|(card, runs)| release(card, &runs, AlbumType::Single, artist, language)),
    );
}

/// An artist's page as read, before it becomes a `Page`.
struct Artist {
    /// The artist's own ID, which an alias's page leads to.
    id: String,
    header: Header,
    /// The top songs, then the shelves' videos and other songs.
    songs: Vec<Track>,
    releases: Vec<Release>,
    /// True when at least one release carousel offers a "More" discography button.
    has_more_releases: bool,
    playlists: Vec<Card>,
    similar: Vec<Card>,
}

struct Release {
    card: Card,
    kind: AlbumType,
}

impl Artist {
    fn add(&mut self, mut item: Item, shelf_type: AlbumType, by: &ArtistRef, language: &str) {
        // A tile that plays nothing opens a release, playlist or artist.
        if item.music_responsive_list_item_renderer.is_none()
            && let Some(tile) = (item.music_two_row_item_renderer)
                .take_if(|t| t.navigation_endpoint.watch_endpoint.is_none())
        {
            return self.add_tile(*tile, shelf_type, &by.name, language);
        }
        // Episodes aren't top songs.
        self.songs.extend(
            item.track_in(language)
                .filter(|t| !t.is_episode())
                .map(|mut t| {
                    if t.artists.is_empty() {
                        t.artists.push(by.clone());
                    }
                    t
                }),
        );
    }

    fn add_tile(&mut self, tile: TwoRow, shelf_type: AlbumType, artist: &str, language: &str) {
        let Some((mut card, runs)) = tile_card(tile, language) else {
            return;
        };
        match card.kind {
            CardKind::Album => self
                .releases
                .push(release(card, &runs, shelf_type, artist, language)),
            CardKind::Artist => {
                card.subtitle = describe_in(card.kind, &runs, language);
                self.similar.push(card);
            }
            CardKind::Playlist | CardKind::Podcast => {
                card.subtitle = describe_in(card.kind, &runs, language);
                self.playlists.push(card);
            }
            CardKind::Genre | CardKind::Song => {}
        }
    }

    fn into_page(self) -> Page {
        let (singles, albums): (Vec<_>, Vec<_>) = self
            .releases
            .into_iter()
            .partition(|r| r.kind.is_single_or_ep());
        let cards = |releases: Vec<Release>| -> Vec<Card> {
            releases.into_iter().map(|r| r.card).collect()
        };
        let sections = [
            track_section(tr!("Songs"), self.songs, QueueMode::Section),
            card_section(tr!("Albums"), cards(albums), CardLayout::Carousel),
            card_section(tr!("Singles & EPs"), cards(singles), CardLayout::Carousel),
            card_section(tr!("Featured on"), self.playlists, CardLayout::Carousel),
            card_section(
                tr!("Fans might also like"),
                self.similar,
                CardLayout::Carousel,
            ),
        ];
        Page {
            header: Some(self.header),
            sections: sections.into_iter().flatten().collect(),
            ..Default::default()
        }
    }
}

/// A tile's card, with its subtitle's runs to word it from.
fn tile_card(mut tile: TwoRow, language: &str) -> Option<(Card, Vec<Run>)> {
    let runs = std::mem::take(&mut tile.subtitle.runs);
    Some((tile.card_in(language)?, runs))
}

/// "Single • 2024", or a year alone under a shelf named for its kind; the
/// page's artist stands in for the tile's.
fn release(
    mut card: Card,
    runs: &[Run],
    default: AlbumType,
    artist: &str,
    language: &str,
) -> Release {
    let words = || parts(runs).filter_map(|p| Some(p.first()?.text.as_str()));
    let kind = words()
        .find_map(|w| locale::album_type(w, language))
        .unwrap_or(default);
    let year = words().rev().find_map(format::year).map(|y| y.to_string());
    let by = (!artist.is_empty()).then_some(artist);
    card.subtitle = [Some(kind.label()), by, year.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(DOT);
    Release { card, kind }
}

/// "59.3M" or "5930万" as "59.3M subscribers", in the app's wording.
fn subscribers(text: &str, language: &str) -> Option<String> {
    count_in(text, language).map(|n| tr!("{} subscribers", compact(n)))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtistAnswer {
    header: ArtistHeaderWrap,
    contents: Columns,
    #[serde(skip)]
    signed_in: bool,
}

impl ArtistAnswer {
    /// The artist's own ID, field 3 of the share button's protobuf; an alias's differs.
    fn own_id(&self) -> Option<String> {
        let share = &self.header.music_immersive_header_renderer.share_endpoint;
        text_field(&share.share_entity_endpoint.serialized_share_entity, 3)
    }

    fn artist(self, id: String, language: &str) -> Artist {
        let header = self.header.music_immersive_header_renderer;
        let name = header.title.text();
        let description = {
            let text = header.description.text();
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let subscription = header.subscription_button.subscribe_button_renderer;
        let radio = header
            .start_radio_button
            .button_renderer
            .navigation_endpoint;
        let by = ArtistRef {
            id: Some(id.clone()),
            name: name.clone(),
        };
        let mut artist = Artist {
            header: Header {
                label: tr!("Artist").to_owned(),
                title: name,
                subtitle: (subscription.as_ref())
                    .and_then(|s| subscribers(&s.subscriber_count_text.text(), language))
                    .unwrap_or_default(),
                description,
                // Wide banners must keep their aspect, so the largest as is.
                thumb: header
                    .thumbnail
                    .music_thumbnail_renderer
                    .thumbnail
                    .largest(),
                round: true,
                banner: true,
                // `watchEndpoint` in older client versions.
                radio_id: (radio.watch_endpoint.or(radio.watch_playlist_endpoint))
                    .map(|w| w.playlist_id)
                    .filter(|id| !id.is_empty()),
                // Signed out, YouTube says false whatever the account does.
                subscribed: (subscription.as_ref())
                    .filter(|_| self.signed_in)
                    .map(|s| s.subscribed),
                channel_id: subscription
                    .map(|s| s.channel_id)
                    .filter(|id| !id.is_empty()),
                artist_id: Some(id.clone()),
                ..Default::default()
            },
            id,
            songs: Vec::new(),
            releases: Vec::new(),
            has_more_releases: false,
            playlists: Vec::new(),
            similar: Vec::new(),
        };
        let sections = self
            .contents
            .single_column_browse_results_renderer
            .sections();
        for shelf in sections.into_iter().flat_map(|s| s.lists()) {
            if artist.header.shuffle_playlist.is_none() {
                // The top songs' "Show all", their playlist.
                let all = shelf
                    .bottom_endpoint
                    .browse_endpoint
                    .as_deref()
                    .and_then(Browse::card);
                artist.header.shuffle_playlist =
                    all.and_then(|(kind, id)| (kind == CardKind::Playlist).then_some(id));
            }
            let has_more = shelf.more().is_some();
            // Prefer YouTube's stable More button params over title matching.
            let shelf_type = match shelf.more().map(|b| b.params.as_str()) {
                Some(SINGLES_PARAMS) => AlbumType::Single,
                Some(ALBUMS_PARAMS) => AlbumType::Album,
                _ => {
                    let title = shelf.title();
                    locale::album_type(&title, language).unwrap_or_else(|| {
                        if locale::is_singles_shelf(&title) {
                            AlbumType::Single
                        } else {
                            AlbumType::Album
                        }
                    })
                }
            };
            let before_releases = artist.releases.len();
            for item in shelf.items() {
                artist.add(item, shelf_type, &by, language);
            }
            if artist.releases.len() > before_releases && has_more {
                artist.has_more_releases = true;
            }
        }
        artist
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistHeaderWrap {
    #[serde(alias = "musicVisualHeaderRenderer")]
    music_immersive_header_renderer: ArtistHeader,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistHeader {
    title: Runs,
    description: Runs,
    subscription_button: SubscriptionButton,
    thumbnail: ThumbnailRenderer,
    share_endpoint: ShareEndpoint,
    start_radio_button: MoreButton,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SubscriptionButton {
    subscribe_button_renderer: Option<Subscription>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Subscription {
    subscriber_count_text: Runs,
    subscribed: bool,
    channel_id: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ShareEndpoint {
    share_entity_endpoint: ShareEntity,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ShareEntity {
    serialized_share_entity: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistThumbnailResponse {
    header: ArtistThumbnailHeaderWrap,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistThumbnailHeaderWrap {
    music_visual_header_renderer: Option<ArtistThumbnailHeader>,
    music_immersive_header_renderer: Option<ArtistThumbnailHeader>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistThumbnailHeader {
    foreground_thumbnail: ArtistThumbSlot,
    thumbnail: ArtistThumbSlot,
    share_endpoint: ShareEndpoint,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistThumbSlot {
    music_thumbnail_renderer: Option<Thumbnail>,
    cropped_square_thumbnail_renderer: Option<Thumbnail>,
}

impl ArtistThumbSlot {
    fn best_url(&self, edge: u32) -> Option<&str> {
        fn pick(t: &Thumbnail, edge: u32) -> Option<&str> {
            best_thumb_url(
                t.thumbnail
                    .thumbnails
                    .iter()
                    .map(|t| (t.width, t.url.as_str())),
                edge,
            )
        }
        self.music_thumbnail_renderer
            .as_ref()
            .and_then(|t| pick(t, edge))
            .or_else(|| {
                self.cropped_square_thumbnail_renderer
                    .as_ref()
                    .and_then(|t| pick(t, edge))
            })
    }
}

fn parse_artist_thumbnail(
    body: &str,
    id: &str,
) -> std::result::Result<(String, Option<String>), TubeError> {
    let parsed: ArtistThumbnailResponse = serde_json::from_str(body)
        .map_err(|e| TubeError::Failed(FetchError::from(e.to_string())))?;
    let visual = parsed.header.music_visual_header_renderer.as_ref();
    let immersive = parsed.header.music_immersive_header_renderer.as_ref();
    let own_id = visual
        .into_iter()
        .chain(immersive)
        .find_map(|h| {
            text_field(
                &h.share_endpoint
                    .share_entity_endpoint
                    .serialized_share_entity,
                3,
            )
            .filter(|own| !own.is_empty() && id_chars(own))
        })
        .unwrap_or_else(|| id.to_owned());
    // Visual headers carry a dedicated square avatar ahead of the banner.
    let raw = visual
        .and_then(|h| {
            h.foreground_thumbnail
                .best_url(CARD_THUMB)
                .or_else(|| h.thumbnail.best_url(CARD_THUMB))
        })
        .or_else(|| immersive.and_then(|h| h.thumbnail.best_url(CARD_THUMB)));
    Ok((own_id, raw.and_then(allowed_portrait)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Section;

    const OWN: &str = "UClmXPfaYhXOYsNn_QUyheWQ";
    /// Field 3 holding `OWN`, as an alias's share button carries it.
    const SHARED: &str = "GhhVQ2xtWFBmYVloWE9Zc05uX1FVeWhlV1E%3D";

    fn page(logged_in: &str, share: &str) -> String {
        let browse = |id: &str, page: &str| {
            format!(
                r#"{{"browseEndpoint":{{"browseId":"{id}","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page}"}}}}}}}}"#
            )
        };
        let tile = |title: &str, subtitle: &str, nav: &str| {
            format!(
                r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"subtitle":{{"runs":{subtitle}}},"navigationEndpoint":{nav}}}}}"#
            )
        };
        let carousel = |title: &str, tiles: &[String]| {
            format!(
                r#"{{"musicCarouselShelfRenderer":{{"header":{{"musicCarouselShelfBasicHeaderRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}}}}}},"contents":[{}]}}}}"#,
                tiles.join(",")
            )
        };
        let row = |id: &str, artist: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{id}"}},"flexColumns":[
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Song {id}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{artist}]}}}}}}]}}}}"#
            )
        };
        let dot = r#"{"text":" • "}"#;
        let sections = [
            format!(
                r#"{{"musicShelfRenderer":{{"contents":[{},{}],"bottomEndpoint":{}}}}}"#,
                row(
                    "aaaaaaaaaaa",
                    &format!(
                        r#"{{"text":"Ed Sheeran","navigationEndpoint":{}}}"#,
                        browse(OWN, "ARTIST")
                    )
                ),
                row("bbbbbbbbbbb", ""),
                browse("VLOLAK5uy_top", "PLAYLIST"),
            ),
            carousel(
                "Albums",
                &[tile(
                    "Divide",
                    r#"[{"text":"2017"}]"#,
                    &browse("MPREb_a", "ALBUM"),
                )],
            ),
            carousel(
                "Singles & EPs",
                &[
                    tile(
                        "Sapphire",
                        &format!(r#"[{{"text":"Single"}},{dot},{{"text":"2025"}}]"#),
                        &browse("MPREb_s", "ALBUM"),
                    ),
                    tile(
                        "No.5",
                        &format!(r#"[{{"text":"EP"}},{dot},{{"text":"2019"}}]"#),
                        &browse("MPREb_e", "ALBUM"),
                    ),
                    tile(
                        "Perfect",
                        r#"[{"text":"2017"}]"#,
                        &browse("MPREb_y", "ALBUM"),
                    ),
                ],
            ),
            carousel(
                "Videos",
                &[tile(
                    "Shape of You",
                    r#"[{"text":"Ed Sheeran"}]"#,
                    r#"{"watchEndpoint":{"videoId":"JGwWNGJdvx8","watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}"#,
                )],
            ),
            carousel(
                "Featured on",
                &[
                    tile(
                        "Hits",
                        &format!(r#"[{{"text":"Playlist"}},{dot},{{"text":"YouTube Music"}}]"#),
                        &browse("VLRDCLAK5uy_hits", "PLAYLIST"),
                    ),
                    tile(
                        "Mine",
                        &format!(
                            r#"[{{"text":"Playlist"}},{dot},{{"text":"Ed Sheeran","navigationEndpoint":{}}},{dot},{{"text":"82M views"}}]"#,
                            browse(OWN, "ARTIST")
                        ),
                        &browse("VLPLmine", "PLAYLIST"),
                    ),
                ],
            ),
            carousel(
                "Podcasts",
                &[tile(
                    "Talks",
                    r#"[{"text":"Ed"}]"#,
                    &browse("MPSPPLtalks", "PODCAST_SHOW_DETAIL_PAGE"),
                )],
            ),
            carousel(
                "Fans might also like",
                &[
                    tile(
                        "Lewis",
                        r#"[{"text":"3.83M monthly audience"}]"#,
                        &browse("UClewis", "ARTIST"),
                    ),
                    tile("New", r#"[]"#, &browse("UCnew", "ARTIST")),
                    tile("Channel", r#"[]"#, &browse("UCchannel", "USER_CHANNEL")),
                ],
            ),
        ];
        format!(
            r#"{{"responseContext":{{"serviceTrackingParams":[{{"params":[{{"key":"logged_in","value":"{logged_in}"}}]}}]}},
            "header":{{"musicImmersiveHeaderRenderer":{{"title":{{"runs":[{{"text":"Ed Sheeran"}}]}},
              "description":{{"runs":[{{"text":"  English singer-songwriter.  "}}]}},
              "subscriptionButton":{{"subscribeButtonRenderer":{{"subscriberCountText":{{"runs":[{{"text":"59.3M"}}]}},"subscribed":true,"channelId":"UC0C-alias"}}}},
              "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"small","width":540}},{{"url":"wide","width":2880}},{{"url":"mid","width":1440}}]}}}}}},
              "shareEndpoint":{{"shareEntityEndpoint":{{"serializedShareEntity":"{share}"}}}},
              "startRadioButton":{{"buttonRenderer":{{"navigationEndpoint":{{"watchPlaylistEndpoint":{{"playlistId":"RDEM_ed"}}}}}}}}}}}},
            "contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[{}]}}}}}}}}]}}}}}}"#,
            sections.join(",")
        )
    }

    fn built(logged_in: &str) -> Page {
        read(&page(logged_in, SHARED))
            .unwrap()
            .artist(OWN.to_owned(), "en")
            .into_page()
    }

    fn cards<'a>(page: &'a Page, title: &str) -> Vec<(&'a str, &'a str)> {
        page.sections
            .iter()
            .find_map(|s| match s {
                Section::Cards {
                    title: t, cards, ..
                } if t == title => Some(
                    cards
                        .iter()
                        .map(|c| (c.id.as_str(), c.subtitle.as_str()))
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn reads_the_header() {
        let page = built("1");
        let header = page.header.as_ref().unwrap();
        assert_eq!(header.title, "Ed Sheeran");
        assert_eq!(header.subtitle, "59.3M subscribers");
        assert_eq!(
            header.description.as_deref(),
            Some("English singer-songwriter.")
        );
        assert_eq!(
            header.thumb.as_deref(),
            Some("wide"),
            "the widest banner as is"
        );
        assert!(header.round && header.banner);
        assert_eq!(header.shuffle_playlist.as_deref(), Some("OLAK5uy_top"));
        assert_eq!(header.radio_id.as_deref(), Some("RDEM_ed"));
        assert_eq!(header.subscribed, Some(true));
        assert_eq!(header.channel_id.as_deref(), Some("UC0C-alias"));
        assert_eq!(header.artist_id.as_deref(), Some(OWN));
    }

    #[test]
    fn knows_no_subscription_from_an_answer_served_signed_out() {
        assert_eq!(built("0").header.unwrap().subscribed, None);
    }

    #[test]
    fn rejects_an_answer_with_no_artist() {
        assert!(read("{}").is_err());
    }

    #[test]
    fn follows_the_top_songs_with_the_videos() {
        let page = built("1");
        let Section::Tracks { title, tracks, .. } = &page.sections[0] else {
            panic!("songs first")
        };
        assert_eq!(title, "Songs");
        let ids: Vec<_> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb", "JGwWNGJdvx8"]);
        assert_eq!(
            tracks[1].artists[0].id.as_deref(),
            Some(OWN),
            "the page's artist stands in"
        );
        assert_eq!(tracks[1].artist_names(), "Ed Sheeran");
        assert!(tracks[2].video);
    }

    #[test]
    fn splits_singles_and_eps_from_albums() {
        let page = built("1");
        assert_eq!(
            cards(&page, "Albums"),
            [("MPREb_a", "Album • Ed Sheeran • 2017")]
        );
        assert_eq!(
            cards(&page, "Singles & EPs"),
            [
                ("MPREb_s", "Single • Ed Sheeran • 2025"),
                ("MPREb_e", "EP • Ed Sheeran • 2019"),
                ("MPREb_y", "Single • Ed Sheeran • 2017")
            ],
            "a year alone takes the shelf's kind"
        );
    }

    #[test]
    fn words_playlists_and_artists_as_their_cards() {
        let page = built("1");
        assert_eq!(
            cards(&page, "Featured on"),
            [
                ("RDCLAK5uy_hits", "Playlist"),
                ("PLmine", "Playlist • Ed Sheeran"),
                ("PLtalks", "Podcast • Ed")
            ],
            "a podcast by its episodes' playlist"
        );
        let shows = page.sections.iter().flat_map(Section::cards);
        let show = shows.filter(|c| c.id == "PLtalks").map(|c| c.kind);
        assert_eq!(show.collect::<Vec<_>>(), [CardKind::Podcast]);
        assert_eq!(
            cards(&page, "Fans might also like"),
            [("UClewis", "3.83M monthly audience"), ("UCnew", "Artist")],
            "the artist's channel is left out"
        );
    }

    #[test]
    fn finds_an_alias_s_own_id() {
        assert_eq!(
            read(&page("0", SHARED)).unwrap().own_id().as_deref(),
            Some(OWN)
        );
        assert_eq!(read(&page("0", "")).unwrap().own_id(), None);
    }

    #[test]
    fn labels_discography_tiles_by_their_own_type() {
        let grid: List = serde_json::from_str(
            r#"{"items":[{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Play"}]},
                  "subtitle":{"runs":[{"text":"Album"},{"text":" • "},{"text":"2025"}]},
                  "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_p","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}},
                {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Untyped"}]},
                  "subtitle":{"runs":[{"text":"2020"}]},
                  "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_u","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}}]}"#,
        )
        .unwrap();
        let mut releases = Vec::new();
        add_releases(&mut releases, &grid, "Ed Sheeran", "en");
        let read: Vec<_> = releases
            .iter()
            .map(|r| (r.card.subtitle.as_str(), r.kind))
            .collect();
        assert_eq!(
            read,
            [
                ("Album • Ed Sheeran • 2025", AlbumType::Album),
                ("Single • Ed Sheeran • 2020", AlbumType::Single)
            ]
        );
    }

    #[test]
    fn params_classify_non_english_release_shelves() {
        let json = format!(
            r#"{{"header":{{"musicImmersiveHeaderRenderer":{{"title":{{"runs":[{{"text":"米津玄師"}}]}}}}}},
            "contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[
                {{"musicCarouselShelfRenderer":{{"header":{{"musicCarouselShelfBasicHeaderRenderer":{{"title":{{"runs":[{{"text":"謎の棚"}}]}},
                  "moreContentButton":{{"buttonRenderer":{{"navigationEndpoint":{{"browseEndpoint":{{"browseId":"MPAD1","params":"{SINGLES_PARAMS}"}}}}}}}}}}}},
                  "contents":[{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"Lemon"}}]}},"subtitle":{{"runs":[{{"text":"2018年"}}]}},
                    "navigationEndpoint":{{"browseEndpoint":{{"browseId":"MPREb_l","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}}}}}}}}]}}}}
            ]}}}}}}}}]}}}}}}"#
        );
        let parsed = read(&json).unwrap().artist("UCy".into(), "ja");
        assert_eq!(parsed.releases.len(), 1);
        assert_eq!(parsed.releases[0].kind, AlbumType::Single);
        assert_eq!(parsed.releases[0].card.subtitle, "Single • 米津玄師 • 2018");
        assert!(parsed.has_more_releases);
    }

    #[test]
    fn merged_releases_dedupes_preserving_order() {
        let mk = |id: &str, kind: AlbumType| Release {
            card: Card::bare(CardKind::Album, id, id),
            kind,
        };
        let discography = vec![
            mk("MPREb_1", AlbumType::Album),
            mk("MPREb_2", AlbumType::Single),
            mk("MPREb_1", AlbumType::Album),
        ];
        let shown = vec![
            mk("MPREb_2", AlbumType::Single),
            mk("MPREb_3", AlbumType::Ep),
        ];
        let merged = merged_releases(discography, shown);
        let ids: Vec<&str> = merged.iter().map(|r| r.card.id.as_str()).collect();
        assert_eq!(ids, ["MPREb_1", "MPREb_2", "MPREb_3"]);
        // A page without any release carousel "More" button skips `MPAD`.
        let small = read(&page("0", SHARED))
            .unwrap()
            .artist(OWN.to_owned(), "en");
        assert!(!small.has_more_releases);
    }

    #[test]
    fn parses_artist_thumbnails_with_visual_priority_alias_and_allowlist() {
        let visual = r#"{"header":{"musicVisualHeaderRenderer":{
            "foregroundThumbnail":{"croppedSquareThumbnailRenderer":{"thumbnail":{"thumbnails":[
                {"url":"https://yt3.ggpht.com/avatar=s800-c-k-no-rj","width":800}]}}},
            "thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[
                {"url":"https://lh3.googleusercontent.com/banner=w1440-h600","width":1440}]}}}}}}"#;
        assert_eq!(
            parse_artist_thumbnail(visual, "UCv").unwrap(),
            (
                "UCv".to_owned(),
                Some("https://yt3.ggpht.com/avatar=w240-h240-c-l80-rj".to_owned())
            )
        );

        let visual_banner_only = r#"{"header":{"musicVisualHeaderRenderer":{
            "thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[
                {"url":"https://lh3.googleusercontent.com/banner=w1440-h600","width":1440}]}}}}}}"#;
        assert_eq!(
            parse_artist_thumbnail(visual_banner_only, "UCb").unwrap(),
            (
                "UCb".to_owned(),
                Some("https://lh3.googleusercontent.com/banner=w240-h240-p-l80-rj".to_owned())
            )
        );

        let alias_empty = format!(
            r#"{{"header":{{"musicImmersiveHeaderRenderer":{{"shareEndpoint":{{"shareEntityEndpoint":{{"serializedShareEntity":"{SHARED}"}}}}}}}}}}"#
        );
        assert_eq!(
            parse_artist_thumbnail(&alias_empty, "UCalias").unwrap(),
            (OWN.to_owned(), None)
        );

        // Protobuf field 3 length 0 decodes to an empty string and keeps the original ID.
        let blank_alias = r#"{"header":{"musicImmersiveHeaderRenderer":{"shareEndpoint":{"shareEntityEndpoint":{"serializedShareEntity":"GgA"}}}}}"#;
        assert_eq!(
            parse_artist_thumbnail(blank_alias, "UCblank").unwrap(),
            ("UCblank".to_owned(), None)
        );

        let bad_host = r#"{"header":{"musicImmersiveHeaderRenderer":{"thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[
            {"url":"https://evil.example/a.jpg","width":544}]}}}}}}"#;
        assert_eq!(
            parse_artist_thumbnail(bad_host, "UCbad").unwrap(),
            ("UCbad".to_owned(), None)
        );

        assert!(parse_artist_thumbnail("not json", "UCerr").is_err());
    }
}
