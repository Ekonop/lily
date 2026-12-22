//! Lossless FLAC copies of songs from Monochrome, a third-party service,
//! when Lossless is on. Ported from Lily's iOS client.
//!
//! Every song asks Monochrome before playing: first with its title and first
//! artist, matched to one of Monochrome's catalogue rows, then for a signed
//! link to a FLAC. The link's first bytes are checked (STREAMINFO: bit depth,
//! sample rate, length) and its length held to what that header decodes to,
//! so a bad or swapped file never plays. Any doubt leaves the song on YouTube.
//!
//! Like the lyrics hub, Monochrome's API sits behind Cloudflare, whose check
//! runs in a browser page; its token buys a session that lasts a while and is
//! renewed when it runs short. Nothing of Monochrome's is stored except that
//! session (encrypted), and turning Lossless off drops both.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::api::Track;
use crate::streams::ResolvedStream;

/// The format number a lossless copy is filed under, far above any YouTube
/// itag, so it is told apart wherever itags decide (kept copies, stats).
pub(crate) const ITAG: u32 = 90_000;

/// Monochrome's API host.
const HOST: &str = crate::http::MONOCHROME_HOST;
/// The page Cloudflare's check runs on, and the host it may show.
pub(crate) const CHECK_HOST: &str = "monochrome.st";
pub(crate) const CHECK_URL: &str = "https://monochrome.st/challenge";

const SEARCH_LIMIT: usize = 8;
const ANSWER_LIMIT: usize = 256 << 10;
/// The bytes the probe reads, up to the end of STREAMINFO.
pub const HEAD_LENGTH: usize = 42;

/// How long a song waits on a lookup, session check and probe together.
const DEADLINE: Duration = Duration::from_secs(6);
/// How long a song waits on a Cloudflare check that is under way.
const PASS_WAIT: Duration = Duration::from_secs(3);
/// A saved session this close to lapsing is refused rather than used.
const USE_UNTIL: u64 = 60;
/// A session is renewed once it is this close to its end, so a check (which
/// may want a click) runs in time and never song after song.
const RENEW_WITHIN: u64 = 60 * 60;
/// Monochrome's session may last a month at most.
const LONGEST: u64 = 30 * 24 * 60 * 60;
/// Renewal reserved this long while the UI runs its check.
pub(crate) const RENEWAL_LIMIT: Duration = Duration::from_secs(180);
/// After a check that didn't pass, or a session refused at once.
const BACK_OFF: Duration = Duration::from_secs(10 * 60);
/// Wait after a 401, so a refused session isn't asked again a hundred times.
const LONGEST_BACK_OFF: Duration = Duration::from_secs(4 * 60 * 60);
const MAX_DOUBLINGS: u32 = 6;

/// A song whose lookup found nothing is not asked again for this long.
const MISS: Duration = Duration::from_secs(30 * 60);
/// A file found but not trusted is never asked for again this run.
const BAD_FILE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

static ENABLED: AtomicBool = AtomicBool::new(false);

/// A lossless copy of a song, its first bytes already checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub url: String,
    pub size: u64,
    pub head: Vec<u8>,
    /// When the signed link runs out, in unix seconds.
    pub expiry: Option<u64>,
}

/// Reads the enabled flag, set from Settings.
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Turns Lossless on or off. Off drops the session and forgets its misses.
pub(crate) fn set_enabled(on: bool) {
    let was = ENABLED.swap(on, Ordering::Relaxed);
    if on {
        if !was {
            reset();
        }
        return;
    }
    if was {
        forget();
    }
}

fn pass_path() -> std::path::PathBuf {
    crate::settings::data_dir().join("monochrome-session.bin")
}

/// Off: no session, no kept session on disk, no lookup answers kept.
fn forget() {
    let _ = std::fs::remove_file(pass_path());
    let mut state = lock(&SESS);
    state.saved = None;
    state.got_at = None;
    state.retry_after = None;
    state.failures = 0;
    drop(state);
    lock(&LOOKUPS).clear();
    lock(&REST).until = None;
    SEQ.send_modify(|seq| *seq = seq.wrapping_add(1));
}

fn reset() {
    lock(&LOOKUPS).clear();
    let mut state = lock(&SESS);
    state.retry_after = None;
    state.failures = 0;
    state.renewal_deadline = None;
    drop(state);
    lock(&REST).until = None;
}

/// One song's catalogue id once matched, and how its last lookup went.
#[derive(Debug, Default, Clone)]
struct Lookup {
    id: Option<String>,
    missed_until: Option<Instant>,
}

