mod artist;
mod credits;
mod explore;
mod library;
mod next;
mod playlist;
mod replays;
mod search;
mod uploads;

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{Arc, PoisonError},
};

pub use credits::Credit;
pub(super) use explore::{Charts, Genre, MoodsCache};
pub(super) use next::{Details, TabIds, extract_tab_ids};
pub(super) use playlist::playlist_video_ids;
pub use replays::{Chapter, Markers, Replays, chapter_at};
pub use search::no_results;

use super::{
    Api, Card, CardKind, CardLayout, Header, LibraryList, LibrarySort, Lyrics, More, MoreTracks,
    Page, QueueMode, Result, Route, SHELF_SONGS, Section, Track,
    convert::{card_section, library_list, track_section},
    format::playlist_meta,
    home_feed,
    import::ImportRow,
    innertube::{ContentLocale, Query, masks},
    is_upload_page, is_video_id, lyrics,
    parse::locale::AlbumType,
};
use crate::http::FetchError;
use crate::i18n::{tr, tr_noop};

const HOME_SHELF: usize = 20;
const HOME_GENRES: usize = 12;

fn genre_section<'a>(
    title: &str,
    genres: impl Iterator<Item = &'a Genre>,
    layout: CardLayout,
) -> Option<Section> {
    card_section(title, genres.map(|g| g.card.clone()).collect(), layout)
}

fn sections_page(sections: Vec<Section>) -> Page {
    Page {
        sections,
        ..Default::default()
    }
}

/// Adds the cards after `token` to `cards`, answering the next token while
/// the list goes on; `Err` should the step fail, add nothing or point at
/// itself, as asking on would loop.
async fn more_cards(
    q: &Query,
    token: &str,
    kind: CardKind,
    cards: Option<&mut Vec<Card>>,
) -> std::result::Result<Option<String>, ()> {
    let (added, next) = (library::library_cards(q, token, kind).await)
        .map_err(|e| log::warn!("could not load more cards: {e}"))?;
    let stuck = added.is_empty() || next.as_deref() == Some(token);
    if let Some(cards) = cards {
        cards.extend(added);
    }
    match next {
        Some(_) if stuck => Err(()),
        next => Ok(next),
    }
}

/// Parses ISO-8601 datetimes (`2025-11-26T08:00:00Z`) or bare dates (`2025-11-26`) to UTC unix secs.
fn parse_publish_date(json: &str) -> Option<i64> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let text = value
        .pointer("/microformat/microformatDataRenderer/publishDate")?
        .as_str()?
        .trim();
    if let Ok(dt) = time::OffsetDateTime::parse(
        text,
        &time::format_description::well_known::Iso8601::DEFAULT,
    ) {
        return Some(dt.unix_timestamp());
    }
    let date_fmt = time::macros::format_description!("[year]-[month]-[day]");
    let date = time::Date::parse(text, date_fmt).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp())
}

impl Api {
    pub async fn page(&self, route: &Route, signed_in: bool) -> Result<Page> {
        let q = &self.query();
        match route {
            Route::Home => self.home(signed_in).await,
            Route::HomeMood(params) => self.personal_home(Some(params)).await,
            Route::Explore => self.explore().await,
            Route::Library => self.library().await,
            Route::LibraryPlaylists => {
                self.library_list_page(LibraryList::Playlists, LibrarySort::Added)
                    .await
            }
            Route::LibraryAlbums => {
                self.library_list_page(LibraryList::Albums, LibrarySort::Added)
                    .await
            }
            Route::LibraryArtists => {
                self.library_list_page(LibraryList::Artists, LibrarySort::Added)
                    .await
            }
            Route::LibrarySongs => {
                self.library_list_page(LibraryList::Songs, LibrarySort::Added)
                    .await
            }
            Route::LibraryPodcasts => {
                self.library_list_page(LibraryList::Podcasts, LibrarySort::Added)
                    .await
            }
            Route::History => history(q).await,
            Route::Downloads
            | Route::LocalFiles
            | Route::ReleaseRadar
            | Route::Replay(_)
            | Route::Folder(_)
            | Route::LocalPlaylist(_) => Err("only on this PC".into()),
            Route::Search(query, None) => search::search(q, query, &self.cache).await,
            Route::Search(query, Some(kind)) => {
                search::search_kind(q, query, *kind, &self.cache).await
            }
            Route::Uploads(list) => uploads::page(q, *list).await,
            Route::Album(id) => playlist::album(q, id).await,
            Route::Playlist(id) => {
                let (page, more) = playlist::playlist(q, id).await?;
                Ok(Page {
                    more: more.map(More::Tracks),
                    ..page
                })
            }
            Route::Podcast(id) => {
                let (page, more) = playlist::podcast(q, id).await?;
                Ok(Page {
                    more: more.map(More::Tracks),
                    ..page
                })
            }
            Route::Artist(id) if is_upload_page(id) => uploads::artist(q, id).await,
            Route::Artist(id) => artist::artist(q, id).await,
            Route::Genre(id) => explore::genre(q, id).await,
        }
    }

