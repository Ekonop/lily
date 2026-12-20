//! Lyrics sites other than YouTube, each a miss on any failure, as YouTube's
//! own lyrics stand without them.

use std::{borrow::Cow, cell::Cell, collections::HashSet, sync::LazyLock};

use serde::Deserialize;
use serde_json::Value;
use tokio::task::JoinSet;

use super::{Lyrics, Source, formats, matching, search, site_cache::SiteCache};
use crate::api::Track;

pub(super) const LRC_RED: &str = Source::LrcRed.label();
pub(super) const KUGOU: &str = Source::KuGou.label();
const LRCLIB: &str = Source::Lrclib.label();
pub(super) use crate::http::{
    KUGOU_LYRIC_HOST, KUGOU_SEARCH_HOST, LRC_RED_HOST, LRCLIB_HOST, NETEASE_HOST,
};
pub(super) const NETEASE: &str = Source::NetEase.label();
const KUGOU_PAGE_SIZE: &str = "5";
/// Each NetEase search hit costs a lyrics fetch, so the page is kept small.
const NETEASE_LIMIT: usize = 5;
const NETEASE_PAGE_SIZE: &str = "5";
/// Larger answers are no lyrics.
pub(super) const MAX_BODY: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DirectKey {
    source: Source,
    video_id: String,
    title: String,
    artist: String,
    duration: Option<u32>,
}

impl DirectKey {
    fn new(source: Source, track: &Track) -> Self {
        Self {
            source,
            video_id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist_names(),
            duration: track.duration,
        }
    }
}

/// A site's lyrics and whether asking failed.
type DirectOutcome = (Option<Lyrics>, bool);
type DirectCache = SiteCache<DirectKey, DirectOutcome>;

/// Failures stay uncached so transient outages aren't kept as misses.
fn clean(outcome: &DirectOutcome) -> bool {
    !outcome.1
}

impl DirectCache {
    /// `fetch`'s lyrics through the cache, its failure passed on to the caller's `FAILED`.
    async fn lyrics<F, Fut>(&self, key: DirectKey, fetch: F) -> Option<Lyrics>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<Lyrics>> + Send + 'static,
    {
        let fetch = move || {
            let fut = fetch();
            FAILED.scope(Cell::new(false), async move {
                let lyrics = fut.await;
                (lyrics, FAILED.with(Cell::get))
            })
        };
        let (lyrics, failed) = self.get_or_fetch(key, fetch).await.unwrap_or((None, true));
        if failed {
            mark_failed();
        }
        lyrics
    }
}

static DIRECT_CACHE: LazyLock<DirectCache> = LazyLock::new(|| SiteCache::new(clean));

/// A direct site's lyrics through the cache, for a song with an artist and length.
async fn direct<Fut>(
    source: Source,
    track: &Track,
    fetch: impl FnOnce(Track) -> Fut,
) -> Option<Lyrics>
where
    Fut: Future<Output = Option<Lyrics>> + Send + 'static,
{
    matching::artist(track)?;
    track.duration?;
    // Cloned only on a miss.
    DIRECT_CACHE
        .lyrics(DirectKey::new(source, track), || fetch(track.clone()))
        .await
}

pub(super) fn trim_cache() {
    DIRECT_CACHE.trim();
}

/// One hit of a manual search on a lyrics site.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub source: Source,
    pub record: String,
    pub title: String,
    pub artist: String,
    pub duration: Option<u32>,
    pub lyrics: Lyrics,
}

tokio::task_local! {
    /// Set by a request failing other than with a 404, so a site that went
    /// unanswered is told from one without the lyrics.
    pub(super) static FAILED: Cell<bool>;
}

/// Marks the current site lookup as failed so callers don't cache it as a clean miss.
fn mark_failed() {
    // Unset outside `within`, where nothing asks.
    let _ = FAILED.try_with(|failed| failed.set(true));
}

