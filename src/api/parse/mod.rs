//! YouTube Music's renderers, naming only the fields used. Every struct
//! defaults, as YouTube leaves out what a renderer lacks.

pub mod locale;
pub mod proto;

use serde::Deserialize;
use serde_json::value::RawValue;
use time::OffsetDateTime;

use super::{
    ArtistRef, Card, CardKind, Episode, Rating, Track, UPLOADED_ALBUM, UPLOADED_ARTIST,
    convert::{CARD_THUMB, ROW_THUMB, fit_thumb},
    format::{self, songs},
};
use crate::i18n::{self, tr, tr_noop};

/// In English, as errors are; a page shows it through `i18n::text`.
pub const UNEXPECTED: &str = tr_noop!("YouTube answered in an unexpected shape");

pub const DOT: &str = " \u{2022} ";

/// Parses each item, skipping any in an odd shape rather than failing the page.
pub fn each<'a, T: Deserialize<'a>>(
    raw: impl IntoIterator<Item = &'a Box<RawValue>>,
) -> impl Iterator<Item = T> {
    raw.into_iter().filter_map(|item| {
        serde_json::from_str(item.get())
            .map_err(|e| log::debug!("skipped an item: {e}"))
            .ok()
    })
}

/// A subtitle's parts between dots.
pub fn parts(runs: &[Run]) -> impl DoubleEndedIterator<Item = &[Run]> {
    runs.split(|r| r.text == DOT).filter(|p| !p.is_empty())
}

pub fn text(runs: &[Run]) -> String {
    match runs {
        [] => String::new(),
        [only] => only.text.clone(),
        runs => {
            let cap = runs.iter().map(|r| r.text.len()).sum();
            let mut out = String::with_capacity(cap);
            for run in runs {
                out.push_str(&run.text);
            }
            out
        }
    }
}

fn lone(part: &[Run]) -> Option<&str> {
    match part {
        [run] => Some(&run.text),
        _ => None,
    }
}

pub fn is_year(text: &str) -> bool {
    format::year(text).is_some()
}

/// A count as YouTube words it: "1,234 songs", "59.3M subscribers", "750万".
#[cfg(test)]
pub fn count(text: &str) -> Option<u64> {
    count_in(text, "en")
}

pub fn count_in(text: &str, language: &str) -> Option<u64> {
    format::count(text, language)
}

/// A list's length, "12 songs", "492 tracks", "12곡"; none for views.
pub fn song_count(part: &str) -> Option<u64> {
    locale::is_song_count(part).then(|| format::number(part))?
}

/// The release kind a label or shelf title names, as an English catalogue key.
#[cfg(test)]
pub fn release_type(label: &str) -> Option<&'static str> {
    release_type_in(label, "en")
}

pub fn release_type_in(label: &str, language: &str) -> Option<&'static str> {
    if let Some(kind) = locale::album_type(label, language) {
        return Some(kind.key());
    }
    locale::is_singles_shelf(label).then(|| locale::AlbumType::Single.key())
}

/// The runs naming artists, linked or not (collaborators can go unlinked),
/// past the joiners and localised "Various Artists".
fn named_runs(part: &[Run]) -> impl Iterator<Item = &Run> {
    (part.iter().enumerate())
        .filter(|(i, r)| r.is_artist() || (i % 2 == 0 && !locale::is_various_artists(&r.text)))
        .map(|(_, r)| r)
}

pub fn named(part: &[Run]) -> Vec<ArtistRef> {
    named_runs(part)
        .map(|r| ArtistRef {
            id: r
                .browse_id()
                .filter(|id| id.starts_with("UC"))
                .map(str::to_owned),
            name: r.text.clone(),
        })
        .collect()
}

/// An episode's show (else linked author, else trailing name) and date from its
/// detail columns, skipping type labels, durations and view counts.
pub fn episode_in<'a>(
    columns: impl IntoIterator<Item = &'a Runs>,
    language: &str,
) -> (Vec<ArtistRef>, Box<Episode>) {
    let told = |p: &&[Run]| {
        let t = text(p);
        !locale::is_type_label(&t, language) && seconds(&t).is_none() && !locale::is_view_count(&t)
    };
    let columns = columns.into_iter().flat_map(|c| parts(&c.runs));
    let parts: Vec<&[Run]> = columns.filter(told).collect();
    let linked_show = parts
        .iter()
        .copied()
        .flatten()
        .find_map(|r| Some((r, r.show()?)));
    let (artists, show, rest) = if let Some((run, id)) = linked_show {
        let show = ArtistRef {
            id: None,
            name: run.text.clone(),
        };
        (vec![show], Some(id.to_owned()), &parts[..])
    } else {
        let linked_artists: Vec<ArtistRef> = parts
            .iter()
            .copied()
            .flatten()
            .filter(|r| r.is_artist())
            .map(|r| ArtistRef {
                id: r
                    .browse_id()
                    .filter(|id| id.starts_with("UC"))
                    .map(str::to_owned),
                name: r.text.clone(),
            })
            .collect();
        if !linked_artists.is_empty() {
            (linked_artists, None, &parts[..])
        } else if let Some((last, rest)) = parts.split_last() {
            (named(last), None, rest)
        } else {
            (Vec::new(), None, &parts[..])
        }
    };
    let linked = |r: &Run| {
        r.navigation_endpoint
            .as_deref()
            .is_some_and(|n| n.browse_endpoint.is_some())
    };
    let dated = |p: &&&[Run]| !p.iter().any(linked);
    let raw_dates: Vec<String> = rest.iter().filter(dated).map(|p| text(p)).collect();
    let now = OffsetDateTime::now_utc();
    let published = raw_dates
        .iter()
        .find_map(|d| format::episode_day(d, language, now));
    let date: Vec<String> = raw_dates
        .iter()
        .map(|d| format::episode_text(d, language))
        .collect();
    let date = date.join(DOT);
    (
        artists,
        Box::new(Episode {
            date,
            show,
            published,
        }),
    )
}

/// The artists leading a song's subtitle, past any type label; none for a
/// video's lone views.
pub fn artists_in(runs: &[Run], language: &str) -> Vec<ArtistRef> {
    let label = |p: &&[Run]| lone(p).is_some_and(|t| locale::is_type_label(t, language));
    let views =
        |p: &[Run]| lone(p).is_some_and(|t| locale::is_view_count(t) || seconds(t).is_some());
    let part = parts(runs).find(|p| !label(p));
    part.filter(|p| !views(p)).map(named).unwrap_or_default()
}

/// A card's subtitle as the app words it: "Album • Artist • 2024", an
/// artist's audience, "Playlist • Channel • 12 songs".
#[cfg(test)]
pub fn describe(kind: CardKind, runs: &[Run]) -> String {
    describe_in(kind, runs, "en")
}