    /// Kept in RAM for the session and on disk for 7 days per resolved locale;
    /// failures aren't cached so the next visit retries.
    async fn genres(&self, q: &Query) -> Result<Arc<Vec<Genre>>> {
        let locale = q.resolved_locale();
        {
            let guard = self.genres.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((cached_locale, list)) = guard.as_ref()
                && *cached_locale == locale
            {
                return Ok(Arc::clone(list));
            }
        }
        let hl = locale.hl().to_owned();
        let gl = locale.gl().unwrap_or_default().to_owned();
        self.cache
            .coalesce_moods(&hl, &gl, || {
                let locale = locale.clone();
                async move {
                    let moods = Arc::clone(&self.moods);
                    let disk_locale = locale.clone();
                    if let Ok(Some(cached)) =
                        tokio::task::spawn_blocking(move || moods.load(&disk_locale)).await
                    {
                        let cached = Arc::new(cached);
                        *self.genres.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some((locale, Arc::clone(&cached)));
                        return Ok(cached);
                    }
                    let q = q.clone().locale(locale.clone());
                    let fetched = Arc::new(explore::genres(&q).await?);
                    *self.genres.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((locale.clone(), Arc::clone(&fetched)));
                    let moods = Arc::clone(&self.moods);
                    let to_save = Arc::clone(&fetched);
                    tokio::task::spawn_blocking(move || moods.save(&locale, &to_save));
                    Ok(fetched)
                }
            })
            .await
    }

    /// The personal feed signed in (the app picks a stand-in should it fail),
    /// else the charts.
    async fn home(&self, signed_in: bool) -> Result<Page> {
        if signed_in {
            return self.personal_home(None).await;
        }
        self.public_home(&self.query()).await
    }

    /// The personal feed, or one mood chip's by its `params`.
    async fn personal_home(&self, params: Option<&str>) -> Result<Page> {
        let q = self.user_query().pinned();
        let prefetch = Some(&*self.home_prefetch);
        let (mut feed, mut sections, chips) = home_feed::Feed::first(&q, params, prefetch).await?;
        while sections.is_empty() && !feed.done() {
            sections = feed.next_step(&q, prefetch, true).await?;
        }
        if sections.is_empty() {
            return Err("the personal home feed was empty".into());
        }
        Ok(Page {
            header: None,
            sections,
            more: (!feed.done()).then_some(More::Shelves(feed)),
            chips,
            ..Default::default()
        })
    }

    /// Single-wave signed-out Home via masked `FEmusic_explore` + `FEmusic_charts`,
    /// falling back lazily per shelf only when Explore omits one.
    async fn public_home(&self, q: &Query) -> Result<Page> {
        let q = &q.pinned();
        let locale = q.resolved_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        let (feed_res, charts_res) = tokio::join!(
            explore::explore_feed(q),
            self.cache.coalesce_charts(hl, gl, || explore::charts(q))
        );
        let feed = feed_res.unwrap_or_default();
        let charts = charts_res?;

        let trending_fallback = async {
            if !feed.trending.is_empty() {
                return feed.trending;
            }
            match &charts.trending_playlist {
                Some(id) => playlist::all_tracks(q, id, SHELF_SONGS)
                    .await
                    .unwrap_or_default(),
                None => charts.trending,
            }
        };
        let albums_fallback = async {
            if !feed.albums.is_empty() {
                return feed.albums;
            }
            explore::new_release_albums(q, HOME_SHELF)
                .await
                .unwrap_or_default()
        };
        let genres_fallback = async {
            if !feed.genres.is_empty() {
                return feed.genres;
            }
            self.genres(q)
                .await
                .map(|g| g.iter().map(|g| g.card.clone()).collect())
                .unwrap_or_default()
        };

        let (trending, mut albums, mut genres) =
            tokio::join!(trending_fallback, albums_fallback, genres_fallback);
        albums.truncate(HOME_SHELF);
        genres.truncate(HOME_GENRES);
        let mut artists = charts.artists;
        artists.truncate(HOME_SHELF);

        let sections = [
            track_section(
                tr!("Trending"),
                trending.into_iter().take(SHELF_SONGS).collect(),
                QueueMode::Section,
            ),
            card_section(tr!("New releases"), albums, CardLayout::Carousel),
            card_section(tr!("Top artists"), artists, CardLayout::Carousel),
            card_section(tr!("Browse moods & genres"), genres, CardLayout::Chips),
        ];
        Ok(sections_page(sections.into_iter().flatten().collect()))
    }

