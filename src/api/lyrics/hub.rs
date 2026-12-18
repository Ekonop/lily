//! Better Lyrics' hub: Apple Music's, Spicy Lyrics', lrc.red's, QQ Music's,
//! KuGou's and LRCLIB's lyrics in one answer, behind a day's pass that only
//! Cloudflare's check in a browser gives, which `crate::lyrics_pass` runs.

use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::sync::watch;

use super::{Lyrics, Source, formats, site_cache::SiteCache, sites};
use crate::api::Track;

pub const HOST: &str = "lyrics.api.dacubeking.com";
pub const CHALLENGE_URL: &str = "https://lyrics.api.dacubeking.com/challenge";
const LYRICS_URL: &str = "https://lyrics.api.dacubeking.com/v2/lyrics";
const VERIFY_URL: &str = "https://lyrics.api.dacubeking.com/verify-turnstile";
/// The answer streams in as each site replies, as Better Lyrics allows.
const DEADLINE: Duration = Duration::from_secs(8);
/// Used until this long before it lapses.
const USE_UNTIL: u64 = 60;
/// How long a song waits on a check under way before going without the hub.
const PASS_WAIT: Duration = Duration::from_secs(5);
/// So a check that never reports back can't keep songs waiting or unkept.
const RENEWAL_LIMIT: Duration = Duration::from_secs(60);
/// After a check that didn't pass, or a pass refused at once, so a failing
/// check isn't run song after song; doubled for each failure in a row, up to
/// `MAX_DOUBLINGS` times.
const BACK_OFF: Duration = Duration::from_secs(15 * 60);
const MAX_DOUBLINGS: u32 = 4;

/// The sites' lyrics, best first in each kind.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Found {
    /// Apple Music's lyrics and those like them.
    pub apple: Vec<Lyrics>,
    pub others: Vec<Lyrics>,
    // Each site's answer is in, lyrics or none, so it isn't asked again;
    // `other_sites` keeps lrc.red's only where searched as lrc.red would.
    pub asked_lrc_red: bool,
    /// KuGou cleanly answered none; its LRC, had it sent some, could still be bettered by KRC.
    pub asked_kugou_miss: bool,
    pub asked_lrclib: bool,
    /// Every site answered, or enough to settle the choice, rather than the
    /// answer failing or stalling short of it.
    pub answered: bool,
    /// Stopped on word timing, unchecked, before the sites below it answered.
    pub settled: bool,
    /// Short provider keys from `PROVIDERS` that returned lyrics.
    pub providers: Vec<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HubKey {
    video_id: String,
    title: String,
    artist: String,
    duration: Option<u32>,
    ignoring: Vec<Source>,
}

impl HubKey {
    fn new(track: &Track, ignoring: &HashSet<Source>) -> Self {
        let mut sorted: Vec<Source> = ignoring.iter().copied().collect();
        sorted.sort_unstable();
        Self {
            video_id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist_names(),
            duration: track.duration,
            ignoring: sorted,
        }
    }
}

/// Only complete or settled answers are kept; stalls are asked again.
fn answered(found: &Option<Found>) -> bool {
    found.as_ref().is_some_and(|f| f.answered)
}

static HUB_CACHE: LazyLock<SiteCache<HubKey, Option<Found>>> =
    LazyLock::new(|| SiteCache::new(answered));

pub(super) fn trim_cache() {
    HUB_CACHE.trim();
}

/// `None` without a pass, which only a check the UI starts renews, or when the
/// hub fails. Read as events arrive until `Answer::settled`, so a stall keeps what came.
pub(crate) async fn lyrics(track: &Track, ignoring: &HashSet<Source>) -> Option<Found> {
    // Cloned only on a miss.
    let fetch = || {
        let (track, ignoring) = (track.clone(), ignoring.clone());
        async move { lyrics_uncached(&track, &ignoring).await }
    };
    HUB_CACHE
        .get_or_fetch(HubKey::new(track, ignoring), fetch)
        .await
        .flatten()
}

async fn lyrics_uncached(track: &Track, ignoring: &HashSet<Source>) -> Option<Found> {
    let jwt = HUB.pass_within(PASS_WAIT, false).await?;
    let artist = track.artist_names();
    let duration = track.duration.map(|d| d.to_string());
    let mut form = vec![
        ("videoId", track.id.as_str()),
        ("song", &track.title),
        ("artist", &artist),
        ("token", &jwt),
    ];
    form.extend(duration.as_deref().map(|d| ("duration", d)));
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let request = crate::http::lyrics_client().post(LYRICS_URL).form(&form);
    let send = crate::http::send_unless_busy(request);
    let mut response = tokio::time::timeout_at(deadline, send)
        .await
        .ok()?
        .map_err(|e| log::debug!("lyrics hub: {e}"))
        .ok()?;
    if response.status() == reqwest::StatusCode::FORBIDDEN {
        refused(&jwt);
        return None;
    }
    let mut answer = Answer::new(ignoring);
    let (mut buffer, mut total, mut ended) = (Vec::new(), 0, false);
    while !answer.settled() && total <= sites::MAX_BODY {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                total += chunk.len();
                answer.feed(&mut buffer, &chunk);
            }
            Ok(Ok(None)) => {
                ended = true;
                break;
            }
            _ => break,
        }
    }
    // The last event may end without its blank line.
    answer.read(&String::from_utf8_lossy(&buffer));
    Some(answer.found(ended))
}

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(borrow)]
    provider: Cow<'a, str>,
    #[serde(borrow, default)]
    results: Option<&'a RawValue>,
}