static LOOKUPS: LazyLock<Mutex<HashMap<String, Lookup>>> = LazyLock::new(Default::default);
/// Audio hosts that passed the probe (their names resolve only to public
/// addresses), which the player's stream downloader accepts as it does
/// YouTube's own.
static AUDIO_HOSTS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Whether `url` is an https audio link on a host the probe accepted.
pub(crate) fn allows_host(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .filter(|url| url.scheme() == "https")
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| lock(&AUDIO_HOSTS).contains(&host))
}
/// Monochrome or a file host in trouble: the songs after don't wait on it.
#[derive(Default)]
struct Rest {
    until: Option<Instant>,
}
static REST: LazyLock<Mutex<Rest>> = LazyLock::new(Default::default);

/// A session from Monochrome, after Cloudflare's token is exchanged for one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Saved {
    session: String,
    issued: u64,
    expiry: u64,
}

impl Saved {
    fn usable_at(&self, now: u64) -> bool {
        self.expiry > now.saturating_add(USE_UNTIL)
    }

    fn renews_early(&self, now: u64) -> bool {
        self.expiry.saturating_sub(now) <= RENEW_WITHIN
    }
}

type Checker = Arc<dyn Fn() + Send + Sync>;

struct Sess {
    saved: Option<Saved>,
    /// When this run got the session, by its own clock.
    got_at: Option<Instant>,
    retry_after: Option<Instant>,
    failures: u32,
    renewal_deadline: Option<Instant>,
}

impl Default for Sess {
    fn default() -> Self {
        Self {
            saved: None,
            got_at: None,
            retry_after: None,
            failures: 0,
            renewal_deadline: None,
        }
    }
}

impl Sess {
    fn back_off(&mut self, now: Instant) {
        let wait = BACK_OFF
            .saturating_mul(1 << self.failures.min(MAX_DOUBLINGS))
            .min(LONGEST_BACK_OFF);
        self.retry_after = Some(now + wait);
        self.failures = self.failures.saturating_add(1);
    }

    fn can_retry(&self, now: Instant) -> bool {
        self.retry_after.is_none_or(|after| now >= after)
    }

    /// The session's life and how long this run has held it, timed by this
    /// run's clock so a skewed PC clock can't spoil it.
    fn held_for(&self, saved: &Saved, mono: Instant) -> Option<(u64, u64)> {
        let at = self.got_at?;
        let held = mono.saturating_duration_since(at).as_secs();
        Some((saved.expiry.saturating_sub(saved.issued), held))
    }

    /// A session usable now: expiry still ahead, by either clock.
    fn usable(&self, epoch: u64, mono: Instant) -> bool {
        self.saved.as_ref().is_some_and(|saved| {
            match self.held_for(saved, mono) {
                Some((life, held)) => life.saturating_sub(held) > USE_UNTIL,
                None => saved.usable_at(epoch),
            }
        })
    }

    fn renews_early(&self, epoch: u64, mono: Instant) -> bool {
        self.saved
            .as_ref()
            .is_some_and(|saved| match self.held_for(saved, mono) {
                Some((life, held)) => life.saturating_sub(held) <= RENEW_WITHIN,
                None => saved.renews_early(epoch),
            })
    }

    fn active_deadline(&self, now: Instant) -> Option<Instant> {
        self.renewal_deadline.filter(|&deadline| now < deadline)
    }
}

static SESS: LazyLock<Mutex<Sess>> = LazyLock::new(|| {
    let saved = crate::platform::secret::read(&pass_path())
        .and_then(|text| serde_json::from_str::<Saved>(&text).ok());
    Mutex::new(Sess {
        saved,
        ..Sess::default()
    })
});
static CHECKER: Mutex<Option<Checker>> = Mutex::new(None);
/// Tells songs waiting on a check that the session changed.
static SEQ: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn checker() -> Option<Checker> {
    lock(&CHECKER).clone()
}

/// How the UI thread is asked to run Cloudflare's check for Monochrome.
pub(crate) fn set_checker(trigger: impl Fn() + Send + Sync + 'static) {
    *lock(&CHECKER) = Some(Arc::new(trigger));
}

/// Whether Cloudflare's check should run now: no usable session, or one in
/// its last hour, and no check failed lately.
pub(crate) fn wants_check() -> bool {
    if !enabled() {
        return false;
    }
    let state = lock(&SESS);
    let (epoch, mono) = (now(), Instant::now());
    (!state.usable(epoch, mono) || state.renews_early(epoch, mono))
        && state.can_retry(mono)
        && checker().is_some()
}

pub(crate) fn begin_renewal() {
    lock(&SESS).renewal_deadline = Some(Instant::now() + RENEWAL_LIMIT);
}