    async fn explore(&self) -> Result<Page> {
        let q = &self.query();
        let (genres, new_albums, new_videos) = tokio::join!(
            self.genres(q),
            explore::new_albums(q),
            explore::new_videos(q)
        );
        let genres = genres?;
        let sections = [
            genre_section(
                tr!("Moods & moments"),
                genres.iter().filter(|g| g.mood),
                CardLayout::Tiles,
            ),
            genre_section(
                tr!("Genres"),
                genres.iter().filter(|g| !g.mood),
                CardLayout::Tiles,
            ),
            card_section(
                tr!("New albums & singles"),
                new_albums.unwrap_or_default(),
                CardLayout::Grid,
            ),
            track_section(
                tr!("New music videos"),
                new_videos.unwrap_or_default(),
                QueueMode::Radio,
            ),
        ];
        Ok(sections_page(sections.into_iter().flatten().collect()))
    }

    async fn library(&self) -> Result<Page> {
        self.library_with_sorts(&HashMap::new()).await
    }

    /// Fetches Library with per-section sort orders, including podcasts.
    pub async fn library_with_sorts(
        &self,
        sorts: &HashMap<LibraryList, LibrarySort>,
    ) -> Result<Page> {
        self.library_with_sorts_opts(sorts, true).await
    }

    /// Fetches Library with per-section sort orders, skipping the podcasts browse when hidden.
    pub async fn library_with_sorts_opts(
        &self,
        sorts: &HashMap<LibraryList, LibrarySort>,
        include_podcasts: bool,
    ) -> Result<Page> {
        let q = &self.query();
        let sort = |list: LibraryList| sorts.get(&list).copied().unwrap_or_default();
        let albums_tok = LibraryList::Albums.token(sort(LibraryList::Albums));
        let artists_tok = LibraryList::Artists.token(sort(LibraryList::Artists));
        let podcasts_tok = LibraryList::Podcasts.token(sort(LibraryList::Podcasts));
        let podcasts_fut = async {
            if include_podcasts {
                library::library_cards(q, &podcasts_tok, CardKind::Podcast).await
            } else {
                Ok((Vec::new(), None))
            }
        };
        let (playlist_cards, albums, artists, podcasts) = tokio::join!(
            playlist::library_playlists(q),
            library::library_cards(q, &albums_tok, CardKind::Album),
            library::library_cards(q, &artists_tok, CardKind::Artist),
            podcasts_fut,
        );
        let mut sections: Vec<Section> =
            card_section(tr!("Playlists"), playlist_cards?, CardLayout::Grid)
                .into_iter()
                .collect();
        let lists = [
            (CardKind::Album, tr!("Albums"), albums),
            (CardKind::Artist, tr!("Artists"), artists),
            (CardKind::Podcast, tr!("Podcasts"), podcasts),
        ];
        let mut rest = Vec::new();
        for (kind, title, list) in lists {
            let (cards, next) = list.unwrap_or_default();
            // No point fetching more of a list that isn't on the page.
            if let Some(next) = next.filter(|_| !cards.is_empty()) {
                rest.push((kind, next));
            }
            sections.extend(card_section(title, cards, CardLayout::Grid));
        }
        Ok(Page {
            sections,
            albums_cut_short: rest.first().is_some_and(|(k, _)| *k == CardKind::Album),
            more: (!rest.is_empty()).then_some(More::Library(rest)),
            ..Default::default()
        })
    }