#[derive(Default, Deserialize)]
struct EventResults {
    lyrics: Option<String>,
    synced: Option<String>,
    plain: Option<String>,
}

/// Providers in the order their lyrics are preferred, Apple Music's kind first.
const PROVIDERS: [(&str, Source); 6] = [
    ("golyrics", Source::BetterLyrics),
    ("spicy", Source::SpicyLyrics),
    ("binimum", Source::LrcRed),
    ("qq", Source::QqMusic),
    ("kugou", Source::KuGou),
    ("lrclib", Source::Lrclib),
];

#[derive(Default)]
struct Answer {
    slots: [Option<Lyrics>; PROVIDERS.len()],
    heard: [bool; PROVIDERS.len()],
    /// Sites reported wrong, counted as heard with none so later ones still wait.
    ignored: [bool; PROVIDERS.len()],
    /// KuGou sent well-formed `results` holding no lyrics.
    kugou_miss: bool,
}

impl Answer {
    fn new(ignoring: &HashSet<Source>) -> Self {
        let ignored = std::array::from_fn(|i| ignoring.contains(&PROVIDERS[i].1));
        Self {
            ignored,
            ..Self::default()
        }
    }
    /// Word timing came from a site every non-ignored one ranked above answered without.
    /// Unchecked yet, so timing that disagrees costs the sites after it.
    fn settled(&self) -> bool {
        for ((slot, &heard), &ignored) in self.slots.iter().zip(&self.heard).zip(&self.ignored) {
            if !heard && !ignored {
                return false;
            }
            if slot.as_ref().is_some_and(Lyrics::is_word_synced) {
                return true;
            }
        }
        false
    }

    /// Reads the events `chunk` completes, keeping an unfinished one in `buffer`.
    fn feed(&mut self, buffer: &mut Vec<u8>, chunk: &[u8]) {
        // The blank line ending an event may straddle the chunks.
        let mut scanned = buffer.len().saturating_sub(1);
        if !chunk.contains(&b'\r') {
            buffer.extend_from_slice(chunk);
        } else {
            buffer.extend(chunk.iter().copied().filter(|&b| b != b'\r'));
        }
        let mut start = 0;
        while let Some(at) = buffer[scanned..].windows(2).position(|w| w == b"\n\n") {
            let end = scanned + at;
            self.read(&String::from_utf8_lossy(&buffer[start..end]));
            (start, scanned) = (end + 2, end + 2);
        }
        // Once per chunk, so the rest isn't shifted down for every event.
        buffer.drain(..start);
    }

    /// An event's `data:` lines of `{"provider": …, "results": {…}}`.
    fn read(&mut self, event: &str) {
        // JSON skips the space after `data:`. One line, the usual, is borrowed.
        let mut data = event.lines().filter_map(|line| line.strip_prefix("data:"));
        let Some(first) = data.next() else {
            return;
        };
        let data: Cow<str> = match data.next() {
            None => first.into(),
            Some(second) => [first, second].into_iter().chain(data).collect(),
        };
        let Ok(event) = serde_json::from_str::<Event>(&data) else {
            return;
        };
        let Some(slot) = PROVIDERS.iter().position(|&(p, _)| p == event.provider) else {
            return;
        };
        self.heard[slot] = true;
        if self.ignored[slot] {
            return;
        }
        // Read apart, so an odd `results` is heard with no lyrics; none clears the slot.
        let results: Option<EventResults> =
            (event.results).and_then(|raw| serde_json::from_str(raw.get()).ok());
        if PROVIDERS[slot].1 == Source::KuGou {
            // Only a clean empty answer vouches that asking KuGou directly finds nothing either.
            self.kugou_miss = (results.as_ref())
                .is_some_and(|r| r.lyrics.as_deref().is_none_or(|t| t.trim().is_empty()));
        }
        let results = results.unwrap_or_default();
        self.slots[slot] = match PROVIDERS[slot].0 {
            "golyrics" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::ttml(&unwrap_ttml(t), Source::BetterLyrics.label())),
            "spicy" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::ttml(t, Source::SpicyLyrics.label())),
            "binimum" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::ttml(t, sites::LRC_RED)),
            // QRC, bare or in QQ Music's XML.
            "qq" => results.lyrics.as_deref().and_then(|t| {
                let t = unwrap_lyrics(t);
                formats::qrc(
                    &formats::qrc_content(&t).map_or(t, Cow::Owned),
                    Source::QqMusic.label(),
                )
            }),
            "kugou" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::lrc(&unwrap_lyrics(t), sites::KUGOU)),
            _ => sites::lrclib_lyrics(results.synced.as_deref(), results.plain.as_deref()),
        };
    }

    /// What came, answered once settled or `ended` with any site's answer,
    /// where a failure, a stall or a page not the hub's (busy) left sites unheard.
    fn found(self, ended: bool) -> Found {
        let settled = self.settled();
        let answered = settled || ended && self.heard.contains(&true);
        let providers = PROVIDERS
            .iter()
            .zip(&self.slots)
            .filter_map(|(&(key, _), slot)| slot.as_ref().map(|_| key))
            .collect();
        let unheard_active = self
            .heard
            .iter()
            .zip(&self.ignored)
            .any(|(&heard, &ignored)| !heard && !ignored);
        let [golyrics, spicy, binimum, qq, kugou, lrclib] = self.slots;
        let [_, _, asked_lrc_red, _, _, asked_lrclib] = self.heard;
        Found {
            apple: [golyrics, spicy, binimum].into_iter().flatten().collect(),
            others: [qq, kugou, lrclib].into_iter().flatten().collect(),
            asked_lrc_red,
            asked_kugou_miss: self.kugou_miss,
            asked_lrclib,
            answered,
            settled: settled && !ended && unheard_active,
            providers,
        }
    }
}