fn finish(state: &mut Sess) {
    state.renewal_deadline = None;
    SEQ.send_modify(|seq| *seq = seq.wrapping_add(1));
}

pub(crate) fn check_failed() {
    let mut state = lock(&SESS);
    state.back_off(Instant::now());
    finish(&mut state);
}

pub(crate) fn check_skipped() {
    let mut state = lock(&SESS);
    finish(&mut state);
}

/// A session answer's `{session, expires}`, held to what is usable.
fn parse_session(data: &[u8], at: u64) -> Option<Saved> {
    #[derive(Deserialize)]
    struct Answer {
        session: String,
        #[serde(default)]
        expires: Option<f64>,
    }
    let Answer { session, expires } = serde_json::from_slice(data).ok()?;
    if session.len() > 4096 {
        return None;
    }
    let expires = expires.map(|e| e as u64);
    // A session about to lapse is refused, as it'd never be used and asking
    // again at once would run the check song after song.
    if !session.is_empty()
        && let Some(expires) = expires
        && expires <= at + 10 * 60
    {
        return None;
    }
    let expiry = match (session.is_empty(), expires) {
        (false, Some(expires)) => expires.min(at + LONGEST),
        _ => at + 40 * 60,
    };
    Some(Saved {
        session,
        issued: at,
        expiry,
    })
}