    /// Loads one dedicated Library subpage (`Playlists`, `Albums`, `Artists`, `Songs`, `Podcasts`).
    pub async fn library_list_page(&self, list: LibraryList, sort: LibrarySort) -> Result<Page> {
        let q = &self.query();
        let header = Header {
            label: tr!("Library").to_owned(),
            title: list.title().to_owned(),
            ..Default::default()
        };
        let kind = match list {
            LibraryList::Playlists => {
                let (cards, next) = playlist::library_playlists_page(q).await?;
                let more = next
                    .filter(|_| !cards.is_empty())
                    .map(|tok| More::Cards(tok, CardKind::Playlist));
                return Ok(Page {
                    header: Some(header),
                    sections: Vec::from_iter(card_section("", cards, CardLayout::Grid)),
                    more,
                    ..Default::default()
                });
            }
            LibraryList::Songs => {
                let (tracks, token) = library::library_songs(q, sort).await?;
                let mut seen = HashSet::new();
                let tracks = playlist::keep_entries(playlist::unseen(&mut seen, tracks), false);
                let header = Header {
                    meta: playlist_meta(None, &tracks, token.is_none()),
                    ..header
                };
                let more = token.map(|token| More::Tracks(MoreTracks::new(token, None, seen)));
                return Ok(Page {
                    header: Some(header),
                    sections: Vec::from_iter(track_section("", tracks, QueueMode::Section)),
                    more,
                    ..Default::default()
                });
            }
            LibraryList::Albums => CardKind::Album,
            LibraryList::Artists => CardKind::Artist,
            LibraryList::Podcasts => CardKind::Podcast,
        };
        let token = list.token(sort);
        let (cards, next) = library::library_cards(q, &token, kind).await?;
        let more = next
            .filter(|_| !cards.is_empty())
            .map(|tok| More::Cards(tok, kind));
        let cut_short = list == LibraryList::Albums && more.is_some();
        Ok(Page {
            header: Some(header),
            sections: Vec::from_iter(card_section("", cards, CardLayout::Grid)),
            more,
            albums_cut_short: cut_short,
            ..Default::default()
        })
    }

    /// Liked music followed by the saved playlists, for the sidebar.
    pub async fn library_playlists(&self) -> Result<Vec<Card>> {
        playlist::library_playlists(&self.query()).await
    }

    /// Artist channel IDs and raw names across Library > Songs, using the stripped mask.
    pub async fn library_song_artists(&self) -> Result<(HashSet<String>, HashSet<String>)> {
        library::library_song_artists(&self.query()).await
    }

    /// Fetches the next step of `page.more`, leaving `more` set while another
    /// follows; keeps what arrived on a failure, and says whether all came.
    pub async fn complete(&self, mut page: Page) -> (Page, bool) {
        let q = &self.query();
        let mut whole = true;
        match page.more.take() {
            None => {}
            // `PLAYLIST_STEP` songs a step, any rest left for the next.
            Some(More::Tracks(rest)) => {
                let count = rest.count;
                let own = page.header.as_ref().is_some_and(|h| h.editable);
                let tracks_now = page.header_tracks();
                let shown = tracks_now.len();
                let include_delete_menu = tracks_now.iter().any(|t| t.upload);
                let (extra, next, all) =
                    playlist::playlist_rest(q, &self.cache, rest, shown, own, include_delete_menu)
                        .await;
                whole = all;
                if let Some(Section::Tracks { tracks, .. }) = page.sections.first_mut() {
                    tracks.extend(extra);
                }
                page.more = next.map(More::Tracks);
                let meta = playlist_meta(count, page.header_tracks(), whole && page.more.is_none());
                if let Some(header) = &mut page.header {
                    header.meta = meta;
                }
            }
            // A page at a time: songs as their rows near the end, cards at once.
            Some(More::Search(token)) => {
                let Some(section) = page.sections.first_mut() else {
                    return (page, whole);
                };
                match search::search_more(q, &token, section).await {
                    Ok(next) => page.more = next.map(More::Search),
                    Err(e) => {
                        log::warn!("could not load more search results: {e}");
                        whole = false;
                        // Songs retry as rows near the end; cards would loop.
                        if let Section::Tracks { .. } = section {
                            page.more = Some(More::Search(token));
                        }
                    }
                }
            }
            Some(More::SearchShelves(query)) => {
                let extra = search::remaining_shelves(q, &query, &self.cache).await;
                page.sections.extend(extra);
            }
            Some(More::Shelves(mut feed)) => {
                match feed
                    .next_step(&self.user_query(), Some(&self.home_prefetch), false)
                    .await
                {
                    Ok(more) => page.sections.extend(more),
                    Err(e) => {
                        log::warn!("could not load more of the home feed: {e}");
                        whole = false;
                        page.sections.extend(feed.release());
                    }
                }
                if !feed.done() {
                    page.more = Some(More::Shelves(feed));
                }
            }
            // One page of the first list per step, so leaving Library stops it.
            Some(More::Library(mut rest)) => {
                if let Some((kind, token)) = rest.first_mut() {
                    let cards = library_list(&mut page.sections, *kind);
                    match more_cards(q, token, *kind, cards).await {
                        Ok(Some(next)) => *token = next,
                        Ok(None) => {
                            if *kind == CardKind::Album {
                                page.albums_cut_short = false;
                            }
                            rest.remove(0);
                        }
                        Err(()) => {
                            whole = false;
                            rest.clear();
                        }
                    }
                }
                page.more = (!rest.is_empty()).then_some(More::Library(rest));
            }
            Some(More::Cards(token, kind)) => {
                let cards = match page.sections.first_mut() {
                    Some(Section::Cards { cards, .. }) => Some(cards),
                    _ => None,
                };
                match more_cards(q, &token, kind, cards).await {
                    Ok(Some(next)) => page.more = Some(More::Cards(next, kind)),
                    Ok(None) => {
                        if kind == CardKind::Album {
                            page.albums_cut_short = false;
                        }
                    }
                    Err(()) => whole = false,
                }
            }
        }
        (page, whole)
    }

