//! Release Radar's page: shows saved releases at once, then reads due artists
//! in chunks with real publish dates and saves the radar for that account.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::app::{App, browse::page::any_credit_run};
use crate::{
    api::{
        self, AlbumType, ArtistRef, Card, CardKind, LibraryList, LibrarySort, More, Page, Route,
        Section, Track,
    },
    http::FetchError,
    i18n::{self, tr},
    settings::{Blocked, Radar, Replay},
};

/// Artists' pages asked for together.
const READS_AT_ONCE: usize = 3;
/// Replay artists considered beside subscriptions and recent history.
const REPLAY_ARTISTS: usize = 300;
/// Minimum wait between automatic Release Radar refreshes when subscriptions haven't changed.
const RADAR_COOLDOWN: Duration = Duration::from_secs(3_600);
/// Per-refresh cap on shared collaborator album and track date lookups.
const DATE_CACHE_LIMIT: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
struct AlbumDate {
    last_date: u64,
    /// Set only when distinct from the last track so first reads skip re-browsing the album.
    first_track: Option<String>,
}

/// Extracts an HTTP status code from InnerTube or reqwest error messages.
fn http_status_code(message: &str) -> Option<u16> {
    if let Some(rest) = message.split("YouTube answered ").nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3 {
            return digits.parse().ok();
        }
    }
    if let Some(rest) = message.split("error (").nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3 {
            return digits.parse().ok();
        }
    }
    None
}

/// True when an offline error, HTTP 429 or 5xx should halt the radar pass and keep artists due.
fn stops_radar_refresh(error: &FetchError) -> bool {
    error.offline
        || http_status_code(&error.message)
            .is_some_and(|code| code == 429 || (500..600).contains(&code))
}

type InflightMap<V> = Mutex<HashMap<String, watch::Receiver<Option<Result<V, FetchError>>>>>;

/// Coalesces and caches per-refresh lookups so collaborator artists share album and track dates.
struct CoalescedCache<V> {
    limit: usize,
    done: Mutex<HashMap<String, V>>,
    inflight: InflightMap<V>,
}

impl<V: Clone> CoalescedCache<V> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            done: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    async fn get_or_fetch<F, Fut>(&self, key: &str, mut fetch: F) -> Result<V, FetchError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<V, FetchError>>,
    {
        loop {
            if let Some(hit) = self
                .done
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key)
                .cloned()
            {
                return Ok(hit);
            }
            enum Role<V> {
                Leader(watch::Sender<Option<Result<V, FetchError>>>),
                Follower(watch::Receiver<Option<Result<V, FetchError>>>),
            }
            let role = {
                let mut map = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(rx) = map.get(key) {
                    Role::Follower(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    map.insert(key.to_owned(), rx);
                    Role::Leader(tx)
                }
            };
            match role {
                Role::Follower(mut rx) => {
                    if let Ok(val) = rx.wait_for(Option::is_some).await
                        && let Some(res) = (*val).clone()
                    {
                        return res;
                    }
                }
                Role::Leader(tx) => {
                    struct Cleanup<'a, V> {
                        map: &'a InflightMap<V>,
                        key: Option<String>,
                    }
                    impl<V> Drop for Cleanup<'_, V> {
                        fn drop(&mut self) {
                            if let Some(key) = self.key.take() {
                                self.map
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .remove(&key);
                            }
                        }
                    }
                    let mut cleanup = Cleanup {
                        map: &self.inflight,
                        key: Some(key.to_owned()),
                    };
                    let res = fetch().await;
                    if let Ok(ref value) = res {
                        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
                        if done.len() < self.limit || done.contains_key(key) {
                            done.insert(key.to_owned(), value.clone());
                        }
                    }
                    if let Some(k) = cleanup.key.take() {
                        self.inflight
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&k);
                    }
                    let _ = tx.send(Some(res.clone()));
                    return res;
                }
            }
        }
    }
}

/// Shared caches for one Release Radar pass so collaborator artists reuse album and track dates.
struct AlbumDateCache {
    albums: CoalescedCache<Option<AlbumDate>>,
    first_tracks: CoalescedCache<Option<u64>>,
}

impl AlbumDateCache {
    fn new() -> Self {
        Self {
            albums: CoalescedCache::new(DATE_CACHE_LIMIT),
            first_tracks: CoalescedCache::new(DATE_CACHE_LIMIT),
        }
    }
}

