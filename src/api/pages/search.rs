//! Search: every kind's first results together, or one kind a page at a time.

use std::{collections::HashSet, hash::Hash};

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::api::{
    Card, CardKind, CardLayout, Header, More, PLAYLIST_LIMIT, Page, QueueMode, Result, SearchKind,
    Section, Track,
    cache::ApiCache,
    convert::{banner_thumb, card_section},
    err,
    innertube::{Query, masks},
    is_song_version,
    lyrics::matching::{Recording, bare_title, same_album, song_title},
    parse::{
        ContinuationContents, Item, List, ListItem, Navigation, Runs, Tabs, ThumbnailRenderer,
        browse_card_in, each,
    },
};
use crate::i18n::tr;

/// Under songs' cap, as a grid holds all its art outside the cache's budget.
const SEARCH_CARDS: usize = 60;

/// What a search finding nothing answers, which isn't a failure.
pub fn no_results(query: &str) -> String {
    tr!("No results for \u{201c}{}\u{201d}", query)
}

/// YouTube Music's own filter for `kind`.
fn params(kind: SearchKind) -> &'static str {
    match kind {
        SearchKind::Songs => "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        SearchKind::Videos => "EgWKAQIQAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        SearchKind::Artists => "EgWKAQIgAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        SearchKind::Albums => "EgWKAQIYAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        // YouTube Music's playlists, not the community's.
        SearchKind::Playlists => "EgeKAQQoADgBahIQAxAEEAkQDhAKEAUQERAQEBU%3D",
        // With their own suffix, as the others' drops these filters.
        SearchKind::Podcasts => "EgWKAQJQAWoMEA4QChADEAQQCRAF",
        SearchKind::Episodes => "EgWKAQJIAWoMEA4QChADEAQQCRAF",
        SearchKind::Library => "agIYBA%3D%3D",
        SearchKind::Uploads => "agIYAw%3D%3D",
    }
}

async fn ask(q: &Query, query: &str, kind: Option<SearchKind>) -> Result<String> {
    let mut body = json!({ "query": query });
    if let Some(kind) = kind {
        body["params"] = params(kind).into();
    }
    let mask = match kind {
        None => masks::SEARCH_TOP_RESULT,
        Some(k) if k.scoped() => masks::SEARCH_FILTERED_SCOPED,
        Some(k) if k.songs() => masks::SEARCH_FILTERED_TRACKS,
        Some(_) => masks::SEARCH_FILTERED_CARDS,
    };
    q.clone()
        .without_visitor()
        .field_mask(mask)
        .post("search", body)
        .await
        .map_err(err)
}

async fn first_page(q: &Query, query: &str, kind: SearchKind) -> Result<List> {
    shelf(&ask(q, query, Some(kind)).await?)
}

/// Converts a search shelf into the standalone chip page cached for filter switches.
fn as_search_chip(section: Section, more: Option<String>) -> Page {
    let section = match section {
        Section::Tracks {
            tracks,
            mode,
            numbered,
            ..
        } => Section::Tracks {
            title: String::new(),
            tracks,
            mode,
            numbered,
        },
        Section::Cards { cards, .. } => Section::Cards {
            title: String::new(),
            cards,
            layout: CardLayout::Grid,
        },
    };
    Page {
        sections: vec![section],
        more: more.map(More::Search),
        ..Default::default()
    }
}

/// Restores a cached chip page back into an `All`-view shelf (title + carousel for cards).
fn from_cached_chip(page: Page, title: &str) -> Option<Section> {
    let section = match page.sections.into_iter().next()? {
        Section::Tracks {
            tracks,
            mode,
            numbered,
            ..
        } => Section::Tracks {
            title: title.to_owned(),
            tracks,
            mode,
            numbered,
        },
        Section::Cards { cards, .. } => Section::Cards {
            title: title.to_owned(),
            cards,
            layout: CardLayout::Carousel,
        },
    };
    (!section.is_empty()).then_some(section)
}

enum ShelfSource {
    Cached(Box<Page>),
    Fetched(Box<List>),
}

async fn shelf_or_cached(
    q: &Query,
    query: &str,
    kind: SearchKind,
    cached: Option<Page>,
) -> Result<ShelfSource> {
    match cached {
        Some(page) => Ok(ShelfSource::Cached(Box::new(page))),
        None => Ok(ShelfSource::Fetched(Box::new(
            first_page(q, query, kind).await?,
        ))),
    }
}

fn kind_page(shelf: &List, query: &str, kind: SearchKind, language: &str) -> Result<Page> {
    let mut section = if kind.songs() {
        Section::Tracks {
            title: String::new(),
            tracks: Vec::new(),
            mode: QueueMode::Radio,
            numbered: false,
        }
    } else {
        Section::Cards {
            title: String::new(),
            cards: Vec::new(),
            layout: CardLayout::Grid,
        }
    };
    let more = add_to_in(shelf, &mut section, language);
    if section.is_empty() {
        return Err(no_results(query));
    }
    Ok(Page {
        sections: vec![section],
        more: more.map(More::Search),
        ..Default::default()
    })
}