/// `Ok(None)` for a 404, these sites' miss; the error is kept for a manual
/// search to show.
async fn get_result(
    host: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Option<Vec<u8>>, String> {
    let request = crate::http::lyrics_client()
        .get(format!("https://{host}{path}"))
        .query(query);
    let response = crate::http::send_unless_busy(request).await.map_err(|e| {
        log::debug!("lyrics from {host}: {e}");
        e
    })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    read_result(response).await.map(Some)
}

/// `None` on any failure, a 404 included, or while held.
async fn get(host: &str, path: &str, query: &[(&str, &str)]) -> Option<Vec<u8>> {
    match get_result(host, path, query).await {
        Ok(body) => body,
        Err(_) => {
            mark_failed();
            None
        }
    }
}

/// The body of a successful answer, read up to `MAX_BODY`, its error
/// without the URL.
async fn read_result(response: reqwest::Response) -> Result<Vec<u8>, String> {
    let response = response.error_for_status().map_err(|e| {
        let err = e.without_url().to_string();
        log::debug!("lyrics: {err}");
        err
    })?;
    crate::http::body(response, MAX_BODY).await.map_err(|e| {
        log::debug!("lyrics: {e}");
        e
    })
}

pub(super) async fn read(response: reqwest::Response) -> Option<Vec<u8>> {
    read_result(response).await.ok()
}

fn rounded_seconds(duration: Option<f64>) -> Option<u32> {
    let secs = duration.filter(|d| d.is_finite() && *d >= 0.0)?.round();
    (secs <= f64::from(u32::MAX)).then_some(secs as u32)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: Option<u64>,
    track_name: Option<String>,
    artist_name: Option<String>,
    duration: Option<f64>,
    instrumental: Option<bool>,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}

#[derive(Debug, PartialEq)]
enum LrclibLookup {
    Lyrics(Box<Lyrics>),
    /// Confirmed instrumental for the matching song, so skip `/api/search`.
    Instrumental,
    Miss,
}

/// LRCLIB's community lyrics, found by name and length, as it knows no video
/// IDs.
// shortcut: line timing only; its `lyricsfile` has word timing for many
// songs, worth reading should lrc.red go quiet.
pub(super) async fn lrclib(track: &Track) -> Option<Lyrics> {
    direct(Source::Lrclib, track, |t| async move {
        lrclib_uncached(&t).await
    })
    .await
}

async fn lrclib_uncached(track: &Track) -> Option<Lyrics> {
    let artist = matching::artist(track)?;
    let duration = track.duration?.to_string();
    let title = matching::title(&track.title);
    let named = [("track_name", title.as_str()), ("artist_name", &artist)];
    let exact = get(
        LRCLIB_HOST,
        "/api/get",
        &[named[0], named[1], ("duration", &duration)],
    )
    .await;
    match exact_lookup(exact.as_deref(), track) {
        LrclibLookup::Lyrics(found) => return Some(*found),
        LrclibLookup::Instrumental => return None,
        LrclibLookup::Miss => {}
    }
    // The exact lookup wants the length to the second, which a record a little
    // off misses.
    let body = get(LRCLIB_HOST, "/api/search", &named).await?;
    let Ok(records) = serde_json::from_slice::<Vec<Record>>(&body) else {
        mark_failed();
        return None;
    };
    searched(records, track)
}

/// A manual search by whatever title and artist the user typed.
pub(super) async fn lrclib_search(title: &str, artist: &str) -> Result<Vec<SearchResult>, String> {
    let both = [("track_name", title), ("artist_name", artist)];
    let query: &[(&str, &str)] = if artist.is_empty() { &both[..1] } else { &both };
    let Some(data) = get_result(LRCLIB_HOST, "/api/search", query).await? else {
        return Ok(Vec::new());
    };
    Ok(lrclib_results(&data))
}

/// Every search row with lyrics, whatever the song, as the user picks.
fn lrclib_results(data: &[u8]) -> Vec<SearchResult> {
    let Ok(records) = serde_json::from_slice::<Vec<Record>>(data) else {
        return Vec::new();
    };
    let mut found: Vec<SearchResult> = Vec::with_capacity(records.len());
    for rec in records {
        let (Some(id), Some(title)) = (rec.id, rec.track_name) else {
            continue;
        };
        let Some(lyrics) = lrclib_lyrics(rec.synced_lyrics.as_deref(), rec.plain_lyrics.as_deref())
        else {
            continue;
        };
        let artist = rec.artist_name.unwrap_or_default();
        let duration = rounded_seconds(rec.duration);
        // Repeat uploads that would list identically are shown once; a page is short.
        let repeat = found.iter().any(|r| {
            r.title == title
                && r.artist == artist
                && r.duration == duration
                && r.lyrics.is_synced() == lyrics.is_synced()
        });
        if !repeat {
            found.push(SearchResult {
                source: Source::Lrclib,
                record: id.to_string(),
                title,
                artist,
                duration,
                lyrics,
            });
        }
    }
    found
}

pub(super) async fn lrclib_record(record: &str) -> Option<Lyrics> {
    if !search::is_valid_record(Source::Lrclib, record) {
        return None;
    }
    let data = get(LRCLIB_HOST, &format!("/api/get/{record}"), &[]).await?;
    let Ok(rec) = serde_json::from_slice::<Record>(&data) else {
        mark_failed();
        return None;
    };
    lrclib_lyrics(rec.synced_lyrics.as_deref(), rec.plain_lyrics.as_deref())
}

fn exact_lookup(data: Option<&[u8]>, track: &Track) -> LrclibLookup {
    let Some(data) = data else {
        return LrclibLookup::Miss;
    };
    let Ok(rec) = serde_json::from_slice::<Record>(data) else {
        mark_failed();
        return LrclibLookup::Miss;
    };
    record(rec, track)
}

/// The first timed record of the track's song, else the first untimed one.
fn searched(records: Vec<Record>, track: &Track) -> Option<Lyrics> {
    let matcher = matching::TrackMatch::new(track);
    let mut plain = None;
    for found in records
        .into_iter()
        .filter_map(|r| match record_with(r, &matcher) {
            LrclibLookup::Lyrics(lyrics) => Some(*lyrics),
            LrclibLookup::Instrumental | LrclibLookup::Miss => None,
        })
    {
        if found.is_synced() {
            return Some(found);
        }
        plain = plain.or(Some(found));
    }
    plain
}

/// Distinguishes matching lyrics, confirmed instrumentals, and non-matching misses.
fn record(record: Record, track: &Track) -> LrclibLookup {
    record_with(record, &matching::TrackMatch::new(track))
}

fn record_with(record: Record, matcher: &matching::TrackMatch) -> LrclibLookup {
    let (Some(track_name), Some(artist_name)) =
        (record.track_name.as_deref(), record.artist_name.as_deref())
    else {
        return LrclibLookup::Miss;
    };
    if !matcher.same_song(track_name, artist_name, record.duration) {
        return LrclibLookup::Miss;
    }
    if record.instrumental == Some(true) {
        return LrclibLookup::Instrumental;
    }
    match lrclib_lyrics(
        record.synced_lyrics.as_deref(),
        record.plain_lyrics.as_deref(),
    ) {
        Some(lyrics) => LrclibLookup::Lyrics(Box::new(lyrics)),
        None => LrclibLookup::Miss,
    }
}

/// The timed lyrics, else the text if there is any.
pub(super) fn lrclib_lyrics(synced: Option<&str>, plain: Option<&str>) -> Option<Lyrics> {
    synced
        .and_then(|synced| formats::lrc(synced, LRCLIB))
        .or_else(|| {
            let plain = plain.filter(|text| !text.trim().is_empty())?;
            Some(Lyrics::plain(plain, LRCLIB.to_owned()))
        })
        .filter(Lyrics::within_limits)
}

/// Apple Music's lyrics, often word by word, as lrc.red keeps them by ISRC.
pub(super) async fn lrc_red(track: &Track) -> Option<Lyrics> {
    direct(Source::LrcRed, track, |t| async move {
        lrc_red_uncached(&t).await
    })
    .await
}

async fn lrc_red_uncached(track: &Track) -> Option<Lyrics> {
    let artist = matching::artist(track)?;
    let title = matching::title(&track.title);
    let mut isrc = lrc_red_search(&title, &artist, track).await;
    if isrc.is_none()
        && let Some((title, artist)) = simplified(&title, &artist)
    {
        isrc = lrc_red_search(&title, &artist, track).await;
    }
    let ttml = get(LRC_RED_HOST, &format!("/s/{}.ttml", isrc?), &[]).await?;
    formats::ttml(std::str::from_utf8(&ttml).ok()?, LRC_RED)
}

/// Whether `lrc_red` searches only under the names the hub is sent, with
/// nothing cut or simplified.
pub(super) fn lrc_red_searches_as_given(track: &Track) -> bool {
    let Some(artist) = matching::artist(track) else {
        return true;
    };
    let title = matching::title(&track.title);
    title == track.title && artist == track.artist_names() && simplified(&title, &artist).is_none()
}

/// Whether direct KuGou searches under the exact title and artist the hub already sent.
pub(super) fn kugou_searches_as_given(track: &Track) -> bool {
    let Some(artist) = matching::artist(track) else {
        return true;
    };
    matching::title(&track.title) == track.title && artist == track.artist_names()
}

/// The names in Simplified, as Chinese songs are filed, should that change
/// them; never with kana, as Japanese kanji aren't Chinese to simplify.
fn simplified<'a>(title: &'a str, artist: &'a str) -> Option<(Cow<'a, str>, Cow<'a, str>)> {
    let kana = |text: &str| text.chars().any(|c| ('\u{3040}'..'\u{3100}').contains(&c));
    if kana(title) || kana(artist) {
        return None;
    }
    let names = (matching::simplified(title), matching::simplified(artist));
    (names.0 != title || names.1 != artist).then_some(names)
}