    /// Tracks of an album, playlist or artist, for playing a card directly.
    pub async fn card_tracks(&self, kind: CardKind, id: &str) -> Result<Vec<Track>> {
        match kind {
            // `header_tracks`, taken rather than cloned.
            CardKind::Album => Ok(playlist::album(&self.query(), id)
                .await?
                .into_header_tracks()),
            CardKind::Playlist => self.playlist_tracks(id).await,
            // Load every batch of an uploaded artist's songs so Play queues all of them.
            CardKind::Artist if is_upload_page(id) => {
                let mut page = uploads::artist(&self.query(), id).await?;
                while page.more.is_some() {
                    let (next, whole) = self.complete(page).await;
                    page = next;
                    if !whole {
                        break;
                    }
                }
                Ok(page.into_header_tracks())
            }
            // Top songs only, skipping the page's discography request.
            CardKind::Artist => artist::top_songs(&self.query(), id).await,
            // A show plays from its page, and its hundreds of hour-long
            // episodes are never downloaded at a click.
            CardKind::Genre | CardKind::Song | CardKind::Podcast => Ok(Vec::new()),
        }
    }

    /// A playlist as its owner sees it, an endless mix up to `PLAYLIST_LIMIT`.
    pub async fn playlist_tracks(&self, id: &str) -> Result<Vec<Track>> {
        playlist::playlist_tracks(&self.query(), id).await
    }

    /// Every song of a playlist, as its owner sees it, or an error.
    pub async fn whole_playlist(&self, id: &str) -> Result<Vec<Track>> {
        playlist::whole_playlist(&self.query(), id).await
    }

    /// The releases an artist's page shows, with their release kind, in one signed-out request.
    pub async fn latest_releases(
        &self,
        artist_id: &str,
    ) -> std::result::Result<Vec<(Card, AlbumType)>, FetchError> {
        artist::releases(&self.query(), artist_id).await
    }

    /// A video's publish timestamp (UTC unix seconds) from masked English `player` microformat.
    pub async fn publish_date(
        &self,
        video_id: &str,
    ) -> std::result::Result<Option<i64>, FetchError> {
        let id = super::video_id(video_id).map_err(|message| FetchError {
            message,
            offline: false,
            lasting: true,
        })?;
        let json = self
            .query()
            .without_visitor()
            .field_mask(masks::PUBLISH_DATE)
            .locale(ContentLocale::ENGLISH)
            .post("player", serde_json::json!({ "videoId": id }))
            .await?;
        Ok(parse_publish_date(&json))
    }

    /// Minimal album video IDs (signed out) for Release Radar release-date lookups.
    pub async fn album_video_ids(&self, id: &str) -> std::result::Result<Vec<String>, FetchError> {
        playlist::album_video_ids(&self.query(), id).await
    }

