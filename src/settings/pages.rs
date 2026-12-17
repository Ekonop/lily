//! Album, playlist and artist pages as they last loaded whole, so the next
//! launch shows them at once while a fresh copy loads. They belong to the
//! account signed in when they were saved.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use super::{data_dir, files::prune_total, partial, read_json_within, touch, write_atomic};
use crate::api::{Header, Page, Route, Section, Track};

/// Past this, those opened longest ago go: some 200 pages at their largest.
const BUDGET: u64 = 50_000_000;
/// Room for compressed pages up to 3,000 tracks.
const LARGEST: usize = 256 * 1024;
/// Well past typical playlists while keeping gzipped copies under `LARGEST`.
const MOST_SONGS: usize = 3000;
/// Inflated JSON cap, several times `MOST_SONGS` tracks, so a bad file can't expand unbounded.
const MOST_INFLATED: u64 = 8 << 20;
/// Skip redundant mtime writes on repeated loads within an hour.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const UNKNOWN_BYTES: u64 = u64::MAX;

#[derive(Serialize, Deserialize)]
struct Kept {
    header: Option<Header>,
    sections: Vec<Section>,
    /// Own-playlist `set_video_id` entry IDs alongside `sections[0]`, so `Track.set_video_id`
    /// stays skipped in session/history JSON while own playlists stay editable from disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry_ids: Option<Vec<Option<String>>>,
    /// Unix seconds when fetched; absent in legacy files (treated as stale).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fetched_at: Option<u64>,
    /// The `hl` asked with; absent in legacy files, which then load as stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    /// Content region override active when fetched (`None` = system default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    region: Option<String>,
}

struct SaveOpts<'a> {
    fetched_at: u64,
    language: &'a str,
    region: Option<&'a str>,
}

impl Kept {
    fn from_page(mut page: Page, opts: &SaveOpts<'_>) -> Self {
        let mut header = page.header;
        let entry_ids = if let Some(h) = header.as_mut().filter(|h| h.editable) {
            // Own playlists stay editable on disk, while library save flags never apply to them.
            h.saved = None;
            h.save_id = None;
            let ids = match page.sections.first_mut() {
                Some(Section::Tracks { tracks, .. }) => {
                    tracks.iter_mut().map(|t| t.set_video_id.take()).collect()
                }
                _ => Vec::new(),
            };
            Some(ids)
        } else {
            None
        };
        Self {
            header,
            sections: page.sections,
            entry_ids,
            fetched_at: Some(opts.fetched_at),
            language: Some(opts.language.to_owned()),
            region: opts.region.map(str::to_owned),
        }
    }
}

/// How long a cached copy of `route` stays fresh before background revalidation.
pub fn page_ttl(route: &Route) -> Duration {
    if route.is_upload() {
        return Duration::from_secs(30 * 60);
    }
    match route {
        Route::Album(_) => Duration::from_secs(7 * 24 * 60 * 60),
        Route::Artist(_) | Route::Genre(_) => Duration::from_secs(12 * 60 * 60),
        Route::Explore => Duration::from_secs(2 * 60 * 60),
        Route::Home
        | Route::HomeMood(_)
        | Route::Library
        | Route::LibraryPlaylists
        | Route::LibraryAlbums
        | Route::LibraryArtists
        | Route::LibrarySongs
        | Route::LibraryPodcasts
        | Route::Playlist(_)
        | Route::Podcast(_)
        | Route::Uploads(_) => Duration::from_secs(30 * 60),
        Route::Search(..) => Duration::from_secs(15 * 60),
        Route::History
        | Route::Downloads
        | Route::LocalFiles
        | Route::ReleaseRadar
        | Route::Replay(_)
        | Route::Folder(_)
        | Route::LocalPlaylist(_) => Duration::ZERO,
    }
}

/// Whether a copy fetched at `fetched_at` is still fresh for `route` at `now` (Unix secs).
/// Missing or future timestamps count as stale.
pub fn page_is_fresh(route: &Route, fetched_at: Option<u64>, now: u64) -> bool {
    let ttl = page_ttl(route);
    let Some(at) = fetched_at else {
        return false;
    };
    !ttl.is_zero() && at > 0 && now >= at && now - at < ttl.as_secs()
}

/// Not editable, as its entry IDs aren't saved, nor offered to the library,
/// as it is the account's own; the fresh copy brings both back.
fn unkept(header: &mut Option<Header>) {
    if let Some(h) = header.as_mut().filter(|h| h.editable) {
        h.editable = false;
        h.saved = None;
        h.save_id = None;
    }
}