pub fn describe_in(kind: CardKind, runs: &[Run], language: &str) -> String {
    let add = |words: &mut String, word: &str| {
        words.push_str(DOT);
        words.push_str(word);
    };
    match kind {
        CardKind::Album => {
            let mut parts = parts(runs);
            let first = parts.next();
            let label = first
                .and_then(lone)
                .and_then(|t| release_type_in(t, language));
            let mut words = i18n::text(label.unwrap_or("Album")).to_owned();
            // A year comes last; failing one, the artists may.
            let last = parts.next_back();
            let year = last
                .and_then(lone)
                .and_then(|t| format::year(t).map(|y| y.to_string()));
            let unlabelled_first =
                first.filter(|p| label.is_none() && lone(p).and_then(format::year).is_none());
            let by = unlabelled_first
                .or_else(|| parts.next())
                .or_else(|| last.filter(|_| year.is_none()));
            let names: Vec<&str> = (by.into_iter().flat_map(named_runs))
                .map(|r| r.text.as_str())
                .collect();
            let names = names.join(", ");
            if !names.is_empty() {
                add(&mut words, &names);
            }
            if let Some(year) = year {
                add(&mut words, &year);
            }
            words
        }
        // Subscribers, a monthly audience, or an uploaded artist's song count.
        CardKind::Artist => {
            let counted =
                parts(runs).find(|p| p.iter().any(|r| r.text.bytes().any(|b| b.is_ascii_digit())));
            counted.map(text).map_or_else(
                || tr!("Artist").to_owned(),
                |words| {
                    if let Some(n) = song_count(&words) {
                        songs(n)
                    } else if let Some(n) = words.strip_suffix(" monthly audience") {
                        tr!("{} monthly audience", i18n::decimal(n.to_owned()))
                    } else if let Some(n) = words.strip_suffix(" subscribers") {
                        tr!("{} subscribers", i18n::decimal(n.to_owned()))
                    } else {
                        words
                    }
                },
            )
        }
        CardKind::Playlist => {
            let mut words = tr!("Playlist").to_owned();
            if let Some(owner) = runs.iter().find(|r| r.is_artist()) {
                add(&mut words, &owner.text);
            }
            // Others' playlists count views instead, which aren't songs.
            if let Some(n) = parts(runs).filter_map(lone).find_map(song_count) {
                add(&mut words, &songs(n));
            }
            words
        }
        // The type first, whatever order YouTube gives, then who makes it.
        CardKind::Podcast => {
            let mut words = tr!("Podcast").to_owned();
            let author = parts(runs)
                .map(text)
                .find(|t| !locale::is_type_label(t, language));
            if let Some(author) = author {
                add(&mut words, &author);
            }
            words
        }
        CardKind::Genre | CardKind::Song => text(runs),
    }
}