/// Each kind asked for alone, all at once, as the unfiltered answer holds few
/// of each; only the songs must come. Caches each non-empty shelf for chip switches.
pub(super) async fn search(q: &Query, query: &str, cache: &ApiCache) -> Result<Page> {
    let generation = cache.generation();
    let q = q.pinned();
    let locale = q.resolved_locale();
    let lang = locale.hl();
    let gl = locale.gl().unwrap_or_default();
    let cached_songs = cache.search_shelf(query, SearchKind::Songs, lang, gl);
    let cached_videos = cache.search_shelf(query, SearchKind::Videos, lang, gl);
    let cached_artists = cache.search_shelf(query, SearchKind::Artists, lang, gl);
    let cached_albums = cache.search_shelf(query, SearchKind::Albums, lang, gl);
    let cached_playlists = cache.search_shelf(query, SearchKind::Playlists, lang, gl);
    let (top_res, songs, videos, artists, albums, playlists) = tokio::join!(
        async { top(&ask(&q, query, None).await?, lang) },
        shelf_or_cached(&q, query, SearchKind::Songs, cached_songs),
        shelf_or_cached(&q, query, SearchKind::Videos, cached_videos),
        shelf_or_cached(&q, query, SearchKind::Artists, cached_artists),
        shelf_or_cached(&q, query, SearchKind::Albums, cached_albums),
        shelf_or_cached(&q, query, SearchKind::Playlists, cached_playlists),
    );
    let songs_source = songs?;
    let mut sections = Vec::new();
    let mut header = None;
    if let Ok(Some((card, artist))) = top_res {
        // Kept first beneath an artist's banner, so the header's tracks stay none.
        header = artist;
        sections.extend(card_section(tr!("Top result"), vec![card], CardLayout::Top));
    }
    let track_shelf = |title: &str, kind: SearchKind, source: ShelfSource| -> Option<Section> {
        match source {
            ShelfSource::Cached(page) => from_cached_chip(*page, title),
            ShelfSource::Fetched(list) => {
                let mut chip = Section::Tracks {
                    title: title.to_owned(),
                    tracks: Vec::new(),
                    mode: QueueMode::Radio,
                    numbered: false,
                };
                let more = add_to_in(&list, &mut chip, lang);
                if chip.is_empty() {
                    return None;
                }
                cache.store_search_shelf(
                    query,
                    kind,
                    lang,
                    gl,
                    as_search_chip(chip.clone(), more),
                    generation,
                );
                Some(chip)
            }
        }
    };
    let card_shelf = |title: &str, kind: SearchKind, source: ShelfSource| -> Option<Section> {
        match source {
            ShelfSource::Cached(page) => from_cached_chip(*page, title),
            ShelfSource::Fetched(list) => {
                let mut chip = Section::Cards {
                    title: title.to_owned(),
                    cards: Vec::new(),
                    layout: CardLayout::Carousel,
                };
                let more = add_to_in(&list, &mut chip, lang);
                if chip.is_empty() {
                    return None;
                }
                cache.store_search_shelf(
                    query,
                    kind,
                    lang,
                    gl,
                    as_search_chip(chip.clone(), more),
                    generation,
                );
                Some(chip)
            }
        }
    };
    sections.extend(track_shelf(tr!("Songs"), SearchKind::Songs, songs_source));
    // Uploads too, as edits, mashups and live versions are videos there.
    if let Ok(source) = videos {
        sections.extend(track_shelf(tr!("Videos"), SearchKind::Videos, source));
    }
    if let Ok(source) = artists {
        sections.extend(card_shelf(tr!("Artists"), SearchKind::Artists, source));
    }
    if let Ok(source) = albums {
        sections.extend(card_shelf(tr!("Albums"), SearchKind::Albums, source));
    }
    if let Ok(source) = playlists {
        sections.extend(card_shelf(tr!("Playlists"), SearchKind::Playlists, source));
    }
    if sections.is_empty() {
        return Err(no_results(query));
    }
    Ok(Page {
        header,
        sections,
        ..Default::default()
    })
}

/// One kind's first page, reusing a warm `All` shelf when present within TTL.
pub(super) async fn search_kind(
    q: &Query,
    query: &str,
    kind: SearchKind,
    cache: &ApiCache,
) -> Result<Page> {
    let q = q.pinned();
    let locale = q.resolved_locale();
    let lang = locale.hl();
    let gl = locale.gl().unwrap_or_default();
    // The account's own matches change with its library, so only the app's
    // page cache keeps them, where a library edit can drop them.
    if kind.scoped() {
        let mine = crate::api::signed_in(&q)?;
        return scoped_page(&ask(&mine, query, Some(kind)).await?, query, lang);
    }
    if let Some(cached) = cache.search_shelf(query, kind, lang, gl) {
        return Ok(cached);
    }
    let generation = cache.generation();
    let page = kind_page(&first_page(&q, query, kind).await?, query, kind, lang)?;
    cache.store_search_shelf(query, kind, lang, gl, page.clone(), generation);
    Ok(page)
}