#[derive(Deserialize)]
struct TtmlEnvelope {
    ttml: Option<String>,
}

#[derive(Deserialize)]
struct LyricsEnvelope {
    lyrics: Option<String>,
}

/// Some sites' lyrics come as JSON holding them under `ttml`.
fn unwrap_ttml(text: &str) -> Cow<'_, str> {
    if text.starts_with('{')
        && let Ok(TtmlEnvelope { ttml: Some(inner) }) = serde_json::from_str(text)
    {
        return Cow::Owned(inner);
    }
    Cow::Borrowed(text)
}

/// Some sites' lyrics come as JSON holding them under `lyrics`.
fn unwrap_lyrics(text: &str) -> Cow<'_, str> {
    if text.starts_with('{')
        && let Ok(LyricsEnvelope {
            lyrics: Some(inner),
        }) = serde_json::from_str(text)
    {
        return Cow::Owned(inner);
    }
    Cow::Borrowed(text)
}

/// The hub's pass: a JWT good for a day from one address.
#[derive(Debug, PartialEq)]
struct Pass {
    jwt: String,
    /// Seconds since the epoch, by the hub's clock.
    issued: u64,
    expiry: u64,
}

impl Pass {
    /// `None` unless the JWT says when it was issued and when it lapses.
    fn read(jwt: String) -> Option<Self> {
        #[derive(Deserialize)]
        struct Claims {
            iat: f64,
            exp: f64,
        }
        let mut parts = jwt.split('.');
        let claims = parts.nth(1)?.trim_end_matches('=');
        if parts.count() != 1 {
            return None;
        }
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .ok()?;
        let Claims { iat, exp } = serde_json::from_slice(&claims).ok()?;
        (iat >= 0.0 && exp > iat).then_some(Self {
            jwt,
            issued: iat as u64,
            expiry: exp as u64,
        })
    }

    fn usable_at(&self, at: u64) -> bool {
        self.expiry > at.saturating_add(USE_UNTIL)
    }

    /// In the last tenth of its life by the PC's clock, for a pass read from disk.
    fn renews_early(&self, now: u64) -> bool {
        u128::from(self.expiry.saturating_sub(now)) * 10
            < u128::from(self.expiry.saturating_sub(self.issued))
    }
}

type Checker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    pass: Option<Pass>,
    /// When this run got the pass, by its own clock, which the hub's needn't match.
    got_at: Option<Instant>,
    retry_after: Option<Instant>,
    failures: u32,
    renewal_deadline: Option<Instant>,
    missed_until: Option<Instant>,
}

impl State {
    fn back_off(&mut self, now: Instant) {
        let wait = BACK_OFF * 2u32.pow(self.failures.min(MAX_DOUBLINGS));
        self.retry_after = Some(now + wait);
        self.failures = self.failures.saturating_add(1);
    }

    fn usable_jwt(&self, epoch: u64, mono: Instant) -> Option<String> {
        self.usable(epoch, mono)
            .then(|| self.pass.as_ref().map(|pass| pass.jwt.clone()))
            .flatten()
    }

    fn can_retry(&self, now: Instant) -> bool {
        self.retry_after.is_none_or(|after| now >= after)
    }

    /// The pass's life and how long this run has held it, in seconds, timed
    /// by this run's clock so a skewed PC clock can't spoil it.
    fn held_for(&self, pass: &Pass, mono: Instant) -> Option<(u64, u64)> {
        let at = self.got_at?;
        let held = mono.saturating_duration_since(at).as_secs();
        Some((pass.expiry.saturating_sub(pass.issued), held))
    }

    fn usable(&self, epoch: u64, mono: Instant) -> bool {
        self.pass
            .as_ref()
            .is_some_and(|pass| match self.held_for(pass, mono) {
                Some((life, held)) => life.saturating_sub(held) > USE_UNTIL,
                None => pass.usable_at(epoch),
            })
    }

    /// Into the last tenth of the pass's life, so a check renews it in time.
    fn renews_early(&self, epoch: u64, mono: Instant) -> bool {
        self.pass
            .as_ref()
            .is_some_and(|pass| match self.held_for(pass, mono) {
                Some((life, held)) => held.saturating_mul(10) > life.saturating_mul(9),
                None => pass.renews_early(epoch),
            })
    }

    fn active_deadline(&self, now: Instant) -> Option<Instant> {
        self.renewal_deadline.filter(|&deadline| now < deadline)
    }

    /// Only while a renewal runs, so a backed-off check doesn't loop refetches.
    fn note_miss(&mut self, now: Instant) {
        if let Some(deadline) = self.active_deadline(now) {
            self.missed_until = Some(deadline);
        }
    }

    fn finish_renewal(&mut self, now: Instant) {
        self.renewal_deadline = None;
        if let Some(until) = self.missed_until.as_mut() {
            *until = (*until).min(now);
        }
    }
}

struct HubPass {
    state: Mutex<State>,
    checker: Mutex<Option<Checker>>,
    renewal_seq: watch::Sender<u64>,
}

impl HubPass {
    fn from_pass(pass: Option<Pass>) -> Self {
        Self {
            state: Mutex::new(State {
                pass,
                ..State::default()
            }),
            checker: Mutex::new(None),
            renewal_seq: watch::channel(0).0,
        }
    }