fn empty() -> &'static str {
    tr!("No new releases from the artists you follow yet.")
}

fn now() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0)
}

fn artist_blocked(blocked: &Blocked, id: Option<&str>, name: &str) -> bool {
    let track = Track {
        artists: vec![ArtistRef {
            id: id.map(str::to_owned),
            name: name.to_owned(),
        }],
        ..Default::default()
    };
    blocked.has(&track)
}

fn is_year(text: &str) -> bool {
    let body = text.trim();
    let body = body
        .strip_suffix('年')
        .or_else(|| body.strip_suffix('년'))
        .unwrap_or(body);
    body.len() == 4 && body.bytes().all(|b| b.is_ascii_digit())
}

fn release_artist(subtitle: &str) -> &str {
    const DOT: &str = " \u{2022} ";
    let Some((_, rest)) = subtitle.split_once(DOT) else {
        return "";
    };
    match rest.rsplit_once(DOT) {
        Some((artist, tail)) if is_year(tail) => artist,
        None if is_year(rest) => "",
        _ => rest,
    }
}

fn release_blocked(card: &Card, blocked: &Blocked) -> bool {
    let artist = release_artist(&card.subtitle).trim();
    if artist.is_empty() {
        return false;
    }
    artist_blocked(blocked, None, artist)
        || any_credit_run(artist, |part| artist_blocked(blocked, None, part))
}

/// Drops blocked artists' release cards from `radar`'s page, returning `None` if nothing stays.
fn radar_page(radar: &Radar, blocked: &Blocked) -> Option<Page> {
    let mut page = radar.page()?;
    for section in &mut page.sections {
        if let Section::Cards { cards, .. } = section {
            cards.retain(|card| !release_blocked(card, blocked));
        }
    }
    page.sections.retain(|s| !s.is_empty());
    (!page.sections.is_empty()).then_some(page)
}

/// An album's publish date from its last track, also checking its first track on a
/// first read when the last track predates the 60-day window (deluxe editions).
async fn release_date<F, Fut>(
    album: AlbumDate,
    first_read_at: Option<u64>,
    first_date: F,
) -> Result<u64, FetchError>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<Option<u64>, FetchError>>,
{
    if let Some(now) = first_read_at
        && Radar::is_before_window(album.last_date, now)
        && let Some(first) = album.first_track
    {
        match first_date(first).await {
            Ok(Some(date)) => return Ok(album.last_date.max(date)),
            Err(e) if stops_radar_refresh(&e) => return Err(e),
            _ => {}
        }
    }
    Ok(album.last_date)
}

async fn fetch_album_date(api: &api::Api, album_id: &str) -> Result<Option<AlbumDate>, FetchError> {
    let ids = match api.album_video_ids(album_id).await {
        Ok(ids) => ids,
        Err(e) if stops_radar_refresh(&e) => return Err(e),
        Err(_) => return Ok(None),
    };
    let Some(last) = ids.last() else {
        return Ok(None);
    };
    let Some(ts) = api.publish_date(last).await? else {
        return Ok(None);
    };
    let Ok(last_date) = u64::try_from(ts) else {
        return Ok(None);
    };
    let first_track = ids.first().filter(|first| *first != last).cloned();
    Ok(Some(AlbumDate {
        last_date,
        first_track,
    }))
}

async fn fetch_release_date(
    api: &api::Api,
    album_id: &str,
    first_read_at: Option<u64>,
    cache: &AlbumDateCache,
) -> Result<Option<u64>, FetchError> {
    let Some(album) = cache
        .albums
        .get_or_fetch(album_id, || fetch_album_date(api, album_id))
        .await?
    else {
        return Ok(None);
    };
    release_date(album, first_read_at, |first| async move {
        cache
            .first_tracks
            .get_or_fetch(&first, || async {
                let ts = api.publish_date(&first).await?;
                Ok(ts.and_then(|v| u64::try_from(v).ok()))
            })
            .await
    })
    .await
    .map(Some)
}