/// The account's own matches, a section per shelf. Each holds its first
/// page alone, as YouTube's few shelves here rarely go on.
fn scoped_page(json: &str, query: &str, language: &str) -> Result<Page> {
    let response: Response = serde_json::from_str(json).map_err(err)?;
    let shelves = response.contents.tabbed_search_results_renderer.sections();
    let sections: Vec<Section> = (shelves.into_iter())
        .flat_map(|s| each::<SectionItem>(&s.contents))
        .filter_map(|s| s.music_shelf_renderer)
        .flat_map(|list| {
            // An album's row plays too, so what it opens comes first.
            let (mut tracks, mut cards) = (Vec::new(), Vec::new());
            for row in rows(&list) {
                match row.card_in(language) {
                    Some(card) if cards.len() < SEARCH_CARDS => cards.push(card),
                    Some(_) => {}
                    None if tracks.len() < PLAYLIST_LIMIT => tracks.extend(row.track_in(language)),
                    None => {}
                }
            }
            let title = list.title();
            let tracks = (!tracks.is_empty()).then(|| Section::Tracks {
                title: title.clone(),
                tracks,
                mode: QueueMode::Radio,
                numbered: false,
            });
            card_section(&title, cards, CardLayout::Carousel)
                .into_iter()
                .chain(tracks)
        })
        .collect();
    if sections.is_empty() {
        return Err(no_results(query));
    }
    Ok(Page {
        sections,
        ..Default::default()
    })
}

/// Adds the page `token` leads to; see `add_to_in`.
pub(super) async fn search_more(
    q: &Query,
    token: &str,
    section: &mut Section,
) -> Result<Option<String>> {
    let mask = match section {
        Section::Tracks { .. } => masks::SEARCH_CONT_TRACKS,
        Section::Cards { .. } => masks::SEARCH_CONT_CARDS,
    };
    let q = q.pinned().field_mask(mask);
    let lang = q.hl();
    let json = q.continuation("search", token).await.map_err(err)?;
    Ok(add_to_in(&shelf(&json)?, section, &lang))
}

pub(super) async fn song_version(q: &Query, video: &Track) -> Result<Option<Track>> {
    let q = q.pinned();
    let lang = q.hl();
    let query = format!("{} {}", video.title, video.artist_names());
    let shelf = first_page(&q, &query, SearchKind::Songs).await?;
    let wanted = Recording::new(video);
    Ok(tracks_in(&shelf, &lang).find(|song| !song.video && is_song_version(video, &wanted, song)))
}

/// Other takes of `track` (songs first, then videos as live versions often are).
pub(super) async fn other_versions(q: &Query, track: &Track) -> Result<Vec<Track>> {
    let q = q.pinned();
    let lang = q.hl();
    let title = song_title(track);
    let query = format!("{} {}", bare_title(title), track.artist_names());
    let no_retry = q.clone().no_retries();
    let (songs_res, videos_res) = tokio::join!(
        first_page(&q, &query, SearchKind::Songs),
        first_page(&no_retry, &query, SearchKind::Videos),
    );
    let songs: Vec<Track> = tracks_in(&songs_res?, &lang).collect();
    let videos: Vec<Track> = videos_res
        .map(|s| tracks_in(&s, &lang).collect())
        .unwrap_or_default();
    Ok(filter_other_versions(
        track,
        songs.into_iter().chain(videos),
    ))
}

fn filter_other_versions(track: &Track, candidates: impl IntoIterator<Item = Track>) -> Vec<Track> {
    let title = song_title(track);
    let mut seen = HashSet::from([track.id.clone()]);
    candidates
        .into_iter()
        .filter(|version| {
            same_album(song_title(version), title)
                && version.is_by_any(&track.artists)
                && seen.insert(version.id.clone())
        })
        .collect()
}

/// The songs filter's first page, music videos left out.
pub(super) async fn songs(q: &Query, query: &str) -> Result<Vec<Track>> {
    let q = q.pinned();
    let lang = q.hl();
    let shelf = first_page(&q, query, SearchKind::Songs).await?;
    Ok(tracks_in(&shelf, &lang)
        .filter(|song| !song.video)
        .collect())
}