/// Exchanges Cloudflare's token for Monochrome's session and keeps it.
/// `Some(true)` when a usable session came back, `Some(false)` when Monochrome
/// refused the token, `None` when it couldn't be asked.
pub(crate) async fn verify(token: String) -> Option<bool> {
    let body = serde_json::json!({ "token": token }).to_string();
    let request = crate::http::monochrome_client()
        .post(format!("https://{HOST}/session"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "application/json")
        .body(body);
    let saved = async {
        let response = crate::http::send_unless_busy(request).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let data = crate::http::body(response, ANSWER_LIMIT).await.ok()?;
        parse_session(&data, now())
    }
    .await;
    match saved {
        Some(saved) => {
            if let Ok(text) = serde_json::to_string(&saved)
                && let Err(e) = crate::platform::secret::write(&pass_path(), &text)
            {
                log::warn!("could not keep the lossless session: {e}");
            }
            let mut state = lock(&SESS);
            state.saved = Some(saved);
            state.got_at = Some(Instant::now());
            state.retry_after = None;
            state.failures = 0;
            finish(&mut state);
            Some(true)
        }
        None => {
            let mut state = lock(&SESS);
            state.back_off(Instant::now());
            finish(&mut state);
            Some(false)
        }
    }
}

/// Drops a session Monochrome refused and backs the check off.
fn refused(token: &str) {
    let mut state = lock(&SESS);
    if state
        .saved
        .as_ref()
        .is_some_and(|saved| saved.session == token)
    {
        state.saved = None;
        state.got_at = None;
    }
    state.back_off(Instant::now());
    SEQ.send_modify(|seq| *seq = seq.wrapping_add(1));
}

/// A usable session token (empty when Monochrome needs none), starting or
/// waiting on a check when it is missing or near its end.
async fn token(limit: Duration) -> Result<String, ()> {
    let (ready, trigger, rx) = {
        let mut state = lock(&SESS);
        let epoch = now();
        let mono = Instant::now();
        let usable = state.usable(epoch, mono);
        let due = !usable || state.renews_early(epoch, mono);
        let mut trigger = None;
        if due {
            let active = state.active_deadline(mono).is_some();
            let retry = state.can_retry(mono);
            log::debug!("lossless: session due (active {active}, retry {retry})");
            if !active && retry {
                if let Some(check) = checker() {
                    state.renewal_deadline = Some(mono + RENEWAL_LIMIT);
                    trigger = Some(check);
                } else {
                    log::debug!("lossless: no check runner registered");
                }
            }
        }
        let rx = (!usable && state.active_deadline(mono).is_some()).then(|| SEQ.subscribe());
        let ready = usable.then(|| {
            state
                .saved
                .as_ref()
                .map(|saved| saved.session.clone())
                .unwrap_or_default()
        });
        (ready, trigger, rx)
    };
    if let Some(check) = trigger {
        check();
    }
    if let Some(token) = ready {
        return Ok(token);
    }
    let mut rx = rx.ok_or(())?;
    let wait_until = Instant::now() + limit;
    loop {
        let (token, remaining) = {
            let state = lock(&SESS);
            let mono = Instant::now();
            if state.usable(now(), mono) {
                let token = state
                    .saved
                    .as_ref()
                    .map(|saved| saved.session.clone())
                    .unwrap_or_default();
                (Some(token), Duration::ZERO)
            } else {
                let Some(deadline) = state.active_deadline(mono) else {
                    return Err(());
                };
                let end = deadline.min(wait_until);
                match end.checked_duration_since(mono) {
                    Some(rem) if !rem.is_zero() => (None, rem),
                    _ => return Err(()),
                }
            }
        };
        if let Some(token) = token {
            return Ok(token);
        }
        match tokio::time::timeout(remaining, rx.changed()).await {
            Ok(Ok(())) => {}
            _ => return Err(()),
        }
    }
}

enum Ask {
    Refused,
    RateLimited,
    Unreachable,
    Unreadable,
}

async fn ask_once(path: &str, pairs: &[(&str, &str)]) -> Result<Option<Vec<u8>>, Ask> {
    let mut url = reqwest::Url::parse(&format!("https://{HOST}{path}")).map_err(|_| Ask::Unreadable)?;
    if !pairs.is_empty() {
        let mut query = url.query_pairs_mut();
        for (key, value) in pairs {
            query.append_pair(key, value);
        }
    }
    let request = crate::http::monochrome_client()
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json");
    let response = crate::http::send_unless_busy(request)
        .await
        .map_err(|_| Ask::Unreachable)?;
    match response.status().as_u16() {
        200 => match crate::http::body(response, ANSWER_LIMIT).await {
            Ok(data) => Ok(Some(data)),
            Err(_) => Err(Ask::Unreadable),
        },
        401 | 403 => Err(Ask::Refused),
        429 | 503 => Err(Ask::RateLimited),
        _ => Err(Ask::Unreadable),
    }
}

/// Asks with the held session, and should Monochrome refuse it, once more
/// with a fresh one.
async fn ask(path: &str, query: &[(&str, &str)], session: &mut String) -> Result<Vec<u8>, Ask> {
    for attempt in 0..2 {
        let result = {
            let mut pairs = query.to_vec();
            if !session.is_empty() {
                pairs.push(("s", session.as_str()));
            }
            ask_once(path, &pairs).await
        };
        match result {
            Err(Ask::Refused) if attempt == 0 => {
                let held = std::mem::take(session);
                refused(&held);
                *session = token(PASS_WAIT).await.map_err(|()| Ask::Refused)?;
            }
            other => return other.and_then(|data| data.ok_or(Ask::Unreadable)),
        }
    }
    Err(Ask::Refused)
}

/// The lossless stream in the shape the player takes, keeping the YouTube
/// stream's loudness as FLAC carries none of its own.
pub(crate) fn resolved(found: Found, youtube: &ResolvedStream) -> ResolvedStream {
    let duration = youtube.duration.unwrap_or(0.0);
    let bitrate = if duration > 0.0 {
        (found.size as f64 * 8.0 / duration / 1000.0).min(f64::from(i32::MAX))
    } else {
        0.0
    };
    let head = Arc::new(std::sync::OnceLock::new());
    let _ = head.set(found.head);
    ResolvedStream {
        url: found.url,
        size: found.size,
        mime: "audio/flac".into(),
        headers: vec![("User-Agent".into(), "Lily".into())],
        codec: "flac".into(),
        bitrate_kbps: bitrate,
        duration: youtube.duration,
        loudness_db: youtube.loudness_db,
        levelled: youtube.levelled,
        premium: false,
        itag: ITAG,
        file: None,
        client: None,
        web_client: None,
        head,
        redirected_url: Default::default(),
        asked: None,
        sabr: None,
    }
}

/// Marks a song as not to ask after for `how_long`.
fn mark_miss(id: &str, how_long: Duration) {
    let mut lookups = lock(&LOOKUPS);
    if lookups.len() >= 512 {
        lookups.clear();
    }
    let entry = lookups.entry(id.to_owned()).or_default();
    entry.missed_until = Some(Instant::now() + how_long);
}

/// A lossless stream broke off partway, so that song is not asked for again
/// for a while; the song plays from YouTube.
pub(crate) fn missed(video_id: &str) {
    mark_miss(video_id, MISS);
}

fn resting() -> bool {
    lock(&REST).until.is_some_and(|until| Instant::now() < until)
}

fn rest(how_long: Duration) {
    let mut rest = lock(&REST);
    let until = Instant::now() + how_long;
    if rest.until.is_none_or(|current| current < until) {
        rest.until = Some(until);
    }
}

/// The song's lossless copy, or `None` on any doubt. A song Monochrome
/// doesn't have is not asked for again for half an hour.
pub(crate) async fn lookup(track: &Track) -> Option<Found> {
    if !enabled() {
        return None;
    }
    // A podcast episode or music video is never a song Monochrome has, and an
    // upload has no length or artist worth sending.
    if track.video || track.upload || track.episode.is_some() {
        log::debug!("lossless: {} is a video, upload or episode", track.id);
        return None;
    }
    let Some(duration) = track.duration.map(f64::from) else {
        log::debug!("lossless: {} has no length", track.id);
        return None;
    };
    let Some(artist) = artist(track) else {
        log::debug!("lossless: {} has no artist", track.id);
        return None;
    };
    if resting() {
        log::debug!("lossless: resting, not asking for {}", track.id);
        return None;
    }
    if lock(&LOOKUPS)
        .get(&track.id)
        .is_some_and(|entry| entry.missed_until.is_some_and(|until| Instant::now() < until))
    {
        return None;
    }
    let deadline = tokio::time::Instant::now() + DEADLINE;
    match tokio::time::timeout_at(deadline, look_up(track, &artist, duration)).await {
        Ok(Some(found)) => {
            log::info!("lossless: {} plays from Monochrome ({} bytes)", track.id, found.size);
            Some(found)
        }
        Ok(None) => {
            log::debug!("lossless: no copy found for {}", track.id);
            mark_miss(&track.id, MISS);
            None
        }
        Err(_) => {
            log::debug!("lossless: {} took too long", track.id);
            None
        }
    }
}

/// The song's first artist, as Monochrome is sent it.
fn artist(track: &Track) -> Option<String> {
    let first = track.artists.first()?;
    let name = crate::api::lyrics::matching::without_topic(&first.name);
    (!name.is_empty()).then(|| name.to_owned())
}

async fn look_up(track: &Track, artist: &str, duration: f64) -> Option<Found> {
    let mut session = match token(PASS_WAIT).await {
        Ok(token) => token,
        Err(()) => {
            log::debug!("lossless: no session for {}", track.id);
            return None;
        }
    };
    let cached = lock(&LOOKUPS).get(&track.id).and_then(|entry| entry.id.clone());
    let id = match cached {
        Some(id) => id,
        None => {
            let text = format!(
                "{} {}",
                artist,
                crate::api::lyrics::matching::title(&track.title)
            );
            let limit = SEARCH_LIMIT.to_string();
            let data = match ask(
                "/catalog/search/tracks",
                &[("q", &text), ("limit", &limit)],
                &mut session,
            )
            .await
            {
                Ok(data) => data,
                Err(why) => {
                    note_failure(&why);
                    return None;
                }
            };
            let rows = candidates(&data, SEARCH_LIMIT)?;
            let hit = pick(track, &rows, duration)?;
            let mut lookups = lock(&LOOKUPS);
            if lookups.len() >= 512 {
                lookups.clear();
            }
            lookups.entry(track.id.clone()).or_default().id = Some(hit.clone());
            hit
        }
    };
    let data = match ask(&format!("/v2/play/{id}"), &[("q", "lossless")], &mut session).await {
        Ok(data) => data,
        Err(why) => {
            note_failure(&why);
            return None;
        }
    };
    let (url, expiry) = link(&data, now())?;
    probe(&url, expiry, duration)
        .await
        .inspect_err(|_| mark_miss(&track.id, BAD_FILE))
        .ok()
}

fn note_failure(why: &Ask) {
    match why {
        Ask::Refused | Ask::RateLimited | Ask::Unreachable => rest(Duration::from_secs(120)),
        Ask::Unreadable => {}
    }
}

/// The stream's address, resolved against the API and held to https, and when
/// its signed link runs out, trusted no further than YouTube's.
fn link(data: &[u8], at: u64) -> Option<(String, Option<u64>)> {
    #[derive(Deserialize)]
    struct Answer {
        url: String,
        #[serde(default)]
        exp: Option<f64>,
    }
    let Answer { url, exp } = serde_json::from_slice(data).ok()?;
    if url.is_empty() || url.len() > 4096 {
        return None;
    }
    let base = reqwest::Url::parse(&format!("https://{HOST}/")).ok()?;
    let joined = base.join(&url).ok()?;
    if joined.scheme() != "https" || joined.host_str().is_none() {
        return None;
    }
    let expiry = exp.map(|e| (e as u64).min(at + 3 * 60 * 60));
    if let Some(expiry) = expiry
        && expiry < at + 180
    {
        return None;
    }
    Some((joined.to_string(), expiry))
}

/// What a FLAC's STREAMINFO, its first block, says of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub rate: u32,
    pub channels: u32,
    pub bits: u32,
    pub samples: u64,
}