async fn lrc_red_search(title: &str, artist: &str, track: &Track) -> Option<String> {
    let duration = track.duration?.to_string();
    // No album: lrc.red takes it as a filter, and YouTube's often names another
    // edition.
    let query = [
        ("track", title),
        ("artist", artist),
        ("duration", &duration),
    ];
    isrc(&get(LRC_RED_HOST, "/api/v1", &query).await?, track)
}

#[derive(Deserialize)]
struct LrcRedResults {
    results: Vec<LrcRedResult>,
}

#[derive(Deserialize)]
struct LrcRedResult {
    timing_type: Option<String>,
    track_name: String,
    artist_name: String,
    duration: Option<f64>,
    isrc: Option<String>,
}

/// The ISRC of the first timed result that is the track's own recording, as
/// the search returns whatever is nearest. The path is built from a checked
/// ISRC, so nothing else can enter it.
fn isrc(data: &[u8], track: &Track) -> Option<String> {
    let Ok(found) = serde_json::from_slice::<LrcRedResults>(data) else {
        mark_failed();
        return None;
    };
    let matcher = matching::TrackMatch::new(track);
    found.results.into_iter().find_map(|result| {
        let timed = result.timing_type.as_deref() != Some("none");
        let song = matcher.same_song(&result.track_name, &result.artist_name, result.duration);
        let isrc = result.isrc.filter(|_| timed && song)?.to_ascii_uppercase();
        is_isrc(&isrc).then_some(isrc)
    })
}

/// Two letters, three letters or digits, seven digits.
fn is_isrc(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 12
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..5]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && b[5..].iter().all(u8::is_ascii_digit)
}

/// KuGou's lyrics, timed word by word, which fill in many Chinese and
/// Japanese songs Apple Music lacks: three requests to China, in turn.
pub(super) async fn kugou(track: &Track) -> Option<Lyrics> {
    direct(
        Source::KuGou,
        track,
        |t| async move { kugou_uncached(&t).await },
    )
    .await
}

async fn kugou_uncached(track: &Track) -> Option<Lyrics> {
    let artist = matching::artist(track)?;
    let duration = track.duration?;
    let keyword = format!("{} {artist}", matching::title(&track.title));
    let query = [
        ("format", "json"),
        ("keyword", &keyword),
        ("page", "1"),
        ("pagesize", KUGOU_PAGE_SIZE),
        ("showtype", "1"),
    ];
    let hash = kugou_hash(
        &get(KUGOU_SEARCH_HOST, "/api/v3/search/song", &query).await?,
        track,
    )?;
    // The hash names the recording; a search by name alone often finds
    // another version's lyrics.
    let ms = (u64::from(duration) * 1000).to_string();
    let query = [
        ("ver", "1"),
        ("man", "yes"),
        ("client", "mobi"),
        ("keyword", ""),
        ("duration", &ms),
        ("hash", &hash),
    ];
    let (id, key) = kugou_candidate(&get(KUGOU_LYRIC_HOST, "/search", &query).await?, track)?;
    let query = [
        ("ver", "1"),
        ("client", "pc"),
        ("id", &id),
        ("accesskey", &key),
        ("fmt", "krc"),
        ("charset", "utf8"),
    ];
    let body = get(KUGOU_LYRIC_HOST, "/download", &query).await?;
    let Ok(file) = serde_json::from_slice::<Value>(&body) else {
        mark_failed();
        return None;
    };
    formats::krc(&formats::krc_text(file.get("content")?.as_str()?)?, KUGOU)
}

#[derive(Deserialize)]
struct KuGouSearch {
    data: KuGouSongs,
}

#[derive(Deserialize)]
struct KuGouSongs {
    info: Vec<KuGouSong>,
}

#[derive(Deserialize)]
struct KuGouSong {
    songname: String,
    singername: String,
    duration: f64,
    hash: String,
}

/// The hash of the nearest-length result that is the track's own recording.
fn kugou_hash(data: &[u8], track: &Track) -> Option<String> {
    let length = f64::from(track.duration?);
    let Ok(found) = serde_json::from_slice::<KuGouSearch>(data) else {
        mark_failed();
        return None;
    };
    let matcher = matching::TrackMatch::new(track);
    found
        .data
        .info
        .into_iter()
        .filter(|song| {
            !song.hash.is_empty()
                && song.hash.bytes().all(|c| c.is_ascii_hexdigit())
                && matcher.same_song(&song.songname, &song.singername, Some(song.duration))
        })
        .min_by(|a, b| {
            (a.duration - length)
                .abs()
                .total_cmp(&(b.duration - length).abs())
        })
        .map(|song| song.hash)
}

#[derive(Deserialize)]
struct KuGouCandidates {
    candidates: Vec<KuGouCandidate>,
}

#[derive(Deserialize)]
struct KuGouCandidate {
    /// A string or a number.
    id: Value,
    accesskey: String,
    song: String,
    singer: String,
    duration: f64,
}

/// The first lyrics filed under the track's song, as the hash also brings up
/// uploads of others.
fn kugou_candidate(data: &[u8], track: &Track) -> Option<(String, String)> {
    let Ok(found) = serde_json::from_slice::<KuGouCandidates>(data) else {
        mark_failed();
        return None;
    };
    let matcher = matching::TrackMatch::new(track);
    found.candidates.into_iter().find_map(|candidate| {
        let id = match candidate.id {
            Value::String(id) => id,
            Value::Number(id) => id.as_u64()?.to_string(),
            _ => return None,
        };
        let seconds = Some(candidate.duration / 1000.0);
        matcher
            .same_song(&candidate.song, &candidate.singer, seconds)
            .then_some((id, candidate.accesskey))
    })
}

#[derive(Debug, PartialEq)]
struct NetEaseSong {
    id: String,
    title: String,
    artist: String,
    duration: f64,
}

#[derive(Deserialize)]
struct NetEaseSearch {
    code: Option<i64>,
    result: Option<NetEaseResult>,
}

#[derive(Deserialize)]
struct NetEaseResult {
    songs: Option<Vec<NetEaseRawSong>>,
}

