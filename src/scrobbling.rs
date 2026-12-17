//! What Last.fm and ListenBrainz share: the play, the rule for when it
//! counts, the errors, the account and the plays kept until taken.

use std::{collections::VecDeque, path::PathBuf, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    lastfm, listenbrainz,
    settings::{self, Saves},
};

pub const USER_AGENT: &str = concat!("Lily/", env!("CARGO_PKG_VERSION"));
pub const TIMEOUT: Duration = Duration::from_secs(20);
/// Most plays sent in one request, Last.fm's limit.
const BATCH: usize = 50;
/// About a fortnight of heavy listening; Last.fm refuses older plays anyway.
const PENDING_LIMIT: usize = 3000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Service {
    LastFm,
    ListenBrainz,
}

/// Last.fm's session key or a ListenBrainz token. Neither expires, but
/// either can be revoked (`Error::SignedOut`).
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub name: String,
    pub key: String,
}

impl Service {
    pub const ALL: [Service; 2] = [Service::LastFm, Service::ListenBrainz];

    pub fn name(self) -> &'static str {
        match self {
            Service::LastFm => "Last.fm",
            Service::ListenBrainz => "ListenBrainz",
        }
    }

    fn session_path(self) -> PathBuf {
        crate::settings::data_dir().join(match self {
            Service::LastFm => "lastfm.bin",
            Service::ListenBrainz => "listenbrainz.bin",
        })
    }

    /// The connected account, encrypted like the YouTube sign-in.
    pub fn load_session(self) -> Option<Session> {
        serde_json::from_str(&crate::platform::secret::read(&self.session_path())?).ok()
    }

    pub fn save_session(self, session: &Session) {
        let saved = serde_json::to_string(session)
            .map_err(std::io::Error::other)
            .and_then(|json| crate::platform::secret::write(&self.session_path(), &json));
        if let Err(e) = saved {
            log::warn!("could not save the {} account: {e}", self.name());
        }
    }

    pub fn remove_session(self) {
        let _ = std::fs::remove_file(self.session_path());
    }

    /// Where its pending plays are kept, and the numbering of their saves.
    fn pending_file(self) -> (PathBuf, &'static Saves) {
        let (file, saves) = match self {
            Service::LastFm => ("scrobbles.json", &settings::SCROBBLES_SAVES),
            Service::ListenBrainz => ("listens.json", &settings::LISTENS_SAVES),
        };
        (settings::data_dir().join(file), saves)
    }

    pub fn pending(self) -> Pending {
        Pending {
            service: Some(self),
            ..settings::read_json(&self.pending_file().0).unwrap_or_default()
        }
    }

    pub async fn now_playing(self, session: &Session, play: &Play) -> Result<(), Error> {
        match self {
            Service::LastFm => lastfm::now_playing(session, play).await,
            Service::ListenBrainz => listenbrainz::now_playing(session, play).await,
        }
    }

    /// Records `plays`, a batch from `Pending::begin_batch`.
    pub async fn scrobble(self, session: &Session, plays: &[Play]) -> Result<(), Error> {
        match self {
            Service::LastFm => lastfm::scrobble(session, plays).await,
            Service::ListenBrainz => listenbrainz::scrobble(session, plays).await,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Play {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
    /// Length in seconds.
    pub duration: Option<u32>,
    /// When the play started, in Unix seconds.
    pub timestamp: i64,
    /// A local file rather than a YouTube Music song.
    #[serde(default)]
    pub local: bool,
}

#[derive(Debug)]
pub enum Error {
    /// The account's access was revoked; it has to connect again.
    SignedOut,
    /// The user has not yet allowed access in the browser.
    NotYetAllowed,
    /// Refused as sent (bad parameters, an expired token); retrying won't help.
    Rejected(String),
    /// The service asked us to pause for this duration before retrying.
    RateLimited(Duration),
    /// The service could not be reached or could not answer; try again later.
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::SignedOut => f.write_str("access refused"),
            Error::NotYetAllowed => f.write_str("access not yet allowed"),
            Error::RateLimited(wait) => write!(f, "rate limited for {} s", wait.as_secs()),
            Error::Rejected(e) | Error::Failed(e) => f.write_str(e),
        }
    }
}

/// Parses 429/503 `Retry-After` (and ListenBrainz `X-RateLimit-Reset-In`), clamped to 1..=1800 s.
pub(crate) fn rate_limit_delay(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    include_reset_in: bool,
) -> Option<Duration> {
    const MIN_WAIT: Duration = Duration::from_secs(1);
    const DEFAULT_WAIT: Duration = Duration::from_secs(60);
    const MAX_WAIT: Duration = Duration::from_secs(1800);

    let header_wait = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(crate::http::parse_retry_after)
        .or_else(|| {
            if !include_reset_in {
                return None;
            }
            headers
                .get("x-ratelimit-reset-in")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(Duration::from_secs)
        });
    match status {
        reqwest::StatusCode::TOO_MANY_REQUESTS => Some(
            header_wait
                .unwrap_or(DEFAULT_WAIT)
                .clamp(MIN_WAIT, MAX_WAIT),
        ),
        reqwest::StatusCode::SERVICE_UNAVAILABLE => {
            header_wait.map(|wait| wait.clamp(MIN_WAIT, MAX_WAIT))
        }
        _ => None,
    }
}

