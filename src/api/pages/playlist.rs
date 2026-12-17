//! Playlists, albums and the library's playlists.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::library;
use crate::api::{
    ArtistRef, Card, CardKind, CardLayout, Header, MoreTracks, PLAYLIST_LIMIT, PLAYLIST_STEP, Page,
    PlaylistPrivacy, QueueMode, Result, Section, Track, UPLOADED_ALBUM,
    convert::{CARD_THUMB, HEADER_THUMB, ROW_THUMB, card_section, join_artists, track_section},
    err,
    format::{self, playlist_meta, songs},
    innertube::{Query, logged_in, masks},
    model::token_hash,
    parse::{
        self, Button, DOT, Item, List, MoreButton, Navigation, Runs, Shelf, Tab, TabContent, Tabs,
        ThumbnailRenderer, UNEXPECTED, artists_in, continued, each, locale, release_type_in,
        song_count,
    },
    signed_in,
};
use crate::http::FetchError;
use crate::i18n::{self, tr, tr_noop};

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Response {
    contents: Contents,
    /// The older single-column layout's header.
    header: Option<Box<RawValue>>,
    microformat: Microformat,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Contents {
    two_column_browse_results_renderer: Option<TwoColumns>,
    single_column_browse_results_renderer: Option<Tabs>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TwoColumns {
    /// The first tab holds the header.
    tabs: Vec<Tab>,
    secondary_contents: TabContent,
}

fn sections(content: TabContent) -> Vec<Box<RawValue>> {
    content
        .section_list_renderer
        .map(|s| s.contents)
        .unwrap_or_default()
}

fn first_tab(tabs: Vec<Tab>) -> Vec<Box<RawValue>> {
    let tab = tabs.into_iter().next().unwrap_or_default();
    sections(tab.tab_renderer.content)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Microformat {
    microformat_data_renderer: MicroformatData,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MicroformatData {
    url_canonical: String,
}

/// The account's own playlists wrap their header in an editable one.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct HeaderWrap {
    music_responsive_header_renderer: Option<DetailHeader>,
    music_detail_header_renderer: Option<DetailHeader>,
    music_editable_playlist_detail_header_renderer: Option<Box<Editable>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Editable {
    header: HeaderWrap,
    edit_header: EditHeader,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EditHeader {
    music_playlist_edit_header_renderer: Privacy,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Privacy {
    privacy: String,
}

impl HeaderWrap {
    /// The header, whether it came editable, and who can see the playlist.
    fn open(self) -> (Option<DetailHeader>, bool, Option<PlaylistPrivacy>) {
        let Some(editable) = self.music_editable_playlist_detail_header_renderer else {
            let header = self.music_responsive_header_renderer;
            return (header.or(self.music_detail_header_renderer), false, None);
        };
        let privacy = &editable.edit_header.music_playlist_edit_header_renderer;
        let privacy = match privacy.privacy.as_str() {
            "PUBLIC" => Some(PlaylistPrivacy::Public),
            "UNLISTED" => Some(PlaylistPrivacy::Unlisted),
            "PRIVATE" => Some(PlaylistPrivacy::Private),
            _ => None,
        };
        (editable.header.open().0, true, privacy)
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DetailHeader {
    title: Runs,
    /// "Album • 2017", "Playlist • 2026".
    subtitle: Runs,
    /// The album's artists.
    strapline_text_one: Runs,
    /// "1B views • 200 songs • 6+ hours"; empty on the account's mixes.
    second_subtitle: Runs,
    /// Either a wrapped `musicDescriptionShelfRenderer` or direct runs.
    description: Option<Box<RawValue>>,
    thumbnail: ThumbnailRenderer,
    // Read on use, so one in a new shape loses only itself.
    facepile: Option<Box<RawValue>>,
    buttons: Vec<Box<RawValue>>,
    menu: Option<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DescriptionWrap {
    music_description_shelf_renderer: Option<DescriptionShelf>,
    runs: Vec<parse::Run>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DescriptionShelf {
    description: Runs,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Facepile {
    avatar_stack_view_model: AvatarStack,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct AvatarStack {
    text: Content,
    renderer_context: RendererContext,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Content {
    content: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RendererContext {
    command_context: CommandContext,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CommandContext {
    on_tap: OnTap,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct OnTap {
    innertube_command: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct HeaderButton {
    toggle_button_renderer: Option<Toggle>,
    menu_renderer: Option<Menu>,
}

/// The save button; signed out, it only asks to sign in, with no likes.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Toggle {
    is_toggled: bool,
    default_service_endpoint: Like,
    toggled_service_endpoint: Like,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Like {
    like_endpoint: Option<LikeStatus>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LikeStatus {
    status: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Menu {
    top_level_buttons: Vec<MoreButton>,
    items: Vec<MenuItem>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MenuItem {
    menu_navigation_item_renderer: Button,
}

impl Menu {
    /// The playlist its play entries play.
    fn playlist_id(&self) -> Option<String> {
        let top = self.top_level_buttons.iter().map(|b| &b.button_renderer);
        let items = self.items.iter().map(|i| &i.menu_navigation_item_renderer);
        top.chain(items)
            .filter_map(|e| e.navigation_endpoint.watch_playlist_endpoint.as_deref())
            .find(|w| !w.playlist_id.is_empty())
            .map(|w| w.playlist_id.clone())
    }
}

impl DetailHeader {
    /// The whole list's song count, matching localised labels then falling back by slot.
    fn count(&self) -> Option<u64> {
        let joined = self.second_subtitle.text();
        let parts: Vec<&str> = joined.split(DOT).filter(|p| !p.is_empty()).collect();
        if let Some(n) = parts.iter().find_map(|p| song_count(p)) {
            return Some(n);
        }
        let idx = if parts.len() > 2 { 1 } else { 0 };
        let part = parts.get(idx)?;
        (!locale::is_view_count(part)).then(|| format::number(part))?
    }

    fn description_text(&self) -> Option<String> {
        let raw = self.description.as_ref()?;
        let wrap: DescriptionWrap = serde_json::from_str(raw.get()).ok()?;
        let text = match wrap.music_description_shelf_renderer {
            Some(shelf) => shelf.description.text(),
            None => parse::text(&wrap.runs),
        };
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    /// The user its facepile links to, else a channel its strapline or
    /// subtitle does; YouTube Music's own name none.
    fn owner(&self) -> String {
        if let Some(raw) = &self.facepile {
            let face: Facepile = serde_json::from_str(raw.get()).unwrap_or_default();
            let stack = &face.avatar_stack_view_model;
            let tap = &stack.renderer_context.command_context.on_tap;
            let user = (tap.innertube_command.browse_endpoint.as_deref())
                .is_some_and(|b| b.page_type() == "MUSIC_PAGE_TYPE_USER_CHANNEL");
            return if user {
                stack.text.content.clone()
            } else {
                String::new()
            };
        }
        let runs = match &self.strapline_text_one {
            runs if runs.runs.is_empty() => &self.subtitle,
            runs => runs,
        };
        let channel = runs.runs.iter().find(|r| r.is_artist());
        channel.map(|r| r.text.clone()).unwrap_or_default()
    }

    /// Saved if pressing save would remove the like.
    fn saved(&self) -> Option<bool> {
        each::<HeaderButton>(&self.buttons).find_map(|b| {
            let toggle = b.toggle_button_renderer?;
            let off = toggle.default_service_endpoint.like_endpoint?;
            let on = toggle.toggled_service_endpoint.like_endpoint?;
            let press = if toggle.is_toggled { on } else { off };
            Some(press.status == "INDIFFERENT")
        })
    }
}

/// A list's songs and the next page's token; an upload's row carries what
/// deleting it takes, unless it is a playlist's entry.
pub(super) fn rows_in(list: &List, language: &str) -> (Vec<Track>, Option<String>) {
    (tracks_of(list, language, false), list.next())
}

/// `rows_in`'s songs; with `omv_songs`, an official video row with a length
/// becomes the song its menu credits.
fn tracks_of(list: &List, language: &str, omv_songs: bool) -> Vec<Track> {
    (list.contents.iter())
        .filter_map(|raw| {
            let item = each::<Item>([raw]).next()?;
            let omv_song = if omv_songs
                && let Some(row) = item.music_responsive_list_item_renderer.as_deref()
                && row
                    .watch()
                    .is_some_and(|w| w.video_type() == "MUSIC_VIDEO_TYPE_OMV")
            {
                row.menu.credited_song().map(str::to_owned)
            } else {
                None
            };
            let mut track = item.track_in(language)?;
            if track.upload && track.set_video_id.is_none() {
                track.set_video_id = library::row_upload_entity(raw.get());
            }
            if track.duration.is_some_and(|d| d > 0)
                && let Some(song) = omv_song
                && song != track.id
            {
                track.id = song;
                track.video = false;
            }
            Some(track)
        })
        .collect()
}

/// An album's or playlist's page as YouTube answered it.
struct Detail {
    header: Option<DetailHeader>,
    /// The account's own, which only a signed-in answer can say.
    editable: bool,
    privacy: Option<PlaylistPrivacy>,
    signed_in: bool,
    shelf: Option<Box<List>>,
    #[allow(clippy::vec_box)]
    carousels: Vec<Box<List>>,
    canonical: String,
}

impl Detail {
    fn read(body: &str) -> Result<Self> {
        let response: Response = serde_json::from_str(body).map_err(err)?;
        let (header, sections) = match response.contents {
            Contents {
                two_column_browse_results_renderer: Some(two),
                ..
            } => (
                first_tab(two.tabs).into_iter().next().or(response.header),
                sections(two.secondary_contents),
            ),
            Contents {
                single_column_browse_results_renderer: Some(one),
                ..
            } => (response.header, first_tab(one.tabs)),
            _ => (response.header, Vec::new()),
        };
        let wrap = header.and_then(|raw| serde_json::from_str::<HeaderWrap>(raw.get()).ok());
        let (header, editable, privacy) = wrap.unwrap_or_default().open();
        let mut shelf = None;
        let mut carousels = Vec::new();
        for item in each::<Shelf>(&sections) {
            if shelf.is_none() {
                shelf = (item.music_playlist_shelf_renderer).or(item.music_shelf_renderer);
            }
            carousels.extend(item.music_carousel_shelf_renderer);
        }
        if header.is_none() && shelf.is_none() {
            return Err(tr_noop!("YouTube Music has no such page").into());
        }
        let signed_in = logged_in(body);
        Ok(Self {
            header,
            editable: editable && signed_in,
            privacy,
            signed_in,
            shelf,
            carousels,
            canonical: response.microformat.microformat_data_renderer.url_canonical,
        })
    }

    fn rows_in(&self, language: &str) -> (Vec<Track>, Option<String>) {
        self.shelf
            .as_deref()
            .map(|s| rows_in(s, language))
            .unwrap_or_default()
    }

    /// Reads album rows, rewriting OMV rows with a consistent `MPTC<videoId>` to their song ID.
    fn album_rows_in(&self, id: &str, language: &str) -> Vec<Track> {
        (self.shelf.as_deref())
            .map(|s| tracks_of(s, language, id.starts_with("MPRE")))
            .unwrap_or_default()
    }

    /// The header's count while more is to come, else those listed.
    fn count(&self, more: bool, listed: usize) -> Option<u64> {
        if more {
            self.header.as_ref()?.count()
        } else {
            Some(listed as u64)
        }
    }

    /// Known only from a signed-in answer.
    fn saved(&self) -> Option<bool> {
        self.header.as_ref().filter(|_| self.signed_in)?.saved()
    }

    /// An album's audio playlist, which its address names, else its menus.
    fn audio_playlist(&self) -> Option<String> {
        let canonical = (self.canonical).strip_prefix("https://music.youtube.com/playlist?list=");
        if let Some(id) = canonical.filter(|id| !id.is_empty()) {
            return Some(id.to_owned());
        }
        let header = self.header.as_ref()?;
        (header.menu.iter().chain(&header.buttons))
            .filter_map(|raw| serde_json::from_str::<HeaderButton>(raw.get()).ok())
            .find_map(|b| b.menu_renderer?.playlist_id())
    }
}

/// Only own playlists keep entry IDs, which their edits take, and uploads
/// what deleting them takes.
pub(super) fn keep_entries(mut tracks: Vec<Track>, own: bool) -> Vec<Track> {
    if !own {
        for track in tracks.iter_mut().filter(|t| t.upload_entity().is_none()) {
            track.set_video_id = None;
        }
    }
    tracks
}

/// Drops entries already listed, as a next page may restart; by entry, so a
/// song listed twice keeps both.
pub(super) fn unseen(seen: &mut HashSet<String>, mut tracks: Vec<Track>) -> Vec<Track> {
    tracks.retain(|t| {
        t.set_video_id
            .as_ref()
            .is_none_or(|e| seen.insert(e.clone()))
    });
    tracks
}

/// An unknown shape fails rather than ending the list as whole.
fn next_rows(body: &str, language: &str) -> Result<(Vec<Track>, Option<String>)> {
    Ok(rows_in(&continued(body)?.ok_or(UNEXPECTED)?, language))
}

/// Most songs listed of an endless mix; real playlists have no cap.
fn cap_for(id: &str) -> usize {
    if id.starts_with("RD") {
        PLAYLIST_LIMIT
    } else {
        usize::MAX
    }
}

/// The pages after `token` up to `limit` songs, ending at a repeated token or an empty page;
/// gives the token left and whether every page came.
async fn later(
    q: &Query,
    cache: Option<&crate::api::cache::ApiCache>,
    mut token: Option<String>,
    mut fetched: usize,
    limit: usize,
    seen: &mut HashSet<String>,
    used: &mut HashSet<u64>,
) -> (Vec<Track>, Option<String>, bool) {
    let q = q.pinned();
    let locale = q.resolved_locale();
    let lang = locale.hl();
    let gl = locale.gl().unwrap_or_default();
    let signed_in = q.is_signed_in();
    let mut tracks = Vec::new();
    while fetched < limit
        && let Some(next) = token.take()
        && used.insert(token_hash(&next))
    {
        let page = match cache {
            Some(c) => {
                c.coalesce_batch(signed_in, lang, gl, &next, || async {
                    q.continuation("browse", &next).await.map_err(err)
                })
                .await
            }
            None => q.continuation("browse", &next).await.map_err(err),
        };
        match page.and_then(|body| next_rows(&body, lang)) {
            // A page of songs all greyed out still leads on.
            Ok((batch, after))
                if !batch.is_empty() || after.as_ref().is_some_and(|a| *a != next) =>
            {
                fetched += batch.len().max(1);
                let (rows, before) = (batch.len(), tracks.len());
                tracks.extend(batch.into_iter().filter(|t| {
                    t.set_video_id
                        .as_ref()
                        .is_none_or(|e| seen.insert(e.clone()))
                }));
                // Nothing new on a full page means the tokens went round in a loop.
                if rows > 0 && tracks.len() == before {
                    break;
                }
                token = after;
            }
            Ok(_) => break,
            // Ends the list, so a page draining it whole can't retry in a loop.
            Err(e) => {
                log::warn!("could not load the rest of a playlist: {e}");
                return (tracks, None, false);
            }
        }
    }
    (tracks, token, true)
}

/// Fetches up to `limit` tracks with the lightweight track mask, and reports if all pages came.
async fn fetch_tracks(q: &Query, id: &str, limit: usize) -> Result<(Vec<Track>, bool)> {
    let signed_in = q.is_signed_in();
    let q = q.pinned();
    let lang = q.hl();
    let first_q = q
        .clone()
        .field_mask(masks::playlist_tracks_first(signed_in));
    let body = first_q
        .browse(&format!("VL{id}"), None)
        .await
        .map_err(err)?;
    let (first, token) = Detail::read(&body)?.rows_in(&lang);
    let fetched = first.len();
    let mut seen = HashSet::new();
    let mut tracks = unseen(&mut seen, first);
    let cont_q = q.field_mask(masks::playlist_tracks_cont(signed_in, false));
    let (more, _, whole) = later(
        &cont_q,
        None,
        token,
        fetched,
        limit,
        &mut seen,
        &mut HashSet::new(),
    )
    .await;
    tracks.extend(more);
    Ok((keep_entries(tracks, false), whole))
}

/// At least `limit` songs; a later page failing keeps what came.
pub(super) async fn all_tracks(q: &Query, id: &str, limit: usize) -> Result<Vec<Track>> {
    Ok(fetch_tracks(q, id, limit).await?.0)
}

/// Every song as the account sees the playlist, or an error rather than part
/// of it. Liked music can outgrow YouTube's 5000-song cap, so this goes past it.
pub(super) async fn whole_playlist(q: &Query, id: &str) -> Result<Vec<Track>> {
    match fetch_tracks(&q.clone().signed_in(), id, cap_for(id).min(50_000)).await? {
        (tracks, true) => Ok(tracks),
        _ => Err(tr!("Could not load the whole playlist").to_owned()),
    }
}

fn playlist_page(body: &str, id: &str, language: &str) -> Result<(Page, Option<MoreTracks>)> {
    let detail = Detail::read(body)?;
    if let Some(shelf) = &detail.shelf
        && !shelf.playlist_id.is_empty()
        && shelf.playlist_id != id
    {
        return Err(format!("YouTube answered {} for {id}", shelf.playlist_id));
    }
    // Only those the account made take edits, not Liked music or the mixes.
    let own = detail.editable && id.starts_with("PL");
    let (tracks, token) = detail.rows_in(language);
    let mut seen = HashSet::new();
    let tracks = keep_entries(unseen(&mut seen, tracks), own);
    let token = token.filter(|_| !tracks.is_empty());
    let count = detail.count(token.is_some(), tracks.len());
    let header = detail.header.as_ref();
    // An album's playlist may come without a header; its songs name the album.
    let album = || tracks.first().map(|t| t.album_name().to_owned());
    let title = header.map_or_else(|| album().unwrap_or_default(), |h| h.title.text());
    let thumb = (header.and_then(|h| h.thumbnail.pick(HEADER_THUMB)))
        .or_else(|| tracks.first()?.large_thumb());
    let saved = detail.saved();
    let header = Header {
        label: tr!("Playlist").to_owned(),
        title,
        subtitle: header.map(DetailHeader::owner).unwrap_or_default(),
        meta: playlist_meta(count, &tracks, token.is_none()),
        description: header.and_then(DetailHeader::description_text),
        thumb,
        radio_id: Some(format!("RDAMPL{id}")),
        count,
        editable: own,
        privacy: detail.privacy.filter(|_| own),
        saved,
        save_id: saved.map(|_| id.to_owned()),
        ..Default::default()
    };
    let page = Page {
        header: Some(header),
        sections: Vec::from_iter(track_section("", tracks, QueueMode::Section)),
        ..Default::default()
    };
    let more = token.map(|token| MoreTracks {
        cap: cap_for(id),
        ..MoreTracks::new(token, count, seen)
    });
    Ok((page, more))
}

/// As the account sees it, so private playlists, Liked music and mixes open.
pub(super) async fn playlist(q: &Query, id: &str) -> Result<(Page, Option<MoreTracks>)> {
    let browse_id = &format!("VL{id}");
    q.as_user(|q| async move {
        let signed_in = q.is_signed_in();
        let q = q.pinned().field_mask(masks::playlist_page(signed_in));
        let lang = q.hl();
        playlist_page(&q.browse(browse_id, None).await.map_err(err)?, id, &lang)
    })
    .await
}

/// A show: its own page's header over its playlist's episodes, as the
/// playlist's rows carry exact lengths, dates and the show, which the show
/// page's rows round or leave out.
pub(super) async fn podcast(q: &Query, id: &str) -> Result<(Page, Option<MoreTracks>)> {
    let browse_id = &format!("MPSP{id}");
    let (show, episodes) = tokio::join!(
        q.as_user(|q| async move {
            let signed_in = q.is_signed_in();
            let q = q.field_mask(masks::podcast_header(signed_in));
            q.browse(browse_id, None).await.map_err(err)
        }),
        playlist(q, id),
    );
    let (mut page, more) = episodes?;
    let show = show.map_err(|e| log::warn!("could not load a show's page: {e}"));
    head_podcast(&mut page, show.ok().as_deref(), id);
    Ok((page, more))
}

/// The show's title, author, art and saved state over the playlist's
/// header, which stands in should the show's page fail; never a radio.
fn head_podcast(page: &mut Page, show: Option<&str>, id: &str) {
    let Some(header) = page.header.as_mut() else {
        return;
    };
    header.label = tr!("Podcast").to_owned();
    header.radio_id = None;
    let Some(detail) = show.and_then(|body| Detail::read(body).ok()) else {
        return;
    };
    let saved = detail.saved();
    let Some(show) = detail.header.filter(|h| !h.title.runs.is_empty()) else {
        return;
    };
    header.title = show.title.text();
    let author = show.strapline_text_one.text();
    if !author.is_empty() {
        header.subtitle = author;
    }
    header.description = show.description_text().or(header.description.take());
    header.thumb = show.thumbnail.pick(HEADER_THUMB).or(header.thumb.take());
    if saved.is_some() {
        header.saved = saved;
        header.save_id = Some(id.to_owned());
    }
}

/// The next `PLAYLIST_STEP` songs, signed in for private playlists; what is
/// still to come, and whether all asked for came.
pub(super) async fn playlist_rest(
    q: &Query,
    cache: &crate::api::cache::ApiCache,
    mut more: MoreTracks,
    shown: usize,
    own: bool,
    include_delete_menu: bool,
) -> (Vec<Track>, Option<MoreTracks>, bool) {
    let q = q.clone().signed_in();
    let signed_in = q.is_signed_in();
    let q = q.field_mask(masks::playlist_tracks_cont(signed_in, include_delete_menu));
    let limit = shown.saturating_add(PLAYLIST_STEP).min(more.cap);
    let token = std::mem::take(&mut more.token);
    let (tracks, left, whole) = later(
        &q,
        Some(cache),
        Some(token),
        shown,
        limit,
        &mut more.seen,
        &mut more.used,
    )
    .await;
    // At the cap, an endless mix stops there.
    let rest = left
        .filter(|_| limit < more.cap)
        .map(|token| MoreTracks { token, ..more });
    (keep_entries(tracks, own), rest, whole)
}

/// Every song, or an endless mix's first `PLAYLIST_LIMIT`, for playing from its card.
pub(super) async fn playlist_tracks(q: &Query, id: &str) -> Result<Vec<Track>> {
    q.as_user(|q| async move { all_tracks(&q, id, cap_for(id)).await })
        .await
}

/// Extracts `(video_id, playlist_set_video_id)` from minimal masked rows without reading titles.
fn row_video_id(item: &Item) -> Option<(&str, Option<&str>)> {
    if let Some(row) = item.music_responsive_list_item_renderer.as_deref() {
        let id = if !row.playlist_item_data.video_id.is_empty() {
            row.playlist_item_data.video_id.as_str()
        } else {
            row.overlay
                .music_item_thumbnail_overlay_renderer
                .content
                .music_play_button_renderer
                .play_navigation_endpoint
                .watch_endpoint
                .as_deref()
                .map(|w| w.video_id.as_str())
                .filter(|id| !id.is_empty())?
        };
        let entry = (!row.playlist_item_data.playlist_set_video_id.is_empty())
            .then_some(row.playlist_item_data.playlist_set_video_id.as_str());
        return Some((id, entry));
    }
    let id = item
        .music_multi_row_list_item_renderer
        .as_deref()?
        .on_tap
        .watch_endpoint
        .as_deref()?
        .video_id
        .as_str();
    (!id.is_empty()).then_some((id, None))
}

fn list_video_ids(list: &List) -> (Vec<(String, Option<String>)>, Option<String>) {
    let rows = list
        .items()
        .filter_map(|item| {
            let (id, entry) = row_video_id(&item)?;
            Some((id.to_owned(), entry.map(str::to_owned)))
        })
        .collect();
    (rows, list.next())
}

/// Every video ID in a playlist, failing if any continuation failed.
pub(in crate::api) async fn playlist_video_ids(q: &Query, id: &str) -> Result<HashSet<String>> {
    q.as_user(|q| async move {
        let signed_in = q.is_signed_in();
        let first_q = q.clone().field_mask(masks::video_ids_first(signed_in));
        let body = first_q
            .browse(&format!("VL{id}"), None)
            .await
            .map_err(err)?;
        let detail = Detail::read(&body)?;
        let (first, mut token) = detail
            .shelf
            .as_deref()
            .map(list_video_ids)
            .unwrap_or_default();
        let mut fetched = first.len();
        let mut seen_entries = HashSet::new();
        let mut used = HashSet::new();
        let mut ids = HashSet::with_capacity(fetched);
        for (vid, entry) in first {
            if entry.is_none_or(|e| seen_entries.insert(e)) {
                ids.insert(vid);
            }
        }
        let cont_q = q.field_mask(masks::video_ids_cont(signed_in));
        let cap = cap_for(id).min(50_000);
        while fetched < cap
            && let Some(next) = token.take()
            && used.insert(token_hash(&next))
        {
            let page = cont_q.continuation("browse", &next).await.map_err(err)?;
            let list = continued(&page)?.ok_or(UNEXPECTED)?;
            let (batch, after) = list_video_ids(&list);
            if batch.is_empty() && !after.as_ref().is_some_and(|a| *a != next) {
                break;
            }
            fetched += batch.len().max(1);
            let (rows, before_seen, before_ids) = (batch.len(), seen_entries.len(), ids.len());
            for (vid, entry) in batch {
                if entry.is_none_or(|e| seen_entries.insert(e)) {
                    ids.insert(vid);
                }
            }
            // A non-empty batch adding nothing new means continuations looped.
            if rows > 0 && seen_entries.len() == before_seen && ids.len() == before_ids {
                break;
            }
            token = after;
        }
        Ok(ids)
    })
    .await
}

fn read_album_video_ids(body: &str) -> Result<Vec<String>> {
    let detail = Detail::read(body)?;
    let Some(shelf) = detail.shelf.as_deref() else {
        return Ok(Vec::new());
    };
    Ok(shelf
        .items()
        .filter_map(|item| row_video_id(&item).map(|(id, _)| id.to_owned()))
        .collect())
}

/// Album video IDs alone (signed out) for Release Radar release-date lookups.
pub(super) async fn album_video_ids(
    q: &Query,
    id: &str,
) -> std::result::Result<Vec<String>, FetchError> {
    let body = q
        .clone()
        .field_mask(masks::RADAR_ALBUM)
        .browse(id, None)
        .await?;
    read_album_video_ids(&body).map_err(FetchError::from)
}

/// An album as its page lists it, before its playlist fills it in.
struct Album {
    /// ID and title, as its tracks name it.
    album: (String, String),
    label: &'static str,
    artists: Vec<ArtistRef>,
    year: Option<String>,
    description: Option<String>,
    cover: Option<String>,
    row_cover: Option<String>,
    playlist_id: Option<String>,
    saved: Option<bool>,
    /// The header's.
    count: usize,
    tracks: Vec<Track>,
    versions: Vec<Card>,
}

fn read_album(body: &str, id: &str, language: &str) -> Result<Album> {
    let detail = Detail::read(body)?;
    let saved = detail.saved();
    let playlist_id = detail.audio_playlist();
    let mut tracks = detail.album_rows_in(id, language);
    let header = detail.header.ok_or("this album has no header")?;
    let subtitle = header.subtitle.text();
    let mut parts = subtitle.split(DOT);
    let label = release_type_in(parts.next().unwrap_or_default(), language).unwrap_or("Album");
    let year = parts.find_map(|p| format::year(p).map(|y| y.to_string()));
    let upload = id.starts_with(UPLOADED_ALBUM);
    // An upload names its artists in the subtitle, "Album • Artist • 2015".
    let artists = match upload {
        true => (parse::parts(&header.subtitle.runs).nth(1))
            .filter(|p| !matches!(p, [run] if parse::is_year(&run.text)))
            .map_or_else(Vec::new, parse::named),
        false => artists_in(&header.strapline_text_one.runs, language),
    };
    let album = (id.to_owned(), header.title.text());
    let mut number = 0;
    for track in &mut tracks {
        // A row leaves its artists out when they are the album's.
        if track.artists.is_empty() {
            track.artists.clone_from(&artists);
        }
        track.album.get_or_insert_with(|| album.clone());
        // A few albums number some tracks 0; those follow on.
        number = track.track_nr.filter(|&n| n > 0).unwrap_or(number + 1);
        track.track_nr = Some(number);
        if track.upload_entity().is_none() {
            track.set_video_id = None;
        }
    }
    let versions = (detail.carousels.iter())
        .filter(|c| locale::is_other_versions(&c.title()))
        .flat_map(|c| c.items())
        .filter_map(|item| (*item.music_two_row_item_renderer?).card_in(language))
        .collect();
    let description = header.description_text();
    Ok(Album {
        album,
        label,
        artists,
        year,
        description,
        cover: header.thumbnail.pick(HEADER_THUMB),
        row_cover: header.thumbnail.pick(ROW_THUMB),
        // An upload's is the account's alone: no radio, nothing to save,
        // and nothing a signed-out read could fill in.
        playlist_id: playlist_id.filter(|_| !upload),
        saved,
        count: header.count().map_or(tracks.len(), |n| n as usize),
        tracks,
        versions,
    })
}

impl Album {
    /// Some albums list music videos, or are cut short; their playlist isn't.
    fn needs_playlist(&self) -> bool {
        let last = self.tracks.last().and_then(|t| t.track_nr).unwrap_or(0);
        self.tracks.iter().any(|t| t.video) || usize::from(last) < self.count
    }

    /// Swaps music videos for the playlist's songs by title, and adds the rest.
    fn adopt(&mut self, playlist: Vec<Track>) {
        for track in self.tracks.iter_mut().filter(|t| t.video) {
            if let Some(song) = playlist.iter().find(|s| !s.video && s.title == track.title) {
                track.id.clone_from(&song.id);
                track.duration = song.duration.or(track.duration);
                track.video = false;
            }
        }
        let mut number = self.tracks.last().and_then(|t| t.track_nr).unwrap_or(0);
        let listed = self.tracks.len();
        self.tracks
            .extend(playlist.into_iter().skip(listed).map(|track| {
                number += 1;
                Track {
                    album: Some(self.album.clone()),
                    track_nr: Some(number),
                    ..track
                }
            }));
    }

    fn page(self) -> Page {
        let mut tracks = self.tracks;
        // Album rows come without art, so they show the cover.
        for track in tracks.iter_mut().filter(|t| t.thumb.is_none()) {
            track.thumb.clone_from(&self.row_cover);
        }
        let meta = playlist_meta(None, &tracks, true);
        let meta = match self.year {
            Some(year) => format!("{year}{DOT}{meta}"),
            None => meta,
        };
        let header = Header {
            label: i18n::text(self.label).to_owned(),
            title: self.album.1,
            subtitle: join_artists(&self.artists),
            meta,
            description: self.description,
            thumb: self.cover,
            radio_id: self.playlist_id.as_ref().map(|p| format!("RDAMPL{p}")),
            saved: self.saved,
            save_id: self.playlist_id,
            ..Default::default()
        };
        let list = Section::Tracks {
            title: String::new(),
            tracks,
            mode: QueueMode::Section,
            numbered: true,
        };
        let versions = card_section(tr!("Other versions"), self.versions, CardLayout::Carousel);
        Page {
            header: Some(header),
            sections: std::iter::once(list).chain(versions).collect(),
            ..Default::default()
        }
    }
}

/// As the account sees it, for whether it is saved.
pub(super) async fn album(q: &Query, id: &str) -> Result<Page> {
    let is_upload = id.starts_with(UPLOADED_ALBUM);
    let mut album = q
        .as_user(|q| async move {
            let signed_in = q.is_signed_in();
            let q = q.pinned().field_mask(masks::album(signed_in, is_upload));
            let lang = q.hl();
            read_album(&q.browse(id, None).await.map_err(err)?, id, &lang)
        })
        .await?;
    if let Some(playlist) = album.playlist_id.clone().filter(|_| album.needs_playlist()) {
        match all_tracks(q, &playlist, album.count).await {
            Ok(songs) => album.adopt(songs),
            Err(e) => log::warn!("could not load an album's playlist: {e}"),
        }
    }
    Ok(album.page())
}

fn liked_card(body: &str) -> Option<Card> {
    let detail = Detail::read(body).ok()?;
    let shelf = detail.shelf.as_deref()?;
    let more = shelf.next().is_some();
    // Counted only where the header's count isn't taken; works with trimmed `LIKED_MUSIC_CARD`.
    let listed = if more {
        0
    } else {
        shelf
            .items()
            .filter(|item| row_video_id(item).is_some())
            .count()
    };
    let label = tr!("Auto playlist");
    let count = detail.count(more, listed);
    Some(Card {
        kind: CardKind::Playlist,
        id: "LM".to_owned(),
        title: tr!("Liked music").to_owned(),
        subtitle: count.map_or_else(|| label.to_owned(), |n| format!("{label}{DOT}{}", songs(n))),
        thumb: detail.header.and_then(|h| h.thumbnail.pick(CARD_THUMB)),
        track: None,
    })
}

/// Liked music followed by the first page of saved playlists and any continuation token.
pub(super) async fn library_playlists_page(q: &Query) -> Result<(Vec<Card>, Option<String>)> {
    let failed = |e: String| format!("could not load your library: {e}");
    let q = signed_in(q).map_err(failed)?.pinned();
    let liked_q = q.clone().field_mask(masks::LIKED_MUSIC_CARD);
    let (saved, liked) = tokio::join!(library::saved_playlists(&q), liked_q.browse("VLLM", None));
    let (saved, next) = saved.map_err(failed)?;
    let liked = liked.ok().and_then(|body| liked_card(&body));
    let listed = liked.is_some();
    let saved = saved.into_iter().filter(|c| {
        // SE (Episodes for Later) is a podcast page, MLCT a list row's shortcut.
        !matches!(c.id.as_str(), "SE" | "MLCT") && !(listed && c.id == "LM")
    });
    Ok((liked.into_iter().chain(saved).collect(), next))
}

/// Liked music followed by the saved playlists, for the sidebar.
pub(super) async fn library_playlists(q: &Query) -> Result<Vec<Card>> {
    Ok(library_playlists_page(q).await?.0)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn answer(signed_in: bool, header: Value, sections: Value) -> String {
        let value = if signed_in { "1" } else { "0" };
        json!({
            "responseContext": {"serviceTrackingParams": [{"params": [{"key": "logged_in", "value": value}]}]},
            "contents": {"twoColumnBrowseResultsRenderer": {
                "tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [header]}}}}],
                "secondaryContents": {"sectionListRenderer": {"contents": sections}}
            }},
            "microformat": {"microformatDataRenderer": {"urlCanonical": "https://music.youtube.com/playlist?list=OLAKalbum"}}
        })
        .to_string()
    }

    fn runs(texts: &[&str]) -> Value {
        json!({"runs": texts.iter().map(|t| json!({"text": t})).collect::<Vec<_>>()})
    }

    fn header(second_subtitle: Value, buttons: Value) -> Value {
        json!({"musicResponsiveHeaderRenderer": {
            "title": runs(&["Road trip"]),
            "subtitle": runs(&["Playlist", DOT, "2026"]),
            "secondSubtitle": second_subtitle,
            "description": {"musicDescriptionShelfRenderer": {"description": runs(&["Coast-to-coast mix."])}},
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://lh3.googleusercontent.com/p=w544-h544", "width": 544}]}}},
            "facepile": {"avatarStackViewModel": {"text": {"content": "Some User"},
                "rendererContext": {"commandContext": {"onTap": {"innertubeCommand": {"browseEndpoint": {
                    "browseId": "UCuser",
                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_USER_CHANNEL"}}}}}}}}},
            "buttons": buttons
        }})
    }

    fn editable(privacy: &str) -> Value {
        json!({"musicEditablePlaylistDetailHeaderRenderer": {
            "header": header(runs(&["2 songs"]), json!([])),
            "editHeader": {"musicPlaylistEditHeaderRenderer": {"privacy": privacy}}
        }})
    }

    fn save_button(saved: bool) -> Value {
        let like = |status| json!({"likeEndpoint": {"status": status}});
        json!([{"toggleButtonRenderer": {"isToggled": saved,
            "defaultServiceEndpoint": like("LIKE"), "toggledServiceEndpoint": like("INDIFFERENT")}}])
    }

    fn row(id: &str, title: &str, entry: &str) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id, "playlistSetVideoId": entry},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": runs(&[title])}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Singer",
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "UCsinger"}}}]}}}
            ],
            "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": runs(&["3:00"])}}]
        }})
    }

    fn more(token: &str) -> Value {
        json!({"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": token}}}})
    }

    fn shelf(id: &str, rows: Vec<Value>) -> Value {
        json!([{"musicPlaylistShelfRenderer": {"playlistId": id, "contents": rows}}])
    }

    fn rows() -> Vec<Value> {
        let one = row("aaaaaaaaaaa", "One", "E1");
        vec![one, row("bbbbbbbbbbb", "Two", "E2")]
    }

    fn listing(signed_in: bool, second_subtitle: Value, id: &str, rows: Vec<Value>) -> String {
        let header = header(second_subtitle, json!([]));
        answer(signed_in, header, shelf(id, rows))
    }

    #[test]
    fn reads_an_own_playlist_only_from_an_answer_served_signed_in() {
        let body = answer(true, editable("PRIVATE"), shelf("PLown", rows()));
        let (page, more) = playlist_page(&body, "PLown", "en").unwrap();
        assert!(more.is_none());
        let header = page.header.as_ref().unwrap();
        assert!(header.editable);
        assert_eq!(header.privacy, Some(PlaylistPrivacy::Private));
        assert_eq!(header.saved, None, "own playlists have no save button");
        assert_eq!(header.title, "Road trip");
        assert_eq!(header.subtitle, "Some User");
        assert_eq!(header.description.as_deref(), Some("Coast-to-coast mix."));
        assert_eq!(header.meta, "2 songs \u{2022} 6 min");
        assert_eq!(header.radio_id.as_deref(), Some("RDAMPLPLown"));
        assert_eq!(page.header_tracks()[1].set_video_id.as_deref(), Some("E2"));

        let body = answer(false, editable("PRIVATE"), shelf("PLown", rows()));
        let (page, _) = playlist_page(&body, "PLown", "en").unwrap();
        let header = page.header.as_ref().unwrap();
        assert!(!header.editable && header.privacy.is_none());
        assert_eq!(page.header_tracks()[0].set_video_id, None);

        let body = answer(true, editable("PUBLIC"), shelf("LM", rows()));
        let (page, _) = playlist_page(&body, "LM", "en").unwrap();
        assert!(!page.header.unwrap().editable, "Liked music takes no edits");
    }

    #[test]
    fn reads_saved_only_from_an_answer_served_signed_in() {
        let page = |signed_in, saved| {
            let header = header(runs(&["2 songs"]), save_button(saved));
            let body = answer(signed_in, header, shelf("PLx", rows()));
            playlist_page(&body, "PLx", "en").unwrap().0.header.unwrap()
        };
        let saved = page(true, true);
        assert_eq!(saved.saved, Some(true));
        assert_eq!(saved.save_id.as_deref(), Some("PLx"));
        assert_eq!(page(true, false).saved, Some(false));
        let signed_out = page(false, true);
        assert_eq!((signed_out.saved, signed_out.save_id), (None, None));
        assert_eq!(page(true, true).privacy, None);
    }

    #[test]
    fn counts_from_the_header_only_while_more_is_to_come() {
        let mut long = rows();
        long.push(more("NEXT"));
        let views = runs(&["1.2M views \u{2022} 1,234 songs \u{2022} 7 hours"]);
        let body = listing(false, views, "PLx", long.clone());
        let (page, rest) = playlist_page(&body, "PLx", "en").unwrap();
        let rest = rest.unwrap();
        assert_eq!(rest.token, "NEXT");
        assert_eq!(rest.seen.len(), 2, "entries kept to leave repeats out");
        assert_eq!(rest.cap, usize::MAX, "a real playlist streams to its end");
        assert_eq!(page.header.unwrap().count, Some(1234));
        assert_eq!(page.sections[0].cards().len(), 0);

        // A mix's header gives no count, but must still open.
        let body = listing(false, json!({}), "RDTMAKmix", long);
        let (page, rest) = playlist_page(&body, "RDTMAKmix", "en").unwrap();
        assert_eq!(rest.unwrap().cap, PLAYLIST_LIMIT, "an endless mix stops");
        let header = page.header.unwrap();
        assert_eq!(header.count, None);
        assert_eq!(header.meta, "");
    }

    #[test]
    fn refuses_another_playlist_and_an_empty_answer() {
        let body = listing(false, runs(&[]), "PLother", rows());
        assert!(playlist_page(&body, "PLx", "en").is_err());
        assert!(playlist_page(r#"{"responseContext":{}}"#, "PLx", "en").is_err());
    }

    #[test]
    fn drops_a_page_repeated_from_the_start_but_not_songs_listed_twice() {
        let track = |id: &str, entry: Option<&str>| Track {
            id: id.into(),
            set_video_id: entry.map(Into::into),
            ..Default::default()
        };
        let mut seen = HashSet::new();
        let first = unseen(
            &mut seen,
            vec![track("a", Some("1")), track("b", Some("2"))],
        );
        let again = vec![
            track("b", Some("2")),
            track("a", Some("4")),
            track("d", None),
            track("d", None),
        ];
        let again = unseen(&mut seen, again);
        let songs: Vec<_> = first.iter().chain(&again).map(|t| t.id.as_str()).collect();
        assert_eq!(songs, ["a", "b", "a", "d", "d"]);
    }

    #[test]
    fn reads_both_continuation_shapes() {
        let new = json!({"onResponseReceivedActions": [{"appendContinuationItemsAction": {
            "continuationItems": [row("ccccccccccc", "Three", "E3"), more("AFTER")]}}]});
        let (tracks, token) = next_rows(&new.to_string(), "en").unwrap();
        assert_eq!(tracks[0].set_video_id.as_deref(), Some("E3"));
        assert_eq!(token.as_deref(), Some("AFTER"));
        let old = json!({"continuationContents": {"musicPlaylistShelfContinuation": {
            "contents": [row("ccccccccccc", "Three", "E3")],
            "continuations": [{"nextContinuationData": {"continuation": "OLD"}}]}}});
        let (tracks, token) = next_rows(&old.to_string(), "en").unwrap();
        assert_eq!((tracks.len(), token.as_deref()), (1, Some("OLD")));
        assert!(
            next_rows("{}", "en").is_err(),
            "an unknown shape isn't the end"
        );
    }

    fn album_row(id: &str, title: &str, index: &str, video_type: &str, artists: Value) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id, "playlistSetVideoId": "E"},
            "overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {
                "playNavigationEndpoint": {"watchEndpoint": {"videoId": id,
                    "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {"musicVideoType": video_type}}}}}}}},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": runs(&[title])}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": artists}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": runs(&["2.5M plays"])}}
            ],
            "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": runs(&["4:00"])}}],
            "index": runs(&[index])
        }})
    }

    fn album_answer(signed_in: bool) -> String {
        let header = json!({"musicResponsiveHeaderRenderer": {
            "title": runs(&["Debut"]),
            "subtitle": runs(&["EP", DOT, "2019"]),
            "straplineTextOne": {"runs": [{"text": "Band", "navigationEndpoint": {"browseEndpoint": {"browseId": "UCband"}}}]},
            "secondSubtitle": runs(&["4 songs", DOT, "16 minutes"]),
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://lh3.googleusercontent.com/c=w544-h544", "width": 544}]}}},
            "buttons": save_button(true)
        }});
        let guest = json!({"runs": [{"text": "Guest", "navigationEndpoint": {"browseEndpoint": {"browseId": "UCguest"}}}]});
        let sections = json!([
            {"musicShelfRenderer": {"contents": [
                album_row("aaaaaaaaaaa", "First", "1", "MUSIC_VIDEO_TYPE_ATV", json!({})),
                album_row("vvvvvvvvvvv", "Second", "0", "MUSIC_VIDEO_TYPE_OMV", guest),
                album_row("ccccccccccc", "Third", "", "MUSIC_VIDEO_TYPE_ATV", json!({}))
            ]}},
            {"musicCarouselShelfRenderer": {"header": {"musicCarouselShelfBasicHeaderRenderer": {"title": runs(&["Releases for you"])}},
                "contents": [{"musicTwoRowItemRenderer": {"title": runs(&["Elsewhere"]),
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREb_other",
                        "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}}}}}]}},
            {"musicCarouselShelfRenderer": {"header": {"musicCarouselShelfBasicHeaderRenderer": {"title": runs(&["Other versions"])}},
                "contents": [{"musicTwoRowItemRenderer": {"title": runs(&["Debut (Deluxe)"]),
                    "subtitle": runs(&["Album", DOT, "Band"]),
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREb_deluxe",
                        "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}}}}}]}}
        ]);
        answer(signed_in, header, sections)
    }

    #[test]
    fn fills_album_tracks_from_the_album() {
        let album = read_album(&album_answer(true), "MPREb_debut", "en").unwrap();
        assert_eq!(album.playlist_id.as_deref(), Some("OLAKalbum"));
        assert_eq!((album.count, album.saved), (4, Some(true)));
        assert!(album.needs_playlist(), "a music video, and one song short");
        let numbers: Vec<_> = album.tracks.iter().map(|t| t.track_nr).collect();
        assert_eq!(numbers, [Some(1), Some(2), Some(3)], "0 and none follow on");
        assert_eq!(album.tracks[0].artist_names(), "Band", "a row naming none");
        assert_eq!(album.tracks[1].artist_names(), "Guest");
        assert!(album.tracks.iter().all(|t| t.set_video_id.is_none()));

        let page = album.page();
        let header = page.header.as_ref().unwrap();
        assert_eq!(header.label, "EP");
        assert_eq!(header.subtitle, "Band");
        assert_eq!(header.meta, "2019 \u{2022} 3 songs \u{2022} 12 min");
        assert_eq!(header.radio_id.as_deref(), Some("RDAMPLOLAKalbum"));
        assert_eq!(header.save_id.as_deref(), Some("OLAKalbum"));
        let track = &page.header_tracks()[0];
        assert_eq!(track.album, Some(("MPREb_debut".into(), "Debut".into())));
        let cover = "https://lh3.googleusercontent.com/c=w120-h120-l80-rj";
        assert_eq!(track.thumb.as_deref(), Some(cover));
        let Some(Section::Cards { title, cards, .. }) = page.sections.get(1) else {
            panic!("expected other versions")
        };
        assert_eq!((title.as_str(), cards.len()), ("Other versions", 1));
        assert_eq!(cards[0].id, "MPREb_deluxe");

        let signed_out = read_album(&album_answer(false), "MPREb_debut", "en").unwrap();
        assert_eq!(signed_out.saved, None);

        // Localised "Other versions" shelf title still populates the section.
        let ja = album_answer(false).replace("Other versions", "他のバージョン");
        let ja_album = read_album(&ja, "MPREb_debut", "ja").unwrap();
        assert_eq!(ja_album.versions.len(), 1);
    }

    #[test]
    fn opens_an_uploaded_album_without_a_radio() {
        let id = "FEmusic_library_privately_owned_release_detailb_po_y";
        let artist = json!({"text": "The Lanterns", "navigationEndpoint": {"browseEndpoint": {
            "browseId": "FEmusic_library_privately_owned_artist_detaila_po_x",
            "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_UNKNOWN"}}}}});
        let delete = json!({"menuNavigationItemRenderer": {"navigationEndpoint": {"confirmDialogEndpoint": {"content": {
            "confirmDialogRenderer": {"confirmButton": {"buttonRenderer": {"command": {
                "musicDeletePrivatelyOwnedEntityCommand": {"entityId": "t_po_two"}}}}}}}}}});
        let mut row = album_row(
            "uuuuuuuuuuu",
            "Low Tide",
            "1",
            "MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK",
            json!({}),
        );
        let item = &mut row["musicResponsiveListItemRenderer"];
        item["playlistItemData"] = json!({"videoId": "uuuuuuuuuuu"});
        item["menu"] = json!({"menuRenderer": {"items": [delete]}});
        let body = json!({
            "header": {"musicDetailHeaderRenderer": {
                "title": runs(&["Harbour Lights"]),
                "subtitle": {"runs": [{"text": "Album"}, {"text": DOT}, artist, {"text": DOT}, {"text": "2015"}]},
                "secondSubtitle": runs(&["9 songs", DOT, "40 minutes"]),
                "menu": {"menuRenderer": {"topLevelButtons": [{"buttonRenderer": {"navigationEndpoint": {
                    "watchPlaylistEndpoint": {"playlistId": "MLPRb_po_y"}}}}]}}}},
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {"content": {
                "sectionListRenderer": {"contents": [{"musicShelfRenderer": {"contents": [row]}}]}}}}]}}
        });
        let album = read_album(&body.to_string(), id, "en").unwrap();
        assert_eq!(album.playlist_id, None, "the account's alone");
        let page = album.page();
        let header = page.header.as_ref().unwrap();
        assert!(header.radio_id.is_none() && header.save_id.is_none());
        assert_eq!(header.subtitle, "The Lanterns");
        assert!(header.meta.starts_with("2015"));
        let track = &page.header_tracks()[0];
        assert!(track.upload && track.track_nr == Some(1));
        assert_eq!(track.artist_names(), "The Lanterns");
        assert_eq!(track.upload_entity(), Some("t_po_two"), "kept to delete by");

        let mut unnamed = body;
        let subtitle = runs(&["Album", DOT, "2015"]);
        unnamed["header"]["musicDetailHeaderRenderer"]["subtitle"] = subtitle;
        let album = read_album(&unnamed.to_string(), id, "en").unwrap();
        assert!(album.artists.is_empty(), "never the year");
    }

    #[test]
    fn swaps_music_videos_for_songs_and_adds_the_rest() {
        let mut album = read_album(&album_answer(false), "MPREb_debut", "en").unwrap();
        let song = |id: &str, title: &str| Track {
            id: id.into(),
            title: title.into(),
            duration: Some(250),
            ..Default::default()
        };
        let mut video = song("vvvvvvvvvvv", "Second");
        video.video = true;
        album.adopt(vec![
            song("aaaaaaaaaaa", "First"),
            video,
            song("sssssssssss", "Second"),
            song("ddddddddddd", "Fourth"),
        ]);
        let ids: Vec<_> = album.tracks.iter().map(|t| t.id.as_str()).collect();
        let want = ["aaaaaaaaaaa", "sssssssssss", "ccccccccccc", "ddddddddddd"];
        assert_eq!(ids, want, "the video's song, then the rest");
        assert!(!album.tracks[1].video);
        assert_eq!(album.tracks[1].duration, Some(250));
        assert_eq!(album.tracks[3].track_nr, Some(4));
        assert_eq!(album.tracks[3].album_name(), "Debut");
    }

    #[test]
    fn rewrites_omv_album_row_with_consistent_mptc_credits_to_song_in_place() {
        let mut omv = album_row(
            "vvvvvvvvvvv",
            "Second",
            "1",
            "MUSIC_VIDEO_TYPE_OMV",
            json!({}),
        );
        omv["musicResponsiveListItemRenderer"]["menu"] = json!({"menuRenderer": {"items": [
            {"menuNavigationItemRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": "MPTCsssssssssss"}}}}
        ]}});
        let mut conflicting = album_row(
            "mmmmmmmmmmm",
            "Third",
            "2",
            "MUSIC_VIDEO_TYPE_OMV",
            json!({}),
        );
        conflicting["musicResponsiveListItemRenderer"]["menu"] = json!({"menuRenderer": {"items": [
            {"menuNavigationItemRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": "MPTCsssssssssss"}}}},
            {"menuNavigationItemRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": "MPTCttttttttttt"}}}}
        ]}});
        let mut same_id = album_row(
            "zzzzzzzzzzz",
            "Fourth",
            "3",
            "MUSIC_VIDEO_TYPE_OMV",
            json!({}),
        );
        same_id["musicResponsiveListItemRenderer"]["menu"] = json!({"menuRenderer": {"items": [
            {"menuNavigationItemRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": "MPTCzzzzzzzzzzz"}}}}
        ]}});
        let header = json!({"musicResponsiveHeaderRenderer": {
            "title": runs(&["Debut"]),
            "subtitle": runs(&["Album", DOT, "2024"]),
            "secondSubtitle": runs(&["3 songs"]),
            "straplineTextOne": runs(&["Band"])
        }});
        let body = answer(
            false,
            header,
            json!([{"musicShelfRenderer": {"contents": [omv, conflicting, same_id]}}]),
        );
        let album = read_album(&body, "MPREb_debut", "en").unwrap();
        assert_eq!(album.tracks[0].id, "sssssssssss");
        assert!(
            !album.tracks[0].video,
            "consistent MPTC<songId> rewrites OMV row to song"
        );
        assert_eq!(album.tracks[1].id, "mmmmmmmmmmm");
        assert!(
            album.tracks[1].video,
            "conflicting MPTC browseIds leave OMV row as video"
        );
        assert!(
            album.tracks[2].video,
            "same-ID MPTC leaves OMV row as video"
        );
    }

    #[test]
    fn heads_a_show_with_its_own_page_and_never_a_radio() {
        // A show's playlist answers with no header of its own.
        let episodes = answer(false, json!({}), shelf("", rows()));
        let show = json!({"musicResponsiveHeaderRenderer": {
            "title": runs(&["Quiet Hours"]),
            "straplineTextOne": runs(&["Harbour Radio"]),
            "description": runs(&["Late night radio stories."]),
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://i.ytimg.com/podcasts_artwork/PLquiet/a.jpg", "width": 544}]}}},
            "buttons": save_button(true)
        }});
        let show = answer(true, show, json!([]));
        let (mut page, _) = playlist_page(&episodes, "PLquiet", "en").unwrap();
        head_podcast(&mut page, Some(&show), "PLquiet");
        let header = page.header.as_ref().unwrap();
        assert_eq!(header.label, "Podcast");
        assert_eq!(header.title, "Quiet Hours");
        assert_eq!(header.subtitle, "Harbour Radio");
        assert_eq!(
            header.description.as_deref(),
            Some("Late night radio stories.")
        );
        assert!(header.thumb.is_some() && header.radio_id.is_none());
        assert_eq!(header.saved, Some(true));
        assert_eq!(header.save_id.as_deref(), Some("PLquiet"));

        let (mut page, _) = playlist_page(&episodes, "PLquiet", "en").unwrap();
        head_podcast(&mut page, None, "PLquiet");
        let header = page.header.unwrap();
        assert_eq!(header.label, "Podcast", "the playlist's header stands in");
        assert!(header.radio_id.is_none() && header.saved.is_none());
    }

    /// Signed out and read-only, a long-running public show:
    /// `cargo test --locked live_opens_a_podcast -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "asks YouTube Music"]
    async fn live_opens_a_podcast() {
        use crate::api::{Route, SearchKind, library::tests::Scratch};
        const SHOW: &str = "PLdMrbgYfVl-s16D_iT2BJCJ90pWtTO1A4";
        let dir = Scratch::new("podcast");
        let api = dir.api();

        let page = api.page(&Route::Podcast(SHOW.into()), false).await;
        let page = page.expect("the show opens");
        let header = page.header.as_ref().expect("a header");
        eprintln!("{} by {}: {}", header.title, header.subtitle, header.meta);
        assert!(header.label == "Podcast" && !header.title.is_empty() && header.thumb.is_some());
        assert!(header.radio_id.is_none());
        assert!(page.more.is_some(), "a long show loads on");
        let episodes = page.header_tracks();
        assert!(!episodes.is_empty());
        let episode = &episodes[0];
        let (title, details) = (&episode.title, &episode.episode);
        eprintln!("{title}: {details:?}, {:?} s", episode.duration);
        assert!(episodes.iter().all(Track::is_episode));
        assert!(episodes.iter().all(|e| e.show() == Some(SHOW)));
        assert!(episode.duration.is_some() && !episode.artists.is_empty());
        assert!(episode.episode.as_ref().is_some_and(|e| !e.date.is_empty()));

        // The newest episode opens as a song would.
        let visitor = api.visitor_data(true).await.expect("a visitor ID");
        let stream = crate::streams::resolve(&episode.id, &visitor, None, None).await;
        let stream = stream.expect("the episode's stream");
        let kbps = stream.bitrate_kbps.round();
        eprintln!(
            "{}: {} {kbps} kbps, {} bytes",
            episode.id, stream.mime, stream.size
        );
        assert!(stream.size > 0 && stream.duration.is_some_and(|d| d > 60.0));

        let shows = Route::Search("The Daily".into(), Some(SearchKind::Podcasts));
        let shows = api.page(&shows, false).await.expect("shows found");
        let mut cards = shows.sections.iter().flat_map(Section::cards);
        assert!(cards.any(|c| c.kind == CardKind::Podcast && c.id == SHOW));
        let found = Route::Search("The Daily".into(), Some(SearchKind::Episodes));
        let found = api.page(&found, false).await.expect("episodes found");
        let Some(Section::Tracks { tracks, .. }) = found.sections.first() else {
            panic!("episodes listed as rows")
        };
        assert!(tracks.iter().all(|t| t.show().is_some()));
    }

    #[test]
    fn makes_a_card_of_liked_music() {
        let liked = vec![row("aaaaaaaaaaa", "One", "E1"), more("N")];
        let liked = liked_card(&listing(true, runs(&["40 songs"]), "LM", liked)).unwrap();
        assert_eq!(liked.id, "LM");
        assert_eq!(liked.title, "Liked music");
        assert_eq!(liked.subtitle, "Auto playlist \u{2022} 40 songs");
        assert!(liked.thumb.is_some());

        // Trimmed `LIKED_MUSIC_CARD` omits `flexColumns` and still counts playable rows.
        let slim_rows = vec![
            json!({"musicResponsiveListItemRenderer": {"playlistItemData": {"videoId": "aaaaaaaaaaa"}}}),
            json!({"musicResponsiveListItemRenderer": {}}),
            json!({"musicResponsiveListItemRenderer": {"overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {"playNavigationEndpoint": {"watchEndpoint": {"videoId": "bbbbbbbbbbb"}}}}}}}}),
        ];
        let slim = liked_card(&listing(true, runs(&[]), "LM", slim_rows)).unwrap();
        assert_eq!(slim.subtitle, "Auto playlist \u{2022} 2 songs");
    }

    #[test]
    fn extracts_minimal_playlist_and_album_video_ids_without_titles() {
        let shelf = json!({
            "contents": [
                {"musicResponsiveListItemRenderer": {"playlistItemData": {"videoId": "vid_a000001", "playlistSetVideoId": "E1"}}},
                {"musicResponsiveListItemRenderer": {"overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {"playNavigationEndpoint": {"watchEndpoint": {"videoId": "vid_b000002"}}}}}}}},
                {"musicMultiRowListItemRenderer": {"onTap": {"watchEndpoint": {"videoId": "vid_c000003"}}}},
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "NEXT_IDS"}}}}
            ]
        });
        let list: List = serde_json::from_value(shelf).unwrap();
        let (rows, next) = list_video_ids(&list);
        assert_eq!(
            rows,
            vec![
                ("vid_a000001".into(), Some("E1".into())),
                ("vid_b000002".into(), None),
                ("vid_c000003".into(), None),
            ]
        );
        assert_eq!(next.as_deref(), Some("NEXT_IDS"));

        let album_body = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicShelfRenderer": {
                                    "contents": [
                                        {"musicResponsiveListItemRenderer": {"playlistItemData": {"videoId": "alb_trk_001"}}},
                                        {"musicResponsiveListItemRenderer": {"overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {"playNavigationEndpoint": {"watchEndpoint": {"videoId": "alb_trk_002"}}}}}}}}
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        })
        .to_string();
        assert_eq!(
            read_album_video_ids(&album_body).unwrap(),
            vec!["alb_trk_001", "alb_trk_002"]
        );
    }
}
