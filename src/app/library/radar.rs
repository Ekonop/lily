//! Release Radar's page: shows saved releases at once, then reads due artists
//! in chunks with real publish dates and saves the radar for that account.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    rc::Rc,
    sync::Arc,
};

use tokio::{sync::mpsc, task::JoinSet};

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

/// Resolves an album's publish date from its last track, also checking its first
/// track on a first read when the last track predates the 60-day window (deluxe editions).
async fn resolve_release_date<F, Fut>(
    track_ids: &[String],
    first_read_at: Option<u64>,
    mut fetch_date: F,
) -> Result<Option<u64>, FetchError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Option<i64>, FetchError>>,
{
    let Some(last) = track_ids.last() else {
        return Ok(None);
    };
    let Some(ts) = fetch_date(last.clone()).await? else {
        return Ok(None);
    };
    let Ok(date) = u64::try_from(ts) else {
        return Ok(None);
    };
    if let Some(now) = first_read_at
        && Radar::is_before_window(date, now)
        && let Some(first) = track_ids.first()
        && first != last
    {
        match fetch_date(first.clone()).await {
            Ok(Some(first_ts)) => {
                if let Ok(first_date) = u64::try_from(first_ts) {
                    return Ok(Some(date.max(first_date)));
                }
            }
            Ok(None) => {}
            Err(e) if e.offline => return Err(e),
            Err(_) => {}
        }
    }
    Ok(Some(date))
}

async fn fetch_release_date(
    api: &api::Api,
    album_id: &str,
    first_read_at: Option<u64>,
) -> Result<Option<u64>, FetchError> {
    let ids = api.album_video_ids(album_id).await?;
    resolve_release_date(&ids, first_read_at, |id| {
        let api = api.clone();
        async move { api.publish_date(&id).await }
    })
    .await
}

/// Fetches one artist's latest releases and dates unseen ones (stopping each release kind
/// after two in a row before the 60-day window).
async fn read_artist(
    api: api::Api,
    id: String,
    before: Arc<Radar>,
    now: u64,
) -> (
    String,
    Result<(Vec<Card>, HashMap<String, u64>), FetchError>,
) {
    let releases = match api.latest_releases(&id).await {
        Ok(r) => r,
        Err(e) => return (id, Err(e)),
    };
    let cards: Vec<Card> = releases.iter().map(|(c, _)| c.clone()).collect();
    let unseen: HashSet<String> = before
        .unseen(&cards, &id, now)
        .into_iter()
        .map(|c| c.id)
        .collect();
    let first_read_at = before.is_first_read(&id).then_some(now);
    let mut published: HashMap<String, u64> = HashMap::new();
    let mut past: HashMap<AlbumType, u8> = HashMap::new();
    for (card, kind) in &releases {
        if !unseen.contains(&card.id) || past.get(kind).copied().unwrap_or(0) >= 2 {
            continue;
        }
        match fetch_release_date(&api, &card.id, first_read_at).await {
            Ok(Some(date)) => {
                published.insert(card.id.clone(), date);
                if Radar::is_before_window(date, now) {
                    *past.entry(*kind).or_insert(0) += 1;
                } else {
                    past.insert(*kind, 0);
                }
            }
            Ok(None) => {
                past.insert(*kind, 0);
            }
            Err(e) if e.offline => return (id, Err(e)),
            Err(e) => {
                log::debug!("release radar could not date {}: {}", card.id, e.message);
            }
        }
    }
    (id, Ok((cards, published)))
}

/// Notes each artist's releases, `READS_AT_ONCE` pages at a time, streaming partial
/// updates through `updates` per chunk until offline; returns whether any read was offline.
async fn read(
    api: api::Api,
    radar: &mut Radar,
    due: Vec<String>,
    now: u64,
    updates: mpsc::UnboundedSender<Radar>,
) -> bool {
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
            ));
        }
        let mut offline = false;
        while let Some(joined) = reads.join_next().await {
            let Ok((id, result)) = joined else {
                continue;
            };
            match result {
                Ok((cards, published)) => radar.note(&id, Some(cards), &published, now),
                Err(e) if e.offline => offline = true,
                Err(e) => {
                    log::debug!("release radar could not read an artist: {}", e.message);
                    radar.note(&id, None, &HashMap::new(), now);
                }
            }
        }
        if radar.releases_cards() != before_cards {
            let _ = updates.send(radar.clone());
        }
        if offline {
            return true;
        }
    }
    false
}

impl App {
    pub(in crate::app) fn show_release_radar(self: &Rc<Self>, generation: u64) {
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
            if let Some(page) = page {
                app.show_or_empty(Some(page), empty());
            }
            app.read_radar(radar, account);
        });
    }

    /// Reads the artists due, one read at a time: a visit meanwhile shows
    /// what that read finds incrementally per chunk.
    fn read_radar(self: &Rc<Self>, mut radar: Radar, account: u64) {
        let now = now();
        if self.state.borrow().radar_reading {
            return;
        }
        // Skip loading Replay / scanning subscribed & heard pools when daily read budget is spent.
        if radar.reads_left(now) == 0 {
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
                        app.show_release_radar(generation);
                    }
                    return;
                }
                match result {
                    Ok((radar, offline, did_read)) => app.show_radar(radar, offline, did_read),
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
        let tracks = vec!["bonus_first".to_owned(), "old_last".to_owned()];

        // First read: last track is 200 days old, first track is 5 days old -> keeps newest.
        let mut asked = Vec::new();
        let got = rt
            .block_on(resolve_release_date(&tracks, Some(NOW), |id| {
                asked.push(id.clone());
                async move {
                    Ok(Some(if id == "old_last" {
                        (NOW - 200 * DAY) as i64
                    } else {
                        (NOW - 5 * DAY) as i64
                    }))
                }
            }))
            .unwrap();
        assert_eq!(got, Some(NOW - 5 * DAY));
        assert_eq!(asked, ["old_last", "bonus_first"]);

        // First read when last track is already recent: skips first track.
        let mut asked_recent = Vec::new();
        let got = rt
            .block_on(resolve_release_date(&tracks, Some(NOW), |id| {
                asked_recent.push(id);
                async move { Ok(Some((NOW - 10 * DAY) as i64)) }
            }))
            .unwrap();
        assert_eq!(got, Some(NOW - 10 * DAY));
        assert_eq!(asked_recent, ["old_last"]);

        // Later read (`first_read_at == None`): never asks the first track.
        let mut asked_later = Vec::new();
        let got = rt
            .block_on(resolve_release_date(&tracks, None, |id| {
                asked_later.push(id);
                async move { Ok(Some((NOW - 200 * DAY) as i64)) }
            }))
            .unwrap();
        assert_eq!(got, Some(NOW - 200 * DAY));
        assert_eq!(asked_later, ["old_last"]);

        // Offline error on deluxe first-track check propagates instead of being swallowed.
        let err = rt
            .block_on(resolve_release_date(&tracks, Some(NOW), |id| async move {
                if id == "old_last" {
                    Ok(Some((NOW - 200 * DAY) as i64))
                } else {
                    Err(FetchError {
                        message: "offline".into(),
                        offline: true,
                        lasting: false,
                    })
                }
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
}