pub fn failed(e: impl std::fmt::Display) -> Error {
    Error::Failed(e.to_string())
}

/// Whether a play heard for `heard` of a track `length` long counts: the
/// track is over 30 seconds, and `percent` of it or four minutes has played.
pub fn counts(heard: Duration, length: Duration, percent: u32) -> bool {
    let cap = Duration::from_secs(240);
    // Capped before multiplying, so a huge length can't overflow.
    let share = (length.min(Duration::from_secs(240 * 100)) * percent) / 100;
    length > Duration::from_secs(30) && heard >= share.min(cap)
}

/// Plays a service has yet to accept, oldest first, kept across runs so
/// none are lost while it cannot be reached.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Pending {
    /// Shared with a save under way, so queuing a play doesn't copy them all.
    plays: Arc<VecDeque<Play>>,
    /// Who the plays were heard as, so no other account gets them.
    #[serde(default)]
    account: Option<String>,
    #[serde(skip)]
    service: Option<Service>,
    #[serde(skip)]
    changed: bool,
    /// Count of leading plays currently in flight, surviving identical duplicate plays.
    #[serde(skip)]
    in_flight: usize,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.plays.is_empty()
    }

    pub fn push(&mut self, play: Play) {
        let plays = Arc::make_mut(&mut self.plays);
        if plays.len() == PENDING_LIMIT {
            plays.pop_front();
            self.in_flight = self.in_flight.saturating_sub(1);
        }
        plays.push_back(play);
        self.changed = true;
    }

    /// Drops every play, as when the account is disconnected.
    pub fn clear(&mut self) {
        self.in_flight = 0;
        if !self.plays.is_empty() {
            self.plays = Arc::default();
            self.changed = true;
        }
    }

    /// Holds the plays for `account`, dropping any heard under another.
    pub fn for_account(&mut self, account: &str) {
        if self.account.as_deref() == Some(account) {
            return;
        }
        if self.account.is_some() {
            self.clear();
        }
        self.account = Some(account.to_owned());
        self.changed = true;
    }

    /// Takes the oldest plays for one request and marks their count in flight.
    pub fn begin_batch(&mut self, one: bool) -> Vec<Play> {
        let size = if one { 1 } else { BATCH };
        let batch: Vec<Play> = self.plays.iter().take(size).cloned().collect();
        self.in_flight = batch.len();
        batch
    }

    /// Drops the in-flight leading plays once accepted or refused.
    pub fn finish_batch(&mut self) {
        let count = self.in_flight.min(self.plays.len());
        self.in_flight = 0;
        if count == 0 {
            return;
        }
        let plays = Arc::make_mut(&mut self.plays);
        plays.drain(..count);
        // Shrinks oversized storage after draining most plays.
        if plays.capacity() > 64 && plays.len().saturating_mul(4) <= plays.capacity() {
            plays.shrink_to_fit();
        }
        self.changed = true;
    }

    /// Its file, should it have changed since the last save.
    fn unsaved_file(&self) -> Option<(PathBuf, &'static Saves)> {
        Some(self.service.filter(|_| self.changed)?.pending_file())
    }

    pub fn save(&mut self) {
        if let Some((path, saves)) = self.unsaved_file() {
            self.changed = !saves.save(saves.ticket(), &path, self, "the scrobbles");
        }
    }

    /// A save of the plays as they are now, to run off the UI thread; numbered,
    /// so a late one never lands over a newer. Returns whether it saved.
    pub fn save_later(&mut self) -> Option<impl FnOnce() -> bool + Send + use<>> {
        let (path, saves) = self.unsaved_file()?;
        self.changed = false;
        let (ticket, copy) = (saves.ticket(), self.clone());
        Some(move || saves.save(ticket, &path, &copy, "the scrobbles"))
    }

    /// Saves again next time, as one from `save_later` failed.
    pub fn save_failed(&mut self) {
        self.changed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_half_a_track_or_four_minutes() {
        let secs = Duration::from_secs;
        assert!(!counts(secs(20), secs(30), 50), "30 seconds is too short");
        assert!(!counts(secs(89), secs(180), 50));
        assert!(counts(secs(90), secs(180), 50));
        assert!(
            counts(secs(240), secs(1200), 50),
            "four minutes of a long one"
        );
        assert!(!counts(secs(239), secs(1200), 50));
    }

    #[test]
    fn counts_the_chosen_share_under_four_minutes() {
        let secs = Duration::from_secs;
        assert!(!counts(secs(44), secs(180), 25));
        assert!(counts(secs(45), secs(180), 25));
        assert!(!counts(secs(134), secs(180), 75));
        assert!(counts(secs(135), secs(180), 75));
        // 90% of 180s must be exact 162s with zero f64 rounding drift
        assert!(!counts(secs(161), secs(180), 90));
        assert!(counts(secs(162), secs(180), 90));
        // four-minute cap still holds on long tracks at high percents
        assert!(!counts(secs(239), secs(1200), 90));
        assert!(counts(secs(240), secs(1200), 90));
        // 30 seconds stays too short even at 25%
        assert!(!counts(secs(30), secs(30), 25));
        // huge durations cap before multiplying so u64 never overflows
        assert!(!counts(secs(239), Duration::MAX, 90));
        assert!(counts(secs(240), Duration::MAX, 90));
        assert!(counts(secs(240), Duration::MAX, 25));
        assert!(counts(secs(240), Duration::MAX, u32::MAX));
    }

    #[test]
    fn keeps_pending_plays_in_order_within_the_limit() {
        let play = |n: i64| Play {
            artist: "A".into(),
            track: n.to_string(),
            album: None,
            duration: None,
            timestamp: n,
            local: false,
        };
        let mut pending = Pending::default();
        for n in 0..PENDING_LIMIT as i64 + 2 {
            pending.push(play(n));
        }
        assert_eq!(pending.plays.len(), PENDING_LIMIT);
        assert_eq!(pending.begin_batch(true).len(), 1);
        let batch = pending.begin_batch(false);
        assert_eq!(batch.len(), BATCH);
        assert_eq!(batch[0].timestamp, 2, "the oldest were dropped");

        // A new play pushes out the oldest while the batch is on its way.
        pending.push(play(PENDING_LIMIT as i64 + 2));
        pending.finish_batch();
        assert_eq!(
            pending.begin_batch(true)[0].timestamp,
            2 + BATCH as i64,
            "only the sent plays are gone"
        );
        // The pushed-out play was one of the batch, so one fewer goes.
        assert_eq!(pending.plays.len(), PENDING_LIMIT - BATCH + 1);

        // Identical duplicate plays pushed mid-flight never shift `finish_batch`.
        let mut dup = Pending::default();
        let same = play(99);
        dup.push(same.clone());
        dup.push(same.clone());
        assert_eq!(dup.begin_batch(true).len(), 1);
        dup.push(same);
        dup.finish_batch();
        assert_eq!(dup.plays.len(), 2);

        pending.for_account("a");
        assert!(
            !pending.is_empty(),
            "untagged plays from before go to the account"
        );
        pending.for_account("a");
        assert!(!pending.is_empty(), "the same account keeps its plays");
        pending.for_account("b");
        assert!(pending.is_empty(), "another account gets none of them");
    }

    #[test]
    fn rate_limit_delay_parses_retry_after_and_listenbrainz_reset_in() {
        use reqwest::{StatusCode, header::HeaderMap};
        let mut headers = HeaderMap::new();
        assert_eq!(
            rate_limit_delay(StatusCode::TOO_MANY_REQUESTS, &headers, true),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            rate_limit_delay(StatusCode::SERVICE_UNAVAILABLE, &headers, true),
            None
        );
        headers.insert("x-ratelimit-reset-in", "12".parse().unwrap());
        assert_eq!(
            rate_limit_delay(StatusCode::TOO_MANY_REQUESTS, &headers, true),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            rate_limit_delay(StatusCode::TOO_MANY_REQUESTS, &headers, false),
            Some(Duration::from_secs(60))
        );
        headers.insert(reqwest::header::RETRY_AFTER, "9999".parse().unwrap());
        assert_eq!(
            rate_limit_delay(StatusCode::SERVICE_UNAVAILABLE, &headers, false),
            Some(Duration::from_secs(1800))
        );
        headers.insert(reqwest::header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(
            rate_limit_delay(StatusCode::TOO_MANY_REQUESTS, &headers, false),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn a_queued_play_is_saved_once() {
        let mut pending = Pending {
            service: Some(Service::LastFm),
            ..Default::default()
        };
        assert!(pending.save_later().is_none(), "nothing new");
        pending.push(Play {
            artist: "A".into(),
            track: "T".into(),
            album: None,
            duration: None,
            timestamp: 0,
            local: false,
        });
        assert!(pending.save_later().is_some());
        assert!(pending.save_later().is_none(), "not again until it changes");
        pending.save_failed();
        assert!(
            pending.save_later().is_some(),
            "a failed save is tried again"
        );
    }
}