/// Seconds from a length such as "3:21" or "1:02:03".
pub fn seconds(text: &str) -> Option<u32> {
    let mut total: u32 = 0;
    let mut parts = 0;
    for part in text.trim().split(':') {
        let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        if !digits || (parts > 0 && part.len() != 2) {
            return None;
        }
        total = total.checked_mul(60)?.checked_add(part.parse().ok()?)?;
        parts += 1;
    }
    (2..=3).contains(&parts).then_some(total)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Runs {
    pub runs: Vec<Run>,
}

impl Runs {
    pub fn text(&self) -> String {
        text(&self.runs)
    }

    /// The album a run links to, as (ID, name).
    pub fn album(&self) -> Option<(String, String)> {
        self.runs.iter().find_map(|run| {
            let album = |id: &&str| id.starts_with("MPRE") || id.starts_with(UPLOADED_ALBUM);
            let id = run.browse_id().filter(album)?;
            Some((id.to_owned(), run.text.clone()))
        })
    }

    /// A length among the runs, as search subtitles carry.
    pub fn duration(&self) -> Option<u32> {
        self.runs.iter().rev().find_map(|r| seconds(&r.text))
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Run {
    pub text: String,
    pub navigation_endpoint: Option<Box<Navigation>>,
}

impl Run {
    pub fn browse_id(&self) -> Option<&str> {
        self.navigation_endpoint
            .as_deref()?
            .browse_endpoint
            .as_deref()
            .map(|b| b.browse_id.as_str())
    }

    /// The show it links, by its playlist ID.
    pub fn show(&self) -> Option<&str> {
        self.navigation_endpoint
            .as_deref()?
            .browse_endpoint
            .as_deref()?
            .show()
    }

    /// Links an artist's or channel's page, as "YouTube Charts" links `FEmusic_charts`.
    pub fn is_artist(&self) -> bool {
        self.navigation_endpoint
            .as_deref()
            .and_then(|n| n.browse_endpoint.as_deref())
            .is_some_and(|b| {
                matches!(b.page_type(), "MUSIC_PAGE_TYPE_ARTIST" | CHANNEL)
                    || b.browse_id.starts_with("UC")
            })
    }
}

/// A user's or channel's page, which the app has none of.
const CHANNEL: &str = "MUSIC_PAGE_TYPE_USER_CHANNEL";

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Navigation {
    pub watch_endpoint: Option<Box<Watch>>,
    pub watch_playlist_endpoint: Option<Box<Watch>>,
    pub browse_endpoint: Option<Box<Browse>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Watch {
    pub video_id: String,
    pub playlist_id: String,
    pub watch_endpoint_music_supported_configs: WatchConfigs,
}

impl Watch {
    pub fn video_type(&self) -> &str {
        let config = &self.watch_endpoint_music_supported_configs;
        &config.watch_endpoint_music_config.music_video_type
    }

    /// A video, which may have a song version; not a song, episode or own upload.
    pub fn is_video(&self) -> bool {
        !matches!(
            self.video_type(),
            "" | "MUSIC_VIDEO_TYPE_ATV" | "MUSIC_VIDEO_TYPE_PODCAST_EPISODE" | UPLOAD
        )
    }

    pub fn is_upload(&self) -> bool {
        self.video_type() == UPLOAD
    }

    pub fn is_episode(&self) -> bool {
        self.video_type() == "MUSIC_VIDEO_TYPE_PODCAST_EPISODE"
    }
}

/// A file the account uploaded.
const UPLOAD: &str = "MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK";

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct WatchConfigs {
    pub watch_endpoint_music_config: WatchConfig,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct WatchConfig {
    pub music_video_type: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Browse {
    pub browse_id: String,
    pub params: String,
    pub browse_endpoint_context_supported_configs: BrowseConfigs,
}

impl Browse {
    /// What the page is, as `MUSIC_PAGE_TYPE_ALBUM`.
    pub fn page_type(&self) -> &str {
        &self
            .browse_endpoint_context_supported_configs
            .browse_endpoint_context_music_config
            .page_type
    }

    /// A show's playlist ID, which its browse ID holds after `MPSP`.
    pub fn show(&self) -> Option<&str> {
        (self.browse_id.strip_prefix("MPSP")).filter(|id| !id.is_empty())
    }

    /// The kind and ID of a card opening this page, if one can.
    pub fn card(&self) -> Option<(CardKind, String)> {
        let id = &self.browse_id;
        // Whatever its page type, which YouTube leaves unknown at times.
        if id.starts_with(UPLOADED_ARTIST) {
            return Some((CardKind::Artist, id.clone()));
        }
        if let Some(show) = self.show() {
            return Some((CardKind::Podcast, show.to_owned()));
        }
        if let Some(artist) = id.strip_prefix("MPLA").filter(|s| !s.is_empty()) {
            return Some((CardKind::Artist, artist.to_owned()));
        }
        Some(match self.page_type() {
            "MUSIC_PAGE_TYPE_ALBUM" => (CardKind::Album, id.clone()),
            "MUSIC_PAGE_TYPE_ARTIST" => (CardKind::Artist, id.clone()),
            // The library's view of an artist, opened here as their own page.
            "MUSIC_PAGE_TYPE_LIBRARY_ARTIST" => (
                CardKind::Artist,
                id.strip_prefix("MPLA").unwrap_or(id).to_owned(),
            ),
            "MUSIC_PAGE_TYPE_PLAYLIST" => (
                CardKind::Playlist,
                id.strip_prefix("VL").unwrap_or(id).to_owned(),
            ),
            _ => return None,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowseConfigs {
    pub browse_endpoint_context_music_config: BrowseConfig,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowseConfig {
    pub page_type: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ThumbnailRenderer {
    pub music_thumbnail_renderer: Thumbnail,
}

impl ThumbnailRenderer {
    pub fn pick(&self, edge: u32) -> Option<String> {
        self.music_thumbnail_renderer.thumbnail.pick(edge)
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Thumbnail {
    pub thumbnail: Thumbnails,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Thumbnails {
    pub thumbnails: Vec<Thumb>,
}

impl Thumbnails {
    pub fn pick(&self, edge: u32) -> Option<String> {
        fit_thumb(
            self.thumbnails.iter().map(|t| (t.width, t.url.as_str())),
            edge,
        )
    }

    /// The largest, unresized, for banners that keep their aspect.
    pub fn largest(&self) -> Option<String> {
        self.thumbnails
            .iter()
            .max_by_key(|t| t.width)
            .map(|t| t.url.clone())
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Thumb {
    pub url: String,
    pub width: u32,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Badge {
    pub music_inline_badge_renderer: InlineBadge,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InlineBadge {
    pub icon: BadgeIcon,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BadgeIcon {
    pub icon_type: String,
}

/// Rows and queue items carry it in `badges`, song tiles in `subtitleBadges`.
pub fn is_explicit(badges: &[Badge]) -> bool {
    badges
        .iter()
        .any(|b| b.music_inline_badge_renderer.icon.icon_type == "MUSIC_EXPLICIT_BADGE")
}

/// A card in a carousel or grid.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct TwoRow {
    pub title: Runs,
    pub subtitle: Runs,
    pub subtitle_badges: Vec<Badge>,
    pub thumbnail_renderer: ThumbnailRenderer,
    pub navigation_endpoint: Navigation,
}

impl TwoRow {
    /// The song the tile plays, if any.
    #[cfg(test)]
    pub fn track(&self) -> Option<Track> {
        self.track_in("en")
    }

    pub fn track_in(&self, language: &str) -> Option<Track> {
        let watch = (self.navigation_endpoint.watch_endpoint.as_deref())
            .filter(|w| !w.video_id.is_empty())?;
        let mut track = Track {
            id: watch.video_id.clone(),
            title: self.title.text(),
            artists: artists_in(&self.subtitle.runs, language),
            thumb: self.thumbnail_renderer.pick(ROW_THUMB),
            video: watch.is_video(),
            upload: watch.is_upload(),
            explicit: is_explicit(&self.subtitle_badges),
            ..Default::default()
        };
        if watch.is_episode() {
            let (shows, episode) = episode_in([&self.subtitle], language);
            (track.artists, track.episode) = (shows, Some(episode));
        }
        Some(track)
    }

    pub fn card_in(self, language: &str) -> Option<Card> {
        let subtitle = self.subtitle.text();
        let thumb = self.thumbnail_renderer.pick(CARD_THUMB);
        if let Some(track) = self.track_in(language) {
            return Some(Card {
                kind: CardKind::Song,
                id: track.id.clone(),
                title: track.title.clone(),
                subtitle,
                thumb,
                track: Some(Box::new(track)),
            });
        }
        let (kind, id) = self.navigation_endpoint.browse_endpoint?.card()?;
        Some(Card {
            kind,
            id,
            title: self.title.text(),
            subtitle,
            thumb,
            track: None,
        })
    }
}

/// A list row: a song, or in search and the library, an artist, album or playlist.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ListItem {
    pub playlist_item_data: PlaylistItemData,
    pub overlay: Overlay,
    pub badges: Vec<Badge>,
    pub flex_columns: Vec<FlexColumn>,
    pub fixed_columns: Vec<FixedColumn>,
    pub thumbnail: ThumbnailRenderer,
    pub index: Runs,
    pub navigation_endpoint: Navigation,
    pub menu: LikeMenu,
}

/// A song's menu, read for its like button and history removal action.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct LikeMenu {
    menu_renderer: LikeMenuRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LikeMenuRenderer {
    top_level_buttons: Vec<LikeButton>,
    items: Vec<MenuAction>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LikeButton {
    like_button_renderer: Option<LikeStatus>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LikeStatus {
    like_status: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MenuAction {
    menu_service_item_renderer: Option<Box<ServiceMenuItem>>,
    menu_navigation_item_renderer: Option<Box<NavMenuItem>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct NavMenuItem {
    navigation_endpoint: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ServiceMenuItem {
    icon: BadgeIcon,
    service_endpoint: FeedbackServiceEndpoint,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct FeedbackServiceEndpoint {
    feedback_endpoint: FeedbackEndpoint,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct FeedbackEndpoint {
    feedback_token: String,
}

impl LikeMenu {
    pub fn rating(&self) -> Rating {
        let buttons = &self.menu_renderer.top_level_buttons;
        (buttons.iter().find_map(|b| b.like_button_renderer.as_ref()))
            .map_or(Rating::None, |b| Rating::from_status(&b.like_status))
    }

    /// The row's Remove from history feedback token, if present.
    pub fn history_removal_token(&self) -> Option<&str> {
        let token = self
            .menu_renderer
            .items
            .iter()
            .filter_map(|item| item.menu_service_item_renderer.as_deref())
            .find(|item| item.icon.icon_type == "REMOVE_FROM_HISTORY")?
            .service_endpoint
            .feedback_endpoint
            .feedback_token
            .as_str();
        (!token.is_empty()).then_some(token)
    }

    /// Unique credited song ID from `MPTC<videoId>` menu links; `None` if absent or conflicting.
    pub fn credited_song(&self) -> Option<&str> {
        let mut song: Option<&str> = None;
        for item in &self.menu_renderer.items {
            let Some(nav) = item.menu_navigation_item_renderer.as_deref() else {
                continue;
            };
            let Some(id) = nav
                .navigation_endpoint
                .browse_endpoint
                .as_deref()
                .map(|b| b.browse_id.as_str())
                .and_then(|id| id.strip_prefix("MPTC"))
            else {
                continue;
            };
            if !crate::api::is_video_id(id) || song.is_some_and(|prev| prev != id) {
                return None;
            }
            song = Some(id);
        }
        song
    }
}

impl ListItem {
    pub fn column(&self, i: usize) -> Option<&Runs> {
        self.flex_columns
            .get(i)
            .map(|c| &c.music_responsive_list_item_flex_column_renderer.text)
    }

    pub fn watch(&self) -> Option<&Watch> {
        let play = &self.overlay.music_item_thumbnail_overlay_renderer.content;
        play.music_play_button_renderer
            .play_navigation_endpoint
            .watch_endpoint
            .as_deref()
            .or_else(|| {
                let title = self.column(0)?.runs.first()?;
                title
                    .navigation_endpoint
                    .as_deref()?
                    .watch_endpoint
                    .as_deref()
            })
    }

    /// The song, if the row is one; a greyed-out unplayable row has no ID, so none.
    #[cfg(test)]
    pub fn track(&self) -> Option<Track> {
        self.track_in("en")
    }

    pub fn track_in(&self, language: &str) -> Option<Track> {
        let watch = self.watch();
        let id = match &self.playlist_item_data.video_id {
            id if id.is_empty() => &watch?.video_id,
            id => id,
        };
        if id.is_empty() {
            return None;
        }
        let subtitle = self.column(1);
        let fixed = self
            .fixed_columns
            .first()
            .map(|c| &c.music_responsive_list_item_fixed_column_renderer.text);
        let (artists, episode) = if watch.is_some_and(Watch::is_episode) {
            let columns = self.flex_columns.iter().skip(1);
            let (shows, episode) = episode_in(
                columns.map(|c| &c.music_responsive_list_item_flex_column_renderer.text),
                language,
            );
            (shows, Some(episode))
        } else {
            (
                subtitle
                    .map(|s| artists_in(&s.runs, language))
                    .unwrap_or_default(),
                None,
            )
        };
        Some(Track {
            id: id.clone(),
            title: self.column(0).map(Runs::text).unwrap_or_default(),
            artists,
            episode,
            album: self.flex_columns.iter().find_map(|c| {
                c.music_responsive_list_item_flex_column_renderer
                    .text
                    .album()
            }),
            duration: fixed
                .and_then(Runs::duration)
                .or_else(|| subtitle?.duration()),
            thumb: self.thumbnail.pick(ROW_THUMB),
            track_nr: self
                .index
                .runs
                .first()
                .and_then(|r| r.text.trim().parse().ok()),
            video: watch.is_some_and(Watch::is_video),
            upload: watch.is_some_and(Watch::is_upload),
            explicit: is_explicit(&self.badges),
            set_video_id: Some(self.playlist_item_data.playlist_set_video_id.clone())
                .filter(|id| !id.is_empty()),
            rating: self.menu.rating(),
        })
    }

    /// An artist, album or playlist the row opens.
    #[cfg(test)]
    pub fn card(&self) -> Option<Card> {
        self.card_in("en")
    }

    pub fn card_in(&self, language: &str) -> Option<Card> {
        let open = &self.navigation_endpoint;
        browse_card_in(
            open,
            self.column(0),
            self.column(1),
            &self.thumbnail,
            language,
        )
    }
}

/// The artist, album or playlist `open` leads to, if it leads to one.
pub fn browse_card_in(
    open: &Navigation,
    title: Option<&Runs>,
    subtitle: Option<&Runs>,
    thumb: &ThumbnailRenderer,
    language: &str,
) -> Option<Card> {
    let (kind, id) = open.browse_endpoint.as_deref()?.card()?;
    Some(Card {
        kind,
        id,
        title: title.map(Runs::text).unwrap_or_default(),
        subtitle: describe_in(kind, subtitle.map_or(&[], |s| &s.runs), language),
        thumb: thumb.pick(CARD_THUMB),
        track: None,
    })
}

/// A multi-row podcast episode card used on Explore and show shelves.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct MultiRow {
    pub title: Runs,
    pub subtitle: Runs,
    pub second_title: Runs,
    pub thumbnail: ThumbnailRenderer,
    pub on_tap: Navigation,
    pub playback_progress: PlaybackProgress,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct PlaybackProgress {
    pub music_playback_progress_renderer: ProgressRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ProgressRenderer {
    pub duration_text: Runs,
}

impl MultiRow {
    pub fn track_in(&self, language: &str) -> Option<Track> {
        let watch = self.on_tap.watch_endpoint.as_deref()?;
        if watch.video_id.is_empty() {
            return None;
        }
        let title = self.title.text();
        if title.is_empty() {
            return None;
        }
        let raw_date = parts(&self.subtitle.runs)
            .map(text)
            .find(|t| !locale::is_view_count(t));
        let length = self
            .playback_progress
            .music_playback_progress_renderer
            .duration_text
            .runs
            .last()
            .map(|r| r.text.as_str())
            .filter(|t| !t.is_empty());
        let now = OffsetDateTime::now_utc();
        let published = raw_date
            .as_deref()
            .and_then(|d| format::episode_day(d, language, now));
        let date = [raw_date.as_deref(), length]
            .into_iter()
            .flatten()
            .map(|s| format::episode_text(s, language))
            .collect::<Vec<_>>()
            .join(DOT);
        let linked_show = self
            .second_title
            .runs
            .iter()
            .find_map(|r| Some((r, r.show()?)));
        let (artists, show) = match linked_show {
            Some((r, id)) => (
                vec![ArtistRef {
                    id: None,
                    name: r.text.clone(),
                }],
                Some(id.to_owned()),
            ),
            None => (Vec::new(), None),
        };
        Some(Track {
            id: watch.video_id.clone(),
            title,
            artists,
            duration: length.and_then(seconds),
            thumb: self.thumbnail.pick(ROW_THUMB),
            episode: Some(Box::new(Episode {
                date,
                show,
                published,
            })),
            ..Default::default()
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct PlaylistItemData {
    pub video_id: String,
    /// The entry's own ID in a playlist, which edits take.
    pub playlist_set_video_id: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Overlay {
    pub music_item_thumbnail_overlay_renderer: OverlayRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct OverlayRenderer {
    pub content: OverlayContent,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct OverlayContent {
    pub music_play_button_renderer: PlayButton,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct PlayButton {
    pub play_navigation_endpoint: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct FlexColumn {
    pub music_responsive_list_item_flex_column_renderer: ColumnText,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct FixedColumn {
    pub music_responsive_list_item_fixed_column_renderer: ColumnText,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ColumnText {
    pub text: Runs,
}

/// A row or card, as lists and carousels hold them.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Item {
    pub music_two_row_item_renderer: Option<Box<TwoRow>>,
    pub music_responsive_list_item_renderer: Option<Box<ListItem>>,
    pub music_multi_row_list_item_renderer: Option<Box<MultiRow>>,
}

impl Item {
    /// An album, artist or playlist.
    #[cfg(test)]
    pub fn card(self) -> Option<Card> {
        self.card_in("en")
    }

    pub fn card_in(self, language: &str) -> Option<Card> {
        if let Some(tile) = self.music_two_row_item_renderer {
            let (title, subtitle) = (Some(&tile.title), Some(&tile.subtitle));
            let open = &tile.navigation_endpoint;
            return browse_card_in(open, title, subtitle, &tile.thumbnail_renderer, language);
        }
        self.music_responsive_list_item_renderer?.card_in(language)
    }

    #[cfg(test)]
    pub fn track(self) -> Option<Track> {
        self.track_in("en")
    }

    pub fn track_in(self, language: &str) -> Option<Track> {
        if let Some(row) = self.music_responsive_list_item_renderer {
            row.track_in(language)
        } else if let Some(tile) = self.music_two_row_item_renderer {
            tile.track_in(language)
        } else {
            self.music_multi_row_list_item_renderer?.track_in(language)
        }
    }
}

/// A browse answer: its sections and the page's title.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Browsed {
    pub contents: Columns,
    pub header: BrowsedHeader,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Columns {
    pub single_column_browse_results_renderer: Tabs,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowsedHeader {
    pub music_header_renderer: Option<Titled>,
}

impl Browsed {
    pub fn read(json: &str) -> super::Result<Self> {
        serde_json::from_str(json).map_err(super::err)
    }

    pub fn sections(&self) -> super::Result<&Sections> {
        (self.contents.single_column_browse_results_renderer)
            .sections()
            .ok_or_else(|| UNEXPECTED.to_owned())
    }

    pub fn title(&self) -> Option<String> {
        Some(self.header.music_header_renderer.as_ref()?.title.text())
    }
}

/// A page's tabs; the selected one holds it, else the first.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Tabs {
    pub tabs: Vec<Tab>,
}

impl Tabs {
    pub fn sections(&self) -> Option<&Sections> {
        let selected = self.tabs.iter().find(|t| t.tab_renderer.selected);
        let content = &selected.or(self.tabs.first())?.tab_renderer.content;
        content.section_list_renderer.as_ref()
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Tab {
    pub tab_renderer: TabRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TabRenderer {
    pub content: TabContent,
    /// The tab the page opens on, where it has several.
    pub selected: bool,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct TabContent {
    pub section_list_renderer: Option<Sections>,
}

/// Raw items: a page's sections, or a panel's rows.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Sections {
    pub contents: Vec<Box<RawValue>>,
    pub continuations: Vec<Continuation>,
    /// Home's mood chips.
    pub header: SectionsHeader,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct SectionsHeader {
    pub chip_cloud_renderer: ChipCloud,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ChipCloud {
    pub chips: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Chip {
    pub chip_cloud_chip_renderer: Option<ChipRenderer>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ChipRenderer {
    pub text: Runs,
    pub navigation_endpoint: Navigation,
}

impl Sections {
    /// Each shelf, grid or list, skipping other sections.
    pub fn lists(&self) -> impl Iterator<Item = List> + '_ {
        each::<Shelf>(&self.contents).filter_map(Shelf::list)
    }
}

/// A section, in whichever renderer holds its items, at times inside an
/// item section.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Shelf {
    pub music_playlist_shelf_renderer: Option<Box<List>>,
    pub music_shelf_renderer: Option<Box<List>>,
    pub music_carousel_shelf_renderer: Option<Box<List>>,
    pub music_immersive_carousel_shelf_renderer: Option<Box<List>>,
    pub grid_renderer: Option<Box<List>>,
    pub item_section_renderer: Option<Box<Sections>>,
}

impl Shelf {
    pub fn list(self) -> Option<List> {
        (self.music_playlist_shelf_renderer)
            .or(self.music_shelf_renderer)
            .or(self.music_carousel_shelf_renderer)
            .or(self.music_immersive_carousel_shelf_renderer)
            .or(self.grid_renderer)
            .map(|list| *list)
            .or_else(|| self.item_section_renderer?.lists().next())
    }
}

/// A shelf's, grid's or continuation's items, title and next part.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct List {
    #[serde(alias = "items", alias = "continuationItems")]
    pub contents: Vec<Box<RawValue>>,
    pub header: ListHeader,
    pub title: Runs,
    pub continuations: Vec<Continuation>,
    /// A shelf's "Show all".
    pub bottom_endpoint: Navigation,
    /// The playlist a playlist's shelf lists.
    pub playlist_id: String,
}

impl List {
    pub fn items(&self) -> impl Iterator<Item = Item> + '_ {
        each(&self.contents)
    }

    pub fn title(&self) -> String {
        let shelf = &self.header.music_carousel_shelf_basic_header_renderer.title;
        let grid = &self.header.grid_header_renderer.title;
        [shelf, grid, &self.title]
            .into_iter()
            .find(|t| !t.runs.is_empty())
            .map(Runs::text)
            .unwrap_or_default()
    }

    /// The next part's token, given after the list or as its last item.
    pub fn next(&self) -> Option<String> {
        next_token(&self.continuations).or_else(|| {
            let last: Continuation = serde_json::from_str(self.contents.last()?.get()).ok()?;
            last.token().map(str::to_owned)
        })
    }

    /// The page its header's "More" opens, else its linked title or "Show all".
    pub fn more(&self) -> Option<&Browse> {
        let header = &self.header.music_carousel_shelf_basic_header_renderer;
        let button = &header.more_content_button.button_renderer;
        let title = header
            .title
            .runs
            .first()
            .and_then(|r| r.navigation_endpoint.as_deref());
        [
            Some(&button.navigation_endpoint),
            title,
            Some(&self.bottom_endpoint),
        ]
        .into_iter()
        .flatten()
        .find_map(|open| open.browse_endpoint.as_deref())
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ListHeader {
    // An immersive carousel's header has the same shape, and a list has only one.
    #[serde(alias = "musicImmersiveCarouselShelfBasicHeaderRenderer")]
    pub music_carousel_shelf_basic_header_renderer: ShelfHeader,
    pub grid_header_renderer: Titled,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ShelfHeader {
    pub title: Runs,
    pub more_content_button: MoreButton,
    pub thumbnail: ThumbnailRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct MoreButton {
    pub button_renderer: Button,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Button {
    pub navigation_endpoint: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Titled {
    pub title: Runs,
}

/// A continuation's answer, in whichever shape it came.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Continued {
    pub continuation_contents: ContinuationContents,
    pub on_response_received_actions: Vec<Action>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ContinuationContents {
    pub section_list_continuation: Option<Sections>,
    pub grid_continuation: Option<List>,
    pub music_shelf_continuation: Option<List>,
    pub music_playlist_shelf_continuation: Option<List>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Action {
    pub append_continuation_items_action: Option<List>,
}

impl ContinuationContents {
    /// The list continued; empty for a section list of none, as an empty library answers.
    pub fn list(self) -> Option<List> {
        (self.grid_continuation)
            .or(self.music_shelf_continuation)
            .or(self.music_playlist_shelf_continuation)
            .or_else(|| {
                Some(
                    self.section_list_continuation?
                        .lists()
                        .next()
                        .unwrap_or_default(),
                )
            })
    }
}

impl Continued {
    /// The list continued; none for an answer in no known shape.
    pub fn list(self) -> Option<List> {
        self.continuation_contents.list().or_else(|| {
            (self.on_response_received_actions.into_iter())
                .find_map(|a| a.append_continuation_items_action)
        })
    }
}

/// A continuation answer's list, read from `json`.
pub fn continued(json: &str) -> super::Result<Option<List>> {
    let answer: Continued = serde_json::from_str(json).map_err(super::err)?;
    Ok(answer.list())
}

/// The next part's token, in either of YouTube's shapes.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Continuation {
    pub next_continuation_data: Option<Token>,
    pub continuation_item_renderer: Option<ContinuationItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Token {
    pub continuation: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ContinuationItem {
    pub continuation_endpoint: ContinuationEndpoint,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ContinuationEndpoint {
    pub continuation_command: Command,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Command {
    pub token: String,
}

impl Continuation {
    pub fn token(&self) -> Option<&str> {
        let token = match (
            &self.next_continuation_data,
            &self.continuation_item_renderer,
        ) {
            (Some(next), _) => &next.continuation,
            (None, Some(item)) => &item.continuation_endpoint.continuation_command.token,
            (None, None) => return None,
        };
        (!token.is_empty()).then_some(token)
    }
}

pub fn next_token(continuations: &[Continuation]) -> Option<String> {
    continuations
        .iter()
        .find_map(Continuation::token)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn reads_lengths() {
        assert_eq!(seconds("3:21"), Some(201));
        assert_eq!(seconds(" 1:02:03 "), Some(3723));
        assert_eq!(seconds("0:07"), Some(7));
        for text in ["", "3", "a:bc", "1:", "3:210", "1.2M plays", "1:2:3:4"] {
            assert_eq!(seconds(text), None, "{text}");
        }
    }

    #[test]
    fn reads_an_immersive_carousels_title() {
        let shelf = r#"{"musicImmersiveCarouselShelfRenderer":{"header":{
            "musicImmersiveCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Hits"}]}}}}}"#;
        let shelf: Shelf = serde_json::from_str(shelf).unwrap();
        assert_eq!(shelf.list().unwrap().title(), "Hits");
    }

    #[test]
    fn reads_a_search_result_row() {
        let row = r#"{"playlistItemData":{"videoId":"TjsfgUkT0eg","playlistSetVideoId":"56B4"},
            "flexColumns":[
              {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Plug Walk",
                "navigationEndpoint":{"watchEndpoint":{"videoId":"TjsfgUkT0eg",
                "watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_ATV"}}}}}]}}},
              {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Song"},{"text":" • "},
                {"text":"Rich The Kid","navigationEndpoint":{"browseEndpoint":{"browseId":"UCr"}}},{"text":" • "},
                {"text":"The World Is Yours","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}},{"text":" • "},{"text":"2:55"}]}}}],
            "index":{"runs":[{"text":"4"}]}}"#;
        let track = serde_json::from_str::<ListItem>(row)
            .unwrap()
            .track()
            .unwrap();
        assert_eq!(track.id, "TjsfgUkT0eg");
        assert_eq!(track.title, "Plug Walk");
        assert_eq!(track.artist_names(), "Rich The Kid");
        assert_eq!(
            track.album,
            Some(("MPREb_1".into(), "The World Is Yours".into()))
        );
        assert_eq!(track.duration, Some(175));
        assert_eq!(track.track_nr, Some(4));
        assert!(!track.video);
        assert_eq!(track.set_video_id.as_deref(), Some("56B4"));
        assert_eq!(track.rating, Rating::None, "no like button, no rating");
    }

    #[test]
    fn reads_a_rows_like_button() {
        let row = |status: &str| {
            format!(
                r#"{{"playlistItemData":{{"videoId":"TjsfgUkT0eg"}},"menu":{{"menuRenderer":{{
                "topLevelButtons":[{{"buttonRenderer":{{}}}},
                {{"likeButtonRenderer":{{"likeStatus":"{status}"}}}}]}}}}}}"#
            )
        };
        let rating = |status| {
            let item: ListItem = serde_json::from_str(&row(status)).unwrap();
            item.track().unwrap().rating
        };
        assert_eq!(rating("LIKE"), Rating::Like);
        assert_eq!(rating("DISLIKE"), Rating::Dislike);
        assert_eq!(rating("INDIFFERENT"), Rating::None);
    }

    #[test]
    fn leaves_out_rows_without_a_song() {
        let greyed = r#"{"flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Gone"}]}}}]}"#;
        assert!(
            serde_json::from_str::<ListItem>(greyed)
                .unwrap()
                .track()
                .is_none()
        );
    }

    #[test]
    fn reads_both_continuation_shapes() {
        let old: Vec<Continuation> =
            serde_json::from_str(r#"[{"nextContinuationData":{"continuation":"A"}}]"#).unwrap();
        assert_eq!(next_token(&old).as_deref(), Some("A"));
        let new: Continuation = serde_json::from_str(
            r#"{"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"B","request":"CONTINUATION_REQUEST_TYPE_BROWSE"}}}}"#,
        )
        .unwrap();
        assert_eq!(new.token(), Some("B"));
        assert_eq!(next_token(&[]), None);
    }

    fn runs(parts: &[(&str, Option<&str>)]) -> Vec<Run> {
        let runs = parts.iter().map(|&(text, id)| match id {
            Some(id) => serde_json::json!({"text": text, "navigationEndpoint": {"browseEndpoint": {"browseId": id}}}),
            None => serde_json::json!({"text": text}),
        });
        serde_json::from_value(runs.collect()).unwrap()
    }

    #[test]
    fn reads_counts() {
        assert_eq!(count("59.3M"), Some(59_300_000));
        assert_eq!(count("3.83M monthly audience"), Some(3_830_000));
        assert_eq!(count("1,234 songs"), Some(1_234));
        assert_eq!(count("12K"), Some(12_000));
        for text in ["", "Artist", "M", "1.2.3M"] {
            assert_eq!(count(text), None, "{text}");
        }
        assert_eq!(song_count("492 tracks"), Some(492));
        assert_eq!(song_count("1 song"), Some(1));
        assert_eq!(song_count("6.2M views"), None);
    }

    #[test]
    fn words_release_types() {
        assert_eq!(release_type(" Singles & EPs "), Some("Single"));
        assert_eq!(release_type("Show"), Some("Podcast"));
        assert_eq!(release_type("Songs"), None);
    }

    #[test]
    fn keeps_unlinked_artists_but_not_the_joins() {
        let part = runs(&[
            ("Singer", Some("UCsinger")),
            (", ", None),
            ("Guest", None),
            (" & ", None),
            ("Various Artists", None),
        ]);
        let named = named(&part);
        let names: Vec<_> = named
            .iter()
            .map(|a| (a.name.as_str(), a.id.as_deref()))
            .collect();
        assert_eq!(names, [("Singer", Some("UCsinger")), ("Guest", None)]);
    }

    #[test]
    fn describes_cards() {
        let album = |parts: &[(&str, Option<&str>)]| describe(CardKind::Album, &runs(parts));
        let d = (DOT, None);
        let both = [
            ("Single", None),
            d,
            ("Dj Dark", Some("UCd")),
            (" & ", None),
            ("Alizé", None),
        ];
        assert_eq!(album(&both), "Single • Dj Dark, Alizé");
        let three = [
            ("Album", None),
            d,
            ("A", Some("UCa")),
            (", ", None),
            ("B", Some("UCb")),
            d,
            ("2019", None),
        ];
        assert_eq!(album(&three), "Album • A, B • 2019");
        let band = [("Album", None), d, ("1349", None), d, ("2019", None)];
        assert_eq!(
            album(&band),
            "Album • 1349 • 2019",
            "a band named like a year"
        );
        assert_eq!(album(&[("EP", None), d, ("Various Artists", None)]), "EP");
        assert_eq!(album(&[("Album", None), d, ("2021", None)]), "Album • 2021");
        assert_eq!(
            album(&[("Show", None), d, ("Host", None)]),
            "Podcast • Host"
        );
        assert_eq!(album(&[]), "Album");
        assert_eq!(album(&[("Single", None)]), "Single");
        assert_eq!(album(&[("2020", None)]), "Album");
        assert_eq!(album(&[("Album", None), d, ("", Some("UCx"))]), "Album");
        let a = ("A", Some("UCa"));
        let tail = |last| album(&[("Album", None), d, a, d, ("X", None), d, (last, None)]);
        assert_eq!(album(&[("Album", None), d, a, d, ("X", None)]), "Album • A");
        assert_eq!(tail("2020"), "Album • A • 2020");
        assert_eq!(tail("Y"), "Album • A");
        assert_eq!(
            describe(
                CardKind::Playlist,
                &runs(&[("Playlist", None), d, ("", Some("UCm"))])
            ),
            "Playlist • "
        );

        let playlist = [
            ("Playlist", None),
            d,
            ("Maker", Some("UCm")),
            d,
            ("1,200 songs", None),
        ];
        assert_eq!(
            describe(CardKind::Playlist, &runs(&playlist)),
            "Playlist • Maker • 1200 songs"
        );
        let views = [
            ("Playlist", None),
            d,
            ("YouTube Music", None),
            d,
            ("2M views", None),
        ];
        assert_eq!(describe(CardKind::Playlist, &runs(&views)), "Playlist");
        let audience = [("Artist", None), d, ("3.8M monthly audience", None)];
        assert_eq!(
            describe(CardKind::Artist, &runs(&audience)),
            "3.8M monthly audience"
        );
        assert_eq!(describe(CardKind::Artist, &[]), "Artist");
        let show = [("Podcast", None), d, ("Harbour Radio", Some("UCh"))];
        assert_eq!(
            describe(CardKind::Podcast, &runs(&show)),
            "Podcast • Harbour Radio"
        );
        assert_eq!(describe(CardKind::Podcast, &[]), "Podcast");
    }

    fn episode_row(columns: &[Value], fixed: Value) -> ListItem {
        let column = |runs: &Value| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        let mut flex = vec![column(&json!([{"text": "The Lighthouse Keepers"}]))];
        flex.extend(columns.iter().map(column));
        let watch = json!({"watchEndpoint": {"videoId": "ep1", "watchEndpointMusicSupportedConfigs":
            {"watchEndpointMusicConfig": {"musicVideoType": "MUSIC_VIDEO_TYPE_PODCAST_EPISODE"}}}});
        serde_json::from_value(json!({
            "playlistItemData": {"videoId": "ep1"},
            "overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {"playNavigationEndpoint": watch}}}},
            "flexColumns": flex,
            "fixedColumns": fixed,
        }))
        .unwrap()
    }

    #[test]
    fn reads_episodes_with_their_show_and_date() {
        let show = json!({"text": "Quiet Hours", "navigationEndpoint": {"browseEndpoint": {"browseId": "MPSPPLquiet",
            "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"}}}}});
        let dot = json!({"text": DOT});
        let date = |t: &Track| t.episode.as_ref().map(|e| e.date.clone());
        // As a search lists them: the date, then the show.
        let searched = [json!([{"text": "Nov 17"}, dot, show])];
        let episode = episode_row(&searched, json!([])).track().unwrap();
        assert_eq!(episode.title, "The Lighthouse Keepers");
        let quiet = ArtistRef {
            id: None,
            name: "Quiet Hours".into(),
        };
        assert_eq!(
            episode.artists,
            [quiet],
            "the show, which is no artist page"
        );
        assert_eq!(episode.show(), Some("PLquiet"));
        assert_eq!(date(&episode).as_deref(), Some("Nov 17"));
        assert!(!episode.video && episode.duration.is_none());

        // As a show's playlist lists them, with their exact length.
        let listed = [json!([show]), json!([{"text": "Nov 26, 2026"}])];
        let fixed = json!([{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "1:13:30"}]}}}]);
        let episode = episode_row(&listed, fixed).track().unwrap();
        assert_eq!(episode.duration, Some(4410));
        assert_eq!(date(&episode).as_deref(), Some("Nov 26, 2026"));
        assert_eq!(episode.show(), Some("PLquiet"));

        let labelled = [
            json!([{"text": "Episode"}, dot, {"text": "Nov 22"}, dot, show, dot, {"text": "58:20"}]),
        ];
        let episode = episode_row(&labelled, json!([])).track().unwrap();
        assert_eq!(
            date(&episode).as_deref(),
            Some("Nov 22"),
            "no type or length"
        );
        assert_eq!(episode.duration, Some(3500));

        let unlinked = [json!([{"text": "Episode"}, dot, {"text": "Nov 22"}, dot,
            {"text": "Quiet Hours"}, dot, {"text": "58:20"}])];
        let episode = episode_row(&unlinked, json!([])).track().unwrap();
        assert_eq!(episode.artist_names(), "Quiet Hours", "never the length");
        assert_eq!(date(&episode).as_deref(), Some("Nov 22"));
        assert_eq!(episode.show(), None);
    }

    #[test]
    fn shows_open_as_podcasts_by_their_playlist() {
        let row: ListItem = serde_json::from_str(r#"{
            "navigationEndpoint":{"browseEndpoint":{"browseId":"MPSPPLquiet",
                "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"}}}},
            "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Quiet Hours"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Harbour Radio",
                    "navigationEndpoint":{"browseEndpoint":{"browseId":"UCharbour"}}}]}}}]}"#)
        .unwrap();
        let card = row.card().unwrap();
        assert_eq!(
            (card.kind, card.id.as_str()),
            (CardKind::Podcast, "PLquiet")
        );
        assert_eq!(card.subtitle, "Podcast • Harbour Radio");
    }

    #[test]
    fn episode_without_show_takes_linked_author_and_parses_published_day() {
        let author = json!({"text": "Harbour Radio", "navigationEndpoint": {"browseEndpoint": {
            "browseId": "UCharbour",
            "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ARTIST"}}
        }}});
        let listed = [json!([author]), json!([{"text": "Jun 13, 2024"}])];
        let ep = episode_row(&listed, json!([])).track().unwrap();
        assert_eq!(
            ep.artists,
            [ArtistRef {
                id: Some("UCharbour".into()),
                name: "Harbour Radio".into(),
            }]
        );
        assert_eq!(ep.show(), None);
        assert_eq!(ep.artist_page(), Some(("UCharbour", false)));
        let details = ep.episode.as_ref().unwrap();
        assert_eq!(details.date, "Jun 13, 2024");
        assert!(details.published.is_some());
    }

    #[test]
    fn explicit_badges_parse_on_list_rows_and_song_tiles() {
        let row: ListItem = serde_json::from_value(json!({
            "playlistItemData": {"videoId": "v1"},
            "badges": [{"musicInlineBadgeRenderer": {"icon": {"iconType": "MUSIC_EXPLICIT_BADGE"}}}],
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Loud"}]}}}
            ]
        }))
        .unwrap();
        assert!(row.track().unwrap().explicit);

        let tile: TwoRow = serde_json::from_value(json!({
            "title": {"runs": [{"text": "Loud"}]},
            "subtitle": {"runs": [{"text": "Song"}, {"text": DOT}, {"text": "Artist"}]},
            "subtitleBadges": [{"musicInlineBadgeRenderer": {"icon": {"iconType": "MUSIC_EXPLICIT_BADGE"}}}],
            "navigationEndpoint": {"watchEndpoint": {"videoId": "v2"}}
        }))
        .unwrap();
        assert!(tile.track().unwrap().explicit);
    }

    #[test]
    fn multi_row_episode_parses_show_date_and_duration() {
        let item: Item = serde_json::from_value(json!({
            "musicMultiRowListItemRenderer": {
                "title": {"runs": [{"text": "Morning Brief"}]},
                "subtitle": {"runs": [{"text": "Nov 26, 2025"}, {"text": DOT}, {"text": "1.2K views"}]},
                "secondTitle": {"runs": [{"text": "Daily News", "navigationEndpoint": {"browseEndpoint": {"browseId": "MPSPPLnews"}}}]},
                "onTap": {"watchEndpoint": {"videoId": "ep99"}},
                "playbackProgress": {"musicPlaybackProgressRenderer": {"durationText": {"runs": [{"text": "24 min"}]}}}
            }
        }))
        .unwrap();
        let ep = item.track_in("en").unwrap();
        assert_eq!(ep.id, "ep99");
        assert_eq!(ep.show(), Some("PLnews"));
        assert_eq!(ep.artist_names(), "Daily News");
        let details = ep.episode.as_ref().unwrap();
        assert_eq!(details.date, "Nov 26, 2025 • 24 min");
        assert!(details.published.is_some());
    }

    #[test]
    fn describes_localised_japanese_cards() {
        let d = (DOT, None);
        let ja_album = runs(&[
            ("アルバム", None),
            d,
            ("米津玄師", Some("UCy")),
            d,
            ("2024年", None),
        ]);
        assert_eq!(
            describe_in(CardKind::Album, &ja_album, "ja"),
            "Album • 米津玄師 • 2024"
        );
        let ja_podcast = runs(&[("ポッドキャスト", None), d, ("番組名", None)]);
        assert_eq!(
            describe_in(CardKind::Podcast, &ja_podcast, "ja"),
            "Podcast • 番組名"
        );
        let ja_playlist = runs(&[
            ("プレイリスト", None),
            d,
            ("作成者", Some("UCm")),
            d,
            ("12曲", None),
        ]);
        assert_eq!(
            describe_in(CardKind::Playlist, &ja_playlist, "ja"),
            "Playlist • 作成者 • 12 songs"
        );
        let ja_uploaded_artist = runs(&[("12曲", None)]);
        assert_eq!(
            describe_in(CardKind::Artist, &ja_uploaded_artist, "ja"),
            "12 songs"
        );
    }

    #[test]
    fn list_more_falls_back_to_title_link_and_bottom_endpoint() {
        let title_link: List = serde_json::from_value(json!({
            "header": {"musicCarouselShelfBasicHeaderRenderer": {
                "title": {"runs": [{"text": "Trending", "navigationEndpoint": {"browseEndpoint": {"browseId": "VLPLtitle"}}}]}
            }}
        }))
        .unwrap();
        assert_eq!(
            title_link.more().map(|b| b.browse_id.as_str()),
            Some("VLPLtitle")
        );

        let bottom: List = serde_json::from_value(json!({
            "bottomEndpoint": {"browseEndpoint": {"browseId": "FEmusic_new_releases"}}
        }))
        .unwrap();
        assert_eq!(
            bottom.more().map(|b| b.browse_id.as_str()),
            Some("FEmusic_new_releases")
        );
    }

    #[test]
    fn browse_card_strips_mpla_prefix_even_without_page_type() {
        let browse: Browse = serde_json::from_value(json!({
            "browseId": "MPLAUC123456"
        }))
        .unwrap();
        assert_eq!(
            browse.card(),
            Some((CardKind::Artist, "UC123456".to_owned()))
        );
    }
}