// Compares two headers ignoring fields stripped from editable own playlists.
fn header_alike(a: &Header, b: &Header) -> bool {
    let Header {
        label: la,
        title: ta,
        subtitle: sa,
        meta: ma,
        description: da,
        thumb: tha,
        round: ra,
        banner: ba,
        shuffle_playlist: spa,
        radio_id: ria,
        count: ca,
        editable: ea,
        privacy: pa,
        saved: sva,
        save_id: sia,
        subscribed: suba,
        channel_id: cha,
        artist_id: aa,
    } = a;
    let Header {
        label: lb,
        title: tb,
        subtitle: sb,
        meta: mb,
        description: db,
        thumb: thb,
        round: rb,
        banner: bb,
        shuffle_playlist: spb,
        radio_id: rib,
        count: cb,
        editable: eb,
        privacy: pb,
        saved: svb,
        save_id: sib,
        subscribed: subb,
        channel_id: chb,
        artist_id: ab,
    } = b;
    let saved_a = (*sva).filter(|_| !*ea);
    let saved_b = (*svb).filter(|_| !*eb);
    let save_id_a = sia.as_deref().filter(|_| !*ea);
    let save_id_b = sib.as_deref().filter(|_| !*eb);
    la == lb
        && ta == tb
        && sa == sb
        && ma == mb
        && da == db
        && tha == thb
        && ra == rb
        && ba == bb
        && spa == spb
        && ria == rib
        && ca == cb
        && pa == pb
        && saved_a == saved_b
        && save_id_a == save_id_b
        && suba == subb
        && cha == chb
        && aa == ab
}

// Compares every kept track field without cloning, ignoring the unsaved `set_video_id`.
fn track_alike(a: &Track, b: &Track) -> bool {
    let Track {
        id: ia,
        title: ta,
        artists: ara,
        album: ala,
        duration: da,
        thumb: tha,
        track_nr: nra,
        video: va,
        upload: ua,
        explicit: exa,
        episode: epa,
        set_video_id: _,
        rating: ra,
    } = a;
    let Track {
        id: ib,
        title: tb,
        artists: arb,
        album: alb,
        duration: db,
        thumb: thb,
        track_nr: nrb,
        video: vb,
        upload: ub,
        explicit: exb,
        episode: epb,
        set_video_id: _,
        rating: rb,
    } = b;
    ia == ib
        && ta == tb
        && ara == arb
        && ala == alb
        && da == db
        && tha == thb
        && nra == nrb
        && va == vb
        && ua == ub
        && exa == exb
        && epa == epb
        && ra == rb
}

fn section_alike(a: &Section, b: &Section) -> bool {
    match (a, b) {
        (
            Section::Tracks {
                title: ta,
                tracks: tra,
                mode: ma,
                numbered: na,
            },
            Section::Tracks {
                title: tb,
                tracks: trb,
                mode: mb,
                numbered: nb,
            },
        ) => {
            ta == tb
                && ma == mb
                && na == nb
                && tra.len() == trb.len()
                && tra.iter().zip(trb).all(|(x, y)| track_alike(x, y))
        }
        (
            Section::Cards {
                title: ta,
                cards: ca,
                layout: la,
            },
            Section::Cards {
                title: tb,
                cards: cb,
                layout: lb,
            },
        ) => ta == tb && la == lb && ca == cb,
        _ => false,
    }
}

/// Whether two copies of a page differ only in what isn't kept, so a fresh
/// one shows just as the disk's did.
pub fn kept_alike(a: (&Option<Header>, &[Section]), b: (&Option<Header>, &[Section])) -> bool {
    let headers = match (a.0, b.0) {
        (Some(ha), Some(hb)) => header_alike(ha, hb),
        (None, None) => true,
        _ => false,
    };
    headers && a.1.len() == b.1.len() && a.1.iter().zip(b.1).all(|(sa, sb)| section_alike(sa, sb))
}

/// Saves are numbered on the UI thread, so a late one never undoes a newer
/// one nor lands after the pages were dropped.
struct Order {
    dropped: u64,
    done: HashMap<String, u64>,
}

static NEXT: AtomicU64 = AtomicU64::new(0);
/// Approximate on-disk bytes of `pages/*.json`; avoids directory scans on every save.
static PAGES_BYTES: AtomicU64 = AtomicU64::new(UNKNOWN_BYTES);
// Maps page filename to (latest ticket, in-flight count) so finished entries prune cleanly.
static ASKED: LazyLock<Mutex<HashMap<String, (u64, u32)>>> = LazyLock::new(Default::default);
/// Held through each save, so they reach the disk one at a time. Taken
/// before `ASKED` wherever both are.
static ORDER: LazyLock<Mutex<Order>> = LazyLock::new(|| {
    Mutex::new(Order {
        dropped: 0,
        done: HashMap::new(),
    })
});

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn pages_dir() -> PathBuf {
    data_dir().join("pages")
}

/// Beside the folder while it holds pages of an account since left, as
/// deleting them failed.
fn stale_mark(dir: &Path) -> PathBuf {
    dir.with_extension("stale")
}

/// Not a save's temporary file.
fn is_page(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "json")
}