#[derive(Deserialize)]
struct NetEaseRawSong {
    id: Option<u64>,
    name: Option<String>,
    artists: Option<Vec<NetEaseArtist>>,
    duration: Option<f64>,
}

#[derive(Deserialize)]
struct NetEaseArtist {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetEaseLyric {
    code: Option<i64>,
    pure_music: Option<bool>,
    nolyric: Option<bool>,
    lrc: Option<NetEaseLrc>,
}

#[derive(Deserialize)]
struct NetEaseLrc {
    lyric: Option<String>,
}

fn netease_search_query(keywords: &str) -> [(&'static str, &str); 4] {
    [
        ("s", keywords),
        ("type", "1"),
        ("limit", NETEASE_PAGE_SIZE),
        ("offset", "0"),
    ]
}

/// NetEase Cloud Music's line-timed lyrics, strong on Chinese, Japanese and
/// Korean songs.
pub(super) async fn netease(track: &Track) -> Option<Lyrics> {
    direct(Source::NetEase, track, |t| async move {
        netease_uncached(&t).await
    })
    .await
}

async fn netease_uncached(track: &Track) -> Option<Lyrics> {
    let artist = matching::artist(track)?;
    let keywords = format!("{} {artist}", matching::title(&track.title));
    let query = netease_search_query(&keywords);
    let found = get(NETEASE_HOST, "/api/search/get", &query).await?;
    let record = netease_id(&found, track)?;
    netease_record(&record).await
}

pub(super) async fn netease_record(record: &str) -> Option<Lyrics> {
    if !search::is_valid_record(Source::NetEase, record) {
        return None;
    }
    let data = get(
        NETEASE_HOST,
        "/api/song/lyric",
        &[("id", record), ("lv", "1")],
    )
    .await?;
    netease_lyrics(&data)
}

/// A manual search; only hits with lyrics are listed, so each one's is fetched.
pub(super) async fn netease_search(title: &str, artist: &str) -> Result<Vec<SearchResult>, String> {
    let keywords = if artist.is_empty() {
        Cow::Borrowed(title)
    } else {
        Cow::Owned(format!("{title} {artist}"))
    };
    let query = netease_search_query(keywords.as_ref());
    netease_search_with(
        get_result(NETEASE_HOST, "/api/search/get", &query),
        |id| async move { netease_record(&id).await },
    )
    .await
}

/// Each hit's lyrics fetched at once, kept in the search's order.
async fn netease_search_with<SFut, RFut>(
    search: SFut,
    mut fetch_record: impl FnMut(String) -> RFut,
) -> Result<Vec<SearchResult>, String>
where
    SFut: Future<Output = Result<Option<Vec<u8>>, String>>,
    RFut: Future<Output = Option<Lyrics>> + Send + 'static,
{
    let Some(found) = search.await? else {
        return Ok(Vec::new());
    };
    let mut hits = netease_songs(&found);
    hits.truncate(NETEASE_LIMIT);
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    let mut tasks = JoinSet::new();
    for (index, song) in hits.iter().enumerate() {
        let fut = fetch_record(song.id.clone());
        tasks.spawn(async move { (index, fut.await) });
    }
    let mut texts: Vec<Option<Lyrics>> = vec![None; hits.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, lyrics)) = joined {
            texts[index] = lyrics;
        }
    }
    Ok(hits
        .into_iter()
        .zip(texts)
        .filter_map(|(song, lyrics)| {
            Some(SearchResult {
                source: Source::NetEase,
                record: song.id,
                title: song.title,
                artist: song.artist,
                duration: rounded_seconds(Some(song.duration)),
                lyrics: lyrics?,
            })
        })
        .collect())
}

fn netease_songs(data: &[u8]) -> Vec<NetEaseSong> {
    let Ok(found) = serde_json::from_slice::<NetEaseSearch>(data) else {
        mark_failed();
        return Vec::new();
    };
    if found.code != Some(200) {
        mark_failed();
        return Vec::new();
    }
    let Some(songs) = found.result.and_then(|r| r.songs) else {
        return Vec::new();
    };
    let mut seen = HashSet::with_capacity(songs.len());
    songs
        .into_iter()
        .filter_map(|song| {
            let (Some(id), Some(title), Some(ms)) = (song.id, song.name, song.duration) else {
                return None;
            };
            if id == 0 || title.is_empty() || !ms.is_finite() || ms < 0.0 || !seen.insert(id) {
                return None;
            }
            let mut artist = String::new();
            for (i, name) in song
                .artists
                .into_iter()
                .flatten()
                .filter_map(|a| a.name)
                .enumerate()
            {
                if i > 0 {
                    artist.push_str(", ");
                }
                artist.push_str(&name);
            }
            Some(NetEaseSong {
                id: id.to_string(),
                title,
                artist,
                duration: ms / 1000.0,
            })
        })
        .collect()
}

/// The track's song among the hits, nearest in length, as covers share names.
fn netease_id(data: &[u8], track: &Track) -> Option<String> {
    let length = f64::from(track.duration?);
    let matcher = matching::TrackMatch::new(track);
    netease_songs(data)
        .into_iter()
        .filter(|song| matcher.same_song(&song.title, &song.artist, Some(song.duration)))
        .min_by(|a, b| {
            (a.duration - length)
                .abs()
                .total_cmp(&(b.duration - length).abs())
        })
        .map(|song| song.id)
}