impl Head {
    pub fn seconds(&self) -> f64 {
        self.samples as f64 / f64::from(self.rate)
    }

    /// A FLAC is never much over the PCM it decodes to, nor music far under,
    /// and art takes a few MB at most.
    pub fn fits(&self, total: u64) -> bool {
        let pcm = self.samples.saturating_mul((self.channels * self.bits / 8) as u64);
        total >= pcm / 10 && total <= pcm.saturating_add(pcm / 50).saturating_add(8 << 20)
    }
}

/// The head's STREAMINFO, refused as the engine's FLAC reader would refuse
/// it, so nothing more is fetched.
fn head(bytes: &[u8]) -> Option<Head> {
    if bytes.len() < HEAD_LENGTH {
        return None;
    }
    let b = &bytes[..HEAD_LENGTH];
    if &b[0..4] != b"fLaC" || b[4] & 0x7F != 0 || b[5] != 0 || b[6] != 0 || b[7] != 34 {
        return None;
    }
    let min_block = (u32::from(b[8]) << 8) | u32::from(b[9]);
    let max_block = (u32::from(b[10]) << 8) | u32::from(b[11]);
    let max_frame = (u32::from(b[15]) << 16) | (u32::from(b[16]) << 8) | u32::from(b[17]);
    let rate = (u32::from(b[18]) << 12) | (u32::from(b[19]) << 4) | (u32::from(b[20]) >> 4);
    let channels = u32::from((b[20] >> 1) & 0x7) + 1;
    let bits = (u32::from(b[20] & 1) << 4 | u32::from(b[21]) >> 4) + 1;
    let mut samples = u64::from(b[21] & 0x0F);
    for byte in &b[22..26] {
        samples = (samples << 8) | u64::from(*byte);
    }
    if !(8_000..=192_000).contains(&rate)
        || channels > 2
        || ![16, 20, 24].contains(&bits)
        || samples == 0
        || !(16..=32_768).contains(&max_block)
        || min_block < 16
        || min_block > max_block
        || max_frame > 0xFFFF
    {
        return None;
    }
    Some(Head {
        rate,
        channels,
        bits,
        samples,
    })
}