/// Adds those of `new` not in `list` already, as YouTube repeats some from
/// page to page, up to `cap`; says whether it added any with room left.
fn grow<T, K>(
    list: &mut Vec<T>,
    new: impl Iterator<Item = T>,
    cap: usize,
    key: impl Fn(&T) -> &K,
) -> bool
where
    K: Eq + Hash + ?Sized,
{
    let before = list.len();
    if before >= cap {
        return false;
    }
    let incoming: Vec<T> = new.collect();
    let total = before + incoming.len();
    if total <= 16 {
        for item in incoming {
            if list.len() >= cap {
                break;
            }
            let k = key(&item);
            if !list.iter().any(|kept| key(kept) == k) {
                list.push(item);
            }
        }
    } else {
        let keep = {
            let mut seen: HashSet<&K> = HashSet::with_capacity(total.min(cap));
            for kept in &*list {
                seen.insert(key(kept));
            }
            let mut room = cap - before;
            let mut keep = Vec::with_capacity(incoming.len());
            for item in &incoming {
                let take = room > 0 && seen.insert(key(item));
                keep.push(take);
                if take {
                    room -= 1;
                }
            }
            keep
        };
        for (item, take) in incoming.into_iter().zip(keep) {
            if take {
                list.push(item);
            }
        }
    }
    (before + 1..cap).contains(&list.len())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Response {
    contents: Contents,
    continuation_contents: ContinuationContents,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Contents {
    tabbed_search_results_renderer: Tabs,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SectionItem {
    music_shelf_renderer: Option<List>,
    music_card_shelf_renderer: Option<CardShelf>,
}

/// The unfiltered answer's top result.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CardShelf {
    title: Runs,
    subtitle: Runs,
    thumbnail: ThumbnailRenderer,
    on_tap: Navigation,
    /// Read one by one, so an odd button costs only itself.
    buttons: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ShelfButton {
    button_renderer: Command,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Command {
    icon: Icon,
    command: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Icon {
    icon_type: String,
}

impl Response {
    /// The first section `pick` takes, parsing none past it.
    fn section<T>(&self, pick: impl FnMut(SectionItem) -> Option<T>) -> Option<T> {
        let sections = self.contents.tabbed_search_results_renderer.sections()?;
        each(&sections.contents).find_map(pick)
    }
}

/// A kind's results or a continuation's; empty for none, ending the list.
fn shelf(json: &str) -> Result<List> {
    let response: Response = serde_json::from_str(json).map_err(err)?;
    let found = response.section(|s| s.music_shelf_renderer);
    Ok(found
        .or_else(|| response.continuation_contents.list())
        .unwrap_or_default())
}

/// The top result, should it be an artist, album or playlist, with an
/// artist's banner header, which the search opens with as their page does.
fn top(json: &str, language: &str) -> Result<Option<(Card, Option<Header>)>> {
    let response: Response = serde_json::from_str(json).map_err(err)?;
    let Some(c) = response.section(|s| s.music_card_shelf_renderer) else {
        return Ok(None);
    };
    let Some(card) = browse_card_in(
        &c.on_tap,
        Some(&c.title),
        Some(&c.subtitle),
        &c.thumbnail,
        language,
    ) else {
        return Ok(None);
    };
    let header = (card.kind == CardKind::Artist && card.thumb.is_some()).then(|| Header {
        label: tr!("Artist").to_owned(),
        title: card.title.clone(),
        // Bare, it says only what the label does.
        subtitle: if card.subtitle == tr!("Artist") {
            String::new()
        } else {
            card.subtitle.clone()
        },
        thumb: card.thumb.as_deref().map(banner_thumb),
        round: true,
        banner: true,
        radio_id: each::<ShelfButton>(&c.buttons)
            .map(|b| b.button_renderer)
            .find(|b| b.icon.icon_type == "MIX")
            .and_then(|b| b.command.watch_playlist_endpoint)
            .map(|w| w.playlist_id)
            .filter(|id| !id.is_empty()),
        artist_id: Some(card.id.clone()),
        ..Default::default()
    });
    Ok(Some((card, header)))
}

fn rows(list: &List) -> impl Iterator<Item = Box<ListItem>> + '_ {
    // Livestreams don't play.
    let playable =
        (list.contents.iter()).filter(|raw| !raw.get().contains("\"liveBadgeRenderer\""));
    each::<Item>(playable).filter_map(|item| item.music_responsive_list_item_renderer)
}

fn tracks_in<'a>(list: &'a List, language: &'a str) -> impl Iterator<Item = Track> + 'a {
    rows(list).filter_map(move |row| row.track_in(language))
}

fn cards_in<'a>(list: &'a List, language: &'a str) -> impl Iterator<Item = Card> + 'a {
    rows(list).filter_map(move |row| row.card_in(language))
}

/// Adds `list` to `section` up to its cap, and gives the next page's token
/// while this one added some with room left.
fn add_to_in(list: &List, section: &mut Section, language: &str) -> Option<String> {
    let room = match section {
        Section::Tracks { tracks: t, .. } => {
            grow(t, tracks_in(list, language), PLAYLIST_LIMIT, |t: &Track| {
                t.id.as_str()
            })
        }
        Section::Cards { cards: c, .. } => {
            grow(c, cards_in(list, language), SEARCH_CARDS, |c: &Card| {
                c.id.as_str()
            })
        }
    };
    room.then(|| list.next()).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    fn row(title: &str, subtitle: &str, video_type: &str, extra: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{title}"}}{extra},
              "overlay":{{"musicItemThumbnailOverlayRenderer":{{"content":{{"musicPlayButtonRenderer":{{"playNavigationEndpoint":
                {{"watchEndpoint":{{"videoId":"{title}","watchEndpointMusicSupportedConfigs":{{"watchEndpointMusicConfig":{{"musicVideoType":"{video_type}"}}}}}}}}}}}}}}}},
              "flexColumns":[{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{title}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":{subtitle}}}}}}}]}}}}"#
        )
    }

    fn card_row(id: &str, page: &str, subtitle: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{
              "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page}"}}}}}}}},
              "flexColumns":[{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{id}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":{subtitle}}}}}}}]}}}}"#
        )
    }

    fn search(sections: &[String]) -> String {
        format!(
            r#"{{"contents":{{"tabbedSearchResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[{}]}}}}}}}}]}}}}}}"#,
            sections.join(",")
        )
    }

    fn shelf_of(rows: &[String], continuations: &str) -> String {
        format!(
            r#"{{"musicShelfRenderer":{{"contents":[{}],"continuations":{continuations}}}}}"#,
            rows.join(",")
        )
    }

    fn tracks_of(rows: &[String]) -> Vec<Track> {
        let json = search(&[shelf_of(rows, "[]")]);
        tracks_in(&shelf(&json).unwrap(), "en").collect()
    }

    const ARTIST: &str =
        r#"{"text":"aespa","navigationEndpoint":{"browseEndpoint":{"browseId":"UCaespa"}}}"#;
    const PAK: &str = r#"{"text":"Anderson .Paak","navigationEndpoint":{"browseEndpoint":{"browseId":"UCpaak"}}}"#;
    const DOT_RUN: &str = r#"{"text":" • "}"#;
    const SONG: &str = "MUSIC_VIDEO_TYPE_ATV";

    #[test]
    fn reads_songs_and_videos() {
        let album = r#"{"text":"KISS N TELL","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}}"#;
        let names =
            format!(r#"{ARTIST},{{"text":", "}},{PAK},{{"text":" & "}},{{"text":"Becky G"}}"#);
        let subtitle = format!(r#"[{names},{DOT_RUN},{album},{DOT_RUN},{{"text":"2:46"}}]"#);
        let song = row("w0t18LgzTSA", &subtitle, SONG, "");
        let views =
            format!(r#"[{ARTIST},{DOT_RUN},{{"text":"7.5M views"}},{DOT_RUN},{{"text":"3:58"}}]"#);
        let official = "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC";
        let video = row("HtK_HSiMDDQ", &views, official, "");
        let badge = r#","badges":[{"liveBadgeRenderer":{}}]"#;
        let live = row("liveliveliv", "[]", "MUSIC_VIDEO_TYPE_UGC", badge);
        let dated = format!(r#"[{{"text":"Dec 20, 2021"}},{DOT_RUN},{ARTIST}]"#);
        let episode = row("H69tJmsgd9I", &dated, "MUSIC_VIDEO_TYPE_PODCAST_EPISODE", "").replace(
            r#"[{"text":"H69tJmsgd9I"}]"#,
            r#"[{"text":"H69tJmsgd9I","navigationEndpoint":{"browseEndpoint":{"browseId":"MPEDH69tJmsgd9I",
              "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE"}}}}}]"#,
        );
        let tracks = tracks_of(&[song, video, live, episode]);
        assert_eq!(tracks.len(), 3, "the livestream is left out");
        let shows = tracks[2].artist_names();
        assert_eq!(shows, "aespa", "an episode's show, not its date");
        assert!(!tracks[2].video);
        let date = tracks[2].episode.as_ref().map(|e| e.date.as_str());
        assert_eq!(date, Some("Dec 20, 2021"));
        assert!(tracks[..2].iter().all(|t| !t.is_episode()));
        assert_eq!(tracks[0].id, "w0t18LgzTSA");
        let names = tracks[0].artist_names();
        assert_eq!(names, "aespa, Anderson .Paak, Becky G", "unlinked too");
        assert_eq!(tracks[0].artists[0].id.as_deref(), Some("UCaespa"));
        assert_eq!(tracks[0].artists[2].id, None);
        let album = ("MPREb_1".into(), "KISS N TELL".into());
        assert_eq!(tracks[0].album, Some(album));
        assert_eq!(tracks[0].duration, Some(166));
        assert!(!tracks[0].video);
        assert_eq!(tracks[1].duration, Some(238), "not the view count");
        assert!(tracks[1].video, "an official source counts as a video");
    }

    #[test]
    fn words_cards_as_the_app_does() {
        let revive =
            r#"{"text":"Revive","navigationEndpoint":{"browseEndpoint":{"browseId":"UCrevive"}}}"#;
        let charts = r#"{"text":"YouTube Charts","navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_charts",
            "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_USER_CHANNEL"}}}}}"#;
        let ep = format!(
            r#"[{{"text":"EP"}},{DOT_RUN},{ARTIST},{{"text":" & "}},{PAK},{DOT_RUN},{{"text":"2026"}}]"#
        );
        let various = format!(
            r#"[{{"text":"Album"}},{DOT_RUN},{{"text":"Various Artists"}},{DOT_RUN},{{"text":"1998"}}]"#
        );
        let audience =
            format!(r#"[{{"text":"Artist"}},{DOT_RUN},{{"text":"56.2M monthly audience"}}]"#);
        let own = format!(r#"[{{"text":"YouTube Music"}},{DOT_RUN},{{"text":"1,104 songs"}}]"#);
        let theirs = format!(
            r#"[{{"text":"Playlist"}},{DOT_RUN},{revive},{DOT_RUN},{{"text":"33K views"}}]"#
        );
        let charted = format!(r#"[{charts},{DOT_RUN},{{"text":"100 songs"}}]"#);
        let rows = [
            card_row("MPREb_a", "ALBUM", &ep),
            card_row("MPREb_b", "ALBUM", &various),
            card_row("UCaespa", "ARTIST", &audience),
            card_row("UCnone", "ARTIST", r#"[{"text":"Artist"}]"#),
            card_row("VLRDCLAK5uy_own", "PLAYLIST", &own),
            card_row("VLPLtheirs", "PLAYLIST", &theirs),
            card_row("VLPLcharts", "PLAYLIST", &charted),
            card_row("UCprofile", "USER_CHANNEL", r#"[{"text":"Profile"}]"#),
        ];
        let json = search(&[shelf_of(&rows, "[]")]);
        let cards: Vec<Card> = cards_in(&shelf(&json).unwrap(), "en").collect();
        let shown: Vec<(&str, &str)> = (cards.iter())
            .map(|c| (c.id.as_str(), c.subtitle.as_str()))
            .collect();
        let expected = [
            ("MPREb_a", "EP • aespa, Anderson .Paak • 2026"),
            ("MPREb_b", "Album • 1998"),
            ("UCaespa", "56.2M monthly audience"),
            ("UCnone", "Artist"),
            ("RDCLAK5uy_own", "Playlist • 1104 songs"),
            ("PLtheirs", "Playlist • Revive"),
            ("PLcharts", "Playlist • YouTube Charts • 100 songs"),
        ];
        assert_eq!(shown, expected, "a profile has no card");
        assert_eq!(cards[2].kind, CardKind::Artist);
    }

    #[test]
    fn finds_the_top_result_past_a_correction() {
        let corrected =
            r#"{"itemSectionRenderer":{"contents":[{"showingResultsForRenderer":{}}]}}"#;
        let top_shelf = |channel: &str, count: &str, on_tap: &str| {
            format!(
                r#"{{"musicCardShelfRenderer":{{"title":{{"runs":[{{"text":"Presenting aespa"}}]}},
                  "subtitle":{{"runs":[{{"text":"Playlist"}},{DOT_RUN},{{"text":"{channel}"}},{DOT_RUN},{{"text":"{count}"}}]}},
                  "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://lh3.googleusercontent.com/x=w60-h60","width":60}}]}}}}}},
                  "onTap":{on_tap}}}}}"#
            )
        };
        let playlist = r#"{"browseEndpoint":{"browseId":"VLRDCLAK5uy_n4","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}"#;
        let own = top_shelf("YouTube Music", "104 songs", playlist);
        let (card, header) = top(&search(&[corrected.to_owned(), own]), "en")
            .unwrap()
            .unwrap();
        assert_eq!(card.kind, CardKind::Playlist);
        assert_eq!(card.id, "RDCLAK5uy_n4");
        assert_eq!(card.title, "Presenting aespa");
        assert_eq!(card.subtitle, "Playlist • 104 songs");
        assert!(card.thumb.unwrap().ends_with("=w240-h240-l80-rj"));
        assert!(header.is_none(), "only an artist leads with a banner");

        let theirs = top_shelf("Someone", "33K views", playlist);
        let (card, _) = top(&search(&[theirs]), "en").unwrap().unwrap();
        assert_eq!(card.subtitle, "Playlist", "views aren't songs");

        let song = top_shelf("", "", r#"{"watchEndpoint":{"videoId":"w0t18LgzTSA"}}"#);
        let none = top(&search(&[song]), "en").unwrap();
        assert!(none.is_none(), "a song leads no card");
        assert!(top(&search(&[]), "en").unwrap().is_none());
    }

    #[test]
    fn an_artist_leads_with_their_banner() {
        let shelf = |subtitle: &str| {
            let button = |icon: &str, id: &str| {
                format!(
                    r#"{{"buttonRenderer":{{"icon":{{"iconType":"{icon}"}},"command":{{"watchPlaylistEndpoint":{{"playlistId":"{id}"}}}}}}}}"#
                )
            };
            format!(
                r#"{{"musicCardShelfRenderer":{{"title":{{"runs":[{{"text":"aespa"}}]}},
                  "subtitle":{{"runs":{subtitle}}},
                  "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://yt3.googleusercontent.com/x=w120-h120-p-l90-rj","width":120}}]}}}}}},
                  "buttons":[{{"buttonRenderer":{{"icon":{{"iconType":7}}}}}},{},{}],
                  "onTap":{{"browseEndpoint":{{"browseId":"UCaespa","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ARTIST"}}}}}}}}}}}}"#,
                button("MUSIC_SHUFFLE", "RDAOaespa"),
                button("MIX", "RDEMaespa"),
            )
        };
        let audience =
            format!(r#"[{{"text":"Artist"}},{DOT_RUN},{{"text":"56.3M monthly audience"}}]"#);
        let (card, header) = top(&search(&[shelf(&audience)]), "en").unwrap().unwrap();
        assert_eq!(card.kind, CardKind::Artist, "the card stays for its menus");
        let header = header.unwrap();
        assert_eq!(header.title, "aespa");
        assert_eq!(header.subtitle, "56.3M monthly audience");
        assert_eq!(
            header.thumb.as_deref(),
            Some("https://yt3.googleusercontent.com/x=w1472-h640-p-l80-rj"),
            "cut to a banner"
        );
        assert!(header.banner);
        assert_eq!(
            header.radio_id.as_deref(),
            Some("RDEMaespa"),
            "the mix, past a button that won't read"
        );
        assert_eq!(header.artist_id.as_deref(), Some("UCaespa"));

        let (_, header) = top(&search(&[shelf(r#"[{"text":"Artist"}]"#)]), "en")
            .unwrap()
            .unwrap();
        assert_eq!(header.unwrap().subtitle, "", "not the label again");
    }

    #[test]
    fn follows_continuations() {
        let rows: Vec<String> = (0..5)
            .map(|i| row(&format!("song{i}"), &format!("[{ARTIST}]"), SONG, ""))
            .collect();
        let next = r#"[{"nextContinuationData":{"continuation":"NEXT"}}]"#;
        let first = search(&[shelf_of(&rows[..3], next)]);
        // YouTube repeats a song from the page before at times.
        let more = format!(
            r#"{{"continuationContents":{{"musicShelfContinuation":{{"contents":[{}],"continuations":{next}}}}}}}"#,
            rows[2..].join(",")
        );
        let mut section = Section::Tracks {
            title: String::new(),
            tracks: Vec::new(),
            mode: QueueMode::Radio,
            numbered: false,
        };
        for json in [first, more] {
            let token = add_to_in(&shelf(&json).unwrap(), &mut section, "en");
            assert_eq!(token.as_deref(), Some("NEXT"));
        }
        let Section::Tracks { tracks, .. } = &section else {
            unreachable!()
        };
        let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["song0", "song1", "song2", "song3", "song4"]);

        let empty = r#"{"continuationContents":{"musicShelfContinuation":{"contents":[]}}}"#;
        let ended = add_to_in(&shelf(empty).unwrap(), &mut section, "en");
        assert_eq!(ended, None, "nothing added ends the list");
        assert!(shelf("{}").unwrap().contents.is_empty(), "no results");
        assert!(shelf("not json").is_err());
    }

    #[test]
    fn filters_other_versions_by_work_and_artist() {
        use crate::api::ArtistRef;
        let by = |name: &str, id: Option<&str>| ArtistRef {
            id: id.map(str::to_owned),
            name: name.to_owned(),
        };
        let orig = Track {
            id: "orig".into(),
            title: "Creep (Remastered)".into(),
            artists: vec![by("Radiohead", Some("UCrh"))],
            ..Default::default()
        };
        assert_eq!(bare_title("Creep (Remastered)"), "Creep");
        assert_eq!(bare_title("Halo feat. Guest (Remix)"), "Halo");
        assert_eq!(bare_title("Halo – Live"), "Halo");
        assert_eq!(bare_title("Ft. Lauderdale (Live)"), "Ft. Lauderdale");
        let live_video = Track {
            id: "live".into(),
            title: "Radiohead - Creep (Live)".into(),
            artists: vec![by("Radiohead", None)],
            video: true,
            ..Default::default()
        };
        assert_eq!(song_title(&live_video), "Creep (Live)");
        let diacritic_video = Track {
            id: "halo".into(),
            title: "Beyoncé – Halo".into(),
            artists: vec![by("Beyonce - Topic", None)],
            video: true,
            ..Default::default()
        };
        assert_eq!(song_title(&diacritic_video), "Halo");
        let acoustic = Track {
            id: "ac".into(),
            title: "Creep - Acoustic".into(),
            artists: vec![by("Radiohead", Some("UCrh"))],
            ..Default::default()
        };
        let cover = Track {
            id: "cov".into(),
            title: "Creep".into(),
            artists: vec![by("Someone Else", Some("UCother"))],
            ..Default::default()
        };
        let other_song = Track {
            id: "no".into(),
            title: "Karma Police".into(),
            artists: vec![by("Radiohead", Some("UCrh"))],
            ..Default::default()
        };
        let kept = filter_other_versions(
            &orig,
            [
                orig.clone(),
                acoustic.clone(),
                live_video.clone(),
                acoustic,
                cover,
                other_song,
            ],
        );
        let ids: Vec<&str> = kept.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["ac", "live"]);
    }

    #[test]
    fn results_stop_at_the_cap() {
        fn key(a: &i32) -> &i32 {
            a
        }
        let mut list = vec![0, 1];
        assert!(
            grow(&mut list, [1, 2, 2, 3].into_iter(), 5, key),
            "added, with room left"
        );
        assert_eq!(list, [0, 1, 2, 3], "each once");
        assert!(!grow(&mut list, [0, 1].into_iter(), 5, key), "only repeats");
        assert!(!grow(&mut list, 4..14, 5, key), "full");
        assert_eq!(list, [0, 1, 2, 3, 4], "never past the cap");
        assert!(!grow(&mut list, 5..6, 5, key), "nothing added");

        // Large batches switch to HashSet deduplication with identical semantics.
        let mut big: Vec<i32> = (0..12).collect();
        assert!(grow(
            &mut big,
            [10, 11, 12, 13, 13, 14, 15, 16, 17].into_iter(),
            20,
            key
        ));
        assert_eq!(big, (0..18).collect::<Vec<_>>());
        assert!(!grow(&mut big, 15..30, 20, key));
        assert_eq!(big, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn as_search_chip_strips_title_sets_grid_and_keeps_continuation() {
        let cards = Section::Cards {
            title: "Albums".into(),
            cards: vec![Card::bare(CardKind::Album, "MPREb_1", "Album")],
            layout: CardLayout::Carousel,
        };
        let page = as_search_chip(cards, Some("TOK".into()));
        assert!(matches!(
            page.sections.as_slice(),
            [Section::Cards {
                title,
                layout: CardLayout::Grid,
                ..
            }] if title.is_empty()
        ));
        assert!(matches!(page.more, Some(More::Search(ref tok)) if tok == "TOK"));

        let tracks = Section::Tracks {
            title: "Songs".into(),
            tracks: vec![Track {
                id: "s1".into(),
                ..Track::default()
            }],
            mode: QueueMode::Radio,
            numbered: false,
        };
        let page = as_search_chip(tracks, None);
        assert!(matches!(
            page.sections.as_slice(),
            [Section::Tracks {
                title,
                mode: QueueMode::Radio,
                ..
            }] if title.is_empty()
        ));
        assert!(page.more.is_none());
    }

    #[test]
    fn search_kind_hits_cache_within_ttl() {
        let cache = ApiCache::new();
        let g = cache.generation();
        let shelf_json = search(&[shelf_of(
            &[row("song1", &format!("[{ARTIST}]"), SONG, "")],
            r#"[{"nextContinuationData":{"continuation":"NEXT"}}]"#,
        )]);
        let parsed = shelf(&shelf_json).unwrap();
        let page = kind_page(&parsed, "aespa", SearchKind::Songs, "en").unwrap();
        cache.store_search_shelf("aespa", SearchKind::Songs, "en", "", page, g);
        let hit = cache
            .search_shelf("  AESPA ", SearchKind::Songs, "en", "")
            .unwrap();
        assert!(matches!(
            hit.sections.as_slice(),
            [Section::Tracks { tracks, .. }] if tracks.len() == 1 && tracks[0].id == "song1"
        ));
        assert!(matches!(hit.more, Some(More::Search(ref tok)) if tok == "NEXT"));
    }

    #[test]
    fn reads_the_selected_scope_shelf_by_shelf() {
        let titled = |title: &str, rows: &[String]| {
            shelf_of(rows, "[]").replacen(
                r#"{"musicShelfRenderer":{"#,
                &format!(r#"{{"musicShelfRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"#),
                1,
            )
        };
        let songs = titled("Songs", &[row("song1", &format!("[{ARTIST}]"), SONG, "")]);
        let year = format!(r#"[{{"text":"Album"}},{DOT_RUN},{{"text":"1998"}}]"#);
        // As YouTube gives them: an album's row has a play button, an artist is the library's.
        let play = r#""overlay":{"musicItemThumbnailOverlayRenderer":{"content":{"musicPlayButtonRenderer":
            {"playNavigationEndpoint":{"watchEndpoint":{"videoId":"first"}}}}}},"navigationEndpoint""#;
        let album =
            card_row("MPREb_a", "ALBUM", &year).replacen(r#""navigationEndpoint""#, play, 1);
        let albums = titled("Albums", &[album]);
        let artists = titled("Artists", &[card_row("MPLAUCa", "LIBRARY_ARTIST", "[]")]);
        let tab = |selected: bool, sections: &[String]| {
            format!(
                r#"{{"tabRenderer":{{"selected":{selected},"content":{{"sectionListRenderer":{{"contents":[{}]}}}}}}}}"#,
                sections.join(",")
            )
        };
        let other = titled("Elsewhere", &[row("other", "[]", SONG, "")]);
        let json = format!(
            r#"{{"contents":{{"tabbedSearchResultsRenderer":{{"tabs":[{},{}]}}}}}}"#,
            tab(false, &[other]),
            tab(true, &[songs, albums, artists]),
        );
        let page = scoped_page(&json, "q", "en").unwrap();
        let [
            Section::Tracks { title, tracks, .. },
            Section::Cards {
                title: albums_title,
                cards: albums,
                ..
            },
            Section::Cards {
                title: artists_title,
                cards: artists,
                ..
            },
        ] = page.sections.as_slice()
        else {
            panic!("a song shelf then two card shelves");
        };
        assert_eq!((title.as_str(), tracks[0].id.as_str()), ("Songs", "song1"));
        assert_eq!(
            (albums_title.as_str(), albums[0].kind, albums[0].id.as_str()),
            ("Albums", CardKind::Album, "MPREb_a")
        );
        assert_eq!(
            (
                artists_title.as_str(),
                artists[0].kind,
                artists[0].id.as_str()
            ),
            ("Artists", CardKind::Artist, "UCa")
        );
        assert!(page.more.is_none());
        let empty = format!(
            r#"{{"contents":{{"tabbedSearchResultsRenderer":{{"tabs":[{}]}}}}}}"#,
            tab(true, &[])
        );
        assert!(scoped_page(&empty, "q", "en").is_err());
    }
}