/// Other pages aren't kept.
fn key(route: &Route) -> Option<(&str, &str)> {
    match route {
        // Uploads can be deleted from elsewhere, so they never outlive the run.
        route if route.is_upload() => None,
        Route::Album(id) => Some(("album", id)),
        Route::Playlist(id) => Some(("playlist", id)),
        Route::Artist(id) => Some(("artist", id)),
        Route::Podcast(id) => Some(("podcast", id)),
        Route::Explore => Some(("explore", "")),
        Route::Genre(id) => Some(("genre", id)),
        Route::LibraryPlaylists => Some(("library_playlists", "")),
        Route::LibraryAlbums => Some(("library_albums", "")),
        Route::LibraryArtists => Some(("library_artists", "")),
        Route::LibrarySongs => Some(("library_songs", "")),
        Route::LibraryPodcasts => Some(("library_podcasts", "")),
        _ => None,
    }
}

/// By a hash, as Windows ignores the case YouTube's IDs keep.
fn file_name(route: &Route) -> Option<String> {
    let (kind, id) = key(route)?;
    Some(format!("{:x}.json", Sha1::digest(format!("{kind} {id}"))))
}

pub fn keeps_page(route: &Route) -> bool {
    key(route).is_some()
}

/// Whether `page` would be saved, asked before copying it.
pub fn worth_saving(page: &Page) -> bool {
    let tracks: usize = page
        .sections
        .iter()
        .map(|s| match s {
            Section::Tracks { tracks, .. } => tracks.len(),
            Section::Cards { .. } => 0,
        })
        .sum();
    page.more.is_none() && tracks <= MOST_SONGS
}

// Numbers a save of `route` while holding `ASKED` so `remove_in` can't race it.
pub fn page_ticket(route: &Route) -> u64 {
    let name = file_name(route);
    let mut asked = lock(&ASKED);
    let ticket = NEXT.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(name) = name {
        let entry = asked.entry(name).or_insert((0, 0));
        entry.0 = ticket;
        entry.1 += 1;
    }
    ticket
}

#[derive(Deserialize)]
struct HeaderThumbProbe {
    header: Option<HeaderThumb>,
}

#[derive(Deserialize)]
struct HeaderThumb {
    thumb: Option<String>,
}

/// Reads only a cached page's header thumbnail without touching its LRU mtime or decoding shelves.
pub fn cached_header_thumbnail(route: &Route) -> Option<String> {
    cached_header_thumbnail_in(&pages_dir(), route)
}

fn cached_header_thumbnail_in(dir: &Path, route: &Route) -> Option<String> {
    let name = file_name(route)?;
    if stale_mark(dir).exists() {
        return None;
    }
    let order = lock(&ORDER);
    let pending = lock(&ASKED).get(&name).map(|&(t, _)| t) > order.done.get(&name).copied();
    drop(order);
    if pending {
        return None;
    }
    let probe: HeaderThumbProbe = read_json_within(&dir.join(name), MOST_INFLATED)?;
    crate::api::allowed_portrait(&probe.header?.thumb?)
}

/// Loads a kept page together with its fetch timestamp (`None` for legacy
/// or different-locale copies, which callers should revalidate).
pub fn load_page_with_age(
    route: &Route,
    language: &str,
    region: Option<&str>,
) -> Option<(Page, Option<u64>)> {
    load_in(&pages_dir(), route, language, region)
}

/// Saves `page` with when it was first fetched, so a re-save never makes it look fresh.
pub fn save_page(
    route: &Route,
    page: Option<Page>,
    ticket: u64,
    fetched_at: u64,
    language: &str,
    region: Option<&str>,
) {
    save_in(
        &pages_dir(),
        route,
        page,
        ticket,
        SaveOpts {
            fetched_at,
            language,
            region,
        },
    );
}

/// Drops every page saved so far (e.g. on account or content-locale change).
pub fn remove_pages() {
    remove_in(&pages_dir());
}

/// At startup, off the UI thread: what a run cut short leaves.
pub fn sweep_pages() {
    sweep_in(&pages_dir());
}

fn adjust_pages_bytes(add: u64, sub: u64) -> u64 {
    let mut current = PAGES_BYTES.load(Ordering::Relaxed);
    loop {
        if current == UNKNOWN_BYTES {
            return UNKNOWN_BYTES;
        }
        let next = current.saturating_sub(sub).saturating_add(add);
        match PAGES_BYTES.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return next,
            Err(actual) => current = actual,
        }
    }
}

// Stop compressing an oversized playlist as soon as it can't be kept.
struct PageBytes(Vec<u8>);