    /// Credits sections for a song (`MPTC` browse); empty when YouTube has none.
    pub async fn credits(&self, video_id: &str) -> Result<Vec<Credit>> {
        let q = self.query().pinned();
        let locale = q.resolved_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        if let Some(cached) = self.cache.credits(hl, gl, video_id) {
            return Ok(cached);
        }
        self.cache
            .coalesce_credits(hl, gl, video_id, || credits::credits(&q, video_id))
            .await
    }

    /// Other song and video takes of `track`, filtered by work title and artist.
    pub async fn other_versions(&self, track: &Track) -> Result<Vec<Track>> {
        search::other_versions(&self.query(), track, &self.cache, false).await
    }

    pub async fn radio(&self, radio_id: &str) -> Result<Vec<Track>> {
        let q = self.query().pinned();
        let locale = q.resolved_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        let signed_in = self.tube.has_login();
        self.cache
            .coalesce_playlist_radio(signed_in, hl, gl, radio_id, || next::radio(&q, radio_id))
            .await
    }

    // starts a song's radio on the song itself and caches its Lyrics and Related tab IDs when harvested
    pub async fn track_radio(&self, video_id: &str) -> Result<Vec<Track>> {
        let q = self.query().pinned();
        let locale = q.resolved_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        self.cache
            .coalesce_radio(hl, gl, video_id, || next::track_radio(&q, video_id))
            .await
    }

    /// A music video's song, by title and artists; uploads (slowed edits and
    /// the like) have none.
    pub async fn song_version(&self, video: &Track) -> Result<Option<Track>> {
        search::song_version(&self.query(), video, &self.cache, false).await
    }

    /// One search for `rows`, which share a title and artist, and the song
    /// each matches, if any.
    pub async fn find_songs(&self, rows: &[ImportRow]) -> Result<Vec<Option<Track>>> {
        let Some(first) = rows.first() else {
            return Ok(Vec::new());
        };
        let songs = search::songs(&self.query(), &first.query(), &self.cache, true).await?;
        Ok(rows.iter().map(|row| row.song(&songs).cloned()).collect())
    }

    async fn resolve_lyrics_browse_id(&self, q: &Query, video_id: &str) -> Result<Option<String>> {
        if let Some(cached) = self.cache.lyrics_browse_id(video_id) {
            return Ok(cached);
        }
        if let Some((lyrics_id, _)) = self.cache.join_rating_tab_ids(video_id).await {
            return Ok(lyrics_id);
        }
        Ok(self.tab_ids(q, video_id).await?.0)
    }

    /// Both tabs' IDs from one `/next`, shared by Lyrics and Related.
    async fn tab_ids(&self, q: &Query, video_id: &str) -> Result<TabIds> {
        self.cache
            .coalesce_tab_ids(video_id, || next::tab_ids(q, video_id))
            .await
    }

    /// The song's Related tab: songs, playlists and artists like it; none when it has no tab.
    pub async fn related(&self, video_id: &str) -> Result<Vec<Section>> {
        let id = super::video_id(video_id)?;
        let q = self.query().pinned();
        let locale = q.resolved_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        match self.resolve_related_browse_id(&q, id).await? {
            Some(related_id) => {
                self.cache
                    .coalesce_related(hl, gl, &related_id, || next::related(&q, &related_id))
                    .await
            }
            None => Ok(Vec::new()),
        }
    }

    /// Usually harvested by the rating's `/next`, so only asked for on its own when missed.
    async fn resolve_related_browse_id(&self, q: &Query, id: &str) -> Result<Option<String>> {
        if let Some(cached) = self.cache.related_browse_id(id) {
            return Ok(cached);
        }
        if let Some((_, related_id)) = self.cache.join_rating_tab_ids(id).await {
            return Ok(related_id);
        }
        Ok(self.tab_ids(q, id).await?.1)
    }

    async fn fetch_android_lyrics(&self, browse_id: &str) -> Result<lyrics::AndroidLyricsOutcome> {
        if let Some(cached) = self.cache.timed_lyrics(browse_id) {
            return Ok(lyrics::AndroidLyricsOutcome::Resolved(cached.map(Box::new)));
        }
        self.cache
            .coalesce_android_lyrics(browse_id, || lyrics::fetch_android(browse_id))
            .await
    }