/// Dates one release kind's unseen albums newest-first, stopping after two before the 60-day window.
async fn date_release_group(
    api: api::Api,
    album_ids: Vec<String>,
    first_read_at: Option<u64>,
    now: u64,
    cache: Arc<AlbumDateCache>,
) -> Result<HashMap<String, u64>, FetchError> {
    let mut published = HashMap::new();
    let mut past = 0u8;
    for album_id in album_ids {
        if past >= 2 {
            break;
        }
        match fetch_release_date(&api, &album_id, first_read_at, &cache).await {
            Ok(Some(date)) => {
                published.insert(album_id, date);
                if Radar::is_before_window(date, now) {
                    past += 1;
                } else {
                    past = 0;
                }
            }
            Ok(None) => past = 0,
            Err(e) if stops_radar_refresh(&e) => return Err(e),
            Err(e) => {
                log::debug!("release radar could not date {album_id}: {}", e.message);
            }
        }
    }
    Ok(published)
}

/// Fetches one artist's latest releases and dates unseen kinds in parallel.
async fn read_artist(
    api: api::Api,
    id: String,
    before: Arc<Radar>,
    now: u64,
    cache: Arc<AlbumDateCache>,
) -> (
    String,
    Result<(Vec<Card>, HashMap<String, u64>), FetchError>,
) {
    let releases = match api.latest_releases(&id).await {
        Ok(r) => r,
        Err(e) => return (id, Err(e)),
    };
    let cards: Vec<Card> = releases.iter().map(|(c, _)| c.clone()).collect();
    let mut unseen: HashSet<String> = before
        .unseen(&cards, &id, now)
        .into_iter()
        .map(|c| c.id)
        .collect();
    let mut by_type: HashMap<AlbumType, Vec<String>> = HashMap::new();
    for (card, kind) in &releases {
        if unseen.remove(&card.id) {
            by_type.entry(*kind).or_default().push(card.id.clone());
        }
    }
    let first_read_at = before.is_first_read(&id).then_some(now);
    let published = match by_type.len() {
        0 => HashMap::new(),
        1 => {
            let group = by_type.into_values().next().unwrap_or_default();
            match date_release_group(api, group, first_read_at, now, cache).await {
                Ok(dates) => dates,
                Err(e) => return (id, Err(e)),
            }
        }
        _ => {
            let mut tasks = JoinSet::new();
            for group in by_type.into_values() {
                tasks.spawn(date_release_group(
                    api.clone(),
                    group,
                    first_read_at,
                    now,
                    Arc::clone(&cache),
                ));
            }
            let mut merged = HashMap::new();
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok(Ok(dates)) => merged.extend(dates),
                    Ok(Err(e)) => {
                        tasks.abort_all();
                        return (id, Err(e));
                    }
                    Err(_) => {}
                }
            }
            merged
        }
    };
    (id, Ok((cards, published)))
}

/// Notes each artist's releases, `READS_AT_ONCE` pages at a time, streaming partial
/// updates through `updates` per chunk until offline or throttled; returns whether stopped.
async fn read(
    api: api::Api,
    radar: &mut Radar,
    due: Vec<String>,
    now: u64,
    updates: mpsc::UnboundedSender<Radar>,
) -> bool {
    let cache = Arc::new(AlbumDateCache::new());
    for chunk in due.chunks(READS_AT_ONCE) {
        let before = Arc::new(radar.clone());
        let before_cards = before.releases_cards();
        let mut reads = JoinSet::new();
        for id in chunk {
            reads.spawn(read_artist(
                api.clone(),
                id.clone(),
                Arc::clone(&before),
                now,
                Arc::clone(&cache),
            ));
        }
        let mut stopped = false;
        while let Some(joined) = reads.join_next().await {
            let Ok((id, result)) = joined else {
                continue;
            };
            match result {
                Ok((cards, published)) => radar.note(&id, Some(cards), &published, now),
                Err(e) if stops_radar_refresh(&e) => stopped = true,
                Err(e) => {
                    log::debug!("release radar could not read an artist: {}", e.message);
                    radar.note(&id, None, &HashMap::new(), now);
                }
            }
        }
        if radar.releases_cards() != before_cards {
            let _ = updates.send(radar.clone());
        }
        if stopped {
            return true;
        }
    }
    false
}

impl App {
    pub(in crate::app) fn show_release_radar(self: &Rc<Self>, generation: u64, manual: bool) {
        let account = self.state.borrow().account;
        let load = self.rt.spawn_blocking(|| Radar::load(now()));
        self.spawn(load, move |app, radar| {
            {
                let state = app.state.borrow();
                if state.page_generation != generation || state.account != account {
                    return;
                }
            }
            let radar = radar.unwrap_or_default();
            let page = radar_page(&radar, &app.state.borrow().settings.blocked_artists);
            let saved = page.is_some();
            if let Some(page) = page {
                app.show_or_empty(Some(page), empty());
            }
            app.read_radar(radar, account, manual, saved);
        });
    }