/// The file's whole length, from exactly the slice asked for its first bytes.
fn length(content_range: &str) -> Option<u64> {
    let prefix = format!("bytes 0-{}/", HEAD_LENGTH - 1);
    let rest = content_range.strip_prefix(&prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let total: u64 = rest.parse().ok()?;
    (total > HEAD_LENGTH as u64 && total <= 1 << 30).then_some(total)
}

/// Whether `ip` is a public address, not this machine's, its network's or a
/// carrier-hidden one.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] & 0xFE) == 18))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xFE00) == 0xFC00
                || (s[0] & 0xFFC0) == 0xFE80
                || (s[0] & 0xFFC0) == 0xFEC0)
        }
    }
}

/// Reads the first bytes of the file and holds it to the song: a FLAC of the
/// same length that fits its own size.
async fn probe(url: &str, expiry: Option<u64>, duration: f64) -> Result<Found, ()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| ())?;
    let host = parsed.host_str().ok_or(())?.to_owned();
    let port = parsed.port().unwrap_or(443);
    // A public name can still point at this machine's own network.
    let addrs: Vec<IpAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| ())?
        .map(|addr| addr.ip())
        .collect();
    if addrs.is_empty() {
        return Err(());
    }
    if !addrs.iter().all(|ip| is_public(*ip)) {
        log::debug!("lossless: {host} resolves off the public internet");
        return Err(());
    }
    let request = crate::http::lossless_client()
        .get(parsed)
        .header(
            reqwest::header::RANGE,
            format!("bytes=0-{}", HEAD_LENGTH - 1),
        )
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    let within = Duration::from_secs(4);
    let response = tokio::time::timeout(within, request.send())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(());
    }
    if let Some(encoding) = response.headers().get(reqwest::header::CONTENT_ENCODING)
        && !encoding
            .to_str()
            .is_ok_and(|value| value.eq_ignore_ascii_case("identity"))
    {
        return Err(());
    }
    let content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .ok_or(())?;
    let size = length(&content_range).ok_or(())?;
    let bytes = tokio::time::timeout(within, response.bytes())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if bytes.len() != HEAD_LENGTH {
        return Err(());
    }
    let head = head(&bytes).ok_or(())?;
    if (head.seconds() - duration).abs() > 3.0 {
        log::debug!("lossless: {host} sent a different recording");
        return Err(());
    }
    if !head.fits(size) {
        return Err(());
    }
    lock(&AUDIO_HOSTS).insert(host);
    Ok(Found {
        url: url.to_owned(),
        size,
        head: bytes.to_vec(),
        expiry,
    })
}