    /// YouTube's timed or plain lyrics in one Android pass, falling back to web only if unresolved.
    async fn youtube_lyrics(&self, q: &Query, lyrics_id: Option<String>) -> Result<Option<Lyrics>> {
        let Some(lyrics_id) = lyrics_id else {
            return Ok(None);
        };
        match self.fetch_android_lyrics(&lyrics_id).await {
            Ok(lyrics::AndroidLyricsOutcome::Resolved(lyrics)) => {
                return Ok(lyrics.map(|l| *l));
            }
            Ok(lyrics::AndroidLyricsOutcome::Unresolved) => {
                log::debug!("timed lyrics came in an unknown shape");
            }
            Err(e) => log::debug!("timed lyrics failed: {e}"),
        }
        let plain = self
            .cache
            .coalesce_plain_lyrics(&lyrics_id, || next::lyrics(q, &lyrics_id))
            .await?;
        Ok(plain.map(|(body, footer)| Lyrics::plain(&body, footer)))
    }

    async fn cached_captions(&self, video_id: &str) -> Option<Option<Lyrics>> {
        self.cache
            .coalesce_captions(video_id, || lyrics::captions::fetch(self, video_id))
            .await
    }

    /// Fetches lyrics for `track`, reusing any already-fetched `existing` providers without re-querying them.
    pub async fn lyrics_with_existing(
        &self,
        track: &Track,
        existing: Vec<Lyrics>,
        excluding: &HashSet<lyrics::Source>,
    ) -> Result<lyrics::Found> {
        // A local file's name never leaves the PC, nor an upload's YouTube,
        // and an episode has no lyrics to find.
        if !is_video_id(&track.id) || track.upload || track.is_episode() {
            return Ok(lyrics::Found::default());
        }
        let q = &self.query();
        let known_duration = track.duration.or_else(|| self.cache.duration(&track.id));
        // Only other sites need the length, and a music video never asks them.
        if known_duration.is_some() || track.video {
            let owned;
            let track = if track.duration.is_none() && known_duration.is_some() {
                owned = Track {
                    duration: known_duration,
                    ..track.clone()
                };
                &owned
            } else {
                track
            };
            let own = async {
                let id = self.resolve_lyrics_browse_id(q, &track.id).await?;
                self.youtube_lyrics(q, id).await
            };
            return lyrics::find_with_existing(
                track,
                own,
                || self.cached_captions(&track.id),
                existing,
                excluding,
            )
            .await;
        }
        // Home's rows lack duration, so ask `/next` for length plus both tab IDs first.
        let details = self
            .cache
            .coalesce_length(&track.id, || next::lyrics_and_length(q, &track.id))
            .await?;
        let track = Track {
            duration: details.duration,
            ..track.clone()
        };
        let own = self.youtube_lyrics(q, details.lyrics_id);
        lyrics::find_with_existing(
            &track,
            own,
            || self.cached_captions(&track.id),
            existing,
            excluding,
        )
        .await
    }

    /// Where a song is sung, by YouTube's timed lyrics; never the hub, so a
    /// song merely played starts no pass check.
    pub async fn sung(&self, id: &str) -> Result<Option<Vec<Range<f64>>>> {
        let q = &self.query();
        let Some(lyrics_id) = self.resolve_lyrics_browse_id(q, id).await? else {
            return Ok(None);
        };
        match self.fetch_android_lyrics(&lyrics_id).await? {
            lyrics::AndroidLyricsOutcome::Resolved(lyrics) => {
                Ok(lyrics.as_deref().and_then(Lyrics::sung))
            }
            lyrics::AndroidLyricsOutcome::Unresolved => Ok(None),
        }
    }

    /// Whether YouTube Music labels the song AI.
    pub async fn ai_labelled(&self, id: &str) -> Result<bool> {
        let id = super::video_id(id)?;
        self.cache
            .coalesce_ai_tag(id, || lyrics::ai_labelled(id))
            .await
    }

    /// Replays heat map, with chapter markers included only when requested.
    pub async fn markers_for(&self, id: &str, include_chapters: bool) -> Result<Markers> {
        let id = super::video_id(id)?;
        let q = self.query();
        self.cache
            .coalesce_markers(id, include_chapters, || {
                replays::markers(&q, id, include_chapters)
            })
            .await
    }

    /// Synchronous cache check for autocomplete suggestions before the debounce timer fires.
    pub fn peek_suggestions(&self, query: &str) -> Option<Vec<String>> {
        if query.trim().is_empty() {
            return None;
        }
        let locale = self.tube.current_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        self.cache.suggestions(hl, gl, query)
    }