    fn load() -> Self {
        let pass = crate::platform::secret::read(&pass_path()).and_then(Pass::read);
        Self::from_pass(pass)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn checker(&self) -> Option<Checker> {
        self.checker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_checker(&self, trigger: impl Fn() + Send + Sync + 'static) {
        let mut slot = self
            .checker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(Arc::new(trigger));
    }

    /// The checker to call once the lock is dropped, with the renewal reserved.
    fn start_renewal(&self, state: &mut State, now: Instant) -> Option<Checker> {
        if state.active_deadline(now).is_some() || !state.can_retry(now) || crate::http::held(HOST)
        {
            return None;
        }
        let trigger = self.checker()?;
        state.renewal_deadline = Some(now + RENEWAL_LIMIT);
        Some(trigger)
    }

    fn has_pass(&self) -> bool {
        self.state().usable(now(), Instant::now())
    }

    fn wants_check(&self) -> bool {
        let state = self.state();
        let (epoch, mono) = (now(), Instant::now());
        (!state.usable(epoch, mono) || state.renews_early(epoch, mono))
            && state.can_retry(mono)
            && !crate::http::held(HOST)
    }

    fn begin_renewal(&self) {
        self.state().renewal_deadline = Some(Instant::now() + RENEWAL_LIMIT);
    }

    fn finish_renewal(&self, state: &mut State, now: Instant) {
        state.finish_renewal(now);
        self.renewal_seq
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    fn check_failed(&self) {
        let mut state = self.state();
        let mono = Instant::now();
        state.back_off(mono);
        self.finish_renewal(&mut state, mono);
    }

    fn check_skipped(&self) {
        let mut state = self.state();
        self.finish_renewal(&mut state, Instant::now());
    }

    fn store_pass(&self, pass: Pass) -> bool {
        let mut state = self.state();
        let mono = Instant::now();
        let went_without = !state.usable(now(), mono);
        state.pass = Some(pass);
        state.got_at = Some(mono);
        state.retry_after = None;
        state.failures = 0;
        self.finish_renewal(&mut state, mono);
        went_without
    }

    /// Whether `jwt` was the pass, now dropped; the UI checks again when lyrics show.
    fn refused_pass(&self, jwt: &str) -> bool {
        let mut state = self.state();
        if state.pass.take_if(|pass| pass.jwt == jwt).is_none() {
            return false;
        }
        let mono = Instant::now();
        if state
            .got_at
            .take()
            .is_some_and(|at| mono.saturating_duration_since(at) < Duration::from_secs(60))
        {
            state.back_off(mono);
        }
        state.note_miss(mono);
        true
    }

    fn missed_since(&self, start: Instant) -> bool {
        self.state().missed_until.is_some_and(|until| until > start)
    }

    /// A usable pass, else one an in-flight renewal brings within `limit`;
    /// `renew` starts a renewal itself when due.
    async fn pass_within(&self, limit: Duration, renew: bool) -> Option<String> {
        let (jwt, trigger, rx) = {
            let mut state = self.state();
            let epoch = now();
            let mono = Instant::now();
            let jwt = state.usable_jwt(epoch, mono);
            let due = jwt.is_none() || state.renews_early(epoch, mono);
            let trigger = (renew && due)
                .then(|| self.start_renewal(&mut state, mono))
                .flatten();
            let rx = (jwt.is_none() && state.active_deadline(mono).is_some())
                .then(|| self.renewal_seq.subscribe());
            (jwt, trigger, rx)
        };
        if let Some(trigger) = trigger {
            trigger();
        }
        if let Some(jwt) = jwt {
            return Some(jwt);
        }
        let mut rx = rx?;
        let wait_until = Instant::now().checked_add(limit);
        loop {
            let remaining = {
                let mut state = self.state();
                let mono = Instant::now();
                if let Some(jwt) = state.usable_jwt(now(), mono) {
                    return Some(jwt);
                }
                let deadline = state.active_deadline(mono)?;
                let end = wait_until.map_or(deadline, |until| until.min(deadline));
                match end.checked_duration_since(mono) {
                    Some(rem) if !rem.is_zero() => rem,
                    _ => {
                        state.note_miss(mono);
                        return None;
                    }
                }
            };
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => {
                    let mut state = self.state();
                    let mono = Instant::now();
                    if let Some(jwt) = state.usable_jwt(now(), mono) {
                        return Some(jwt);
                    }
                    state.note_miss(mono);
                    return None;
                }
            }
        }
    }
}

static HUB: LazyLock<HubPass> = LazyLock::new(HubPass::load);

fn pass_path() -> std::path::PathBuf {
    crate::settings::data_dir().join("lyrics-pass.bin")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How the hub asks the UI thread to run Cloudflare's check, for the self-test.
pub fn set_checker(trigger: impl Fn() + Send + Sync + 'static) {
    HUB.set_checker(trigger);
}

/// Whether songs are asked of the hub, so their lyrics are the best found.
pub fn has_pass() -> bool {
    HUB.has_pass()
}

/// Whether Cloudflare's check should run now: the pass is missing or in its
/// last tenth, no check failed lately, and the hub isn't held as busy.
pub fn wants_check() -> bool {
    HUB.wants_check()
}

/// A check the UI started, which songs wait on briefly.
pub fn begin_renewal() {
    HUB.begin_renewal();
}

/// A check that didn't pass, or a pass the hub wouldn't give for its token.
pub fn check_failed() {
    HUB.check_failed();
}

/// A check dropped unfinished, which waits on nothing before the next.
pub fn check_skipped() {
    HUB.check_skipped();
}

/// A usable pass, starting a check if due and waiting up to `limit` for it.
pub async fn pass_within(limit: Duration) -> Option<String> {
    HUB.pass_within(limit, true).await
}

/// Whether a song fetched from `start` went without the hub while a pass was
/// renewing, so its lyrics aren't kept.
pub fn missed_since(start: Instant) -> bool {
    HUB.missed_since(start)
}

/// Trades the check's token for a pass, kept for the next start: whether songs
/// went without the hub until now, or `None` once `check_failed` is due.
pub async fn verify(token: String) -> Option<bool> {
    let request = crate::http::lyrics_client()
        .post(VERIFY_URL)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::json!({ "token": token }).to_string());
    let response = crate::http::send_unless_busy(request)
        .await
        .map_err(|e| log::debug!("lyrics hub pass: {e}"))
        .ok()?;
    #[derive(Deserialize)]
    struct VerifyAnswer {
        jwt: Option<String>,
    }
    let answer: VerifyAnswer = serde_json::from_slice(&sites::read(response).await?).ok()?;
    let pass = Pass::read(answer.jwt?)?;
    if let Err(e) = crate::platform::secret::write(&pass_path(), &pass.jwt) {
        log::warn!("could not save the lyrics pass: {e}");
    }
    Some(HUB.store_pass(pass))
}

/// The hub refused `jwt`, as it does once the address changes.
fn refused(jwt: &str) {
    if HUB.refused_pass(jwt) {
        let _ = std::fs::remove_file(pass_path());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::Value;
    use tokio::sync::Notify;

    use super::*;

    fn event(provider: &str, results: Value) -> String {
        format!(
            "event: provider\ndata: {}\n\n",
            serde_json::json!({ "provider": provider, "results": results })
        )
    }

    #[test]
    fn reads_each_sites_lyrics_best_first() {
        let stream = [
            "event: metadata\r\ndata: {\"song\":\"Dummy Song\"}\r\n\r\n".to_owned(),
            event(
                "lrclib",
                serde_json::json!({ "synced": "[00:01.00]Alpha", "plain": "Alpha" }),
            ),
            event(
                "qq",
                serde_json::json!({ "lyrics": serde_json::json!({ "lyrics": QRC }).to_string() }),
            ),
            event(
                "binimum",
                serde_json::json!({ "lyrics": LINE_TIMED, "timingType": "line" }),
            ),
            event(
                "golyrics",
                serde_json::json!({ "lyrics": serde_json::json!({ "ttml": LINE_TIMED }).to_string() }),
            ),
            // Split over two `data:` lines, which join.
            event(
                "kugou",
                serde_json::json!({ "lyrics": r#"{"lyrics":"[00:01.00]Alpha"}"# }),
            )
            .replacen(r#","results""#, "\ndata: ,\"results\"", 1),
            event("someday", serde_json::json!({ "lyrics": "Alpha" })),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        assert!(stream.contains("\ndata: ,\"results\""));
        // In chunks that split lines and blank lines.
        let read_all = |stream: &str| {
            let (mut answer, mut buffer) = (Answer::default(), Vec::new());
            for chunk in stream.as_bytes().chunks(7) {
                answer.feed(&mut buffer, chunk);
            }
            answer.read(&String::from_utf8_lossy(&buffer));
            answer.found(false)
        };
        let found = read_all(&stream);
        assert_eq!(
            sources(&found.apple),
            ["Source: Better Lyrics", "Source: lrc.red"]
        );
        assert_eq!(
            sources(&found.others),
            ["Source: QQ Music", "Source: KuGou", "Source: LRCLIB"]
        );
        assert!(found.others[0].is_word_synced());
        assert!(
            found
                .apple
                .iter()
                .chain(&found.others)
                .all(|l| l.lines == ["Alpha"] && l.starts == [1.0])
        );
        assert!(found.asked_lrc_red && found.asked_lrclib);
        assert!(!found.asked_kugou_miss, "KuGou's LRC may still be bettered");
        let kugou_miss = |results| read_all(&event("kugou", results)).asked_kugou_miss;
        assert!(kugou_miss(serde_json::json!({})), "a clean miss");
        assert!(!kugou_miss(Value::Null), "no results isn't one");
        assert!(!kugou_miss(serde_json::json!("odd")), "nor are odd ones");
        assert_eq!(read_all("<html>busy</html>"), Found::default());
    }

    #[test]
    fn answered_once_settled_or_ended_with_an_answer() {
        let lrclib = event("lrclib", serde_json::json!({ "plain": "Alpha" }));
        let golyrics = event(
            "golyrics",
            serde_json::json!({ "lyrics": serde_json::json!({ "ttml": WORD_TIMED }).to_string() }),
        );
        let found = |events: &[&str], ended| {
            let mut answer = Answer::default();
            events.iter().for_each(|e| answer.read(e));
            let found = answer.found(ended);
            (found.answered, found.settled)
        };
        assert_eq!(found(&[], true), (false, false), "a page not the hub's");
        assert_eq!(found(&[&lrclib], true), (true, false), "a site left out");
        assert_eq!(found(&[&lrclib], false), (false, false), "cut short");
        assert_eq!(found(&[&lrclib, &golyrics], false), (true, true));
        assert_eq!(
            found(&[&lrclib, &golyrics], true),
            (true, false),
            "every site had its say"
        );
    }

    const LINE_TIMED: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="1.0" end="2.0">Alpha</p></div></body></tt>"#;
    const WORD_TIMED: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="1.0" end="2.0"><span begin="1.0" end="1.5">Al</span><span begin="1.5" end="2.0">pha</span></p></div></body></tt>"#;
    const QRC: &str =
        r#"<QrcInfos><Lyric_1 LyricContent="[1000,1000]Alpha(1000,1000)"/></QrcInfos>"#;

    fn sources(list: &[Lyrics]) -> Vec<&str> {
        list.iter().map(|l| l.source.as_str()).collect()
    }

    #[test]
    fn settles_on_word_timing_once_every_site_above_has_answered() {
        assert!(formats::ttml(WORD_TIMED, "").is_some_and(|l| l.is_word_synced()));
        let (mut answer, mut buffer) = (Answer::default(), Vec::new());
        let events = [
            event("binimum", serde_json::json!({ "lyrics": LINE_TIMED })),
            event("golyrics", serde_json::json!({})),
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })),
        ];
        for (i, event) in events.iter().enumerate() {
            assert!(!answer.settled(), "settled before event {i}");
            answer.feed(&mut buffer, event.replace('\n', "\r\n").as_bytes());
        }
        assert!(answer.settled());
        // A half-sent event, as a stall leaves, adds nothing to what came.
        answer.feed(&mut buffer, b"data: {\"provi");
        answer.read(&String::from_utf8_lossy(&buffer));
        let found = answer.found(false);
        assert_eq!(
            sources(&found.apple),
            ["Source: Spicy Lyrics", "Source: lrc.red"]
        );
        assert!(found.asked_lrc_red && !found.asked_lrclib);
    }

    #[test]
    fn an_odd_answer_is_heard_with_none_and_null_clears_the_slot() {
        let mut answer = Answer::default();
        answer.read(&event("binimum", serde_json::json!({ "lyrics": 5 })));
        assert!(answer.heard[2] && answer.slots[2].is_none());
        answer.read(&event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })));
        assert!(answer.slots[1].is_some());
        answer.read(&event("spicy", Value::Null));
        assert!(answer.slots[1].is_none());
    }

    #[test]
    fn reads_on_while_a_better_site_may_answer() {
        let golyrics = serde_json::json!({ "ttml": WORD_TIMED }).to_string();
        let (mut answer, mut buffer) = (Answer::default(), Vec::new());
        answer.feed(
            &mut buffer,
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })).as_bytes(),
        );
        assert!(!answer.settled(), "Apple Music's may still come");
        answer.feed(
            &mut buffer,
            event("golyrics", serde_json::json!({ "lyrics": golyrics })).as_bytes(),
        );
        assert!(answer.settled());
        assert_eq!(
            sources(&answer.found(false).apple),
            ["Source: Better Lyrics", "Source: Spicy Lyrics"]
        );
    }

    #[test]
    fn settles_on_other_sites_word_timing_once_apple_musics_kind_has_none() {
        let (mut answer, mut buffer) = (Answer::default(), Vec::new());
        let qq = serde_json::json!({ "lyrics": QRC });
        answer.feed(&mut buffer, event("qq", qq).as_bytes());
        for provider in ["golyrics", "spicy"] {
            answer.feed(
                &mut buffer,
                event(provider, serde_json::json!({})).as_bytes(),
            );
            assert!(!answer.settled(), "a site ranked above QQ may still come");
        }
        let binimum = serde_json::json!({ "lyrics": LINE_TIMED });
        answer.feed(&mut buffer, event("binimum", binimum).as_bytes());
        assert!(answer.settled(), "KuGou's and LRCLIB's rank below QQ's");
    }

    #[test]
    fn a_site_reported_wrong_does_not_settle_the_stream() {
        let ignoring = HashSet::from([Source::BetterLyrics]);
        let (mut answer, mut buffer) = (Answer::new(&ignoring), Vec::new());
        let golyrics = serde_json::json!({ "ttml": WORD_TIMED }).to_string();
        answer.feed(
            &mut buffer,
            event("golyrics", serde_json::json!({ "lyrics": golyrics })).as_bytes(),
        );
        assert!(!answer.settled(), "ignored site drops its lyrics");
        answer.feed(
            &mut buffer,
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })).as_bytes(),
        );
        assert!(
            answer.settled(),
            "golyrics still counted as heard, so spicy settles"
        );
        let found = answer.found(false);
        assert_eq!(sources(&found.apple), ["Source: Spicy Lyrics"]);
        assert_eq!(found.providers, ["spicy"]);

        // An ignored higher-ranked site that never answers must not stall `settled()`.
        let (mut answer, mut buffer) = (Answer::new(&ignoring), Vec::new());
        answer.feed(
            &mut buffer,
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })).as_bytes(),
        );
        assert!(
            answer.settled(),
            "spicy settles immediately without waiting on ignored golyrics"
        );
        let found = answer.found(false);
        assert!(found.answered);
        assert_eq!(found.providers, ["spicy"]);
    }

    fn make_pass(jwt: &str, issued: u64, expiry: u64) -> Pass {
        Pass {
            jwt: jwt.to_owned(),
            issued,
            expiry,
        }
    }

    #[test]
    fn reads_when_a_pass_was_issued_and_lapses() {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"iat":1795411254,"exp":1795497654,"ip":"192.0.2.1"}"#);
        let pass = Pass::read(format!("header.{claims}.signature")).unwrap();
        assert_eq!(pass.issued, 1_795_411_254);
        assert_eq!(pass.expiry, 1_795_497_654);
        assert!(!pass.renews_early(pass.expiry - 8_700), "over a tenth left");
        assert!(
            !pass.renews_early(pass.expiry - 8_640),
            "exactly a tenth left"
        );
        assert!(pass.renews_early(pass.expiry - 8_600), "under a tenth left");
        assert_eq!(Pass::read("not a token".into()), None);
        assert_eq!(Pass::read("a.e30.c".into()), None, "no times");
    }

    #[tokio::test]
    async fn pass_within_marks_missed_while_renewing_and_clamps_when_done() {
        let hub = Arc::new(HubPass::from_pass(None));
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let hub_bg = Arc::clone(&hub);
        let gate_bg = Arc::clone(&gate);
        let calls_bg = Arc::clone(&calls);
        hub.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
            let hub = Arc::clone(&hub_bg);
            let gate = Arc::clone(&gate_bg);
            tokio::spawn(async move {
                gate.notified().await;
                hub.check_failed();
            });
        });

        let start = Instant::now();
        assert!(!hub.missed_since(start));
        assert_eq!(
            hub.pass_within(Duration::from_millis(50), true).await,
            None,
            "waits no longer than asked"
        );
        assert!(hub.missed_since(start), "still renewing");
        gate.notify_one();
        assert_eq!(
            hub.pass_within(Duration::from_secs(5), true).await,
            None,
            "the check failed"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1, "only triggered once");
        assert!(hub.missed_since(start), "ended after the fetch began");
        assert!(!hub.missed_since(Instant::now()), "fetches after it stand");
        assert!(!hub.wants_check(), "failed check backed off");
    }

    #[tokio::test]
    async fn check_skipped_unblocks_waiters_immediately_without_backoff() {
        let hub = Arc::new(HubPass::from_pass(None));
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let hub_bg = Arc::clone(&hub);
        let started_bg = Arc::clone(&started);
        let gate_bg = Arc::clone(&gate);
        let calls_bg = Arc::clone(&calls);
        hub.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
            let hub = Arc::clone(&hub_bg);
            let started = Arc::clone(&started_bg);
            let gate = Arc::clone(&gate_bg);
            tokio::spawn(async move {
                started.notify_one();
                gate.notified().await;
                hub.check_skipped();
            });
        });

        let first_start = Instant::now();
        assert_eq!(hub.pass_within(Duration::from_millis(30), true).await, None);
        started.notified().await;
        assert!(hub.missed_since(first_start));

        // a song fetch only waits on the check under way, never starting one
        let wait_start = Instant::now();
        let hub_wait = Arc::clone(&hub);
        let waiter =
            tokio::spawn(async move { hub_wait.pass_within(Duration::from_secs(5), false).await });
        while hub.renewal_seq.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        gate.notify_one();
        assert_eq!(waiter.await.unwrap(), None);
        assert!(
            wait_start.elapsed() < Duration::from_secs(2),
            "unblocked promptly instead of timing out"
        );
        assert!(hub.missed_since(first_start));
        assert!(!hub.missed_since(Instant::now()));
        assert!(hub.wants_check(), "skipped check does not back off");
        assert_eq!(hub.pass_within(Duration::from_secs(5), false).await, None);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // a second asker can trigger the checker again right away
        let hub_wait = Arc::clone(&hub);
        let waiter =
            tokio::spawn(async move { hub_wait.pass_within(Duration::from_secs(5), true).await });
        started.notified().await;
        gate.notify_one();
        assert_eq!(waiter.await.unwrap(), None);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn pass_within_returns_stored_pass_and_triggers_early_renewal() {
        // waking on a successful pass store returns the new JWT without marking missed
        let hub = Arc::new(HubPass::from_pass(None));
        let epoch = now();
        let fresh = make_pass("fresh.jwt.sig", epoch, epoch + 86_400);
        let hub_bg = Arc::clone(&hub);
        hub.set_checker(move || {
            let hub = Arc::clone(&hub_bg);
            let pass = make_pass("fresh.jwt.sig", epoch, epoch + 86_400);
            tokio::spawn(async move {
                assert!(hub.store_pass(pass));
            });
        });
        let start = Instant::now();
        assert_eq!(
            hub.pass_within(Duration::from_secs(5), true).await,
            Some(fresh.jwt)
        );
        assert!(!hub.missed_since(start));

        // a pass outside its last tenth returns right away and doesn't renew
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        hub.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
        });
        assert!(!hub.wants_check());
        assert_eq!(
            hub.pass_within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("fresh.jwt.sig")
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        // a pass got this run is timed by its clock, so a PC clock far ahead can't renew it
        hub.store_pass(make_pass(
            "skewed.jwt.sig",
            epoch.saturating_sub(80_000),
            epoch + 6_400,
        ));
        assert!(!hub.wants_check());
        {
            let mut state = hub.state();
            let got_at = state.got_at.unwrap();
            assert!(state.renews_early(epoch, got_at + Duration::from_secs(77_800)));
            state.got_at = None;
            assert!(
                state.renews_early(epoch, got_at),
                "a pass from disk goes by the PC's clock"
            );
        }
        // nor lapse it, even with the PC's clock a day past its expiry
        hub.store_pass(make_pass(
            "ahead.jwt.sig",
            epoch.saturating_sub(200_000),
            epoch.saturating_sub(113_600),
        ));
        assert!(hub.has_pass());
        assert!(!hub.wants_check());
        {
            let state = hub.state();
            let got_at = state.got_at.unwrap();
            assert!(!state.usable(epoch, got_at + Duration::from_secs(86_340)));
        }

        // a usable pass inside its last tenth returns immediately and kicks off renewal once
        let hub_early = Arc::new(HubPass::from_pass(Some(make_pass(
            "aging.jwt.sig",
            epoch.saturating_sub(80_000),
            epoch + 6_400,
        ))));
        let early_calls = Arc::new(AtomicUsize::new(0));
        let early_calls_bg = Arc::clone(&early_calls);
        hub_early.set_checker(move || {
            early_calls_bg.fetch_add(1, Ordering::Relaxed);
        });
        assert!(hub_early.wants_check());
        assert_eq!(
            hub_early
                .pass_within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("aging.jwt.sig")
        );
        assert_eq!(
            hub_early
                .pass_within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("aging.jwt.sig")
        );
        assert_eq!(early_calls.load(Ordering::Relaxed), 1);
        // a short pass inside USE_UNTIL still wants a check even with over a tenth left
        let hub_expiring = HubPass::from_pass(Some(make_pass(
            "short.jwt.sig",
            epoch.saturating_sub(10),
            epoch + 30,
        )));
        assert!(!hub_expiring.has_pass());
        assert!(hub_expiring.wants_check());
    }

    #[test]
    fn refused_pass_wants_a_check_unless_just_issued() {
        let epoch = now();
        let hub = HubPass::from_pass(Some(make_pass("old.jwt.sig", epoch, epoch + 86_400)));
        assert!(!hub.refused_pass("other.jwt.sig"));
        assert!(hub.refused_pass("old.jwt.sig"));
        assert!(!hub.has_pass());
        assert!(hub.wants_check());

        // a brand-new pass refused at once backs off
        let hub_new = HubPass::from_pass(None);
        hub_new.store_pass(make_pass("new.jwt.sig", epoch, epoch + 86_400));
        assert!(hub_new.refused_pass("new.jwt.sig"));
        assert!(!hub_new.wants_check());
    }

    #[tokio::test]
    async fn begin_renewal_and_hung_deadline_behave_cleanly() {
        // an external check started via begin_renewal unblocks pass_within when it finishes
        let hub = Arc::new(HubPass::from_pass(None));
        hub.begin_renewal();
        let hub_bg = Arc::clone(&hub);
        let epoch = now();
        let waiter =
            tokio::spawn(async move { hub_bg.pass_within(Duration::from_secs(5), false).await });
        while hub.renewal_seq.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        hub.store_pass(make_pass("direct.jwt.sig", epoch, epoch + 86_400));
        assert_eq!(waiter.await.unwrap().as_deref(), Some("direct.jwt.sig"));

        // past the 60 s cap without a checker, an expired deadline neither blocks nor marks missed
        let hung = HubPass::from_pass(None);
        hung.state().renewal_deadline = Some(Instant::now());
        let start = Instant::now();
        assert_eq!(hung.pass_within(Duration::from_secs(5), true).await, None);
        assert!(!hung.missed_since(start));

        // once a previous deadline expires, start_renewal can fire again instead of wedging forever
        let recovered = Arc::new(HubPass::from_pass(None));
        recovered.state().renewal_deadline = Some(Instant::now());
        let calls = Arc::new(AtomicUsize::new(0));
        let rec_bg = Arc::clone(&recovered);
        let calls_bg = Arc::clone(&calls);
        recovered.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
            let hub = Arc::clone(&rec_bg);
            tokio::spawn(async move {
                hub.store_pass(make_pass("recovered.jwt.sig", epoch, epoch + 86_400));
            });
        });
        assert_eq!(
            recovered
                .pass_within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("recovered.jwt.sig")
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn hub_cache_coalesces_and_caches_only_answered_results() {
        assert_eq!(DEADLINE, Duration::from_secs(8));
        let cache = Arc::new(SiteCache::new(answered));
        let calls = Arc::new(AtomicUsize::new(0));
        let track = Track {
            id: "vid1".into(),
            title: "Song".into(),
            duration: Some(200),
            ..Track::default()
        };
        let key = HubKey::new(&track, &HashSet::from([Source::Lrclib]));

        // Stalled (unanswered) responses are returned but not cached.
        let stalled = Found {
            answered: false,
            ..Found::default()
        };
        let c = Arc::clone(&calls);
        let s = stalled.clone();
        let res = cache
            .get_or_fetch(key.clone(), move || async move {
                c.fetch_add(1, Ordering::Relaxed);
                Some(s)
            })
            .await;
        assert_eq!(res, Some(Some(stalled)));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Concurrent callers share one answered fetch and cache the result.
        let answered = Found {
            answered: true,
            asked_lrclib: true,
            ..Found::default()
        };
        let gate = Arc::new(Notify::new());
        let (a_cache, b_cache) = (Arc::clone(&cache), Arc::clone(&cache));
        let (a_calls, b_calls) = (Arc::clone(&calls), Arc::clone(&calls));
        let (a_gate, b_gate) = (Arc::clone(&gate), Arc::clone(&gate));
        let (a_ans, b_ans) = (answered.clone(), answered.clone());
        let (a_key, b_key) = (key.clone(), key.clone());
        let t1 = tokio::spawn(async move {
            a_cache
                .get_or_fetch(a_key, move || async move {
                    a_calls.fetch_add(1, Ordering::Relaxed);
                    a_gate.notified().await;
                    Some(a_ans)
                })
                .await
        });
        tokio::task::yield_now().await;
        let t2 = tokio::spawn(async move {
            b_cache
                .get_or_fetch(b_key, move || async move {
                    b_calls.fetch_add(1, Ordering::Relaxed);
                    b_gate.notified().await;
                    Some(b_ans)
                })
                .await
        });
        tokio::task::yield_now().await;
        gate.notify_waiters();
        assert_eq!(t1.await.unwrap(), Some(Some(answered.clone())));
        assert_eq!(t2.await.unwrap(), Some(Some(answered.clone())));
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Later lookups hit the cache without running the fetcher, an idle trim keeping fresh answers.
        cache.trim();
        let cached = cache
            .get_or_fetch(key, || async {
                panic!("should hit cache");
            })
            .await;
        assert_eq!(cached, Some(Some(answered)));
    }
}