/// One row of Monochrome's search answer.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    id: String,
    title: String,
    artist: String,
    duration: Option<f64>,
    explicit: Option<bool>,
}

fn id_of(value: &Value) -> Option<String> {
    let id = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.as_i64()?.to_string(),
        _ => return None,
    };
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        return None;
    }
    Some(id)
}

/// Search rows that can play, durations in seconds.
fn candidates(data: &[u8], limit: usize) -> Option<Vec<Candidate>> {
    let json: Value = serde_json::from_slice(data).ok()?;
    let rows = json.get("tracks")?.as_array()?;
    let mut out = Vec::new();
    for row in rows.iter().take(limit) {
        if row.get("playable").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(id) = row
            .get("trackId")
            .and_then(id_of)
            .or_else(|| row.get("id").and_then(id_of))
        else {
            continue;
        };
        let Some(title) = row.get("title").and_then(Value::as_str) else {
            continue;
        };
        let mut artists: Vec<String> = row
            .get("artistNames")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if artists.is_empty() {
            artists = row
                .get("artists")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(|artist| {
                            artist
                                .get("displayName")
                                .or_else(|| artist.get("name"))
                                .and_then(Value::as_str)
                        })
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
        }
        let artists: Vec<String> = artists
            .into_iter()
            .filter(|artist| !artist.trim().is_empty())
            .collect();
        if artists.is_empty() {
            continue;
        }
        // Milliseconds, though older answers gave seconds.
        let duration = row
            .get("duration")
            .and_then(Value::as_f64)
            .map(|d| if d > 10_000.0 { d / 1000.0 } else { d });
        let explicit = row.get("explicit").and_then(Value::as_bool);
        out.push(Candidate {
            id,
            title: title.to_owned(),
            artist: artists.join(", "),
            duration,
            explicit,
        });
    }
    Some(out)
}