    pub async fn suggestions(&self, query: &str) -> Vec<String> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let q = self.query().pinned();
        let locale = q.resolved_locale();
        let hl = locale.hl();
        let gl = locale.gl().unwrap_or_default();
        if let Some(cached) = self.cache.suggestions(hl, gl, query) {
            return cached;
        }
        self.cache
            .coalesce_suggestions(hl, gl, query, || next::suggestions(&q, query))
            .await
    }

    /// Resolves portrait URLs for artist channel IDs, bounded to 4 concurrent fetches.
    /// Returns `(found_urls, confirmed_missing)`; transient errors stay unconfirmed.
    pub async fn artist_thumbnails(
        &self,
        ids: &[String],
        allow_network: bool,
    ) -> (HashMap<String, String>, HashSet<String>) {
        let mut found = HashMap::new();
        let mut missing = HashSet::new();
        let mut uncached = Vec::new();
        let mut seen = HashSet::with_capacity(ids.len());
        let generation = self.cache.generation();

        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            match self.cache.artist_thumbnail(id) {
                Some(Some(url)) => {
                    found.insert(id.clone(), url);
                }
                Some(None) => {
                    missing.insert(id.clone());
                }
                None => uncached.push(id.clone()),
            }
        }

        // Each probe reads and parses a kept page, so all run off the async workers.
        let probed: Vec<(String, Option<String>)> = if uncached.is_empty() {
            Vec::new()
        } else {
            let ids = uncached.clone();
            let probe = tokio::task::spawn_blocking(move || {
                (ids.into_iter())
                    .map(|id| {
                        let url =
                            crate::settings::cached_header_thumbnail(&Route::Artist(id.clone()));
                        (id, url)
                    })
                    .collect()
            });
            // A failed probe falls back to the network rather than dropping these artists.
            match probe.await {
                Ok(probed) => probed,
                Err(_) => uncached.into_iter().map(|id| (id, None)).collect(),
            }
        };
        let mut pending = Vec::new();
        for (id, url) in probed {
            match url {
                Some(url) => {
                    self.cache
                        .store_artist_thumbnail(&id, Some(url.clone()), generation);
                    found.insert(id, url);
                }
                None if allow_network => pending.push(id),
                None => {}
            }
        }

        if !pending.is_empty() {
            let sem = Arc::new(tokio::sync::Semaphore::new(4));
            let mut set = tokio::task::JoinSet::new();
            let q = self.query().pinned();
            for id in pending {
                let permit_sem = Arc::clone(&sem);
                let cache = Arc::clone(&self.cache);
                let q = q.clone();
                set.spawn(async move {
                    let Ok(_permit) = permit_sem.acquire_owned().await else {
                        return (id, None);
                    };
                    let res = cache
                        .coalesce_artist_thumbnail(&id, || artist::fetch_artist_thumbnail(&q, &id))
                        .await;
                    (id, res.ok())
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((id, Some((_, thumb)))) = joined {
                    match thumb {
                        Some(url) => {
                            found.insert(id, url);
                        }
                        None => {
                            missing.insert(id);
                        }
                    }
                }
            }
        }

        (found, missing)
    }
}

/// The account's history, newest first, so other devices' plays show too.
// shortcut: the first page only; follow its continuation if people scroll past it.
async fn history(q: &Query) -> Result<Page> {
    let tracks = library::history(q).await?;
    let Some(section) = track_section("", tracks, QueueMode::Section) else {
        return Err(tr_noop!("Songs you play will show up here.").into());
    };
    Ok(Page {
        header: Some(Header {
            label: tr!("Recently played").to_owned(),
            title: tr!("History").to_owned(),
            // No count: the first page's isn't the whole history's.
            ..Default::default()
        }),
        sections: vec![section],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_datetime_and_bare_date_publish_dates() {
        let dt =
            r#"{"microformat":{"microformatDataRenderer":{"publishDate":"2025-11-26T08:00:00Z"}}}"#;
        assert_eq!(parse_publish_date(dt), Some(1_764_144_000));
        let day = r#"{"microformat":{"microformatDataRenderer":{"publishDate":"2025-11-26"}}}"#;
        assert_eq!(parse_publish_date(day), Some(1_764_115_200));
        assert_eq!(parse_publish_date("{}"), None);
    }
}