    /// Reads the artists due, one read at a time; automatic visits respect the 1 h cooldown
    /// and, while `saved` releases show, `skips_prefetch()`; a manual reload bypasses both.
    fn read_radar(self: &Rc<Self>, mut radar: Radar, account: u64, manual: bool, saved: bool) {
        let now = now();
        let (reading, artists_rev, recently_refreshed) = {
            let state = self.state.borrow();
            let recent = state.radar_refreshed_at.is_some_and(|(at, rev)| {
                rev == state.artists_revision && at.elapsed() < RADAR_COOLDOWN
            });
            (state.radar_reading, state.artists_revision, recent)
        };
        if reading {
            return;
        }
        // Skip Replay decode and artist reads when budget is spent, on cooldown, or saving data/power
        // with saved releases to show; with none, a read offline shows the error with Try again.
        if radar.reads_left(now) == 0
            || (!manual && (recently_refreshed || (saved && self.skips_prefetch())))
        {
            self.show_radar(radar, false, false);
            return;
        }
        let (subscribed, heard, blocked, fetch_unsorted_artists, artists_complete) = {
            let state = self.state.borrow();
            let blocked = state.settings.blocked_artists.clone();
            let library = state.page_cache.get(&Route::Library).map(|(page, _)| page);
            let subscribed: Vec<String> = (library.into_iter())
                .flat_map(|page| page.sections.iter().flat_map(Section::cards))
                .filter(|card| {
                    card.kind == CardKind::Artist
                        && !artist_blocked(&blocked, Some(&card.id), &card.title)
                })
                .map(|card| card.id.clone())
                .collect();
            let heard: Vec<Track> = state
                .history
                .heard()
                .filter(|track| !blocked.has(track))
                .cloned()
                .collect();
            // When Library's Artists are sorted A-Z, fetch recently-added order so A-artists don't crowd the pool.
            let artists_sort = state.settings.library_sort(LibraryList::Artists);
            let fetch_unsorted =
                library.is_some() && LibraryList::Artists.sorted_by_youtube(artists_sort);
            let artists_complete = library.is_some_and(|page| {
                !matches!(&page.more, Some(More::Library(rest))
                    if rest.iter().any(|(kind, _)| *kind == CardKind::Artist))
            });
            (subscribed, heard, blocked, fetch_unsorted, artists_complete)
        };

        self.state.borrow_mut().radar_reading = true;
        let api = self.api.clone();
        let (tx, mut rx) = mpsc::unbounded_channel::<Radar>();
        let app_updates = Rc::clone(self);
        let _ = slint::spawn_local(async move {
            while let Some(partial) = rx.recv().await {
                if app_updates.state.borrow().account != account {
                    break;
                }
                let has_page = radar_page(
                    &partial,
                    &app_updates.state.borrow().settings.blocked_artists,
                )
                .is_some();
                if has_page {
                    app_updates.show_radar(partial, false, false);
                }
            }
        });

        self.spawn(
            async move {
                let replay_top: Vec<String> = tokio::task::spawn_blocking(|| {
                    Replay::load()
                        .ok()
                        .map(|r| r.top_artists(REPLAY_ARTISTS))
                        .unwrap_or_default()
                })
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|id| !artist_blocked(&blocked, Some(id.as_str()), ""))
                .collect();
                let due_of = |subscribed: &[String]| {
                    let pool = Radar::artists(
                        subscribed.iter().map(String::as_str),
                        replay_top.iter().map(String::as_str),
                        heard.iter(),
                    );
                    radar.due(&pool, now)
                };
                let mut due = due_of(&subscribed);
                // A complete cached list already holds every artist the unsorted one could add.
                if fetch_unsorted_artists
                    && !(artists_complete && due.is_empty())
                    && let Ok(page) = api
                        .library_list_page(LibraryList::Artists, LibrarySort::Added)
                        .await
                {
                    let fresh: Vec<String> = page
                        .sections
                        .iter()
                        .flat_map(Section::cards)
                        .filter(|c| {
                            c.kind == CardKind::Artist
                                && !artist_blocked(&blocked, Some(&c.id), &c.title)
                        })
                        .map(|c| c.id.clone())
                        .collect();
                    if !fresh.is_empty() {
                        due = due_of(&fresh);
                    }
                }
                if due.is_empty() {
                    return api::Result::Ok((radar, false, false));
                }
                let offline = read(api, &mut radar, due, now, tx).await;
                radar.trim(now);
                // A `Result`, so a read that panics still clears the flag.
                api::Result::Ok((radar, offline, true))
            },
            move |app, result| {
                let (mismatch, retry_gen) = {
                    let mut state = app.state.borrow_mut();
                    state.radar_reading = false;
                    let mismatch = state.account != account;
                    let retry_gen = (mismatch && state.route == Route::ReleaseRadar)
                        .then_some(state.page_generation);
                    (mismatch, retry_gen)
                };
                if mismatch {
                    if let Some(generation) = retry_gen {
                        app.show_release_radar(generation, false);
                    }
                    return;
                }
                match result {
                    Ok((radar, offline, did_read)) => {
                        if !offline {
                            app.state.borrow_mut().radar_refreshed_at =
                                Some((Instant::now(), artists_rev));
                        }
                        app.show_radar(radar, offline, did_read);
                    }
                    Err(e) => {
                        log::warn!("release radar failed: {e}");
                        if app.state.borrow().route == Route::ReleaseRadar {
                            let ui = app.ui();
                            if ui.get_page_loading() {
                                ui.set_page_loading(false);
                                app.show_error(i18n::text(&e).into());
                            }
                        }
                    }
                }
            },
        );
    }

    /// Shows `radar` should Release Radar be open, saving it if `read`.
    fn show_radar(self: &Rc<Self>, radar: Radar, offline: bool, read: bool) {
        let page = radar_page(&radar, &self.state.borrow().settings.blocked_artists);
        if read {
            self.rt.spawn_blocking(move || radar.save());
        }
        let loading = self.ui().get_page_loading();
        let shown = {
            let state = self.state.borrow();
            let changed = loading
                || page
                    .as_ref()
                    .is_none_or(|p| p.sections != state.page.sections);
            state.route == Route::ReleaseRadar && changed
        };
        if !shown {
            return;
        }
        if !loading {
            self.prepare_reshow();
        }
        if page.is_none() && offline {
            // A failure, so Try again shows.
            self.ui().set_page_loading(false);
            return self.show_error(tr!("Release Radar couldn't reach YouTube.").into());
        }
        self.show_or_empty(page, empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_781_524_800;
    const DAY: u64 = 24 * 60 * 60;

    #[test]
    fn deluxe_first_track_rescues_reedition_on_first_read() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let album = |last_date| AlbumDate {
            last_date,
            first_track: Some("bonus_first".to_owned()),
        };

        // First read: last track is 200 days old, first track is 5 days old -> keeps newest.
        let mut asked = Vec::new();
        let got = rt
            .block_on(release_date(album(NOW - 200 * DAY), Some(NOW), |id| {
                asked.push(id);
                async { Ok(Some(NOW - 5 * DAY)) }
            }))
            .unwrap();
        assert_eq!(got, NOW - 5 * DAY);
        assert_eq!(asked, ["bonus_first"]);

        // First read when last track is already recent: skips first track.
        let got = rt
            .block_on(release_date(album(NOW - 10 * DAY), Some(NOW), |id| {
                asked.push(id);
                async { Ok(None) }
            }))
            .unwrap();
        assert_eq!(got, NOW - 10 * DAY);

        // Later read (`first_read_at == None`): never asks the first track.
        let got = rt
            .block_on(release_date(album(NOW - 200 * DAY), None, |id| {
                asked.push(id);
                async { Ok(None) }
            }))
            .unwrap();
        assert_eq!(got, NOW - 200 * DAY);
        assert_eq!(asked, ["bonus_first"]);

        // Offline error on deluxe first-track check propagates instead of being swallowed.
        let err = rt
            .block_on(release_date(album(NOW - 200 * DAY), Some(NOW), |_| async {
                Err(FetchError {
                    message: "offline".into(),
                    offline: true,
                    lasting: false,
                })
            }))
            .unwrap_err();
        assert!(err.offline);
    }

    #[test]
    fn filters_blocked_artists_from_radar_page() {
        let mut radar = Radar::default();
        let make = |id: &str, subtitle: &str| Card {
            subtitle: subtitle.into(),
            ..Card::bare(CardKind::Album, id, id)
        };
        let cards = vec![
            make("a", "Single \u{2022} Blocked Band \u{2022} 2026"),
            make(
                "b",
                "Album \u{2022} Good Artist & Blocked Band \u{2022} 2026",
            ),
            make("c", "Single \u{2022} Tyler, The Creator \u{2022} 2026"),
            make("d", "EP \u{2022} AI Singer \u{2022} 2026"),
        ];
        let dates = HashMap::from([
            ("a".into(), NOW - DAY),
            ("b".into(), NOW - 2 * DAY),
            ("c".into(), NOW - 3 * DAY),
            ("d".into(), NOW - 4 * DAY),
        ]);
        radar.note("UC1", Some(cards), &dates, NOW);

        let mut blocked: Blocked = [ArtistRef {
            id: Some("UCblk".into()),
            name: "Blocked Band".into(),
        }]
        .into_iter()
        .collect();
        blocked.hold_ai(Some(&Blocked::default()));
        blocked.set_ai_list(["AI Singer"].into_iter().collect());

        assert!(artist_blocked(&blocked, Some("UCblk"), ""));
        assert!(artist_blocked(&blocked, Some("UCother"), "AI Singer"));
        assert!(!artist_blocked(
            &blocked,
            Some("UCok"),
            "Tyler, The Creator"
        ));

        let page = radar_page(&radar, &blocked).unwrap();
        let ids: Vec<&str> = page.sections[0]
            .cards()
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["c"]);

        blocked.toggle(ArtistRef {
            id: None,
            name: "Tyler, The Creator".into(),
        });
        assert!(radar_page(&radar, &blocked).is_none());
    }

    #[test]
    fn stops_radar_refresh_on_offline_429_and_5xx_only() {
        let err = |message: &str, offline: bool| FetchError {
            message: message.into(),
            offline,
            lasting: false,
        };
        assert!(stops_radar_refresh(&err("timed out", true)));
        assert!(stops_radar_refresh(&err("YouTube answered 429", false)));
        assert!(stops_radar_refresh(&err(
            "YouTube answered 503: unavailable",
            false
        )));
        assert!(stops_radar_refresh(&err(
            "HTTP status server error (502 Bad Gateway)",
            false
        )));
        assert!(stops_radar_refresh(&err(
            "HTTP status client error (429 Too Many Requests)",
            false
        )));
        assert!(!stops_radar_refresh(&err("YouTube answered 404", false)));
        assert!(!stops_radar_refresh(&err("YouTube answered 403", false)));
        assert!(!stops_radar_refresh(&err("unexpected json", false)));
    }

    #[test]
    fn coalesced_cache_shares_collaborator_reads_and_skips_caching_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let cache = Arc::new(CoalescedCache::<Option<u64>>::new(4));
            let calls = Arc::new(AtomicUsize::new(0));
            let c1 = Arc::clone(&cache);
            let n1 = Arc::clone(&calls);
            let c2 = Arc::clone(&cache);
            let n2 = Arc::clone(&calls);
            let (r1, r2) = tokio::join!(
                c1.get_or_fetch("MPREb_collab", || {
                    let n = Arc::clone(&n1);
                    async move {
                        n.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok(Some(NOW))
                    }
                }),
                c2.get_or_fetch("MPREb_collab", || {
                    let n = Arc::clone(&n2);
                    async move {
                        n.fetch_add(1, Ordering::Relaxed);
                        Ok(Some(NOW))
                    }
                }),
            );
            assert_eq!(r1.unwrap(), Some(NOW));
            assert_eq!(r2.unwrap(), Some(NOW));
            assert_eq!(calls.load(Ordering::Relaxed), 1);

            // Subsequent lookup hits cache without re-fetching.
            let r3 = cache
                .get_or_fetch("MPREb_collab", || async {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(None)
                })
                .await
                .unwrap();
            assert_eq!(r3, Some(NOW));
            assert_eq!(calls.load(Ordering::Relaxed), 1);

            // Errors are never cached, so a later attempt retries.
            let fail = cache
                .get_or_fetch("MPREb_err", || async {
                    Err(FetchError {
                        message: "YouTube answered 429".into(),
                        offline: false,
                        lasting: false,
                    })
                })
                .await;
            assert!(fail.is_err());
            let ok = cache
                .get_or_fetch("MPREb_err", || async { Ok(Some(NOW - DAY)) })
                .await
                .unwrap();
            assert_eq!(ok, Some(NOW - DAY));
        });
    }
}