/// The same recording or none: the same title and a shared artist within 3 s,
/// marked explicit as the song is, the nearest length of those.
fn pick(track: &Track, rows: &[Candidate], length: f64) -> Option<String> {
    let same: Vec<&Candidate> = rows
        .iter()
        .filter(|row| {
            crate::api::lyrics::matching::same_song(track, &row.title, &row.artist, row.duration)
        })
        .collect();
    // Never another cut: an explicit song takes only rows marked explicit, an
    // unmarked one, perhaps clean behind the explicit filter, only when every
    // row is marked clean.
    let fits: Vec<&Candidate> = if track.explicit {
        same.into_iter()
            .filter(|row| row.explicit == Some(true))
            .collect()
    } else if same.iter().all(|row| row.explicit == Some(false)) {
        same
    } else {
        Vec::new()
    };
    fits.iter()
        .filter_map(|row| row.duration.map(|d| (row.id.clone(), (d - length).abs())))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 5-second stereo 44.1 kHz 16-bit FLAC's first 42 bytes.
    fn flac_head(rate: u32, channels: u32, bits: u32, samples: u64) -> Vec<u8> {
        let mut b = vec![0u8; HEAD_LENGTH];
        b[0..4].copy_from_slice(b"fLaC");
        b[7] = 34;
        b[8..10].copy_from_slice(&4096u16.to_be_bytes());
        b[10..12].copy_from_slice(&4096u16.to_be_bytes());
        b[15..18].copy_from_slice(&[0, 0x10, 0x00]);
        // 20 bits rate, 3 bits channels-1, 5 bits bits-1, 36 bits samples
        let packed: u64 =
            (u64::from(rate) << 44) | (u64::from(channels - 1) << 41) | (u64::from(bits - 1) << 36) | (samples & 0xF_FFFF_FFFF);
        b[18..26].copy_from_slice(&packed.to_be_bytes());
        b
    }

    #[test]
    fn reads_a_flac_head_and_refuses_junk() {
        let bytes = flac_head(44_100, 2, 16, 44_100 * 300);
        let parsed = head(&bytes).unwrap();
        assert_eq!(parsed.rate, 44_100);
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.bits, 16);
        assert_eq!(parsed.samples, 44_100 * 300);
        assert!((parsed.seconds() - 300.0).abs() < 0.001);

        let mut bad = bytes.clone();
        bad[0] = b'x';
        assert!(head(&bad).is_none());
        let mut bad = bytes.clone();
        bad[18] = 0xFF;
        bad[19] = 0xFF; // rate out of range
        assert!(head(&bad).is_none());
        assert!(head(&bytes[..HEAD_LENGTH - 1]).is_none());
    }

    #[test]
    fn a_file_has_to_fit_what_its_head_decodes_to() {
        let parsed = head(&flac_head(44_100, 2, 16, 44_100 * 300)).unwrap();
        let pcm = 44_100u64 * 300 * 4;
        assert!(parsed.fits(pcm)); // compressed a little, as FLAC is
        assert!(parsed.fits(pcm + (4 << 20))); // room for artwork
        assert!(!parsed.fits(pcm / 20)); // far too small to hold it
        assert!(!parsed.fits(pcm * 2)); // far larger than it could decode to
    }

    #[test]
    fn reads_the_length_from_the_content_range() {
        assert_eq!(length("bytes 0-41/1234567"), Some(1_234_567));
        assert_eq!(length("bytes 0-41/42"), None, "not longer than the head");
        assert_eq!(length("bytes 0-41/99999999999"), None, "absurd");
        assert_eq!(length("bytes 0-40/1234567"), None);
        assert_eq!(length("bytes 0-41/12a"), None);
    }

    #[test]
    fn a_link_is_https_and_given_up_on_when_it_expires() {
        let now = 1_000_000;
        let (url, expiry) = link(br#"{"url":"https://cdn.example/a.flac?s=1","exp":1003600}"#, now).unwrap();
        assert_eq!(url, "https://cdn.example/a.flac?s=1");
        assert_eq!(expiry, Some(1003600));
        // Relative addresses resolve against the API host.
        let (url, _) = link(br#"{"url":"/audio/a.flac"}"#, now).unwrap();
        assert_eq!(url, "https://conductor.monochrome.st/audio/a.flac");
        // Plain http, or a link ending too soon, is no use.
        assert!(link(br#"{"url":"http://cdn.example/a.flac"}"#, now).is_none());
        assert!(link(br#"{"url":"https://cdn.example/a.flac","exp":1000000}"#, now).is_none());
        assert!(link(br#"{"url":""}"#, now).is_none());
        // An expiry far out is held to three hours, as YouTube's are.
        let (_, expiry) = link(br#"{"url":"https://cdn.example/a","exp":2000000}"#, now).unwrap();
        assert_eq!(expiry, Some(now + 3 * 60 * 60));
    }

    #[test]
    fn only_public_addresses_are_fetched() {
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.2",
            "172.16.4.4",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:192.168.0.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn reads_search_rows_and_matches_the_same_recording() {
        let data = br#"{"tracks":[
            {"playable":false,"trackId":"skip","title":"Nope","artistNames":["A"],"duration":200000},
            {"trackId":"good","title":"Song","artistNames":["Artist"],"duration":201500,"explicit":false},
            {"id":42,"title":"Song","artists":[{"displayName":"Artist"}],"duration":198000,"explicit":false}
        ]}"#;
        let rows = candidates(data, 8).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].duration, Some(201.5));
        assert_eq!(rows[1].duration, Some(198.0));

        let track = Track {
            id: "v".into(),
            title: "Song".into(),
            artists: vec![crate::api::ArtistRef {
                name: "Artist".into(),
                id: None,
            }],
            duration: Some(200),
            ..Default::default()
        };
        // The nearest length wins.
        assert_eq!(pick(&track, &rows, 200.0), Some("good".into()));

        // An unmarked (clean) song takes clean rows; an explicit song takes only explicit ones.
        let explicit_rows = candidates(
            br#"{"tracks":[{"trackId":"e","title":"Song","artistNames":["Artist"],"duration":200000,"explicit":true}]}"#,
            8,
        )
        .unwrap();
        assert_eq!(pick(&track, &explicit_rows, 200.0), None);
        let explicit_track = Track {
            explicit: true,
            ..track
        };
        assert_eq!(pick(&explicit_track, &explicit_rows, 200.0), Some("e".into()));
    }

    #[test]
    fn sessions_are_held_to_their_life() {
        let now = 1_000_000;
        let saved = parse_session(br#"{"session":"abc","expires":2000000}"#, now).unwrap();
        assert_eq!(saved.expiry, 2_000_000);
        // Almost expired, or empty with no expiry: forty minutes for the empty one, none for the short one.
        assert!(parse_session(br#"{"session":"abc","expires":1000300}"#, now).is_none());
        let empty = parse_session(br#"{"session":"","expires":1000300}"#, now).unwrap();
        assert_eq!(empty.expiry, now + 40 * 60);
        // Kept no longer than a month.
        let long = parse_session(br#"{"session":"abc","expires":9999999999}"#, now).unwrap();
        assert_eq!(long.expiry, now + LONGEST);
        assert!(parse_session(br#"{"nope":1}"#, now).is_none());
    }
}