impl std::io::Write for PageBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > LARGEST - self.0.len() {
            return Err(std::io::Error::other("page too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode_kept(page: Page, opts: &SaveOpts<'_>) -> Option<Vec<u8>> {
    let kept = Kept::from_page(page, opts);
    super::files::gzip_json(PageBytes(Vec::new()), &kept)
        .ok()
        .map(|bytes| bytes.0)
}

fn load_in(
    dir: &Path,
    route: &Route,
    language: &str,
    region: Option<&str>,
) -> Option<(Page, Option<u64>)> {
    let name = file_name(route)?;
    if stale_mark(dir).exists() {
        return None;
    }
    let order = lock(&ORDER);
    let pending = lock(&ASKED).get(&name).map(|&(t, _)| t) > order.done.get(&name).copied();
    drop(order);
    if pending {
        return None;
    }
    let path = dir.join(name);
    let mut kept: Kept = read_json_within(&path, MOST_INFLATED)?;
    // Restore per-track entry IDs for own playlists; strip editability if missing or mismatched.
    let mut restored_entries = false;
    if let Some(ids) = kept.entry_ids.take() {
        match kept.sections.first_mut() {
            Some(Section::Tracks { tracks, .. }) if tracks.len() == ids.len() => {
                for (track, id) in tracks.iter_mut().zip(ids) {
                    track.set_video_id = id;
                }
                restored_entries = true;
            }
            None if ids.is_empty() => restored_entries = true,
            _ => {}
        }
    }
    if !restored_entries && kept.header.as_ref().is_some_and(|h| h.editable) {
        unkept(&mut kept.header);
    }
    // mtime tracks LRU eviction only; freshness uses the stored `fetched_at`.
    let stale_mtime = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .is_none_or(|m| {
            SystemTime::now()
                .duration_since(m)
                .is_ok_and(|age| age >= TOUCH_INTERVAL)
        });
    if stale_mtime {
        touch(&path);
    }
    let same_locale =
        kept.language.as_deref() == Some(language) && kept.region.as_deref() == region;
    let fetched_at = kept.fetched_at.filter(|_| same_locale);
    Some((
        Page {
            header: kept.header,
            sections: kept.sections,
            ..Default::default()
        },
        fetched_at,
    ))
}

fn save_in(dir: &Path, route: &Route, page: Option<Page>, ticket: u64, opts: SaveOpts<'_>) {
    let Some(name) = file_name(route) else {
        return;
    };
    // A newer copy may already be queued before this worker even starts.
    // Check again under ORDER after compressing, as saves can race.
    let current = lock(&ASKED).get(&name).is_some_and(|&(t, _)| t == ticket);
    let bytes = page
        .filter(|_| current)
        .and_then(|page| encode_kept(page, &opts));
    let mut order = lock(&ORDER);
    if ticket <= order.dropped {
        return;
    }
    // Drops tracking entries once the last in-flight ticket for this page finishes.
    let finish = |order: &mut Order| {
        let mut asked = lock(&ASKED);
        let prune_entry = match asked.get_mut(&name) {
            Some((_, in_flight)) => {
                *in_flight = in_flight.saturating_sub(1);
                *in_flight == 0
            }
            None => true,
        };
        if prune_entry {
            asked.remove(&name);
            order.done.remove(&name);
            let asked_cap = asked.capacity();
            if asked_cap > 64 && asked.len().saturating_mul(4) <= asked_cap {
                asked.shrink_to_fit();
            }
            let done_cap = order.done.capacity();
            if done_cap > 64 && order.done.len().saturating_mul(4) <= done_cap {
                order.done.shrink_to_fit();
            }
        }
    };
    // A newer one is on its way.
    let superseded = lock(&ASKED)
        .get(&name)
        .is_some_and(|&(asked, _)| asked > ticket);
    if superseded {
        finish(&mut order);
        return;
    }
    let path = dir.join(&name);
    order.done.insert(name.clone(), ticket);
    let old_len = fs::metadata(&path).ok().map(|m| m.len());
    let Some(bytes) = bytes else {
        if fs::remove_file(&path).is_ok()
            && let Some(removed) = old_len
        {
            adjust_pages_bytes(0, removed);
        }
        finish(&mut order);
        return;
    };
    // Always rewritten, even unchanged, as the new `fetched_at` keeps it fresh.
    let mut should_prune = false;
    if let Err(e) = fs::create_dir_all(dir).and_then(|()| write_atomic(&path, &bytes)) {
        log::warn!("could not save a page: {e}");
        // An older copy would show what the user since changed.
        if fs::remove_file(&path).is_ok()
            && let Some(removed) = old_len
        {
            adjust_pages_bytes(0, removed);
        }
    } else {
        let total = adjust_pages_bytes(bytes.len() as u64, old_len.unwrap_or(0));
        should_prune = (old_len.is_none() && total == UNKNOWN_BYTES)
            || (total != UNKNOWN_BYTES && total > BUDGET);
    }
    finish(&mut order);
    drop(order);
    if should_prune {
        let remaining = prune_total(dir, BUDGET, None, |p| fs::remove_file(p).is_ok(), is_page);
        PAGES_BYTES.store(remaining, Ordering::Relaxed);
    }
}

/// Deleted off the UI thread, renamed aside first, else marked stale so
/// none loads until they are gone.
fn remove_in(dir: &Path) {
    let mut order = lock(&ORDER);
    order.done.clear();
    order.done.shrink_to_fit();
    let mut asked = lock(&ASKED);
    order.dropped = NEXT.load(Ordering::Relaxed);
    asked.clear();
    asked.shrink_to_fit();
    drop(asked);
    // Unknown while a folder left in place still holds pages; the next prune recounts.
    PAGES_BYTES.store(UNKNOWN_BYTES, Ordering::Relaxed);
    let old = partial(dir, "old");
    if fs::rename(dir, &old).is_ok() {
        PAGES_BYTES.store(0, Ordering::Relaxed);
        // Any stale pages went with it.
        let _ = fs::remove_file(stale_mark(dir));
        std::thread::spawn(move || fs::remove_dir_all(old));
    } else if dir.exists() {
        // Refused while a file in it is open.
        if let Err(e) = fs::write(stale_mark(dir), []) {
            log::warn!("could not mark the last account's pages: {e}");
        }
        let dir = dir.to_owned();
        std::thread::spawn(move || remove_stale(&dir));
    }
}

/// Deletes pages marked stale, and then the mark. Unlocked, so no save or
/// load waits on it; a save landing meanwhile leaves the mark for the sweep.
fn remove_stale(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Err(e) if dir.exists() => log::warn!("could not remove the last account's pages: {e}"),
        _ => {
            let _ = fs::remove_file(stale_mark(dir));
        }
    }
}

fn sweep_in(dir: &Path) {
    if stale_mark(dir).exists() {
        remove_stale(dir);
        PAGES_BYTES.store(0, Ordering::Relaxed);
    }
    match fs::read_dir(dir) {
        Ok(entries) => {
            // Under the lock, so no save's own temporary file goes.
            let _order = lock(&ORDER);
            let mut total = 0u64;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|x| x == "tmp") {
                    let _ = fs::remove_file(path);
                } else if is_page(&path)
                    && let Ok(meta) = entry.metadata()
                {
                    total = total.saturating_add(meta.len());
                }
            }
            PAGES_BYTES.store(total, Ordering::Relaxed);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            PAGES_BYTES.store(0, Ordering::Relaxed);
        }
        Err(_) => {}
    }
    // Folders `remove_in` renamed, should the app have closed before they went.
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let found = entry.file_name();
        let found = found.to_string_lossy();
        if found.starts_with(&prefix) && found.ends_with(".old") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::prune;
    use super::*;
    use crate::api::QueueMode;

    fn page(title: &str, songs: usize) -> Page {
        let track = Track {
            id: "abcdefghijk".into(),
            set_video_id: Some("entry".into()),
            ..Default::default()
        };
        Page {
            header: Some(Header {
                title: title.into(),
                editable: true,
                saved: Some(false),
                ..Default::default()
            }),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![track; songs],
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        }
    }

    fn opts(fetched_at: u64) -> SaveOpts<'static> {
        SaveOpts {
            fetched_at,
            language: "en",
            region: None,
        }
    }

    fn save(dir: &Path, route: &Route, page: Page) {
        save_in(
            dir,
            route,
            Some(page).filter(worth_saving),
            page_ticket(route),
            opts(1_000),
        );
    }

    fn title(dir: &Path, route: &Route) -> Option<String> {
        Some(load_in(dir, route, "en", None)?.0.header?.title)
    }

    #[test]
    fn compressed_pages_stop_at_the_disk_limit() {
        use std::io::Write;

        let mut output = PageBytes(vec![0; LARGEST - 1]);
        output.write_all(&[1]).unwrap();
        assert!(output.write_all(&[2]).is_err());
        assert_eq!(output.0.len(), LARGEST);
    }

    #[test]
    #[ignore = "offline playlist compression benchmark"]
    fn benchmark_playlist_saves() {
        use std::io::Read;
        use std::time::Instant;

        let mut playlist = page("Playlist", 0);
        let Section::Tracks { tracks, .. } = &mut playlist.sections[0] else {
            unreachable!()
        };
        *tracks = super::super::session::sample_playlist(1000);
        let kept = Kept::from_page(playlist, &opts(1_000));
        let mut old = [Duration::ZERO; 5];
        let mut new = old;
        let mut sizes = (0, 0);
        let inflate = |bytes: &[u8]| {
            let mut plain = Vec::new();
            flate2::read::GzDecoder::new(bytes)
                .read_to_end(&mut plain)
                .unwrap();
            plain
        };
        for (before, after) in old.iter_mut().zip(&mut new) {
            let start = Instant::now();
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            serde_json::to_writer(&mut enc, &kept).unwrap();
            let original = enc.finish().unwrap();
            *before = start.elapsed();

            let start = Instant::now();
            let encoded = super::super::files::gzip_json(PageBytes(Vec::new()), &kept)
                .unwrap()
                .0;
            *after = start.elapsed();
            sizes = (original.len(), encoded.len());
            assert_eq!(inflate(&original), inflate(&encoded));
        }
        old.sort_unstable();
        new.sort_unstable();
        eprintln!(
            "1,000-track playlist, median of 5 gzip encodes: {:?} -> {:?}, bytes {} -> {}",
            old[2], new[2], sizes.0, sizes.1
        );
    }

    #[test]
    fn an_own_playlist_read_back_is_alike_its_fresh_copy() {
        let alike =
            |a: &Page, b: &Page| kept_alike((&a.header, &a.sections), (&b.header, &b.sections));
        let fresh = page("Mine", 2);
        let json = serde_json::to_string(&Kept::from_page(fresh.clone(), &opts(1_000))).unwrap();
        let kept: Kept = serde_json::from_str(&json).unwrap();
        let read = Page {
            header: kept.header,
            sections: kept.sections,
            ..Default::default()
        };
        assert_ne!(read.header, fresh.header);
        assert!(alike(&read, &fresh), "differs only in what isn't kept");
        assert!(!alike(&read, &page("Renamed", 2)));
        assert!(!alike(&read, &page("Mine", 3)));

        // Only an own playlist's library flags go unkept.
        let mut theirs = page("Theirs", 2);
        theirs.header.as_mut().unwrap().editable = false;
        let mut saved = theirs.clone();
        saved.header.as_mut().unwrap().saved = Some(true);
        assert!(!alike(&theirs, &saved));
    }

    // One test, as dropping the pages voids every ticket taken before.
    #[test]
    fn keeps_whole_pages_in_order_and_within_bounds() {
        let dir = std::env::temp_dir().join(format!("lily-pages-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (mine, theirs) = (Route::Playlist("PLa".into()), Route::Playlist("PLA".into()));

        save(&dir, &mine, page("Mine", 1));
        let (saved, fetched_at) = load_in(&dir, &mine, "en", None).unwrap();
        assert_eq!(fetched_at, Some(1_000));
        let header = saved.header.as_ref().unwrap();
        assert_eq!(header.title, "Mine");
        assert!(header.editable, "own playlists persist entry IDs on disk");
        assert_eq!(
            header.saved, None,
            "nor offered to the library, as it is own"
        );
        assert_eq!(
            saved.header_tracks()[0].set_video_id.as_deref(),
            Some("entry")
        );
        assert_eq!(title(&dir, &theirs), None, "differing in case");
        assert!(!keeps_page(&Route::Library));

        let (older, newer) = (page_ticket(&mine), page_ticket(&mine));
        assert_eq!(title(&dir, &mine), None, "a save on its way");
        save_in(&dir, &mine, Some(page("Newer", 1)), newer, opts(2_000));
        save_in(&dir, &mine, Some(page("Older", 1)), older, opts(1_500));
        assert_eq!(title(&dir, &mine).as_deref(), Some("Newer"));
        let mut partial = page("Partial", 1);
        partial.more = Some(crate::api::More::Search(String::new()));
        save(&dir, &mine, partial);
        assert_eq!(title(&dir, &mine), None, "a partial copy removes it");
        save(&dir, &mine, page("Long", 2000));
        assert_eq!(
            title(&dir, &mine).as_deref(),
            Some("Long"),
            "2000-track playlist compresses cleanly within LARGEST"
        );
        save(&dir, &mine, page("TooLong", MOST_SONGS + 1));
        assert_eq!(title(&dir, &mine), None, "too long to keep");

        let ticket = page_ticket(&mine);
        fs::write(stale_mark(&dir), []).unwrap();
        remove_in(&dir);
        assert!(!stale_mark(&dir).exists(), "gone with the pages it marked");
        save_in(&dir, &mine, Some(page("Late", 1)), ticket, opts(3_000));
        assert!(!dir.exists(), "asked before the pages were dropped");
        save(&dir, &mine, page("Next", 1));
        assert!(title(&dir, &mine).is_some());

        let set = |route: &Route, secs| {
            let path = dir.join(file_name(route).unwrap());
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        save(&dir, &theirs, page("Theirs", 1));
        set(&mine, 1);
        set(&theirs, 2);
        let one = fs::metadata(dir.join(file_name(&theirs).unwrap()))
            .unwrap()
            .len();
        prune(&dir, one, None, |p| fs::remove_file(p).is_ok(), is_page);
        assert_eq!(title(&dir, &mine), None, "opened longest ago");
        assert!(title(&dir, &theirs).is_some());

        // Legacy file without `fetched_at` loads as stale, and unchanged refresh updates timestamp.
        let legacy_route = Route::Album("MPREb_legacy".into());
        let legacy_path = dir.join(file_name(&legacy_route).unwrap());
        let legacy_json = serde_json::json!({
            "header": page("Legacy", 1).header,
            "sections": page("Legacy", 1).sections,
        });
        fs::write(&legacy_path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();
        let (loaded, age) = load_in(&dir, &legacy_route, "en", None).unwrap();
        assert_eq!(loaded.header.unwrap().title, "Legacy");
        assert_eq!(age, None, "legacy files load with no timestamp");

        let t1 = page_ticket(&legacy_route);
        save_in(
            &dir,
            &legacy_route,
            Some(page("Legacy", 1)),
            t1,
            opts(10_000),
        );
        assert_eq!(
            load_in(&dir, &legacy_route, "en", None).unwrap().1,
            Some(10_000)
        );
        let t2 = page_ticket(&legacy_route);
        save_in(
            &dir,
            &legacy_route,
            Some(page("Legacy", 1)),
            t2,
            opts(20_000),
        );
        assert_eq!(
            load_in(&dir, &legacy_route, "en", None).unwrap().1,
            Some(20_000),
            "unchanged refresh still advances fetched_at on disk"
        );

        // locale mismatches force revalidation while exact hl and region matches stay fresh
        let jp_artist = Route::Artist("UC_jp".into());
        let tjp = page_ticket(&jp_artist);
        save_in(
            &dir,
            &jp_artist,
            Some(page("JP", 1)),
            tjp,
            SaveOpts {
                fetched_at: 60_000,
                language: "ja",
                region: Some("JP"),
            },
        );
        assert_eq!(
            load_in(&dir, &jp_artist, "ja", Some("JP")).unwrap().1,
            Some(60_000)
        );
        assert_eq!(
            load_in(&dir, &jp_artist, "en", Some("JP")).unwrap().1,
            None,
            "language mismatch forces revalidation"
        );
        assert_eq!(
            load_in(&dir, &jp_artist, "ja", Some("GB")).unwrap().1,
            None,
            "region mismatch forces revalidation"
        );
        assert_eq!(
            load_in(&dir, &jp_artist, "ja", None).unwrap().1,
            None,
            "default region does not reuse overridden-region cache"
        );
        assert_eq!(
            load_in(&dir, &jp_artist, "en", None).unwrap().1,
            None,
            "default locale does not reuse overridden-locale cache"
        );

        // legacy files without a language field load once as stale even when fetched_at is set
        let own = Route::Playlist("PLown_legacy".into());
        let own_path = dir.join(file_name(&own).unwrap());
        let pre_w7 = serde_json::json!({
            "header": Kept::from_page(page("Old own", 1), &opts(1_000)).header,
            "sections": page("Old own", 1).sections,
            "fetched_at": 1_000,
        });
        fs::write(&own_path, serde_json::to_vec(&pre_w7).unwrap()).unwrap();
        let (legacy_own, legacy_own_at) = load_in(&dir, &own, "en", None).unwrap();
        assert_eq!(legacy_own.header.as_ref().unwrap().title, "Old own");
        assert_eq!(
            legacy_own_at, None,
            "legacy file with missing language loads as stale for en"
        );

        // re-saving an edited page keeps the caller's custom fetched_at intact
        let town = page_ticket(&own);
        save_in(&dir, &own, Some(page("Renamed own", 2)), town, opts(70_000));
        let (updated_own, own_at) = load_in(&dir, &own, "en", None).unwrap();
        assert_eq!(updated_own.header.as_ref().unwrap().title, "Renamed own");
        assert!(updated_own.header.as_ref().unwrap().editable);
        assert_eq!(
            updated_own.header_tracks()[0].set_video_id.as_deref(),
            Some("entry")
        );
        assert_eq!(own_at, Some(70_000));

        let tedit = page_ticket(&own);
        save_in(&dir, &own, Some(page("Edited own", 3)), tedit, opts(70_000));
        let (edited_own, edited_at) = load_in(&dir, &own, "en", None).unwrap();
        assert_eq!(edited_own.header.as_ref().unwrap().title, "Edited own");
        assert_eq!(edited_own.header_tracks().len(), 3);
        assert_eq!(
            edited_at,
            Some(70_000),
            "edited re-save preserves custom fetched_at"
        );

        fs::write(stale_mark(&dir), []).unwrap();
        assert_eq!(title(&dir, &theirs), None, "the last account's");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(stale_mark(&dir));
    }

    #[test]
    fn per_route_ttls_and_extra_kept_routes() {
        use crate::api::{SearchKind, UPLOADED_ALBUM, UPLOADED_ARTIST, UploadList};

        assert_eq!(
            page_ttl(&Route::Album("MPREb_1".into())),
            Duration::from_secs(7 * 24 * 60 * 60)
        );
        assert_eq!(
            page_ttl(&Route::Artist("UC1".into())),
            Duration::from_secs(12 * 60 * 60)
        );
        assert_eq!(
            page_ttl(&Route::Genre("g1".into())),
            Duration::from_secs(12 * 60 * 60)
        );
        assert_eq!(page_ttl(&Route::Explore), Duration::from_secs(2 * 60 * 60));
        assert_eq!(page_ttl(&Route::Home), Duration::from_secs(30 * 60));
        assert_eq!(
            page_ttl(&Route::Playlist("PL1".into())),
            Duration::from_secs(30 * 60)
        );
        assert_eq!(
            page_ttl(&Route::Podcast("PLshow".into())),
            Duration::from_secs(30 * 60)
        );
        assert_eq!(
            page_ttl(&Route::LibraryAlbums),
            Duration::from_secs(30 * 60)
        );
        assert_eq!(
            page_ttl(&Route::Search("q".into(), Some(SearchKind::Songs))),
            Duration::from_secs(15 * 60)
        );
        assert_eq!(page_ttl(&Route::History), Duration::ZERO);
        assert_eq!(
            page_ttl(&Route::Album(format!("{UPLOADED_ALBUM}x"))),
            Duration::from_secs(30 * 60)
        );

        let album = Route::Album("MPREb_1".into());
        assert!(page_is_fresh(&album, Some(1_000), 1_000 + 60));
        assert!(!page_is_fresh(
            &album,
            Some(1_000),
            1_000 + 7 * 24 * 60 * 60
        ));
        assert!(!page_is_fresh(&album, None, 2_000));
        assert!(!page_is_fresh(&album, Some(2_000), 1_999), "clock put back");
        assert!(!page_is_fresh(&Route::History, Some(1_000), 1_000));

        for kept in [
            Route::Explore,
            Route::Genre("g1".into()),
            Route::Album("MPREb_1".into()),
            Route::Artist("UC1".into()),
            Route::Playlist("PL1".into()),
            Route::Podcast("PLshow".into()),
            Route::LibraryPlaylists,
            Route::LibraryAlbums,
            Route::LibraryArtists,
            Route::LibrarySongs,
            Route::LibraryPodcasts,
        ] {
            assert!(keeps_page(&kept), "{kept:?} should be kept on disk");
        }
        for skipped in [
            Route::Home,
            Route::Library,
            Route::History,
            Route::Downloads,
            Route::Uploads(UploadList::Songs),
            Route::Album(format!("{UPLOADED_ALBUM}x")),
            Route::Artist(format!("{UPLOADED_ARTIST}x")),
        ] {
            assert!(!keeps_page(&skipped), "{skipped:?} should not be kept here");
        }
    }

    #[test]
    fn sweeps_what_a_run_cut_short() {
        let root = std::env::temp_dir().join(format!("lily-sweep-{}", std::process::id()));
        let dir = root.join("pages");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pages.3.old")).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.json"), "{}").unwrap();
        fs::write(dir.join("a.1.tmp"), "").unwrap();
        fs::write(root.join("keep.old"), "").unwrap();

        sweep_in(&dir);
        assert!(dir.join("a.json").exists());
        assert!(!dir.join("a.1.tmp").exists());
        assert!(!root.join("pages.3.old").exists());
        assert!(root.join("keep.old").exists(), "not a folder of pages");

        fs::write(stale_mark(&dir), []).unwrap();
        sweep_in(&dir);
        assert!(
            !dir.exists() && !stale_mark(&dir).exists(),
            "the last account's"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cached_header_thumbnail_reads_portrait_without_touching_mtime() {
        let dir = std::env::temp_dir().join(format!("lily-page-thumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let route = Route::Artist("UCthumb1".into());
        let artist_page = Page {
            header: Some(Header {
                title: "Artist".into(),
                thumb: Some("https://lh3.googleusercontent.com/b=w1440-h600".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        save(&dir, &route, artist_page);
        let file = dir.join(file_name(&route).unwrap());
        let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let before = fs::metadata(&file).unwrap().modified().unwrap();

        assert_eq!(
            cached_header_thumbnail_in(&dir, &route).as_deref(),
            Some("https://lh3.googleusercontent.com/b=w240-h240-p-l80-rj")
        );
        assert_eq!(
            fs::metadata(&file).unwrap().modified().unwrap(),
            before,
            "probing header thumbnail must not touch LRU mtime"
        );

        let evil = Route::Artist("UCevil".into());
        let evil_page = Page {
            header: Some(Header {
                title: "Evil".into(),
                thumb: Some("https://evil.example/portrait.jpg".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        save(&dir, &evil, evil_page);
        assert_eq!(cached_header_thumbnail_in(&dir, &evil), None);
        assert_eq!(
            cached_header_thumbnail_in(&dir, &Route::Artist("UCmissing".into())),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