/// Its LRC without the credit lines NetEase puts first or at time zero.
fn netease_lyrics(data: &[u8]) -> Option<Lyrics> {
    let Ok(found) = serde_json::from_slice::<NetEaseLyric>(data) else {
        mark_failed();
        return None;
    };
    if found.code != Some(200) {
        mark_failed();
        return None;
    }
    if found.pure_music == Some(true) || found.nolyric == Some(true) {
        return None;
    }
    let text = found.lrc.and_then(|lrc| lrc.lyric)?;
    let mut sung = String::with_capacity(text.len());
    let mut head = true;
    for line in text
        .strip_prefix('\u{FEFF}')
        .unwrap_or(&text)
        .split([
            '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .filter(|line| !line.is_empty())
    {
        let (stamp, words) = line
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
            .map_or((None, line), |(stamp, words)| (Some(stamp), words));
        let at_zero = stamp.is_some_and(|s| s.bytes().all(|b| matches!(b, b'0' | b':' | b'.')));
        if (head || at_zero) && is_credit(words) {
            continue;
        }
        head &= words.trim().is_empty();
        if !sung.is_empty() {
            sung.push('\n');
        }
        sung.push_str(line);
    }
    formats::lrc(&sung, NETEASE).filter(Lyrics::within_limits)
}

/// NetEase's "作词 : Name" or "Mixing Engineer : Name" credits: a short label
/// with no sentence in it.
fn is_credit(words: &str) -> bool {
    let Some((role, _)) = words.trim_start().split_once(" : ") else {
        return false;
    };
    role.split_whitespace().count() <= 3 && !role.contains([',', '.', '!', '?'])
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::api::ArtistRef;

    fn track(title: &str, artist: Option<&str>, duration: Option<u32>) -> Track {
        Track {
            id: "dummyVideo1".into(),
            title: title.into(),
            artists: artist
                .map(|name| ArtistRef {
                    id: None,
                    name: name.into(),
                })
                .into_iter()
                .collect(),
            duration,
            ..Track::default()
        }
    }

    #[tokio::test]
    async fn reads_bodies_up_to_the_cap() {
        let answer = |status: u16, body: Vec<u8>| {
            reqwest::Response::from(
                ::http::Response::builder()
                    .status(status)
                    .body(body)
                    .unwrap(),
            )
        };
        assert_eq!(
            read(answer(200, b"Alpha".into())).await,
            Some(b"Alpha".into())
        );
        assert_eq!(read(answer(404, b"Alpha".into())).await, None);
        assert_eq!(read(answer(200, vec![0; MAX_BODY + 1])).await, None);
    }

    fn lrclib_answer(lyrics: &str) -> Record {
        serde_json::from_str(&format!(
            r#"{{"id":390,"trackName":"Dummy Song","artistName":"Dummy Artist","albumName":"Dummy Album","duration":200.0,{lyrics},"hasWordSync":false,"lyricsfile":null}}"#
        ))
        .unwrap()
    }

    fn dummy() -> Track {
        track("Dummy Song", Some("Dummy Artist"), Some(200))
    }

    #[test]
    fn lrclib_prefers_synced_lyrics() {
        let answer = lrclib_answer(
            r#""instrumental":false,"plainLyrics":"Alpha\nBeta","syncedLyrics":"[00:13.13]Alpha\n[00:16.56]\n[00:27.16]Beta""#,
        );
        let LrclibLookup::Lyrics(found) = record(answer, &dummy()) else {
            panic!("expected lyrics");
        };
        assert_eq!(found.lines, ["Alpha", "♪", "Beta"]);
        assert_eq!(found.starts, [13.13, 16.56, 27.16]);
        assert_eq!(found.source, LRCLIB);
    }

    #[test]
    fn lrclib_falls_back_to_plain_lyrics() {
        let answer = lrclib_answer(
            r#""instrumental":false,"plainLyrics":"Alpha\n\nBeta\n","syncedLyrics":null"#,
        );
        assert_eq!(
            record(answer, &dummy()),
            LrclibLookup::Lyrics(Box::new(Lyrics::plain("Alpha\n\nBeta", LRCLIB.into())))
        );
    }

    #[test]
    fn lrclib_instrumental_skips_search() {
        let none = lrclib_answer(r#""instrumental":true,"plainLyrics":null,"syncedLyrics":null"#);
        assert_eq!(record(none, &dummy()), LrclibLookup::Instrumental);
        let stamp =
            lrclib_answer(r#""instrumental":true,"plainLyrics":"","syncedLyrics":"[00:00.00]""#);
        assert_eq!(record(stamp, &dummy()), LrclibLookup::Instrumental);
        let raw = br#"{"id":1,"trackName":"Dummy Song","artistName":"Dummy Artist","duration":200.0,"instrumental":true,"plainLyrics":null,"syncedLyrics":null}"#;
        assert_eq!(
            exact_lookup(Some(raw), &dummy()),
            LrclibLookup::Instrumental
        );
        let other = lrclib_answer(
            r#""instrumental":false,"plainLyrics":"Alpha","syncedLyrics":"[00:01.00]Alpha""#,
        );
        assert_eq!(
            record(
                other,
                &track("Another Tune Entirely", Some("Dummy Artist"), Some(200))
            ),
            LrclibLookup::Miss
        );
        assert!(kugou_searches_as_given(&dummy()));
        assert!(!kugou_searches_as_given(&track(
            "Dummy Song (Official Audio)",
            Some("Dummy Artist"),
            Some(200)
        )));
    }

    #[test]
    fn lrclib_searches_for_the_first_timed_record_of_the_song() {
        let records = serde_json::from_str(
            r#"[{"trackName":"Dummy Song","artistName":"Dummy Artist","duration":198.4,"instrumental":false,"plainLyrics":"Plain","syncedLyrics":null},
                {"trackName":"Dummy Song","artistName":"Dummy Artist","duration":230,"instrumental":false,"plainLyrics":"Far","syncedLyrics":"[00:01.00]Far"},
                {"trackName":"Dummy Song","artistName":"Dummy Artist","duration":201.6,"instrumental":false,"plainLyrics":"Timed","syncedLyrics":"[00:01.00]Timed"}]"#,
        )
        .unwrap();
        let found = searched(records, &dummy()).unwrap();
        assert_eq!(
            (found.lines, found.starts),
            (vec!["Timed".to_owned()], vec![1.0])
        );
        assert_eq!(searched(Vec::new(), &dummy()), None);
    }

    fn lrc_red_results(items: &[String]) -> Vec<u8> {
        format!(
            r#"{{"results":[{}],"source":"HIT-LRC-RED","total":{}}}"#,
            items.join(","),
            items.len()
        )
        .into_bytes()
    }

    fn lrc_red_result(title: &str, duration: u32, isrc: &str, timing: &str) -> String {
        format!(
            r#"{{"album_name":"Album","artist_name":"BTS","duration":{duration},"id":1,"isrc":"{isrc}","lyricsUrl":"https://example.com/elsewhere.ttml","timing_type":"{timing}","track_name":"{title}"}}"#
        )
    }

    #[test]
    fn lrc_red_takes_the_first_result_of_the_same_recording() {
        let data = lrc_red_results(&[
            lrc_red_result("Dynamite (Live)", 199, "KRAAA2000001", "word"),
            lrc_red_result("Dynamite", 230, "KRAAA2000002", "word"),
            lrc_red_result("Dynamite", 199, "KRAAA2000009", "none"),
            lrc_red_result("Dynamite", 199, "kraaa2000003", "word"),
            lrc_red_result("Dynamite", 199, "KRAAA2000004", "word"),
        ]);
        let dynamite = track("Dynamite", Some("BTS"), Some(199));
        assert_eq!(isrc(&data, &dynamite).as_deref(), Some("KRAAA2000003"));
    }

    #[test]
    fn lrc_red_refuses_an_isrc_unfit_for_the_path() {
        let dynamite = track("Dynamite", Some("BTS"), Some(199));
        for bad in ["../KRAAA20000", "KRAAA200000", "KRAAA20000é1"] {
            let data = lrc_red_results(&[lrc_red_result("Dynamite", 199, bad, "word")]);
            assert_eq!(isrc(&data, &dynamite), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn lrc_red_misses_are_none() {
        let dynamite = track("Dynamite", Some("BTS"), Some(199));
        assert_eq!(isrc(&lrc_red_results(&[]), &dynamite), None);
        assert_eq!(isrc(b"<html>", &dynamite), None);
        assert_eq!(
            lrc_red(&track("Song", None, Some(200))).await,
            None,
            "no artist, so not asked"
        );
        assert_eq!(
            lrc_red(&track("Song", Some("Band"), None)).await,
            None,
            "no length, so not asked"
        );
    }

    fn sunny() -> Track {
        track("晴天", Some("周杰倫"), Some(270))
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn kugou_picks_the_nearest_recording_of_the_song() {
        let results = r#"{"data":{"info":[
            {"songname":"晴天 (Live)","singername":"周杰伦","duration":270,"hash":"AAAA0001"},
            {"songname":"晴天","singername":"Someone Else","duration":270,"hash":"AAAA0002"},
            {"songname":"晴天","singername":"周杰伦","duration":272,"hash":"AAAA0003"},
            {"songname":"晴天","singername":"周杰伦、Another","duration":269,"hash":"AAAA0004"},
            {"songname":"晴天","singername":"周杰伦","duration":269,"hash":"../evil"}
        ]}}"#;
        assert_eq!(
            kugou_hash(results.as_bytes(), &sunny()).as_deref(),
            Some("AAAA0004")
        );
    }

    /// Asks each site for a well-known song, so a change in their answers
    /// shows: `cargo test --locked live_sites_still_answer -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "asks lrc.red, LRCLIB and KuGou"]
    async fn live_sites_still_answer() {
        let (dynamite, sunny) = (track("Dynamite", Some("BTS"), Some(199)), sunny());
        let (lrc_red, lrclib, kugou) =
            tokio::join!(lrc_red(&dynamite), lrclib(&dynamite), kugou(&sunny));
        for (site, found, by_word) in [
            ("lrc.red", lrc_red, true),
            ("LRCLIB", lrclib, false),
            ("KuGou", kugou, true),
        ] {
            let found = found.unwrap_or_else(|| panic!("{site} found nothing"));
            println!(
                "{site}: {} lines, word timed: {}",
                found.lines.len(),
                found.is_word_synced()
            );
            assert!(found.is_synced() && found.lines.len() > 10, "{site}");
            assert_eq!(found.is_word_synced(), by_word, "{site}");
        }
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn kugou_takes_the_first_lyrics_filed_under_the_song() {
        let results = r#"{"candidates":[
            {"id":"1","accesskey":"K1","song":"晴天 (Cover)","singer":"Someone Else","duration":270000},
            {"id":2,"accesskey":"K2","song":"晴天","singer":"周杰伦","duration":269792},
            {"id":"3","accesskey":"K3","song":"晴天","singer":"周杰伦","duration":270000}
        ]}"#;
        assert_eq!(
            kugou_candidate(results.as_bytes(), &sunny()),
            Some(("2".into(), "K2".into()))
        );
        assert_eq!(kugou_candidate(b"{}", &sunny()), None);
    }

    const NETEASE_SEARCH_SAMPLE: &[u8] = br#"{"result":{"songs":[
        {"album":{"name":"Blinding Lights","id":83768303},"duration":200045,"artists":[{"name":"The Weeknd","id":185858}],"name":"Blinding Lights","id":1406633327},
        {"album":{"name":"After Hours (Deluxe)","id":142157337},"duration":201500,"artists":[{"name":"The Weeknd","id":185858}],"name":"Blinding Lights","id":1930178107},
        {"album":{"name":"Covers"},"duration":200000,"artists":[{"name":"Someone Else"}],"name":"Blinding Lights","id":7},
        {"duration":200000,"artists":[{"name":"The Weeknd"}],"name":"No ID"}
    ],"songCount":4},"code":200}"#;

    #[test]
    fn netease_picks_the_nearest_length_of_the_tracks_own_song() {
        let blinding = track("Blinding Lights", Some("The Weeknd"), Some(200));
        let songs = netease_songs(NETEASE_SEARCH_SAMPLE);
        let ids: Vec<&str> = songs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["1406633327", "1930178107", "7"]);
        assert_eq!(
            netease_id(NETEASE_SEARCH_SAMPLE, &blinding).as_deref(),
            Some("1406633327")
        );
        let other = track("Save Your Tears", Some("The Weeknd"), Some(200));
        assert_eq!(netease_id(NETEASE_SEARCH_SAMPLE, &other), None);
        assert_eq!(
            netease_id(
                NETEASE_SEARCH_SAMPLE,
                &track("Blinding Lights", Some("The Weeknd"), None)
            ),
            None
        );
        assert!(netease_songs(br#"{"result":{"songCount":0},"code":200}"#).is_empty());
        let collab = br#"{"result":{"songs":[{"id":42,"name":"Duet","duration":180500,"artists":[{"name":"A"},{"name":"B"}]}]},"code":200}"#;
        let collab_songs = netease_songs(collab);
        assert_eq!(collab_songs.len(), 1);
        assert_eq!(collab_songs[0].artist, "A, B");
        assert_eq!(collab_songs[0].duration, 180.5);
    }

    #[test]
    fn netease_reads_timed_lines_without_the_credits() {
        let answer = r#"{"sgc":false,"lrc":{"version":9,"lyric":"[00:00.000] 制作人 : The Weeknd/Max Martin\n[00:01.000] 作词 : Max Martin/Abel \"The Weeknd\" Tesfaye\n[00:13.564]Yeah\n[00:14.231]\n[00:27.244]I've been tryna call\n[00:30.028]I've been on my own for long enough\n"},"code":200}"#;
        let lyrics = netease_lyrics(answer.as_bytes()).unwrap();
        assert_eq!(
            lyrics.lines,
            [
                "Yeah",
                "♪",
                "I've been tryna call",
                "I've been on my own for long enough"
            ]
        );
        assert_eq!(lyrics.starts, [13.564, 14.231, 27.244, 30.028]);
        assert_eq!(lyrics.source, NETEASE);
        assert_eq!(lyrics.source, "Source: NetEase Cloud Music");
    }

    #[test]
    fn netease_keeps_a_credit_shaped_line_once_singing_starts() {
        let answer = r#"{"lrc":{"lyric":"[by:someone]\n[00:00.000] 作曲 : Max Martin\n[00:01.000] Mixing Engineer : Serban\n[00:02.000] 母带 : Tom\n[00:12.000]Oh\n[00:00.000] 编曲 : Oscar\n[00:20.000]Baby : don't go\n"},"code":200}"#;
        let lyrics = netease_lyrics(answer.as_bytes()).unwrap();
        assert_eq!(lyrics.lines, ["Oh", "Baby : don't go"]);
        assert_eq!(lyrics.starts, [12.0, 20.0]);
        assert!(!is_credit("Well, baby : don't go"));
        assert_eq!(lyrics.source, NETEASE);
    }

    #[test]
    fn netease_returns_none_for_instrumental_empty_or_failed_answers() {
        assert_eq!(
            netease_lyrics(br#"{"lrc":{"version":1,"lyric":""},"code":200}"#),
            None
        );
        assert_eq!(
            netease_lyrics(
                r#"{"pureMusic":true,"lrc":{"lyric":"[00:00.00]纯音乐，请欣赏\n"},"code":200}"#
                    .as_bytes()
            ),
            None
        );
        assert_eq!(netease_lyrics(br#"{"nolyric":true,"code":200}"#), None);
        assert_eq!(
            netease_lyrics(br#"{"lrc":{"lyric":"[00:01.00]Hi\n"},"code":400}"#),
            None
        );
        assert_eq!(netease_lyrics(b"<html>"), None);
    }

    #[test]
    fn lrclib_lists_every_record_with_lyrics_whatever_the_song() {
        let records = br#"[
            {"id":11,"trackName":"Other Song","artistName":"Someone","duration":198.6,"instrumental":false,"plainLyrics":"Plain","syncedLyrics":null},
            {"id":12,"trackName":"Tune","artistName":"Band","duration":120,"instrumental":true,"plainLyrics":null,"syncedLyrics":null},
            {"trackName":"No ID","artistName":"Band","duration":120,"plainLyrics":"Lost","syncedLyrics":null},
            {"id":13,"trackName":"Song","duration":201,"plainLyrics":"Timed","syncedLyrics":"[00:01.00]Timed"}
        ]"#;
        let found = lrclib_results(records);
        let ids: Vec<&str> = found.iter().map(|r| r.record.as_str()).collect();
        assert_eq!(ids, ["11", "13"]);
        assert_eq!(found[0].source, Source::Lrclib);
        assert_eq!(found[0].title, "Other Song");
        assert_eq!(found[0].artist, "Someone");
        assert_eq!(found[0].duration, Some(199));
        assert!(!found[0].lyrics.is_synced());
        assert_eq!(found[1].source, Source::Lrclib);
        assert_eq!(found[1].artist, "");
        assert_eq!(found[1].duration, Some(201));
        assert_eq!(found[1].lyrics.lines, ["Timed"]);
        assert_eq!(found[1].lyrics.starts, [1.0]);
        assert_eq!(found[1].lyrics.source, LRCLIB);
        assert!(lrclib_results(b"{}").is_empty());
    }

    #[test]
    fn lists_repeat_uploads_once() {
        let records = br#"[
            {"id":1,"trackName":"Song","artistName":"Band","duration":200.2,"syncedLyrics":"[00:01.00]A"},
            {"id":2,"trackName":"Song","artistName":"Band","duration":199.8,"syncedLyrics":"[00:01.00]B"},
            {"id":3,"trackName":"Song","artistName":"Band","duration":200,"plainLyrics":"A"},
            {"id":4,"trackName":"Song","artistName":"Band","duration":263,"syncedLyrics":"[00:01.00]A"}
        ]"#;
        let found = lrclib_results(records);
        let ids: Vec<&str> = found.iter().map(|r| r.record.as_str()).collect();
        assert_eq!(ids, ["1", "3", "4"]);
        assert_eq!(found[0].lyrics.lines, ["A"]);
        assert_eq!(found[0].duration, Some(200));
        assert!(!found[1].lyrics.is_synced());
        assert_eq!(found[2].duration, Some(263));
    }

    #[test]
    fn lrclib_drops_plain_lyrics_past_the_line_limit() {
        let huge = "line\n".repeat(formats::MAX_LINES + 1);
        assert_eq!(lrclib_lyrics(None, Some(&huge)), None);
    }

    #[tokio::test]
    async fn record_fetches_reject_non_digit_ids() {
        for bad in ["", "../1", "12a", "1/2", "12?x=1", " 12", "-1", "١٢٣"] {
            let (lrclib_res, netease_res, failed) = FAILED
                .scope(Cell::new(false), async {
                    let a = lrclib_record(bad).await;
                    let b = netease_record(bad).await;
                    (a, b, FAILED.with(Cell::get))
                })
                .await;
            assert_eq!(lrclib_res, None, "lrclib rejected {bad:?}");
            assert_eq!(netease_res, None, "netease rejected {bad:?}");
            assert!(!failed, "invalid id {bad:?} should not touch the network");
        }
    }

    #[tokio::test]
    async fn netease_misses_without_artist_or_duration() {
        assert_eq!(netease(&track("Song", None, Some(200))).await, None);
        assert_eq!(netease(&track("Song", Some("Band"), None)).await, None);
    }

    #[tokio::test]
    async fn netease_search_preserves_order_swallows_misses_and_propagates_errors() {
        let err =
            netease_search_with(async { Err("network down".to_owned()) }, |_| async { None }).await;
        assert_eq!(err, Err("network down".to_owned()));

        let miss = netease_search_with(async { Ok(None) }, |_| async { None }).await;
        assert_eq!(miss, Ok(Vec::new()));

        let body = br#"{"result":{"songs":[
            {"id":10,"name":"First","duration":200400,"artists":[{"name":"Band"}]},
            {"id":20,"name":"Missing","duration":180000,"artists":[{"name":"Band"}]},
            {"id":30,"name":"Third","duration":210600,"artists":[{"name":"Band"},{"name":"Guest"}]}
        ]},"code":200}"#;
        let found = netease_search_with(async { Ok(Some(body.to_vec())) }, |id| async move {
            // yield on the first hit so the third resolves ahead of it
            if id == "10" {
                tokio::task::yield_now().await;
                formats::lrc("[00:01.00]One", NETEASE)
            } else if id == "30" {
                formats::lrc("[00:02.00]Three", NETEASE)
            } else {
                None
            }
        })
        .await
        .unwrap();
        let records: Vec<&str> = found.iter().map(|r| r.record.as_str()).collect();
        assert_eq!(records, ["10", "30"]);
        assert_eq!(found[0].source, Source::NetEase);
        assert_eq!(found[0].title, "First");
        assert_eq!(found[0].artist, "Band");
        assert_eq!(found[0].duration, Some(200));
        assert_eq!(found[0].lyrics.lines, ["One"]);
        assert_eq!(found[1].title, "Third");
        assert_eq!(found[1].artist, "Band, Guest");
        assert_eq!(found[1].duration, Some(211));
        assert_eq!(found[1].lyrics.lines, ["Three"]);
    }

    #[tokio::test]
    async fn read_result_maps_status_and_size_caps() {
        let answer = |status: u16, body: Vec<u8>| {
            reqwest::Response::from(
                ::http::Response::builder()
                    .status(status)
                    .body(body)
                    .unwrap(),
            )
        };
        assert_eq!(
            read_result(answer(200, b"Alpha".into())).await,
            Ok(b"Alpha".to_vec())
        );
        assert!(read_result(answer(500, b"boom".into())).await.is_err());
        assert!(read_result(answer(429, b"busy".into())).await.is_err());
        assert!(
            read_result(answer(200, vec![0; MAX_BODY + 1]))
                .await
                .is_err()
        );
    }

    #[test]
    fn exposed_async_site_calls_are_send() {
        fn assert_send<T: Send>(_: T) {}
        let sample = dummy();
        assert_send(lrclib(&sample));
        assert_send(lrc_red(&sample));
        assert_send(kugou(&sample));
        assert_send(netease(&sample));
        assert_send(netease_search("Song", "Artist"));
        assert_send(netease_record("123"));
        assert_send(lrclib_record("123"));
        assert_send(lrclib_search("Song", "Artist"));
    }

    #[tokio::test]
    async fn malformed_json_and_netease_errors_mark_failed() {
        let sample = dummy();
        let failed = FAILED
            .scope(Cell::new(false), async {
                assert_eq!(exact_lookup(Some(b"<html>"), &sample), LrclibLookup::Miss);
                FAILED.with(Cell::get)
            })
            .await;
        assert!(failed);

        let failed = FAILED
            .scope(Cell::new(false), async {
                assert_eq!(isrc(b"not json", &sample), None);
                FAILED.with(Cell::get)
            })
            .await;
        assert!(failed);

        let failed = FAILED
            .scope(Cell::new(false), async {
                assert_eq!(kugou_hash(b"not json", &sample), None);
                FAILED.with(Cell::get)
            })
            .await;
        assert!(failed);

        let failed = FAILED
            .scope(Cell::new(false), async {
                assert_eq!(kugou_candidate(b"not json", &sample), None);
                FAILED.with(Cell::get)
            })
            .await;
        assert!(failed);

        let failed = FAILED
            .scope(Cell::new(false), async {
                assert!(netease_songs(br#"{"code":400,"result":{"songs":[]}}"#).is_empty());
                FAILED.with(Cell::get)
            })
            .await;
        assert!(failed);

        let failed = FAILED
            .scope(Cell::new(false), async {
                assert_eq!(
                    netease_lyrics(br#"{"code":400,"lrc":{"lyric":"[00:01.00]Hi"}}"#),
                    None
                );
                FAILED.with(Cell::get)
            })
            .await;
        assert!(failed);

        let clean_miss = FAILED
            .scope(Cell::new(false), async {
                assert_eq!(netease_lyrics(br#"{"code":200,"nolyric":true}"#), None);
                FAILED.with(Cell::get)
            })
            .await;
        assert!(!clean_miss);
    }

    #[test]
    fn netease_songs_validates_and_deduplicates_hits() {
        let raw = br#"{"code":200,"result":{"songs":[
            {"id":0,"name":"Zero ID","duration":180000,"artists":[{"name":"A"}]},
            {"id":1,"name":"","duration":180000,"artists":[{"name":"A"}]},
            {"id":2,"name":"Negative","duration":-5.0,"artists":[{"name":"A"}]},
            {"id":3,"name":"First","duration":180000,"artists":[{"name":"A"}]},
            {"id":3,"name":"Duplicate","duration":190000,"artists":[{"name":"B"}]},
            {"id":4,"name":"Second","duration":0.0,"artists":[{"name":"C"}]}
        ]}}"#;
        let songs = netease_songs(raw);
        let ids: Vec<(&str, &str)> = songs
            .iter()
            .map(|s| (s.id.as_str(), s.title.as_str()))
            .collect();
        assert_eq!(ids, [("3", "First"), ("4", "Second")]);
    }

    #[tokio::test]
    async fn direct_lyrics_cache_coalesces_and_skips_caching_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = Arc::new(SiteCache::new(clean));
        let calls = Arc::new(AtomicUsize::new(0));
        let key = DirectKey::new(Source::Lrclib, &dummy());

        // Transient failure propagates `FAILED` and is not cached.
        let (res, failed) = FAILED
            .scope(Cell::new(false), async {
                let c = Arc::clone(&calls);
                let out = cache
                    .lyrics(key.clone(), move || async move {
                        c.fetch_add(1, Ordering::Relaxed);
                        mark_failed();
                        None
                    })
                    .await;
                (out, FAILED.with(Cell::get))
            })
            .await;
        assert_eq!(res, None);
        assert!(failed);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Concurrent callers share one clean fetch and cache the hit.
        let gate = Arc::new(tokio::sync::Notify::new());
        let expected = Lyrics::plain("Hello", LRCLIB.to_owned());
        let (a_cache, b_cache) = (Arc::clone(&cache), Arc::clone(&cache));
        let (a_calls, b_calls) = (Arc::clone(&calls), Arc::clone(&calls));
        let (a_gate, b_gate) = (Arc::clone(&gate), Arc::clone(&gate));
        let (a_exp, b_exp) = (expected.clone(), expected.clone());
        let (a_key, b_key) = (key.clone(), key.clone());
        let t1 = tokio::spawn(async move {
            a_cache
                .lyrics(a_key, move || async move {
                    a_calls.fetch_add(1, Ordering::Relaxed);
                    a_gate.notified().await;
                    Some(a_exp)
                })
                .await
        });
        tokio::task::yield_now().await;
        let t2 = tokio::spawn(async move {
            b_cache
                .lyrics(b_key, move || async move {
                    b_calls.fetch_add(1, Ordering::Relaxed);
                    b_gate.notified().await;
                    Some(b_exp)
                })
                .await
        });
        tokio::task::yield_now().await;
        gate.notify_waiters();
        assert_eq!(t1.await.unwrap(), Some(expected.clone()));
        assert_eq!(t2.await.unwrap(), Some(expected.clone()));
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Later lookups hit the cache without running the fetcher, an idle trim keeping fresh answers.
        cache.trim();
        let cached = cache
            .lyrics(key, || async {
                panic!("should hit cache");
            })
            .await;
        assert_eq!(cached, Some(expected));
    }
}
