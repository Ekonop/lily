//! Reports plays and the time heard to YouTube, so they reach the
//! account's history and recommendations.

use std::{
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher, Hasher, RandomState},
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::value::RawValue;
use url::Url;

use super::{
    Api, Result, err,
    innertube::{ContentLocale, answered_signed_out, masks},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Player {
    playback_tracking: Option<Tracking>,
}

/// A player answer's `playbackTracking`.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tracking {
    videostats_playback_url: Option<TrackingUrl>,
    videostats_watchtime_url: Option<TrackingUrl>,
    #[serde(default)]
    videostats_scheduled_flush_walltime_seconds: Vec<u32>,
    videostats_default_flush_interval_seconds: Option<u32>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackingUrl {
    base_url: String,
}

fn tracking(json: &str) -> Option<Tracking> {
    serde_json::from_str::<Player>(json).ok()?.playback_tracking
}

/// Tracking stays reusable across replays and loops for an hour.
const TRACKING_FRESH_FOR: Duration = Duration::from_secs(60 * 60);
/// Songs prefetched and then skipped leave theirs behind; 128 covers long listening sessions.
const TRACKING_LIMIT: usize = 128;

/// Kept playback tracking for signed-in web player answers, so replays and
/// cold reports skip extra `/player` calls while the entry is fresh.
static KEPT: Mutex<Kept> = Mutex::new(Kept(Vec::new()));

struct Entry {
    video_id: String,
    login: u64,
    at: Instant,
    tracking: Tracking,
}

/// Oldest first.
struct Kept(Vec<Entry>);

impl Kept {
    fn keep(&mut self, entry: Entry) {
        self.0.retain(|e| {
            e.video_id != entry.video_id
                && entry.at.saturating_duration_since(e.at) < TRACKING_FRESH_FOR
        });
        if self.0.len() >= TRACKING_LIMIT {
            self.0.remove(0);
        }
        self.0.push(entry);
    }

    /// `video_id`'s tracking while fresh and for the login `cookie` is; stays cached until expiry.
    fn take(&mut self, video_id: &str, cookie: &str, now: Instant) -> Option<Tracking> {
        let pos = self.0.iter().position(|e| e.video_id == video_id)?;
        let fresh = now.saturating_duration_since(self.0[pos].at) < TRACKING_FRESH_FOR;
        if !fresh || Some(self.0[pos].login) != login(cookie) {
            self.0.remove(pos);
            return None;
        }
        Some(self.0[pos].tracking.clone())
    }
}

/// Tells apart the logins cookies are for, without keeping the session's
/// secret.
fn login(cookie: &str) -> Option<u64> {
    crate::streams::premium::sapisid(cookie)
        .map(|id| BuildHasherDefault::<DefaultHasher>::default().hash_one(id))
}

/// What a play's report can reuse of `json`, a web player answer asked with
/// `cookie`. Never one answered signed out, which the Premium path doesn't check.
fn entry(
    video_id: &str,
    cookie: &str,
    json: &str,
    tracking: Option<Tracking>,
    at: Instant,
) -> Option<Entry> {
    let tracking = tracking.filter(|t| t.videostats_playback_url.is_some())?;
    if answered_signed_out(json) {
        return None;
    }
    Some(Entry {
        video_id: video_id.to_owned(),
        login: login(cookie)?,
        at,
        tracking,
    })
}

/// Keeps the tracking of the Premium path's answer for `video_id`, so the
/// song's play is reported without asking for it again. `tracking` is the
/// answer's `playbackTracking` as its parse left it.
pub fn keep_tracking(video_id: &str, cookie: &str, json: &str, tracking: Option<&RawValue>) {
    let tracking = tracking.and_then(|raw| serde_json::from_str(raw.get()).ok());
    if let Some(entry) = entry(video_id, cookie, json, tracking, Instant::now()) {
        KEPT.lock().unwrap().keep(entry);
    }
}

/// Signing in or out leaves nothing of the last session's to reuse.
pub fn forget_tracking() {
    KEPT.lock().unwrap().0.clear();
}

/// A client playback nonce: 16 random characters the web player sends
/// with each ping, from the same alphabet.
fn cpn() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let state = RandomState::new();
    (0..16)
        .map(|i| {
            let mut hasher = state.build_hasher();
            hasher.write_usize(i);
            char::from(ALPHABET[(hasher.finish() % 64) as usize])
        })
        .collect()
}

/// A stats URL from the player response, for the play `cpn`.
fn stats_url(url: &str, cpn: &str) -> Result<Url> {
    let mut url = Url::parse(url).map_err(err)?;
    // It carries the sign-in cookie, so only to YouTube itself.
    if !crate::http::within(&url, &["youtube.com"]) {
        return Err("the stats URL is not on youtube.com".into());
    }
    url.query_pairs_mut()
        .append_pair("ver", "2")
        .append_pair("c", "WEB_REMIX")
        .append_pair("cpn", cpn);
    Ok(url)
}

/// Where a play's watch time goes, and when: the web player pings at the
/// scheduled seconds, then at the interval.
pub struct Watchtime {
    url: Url,
    scheduled: Vec<u32>,
    every: u32,
    /// The login that reported the play, so its pings never go as another's.
    login: u64,
}

impl Watchtime {
    /// Wider ping interval used when coalescing watch-time updates.
    pub const COALESCED_INTERVAL_SECS: u32 = 120;

    pub fn login(&self) -> u64 {
        self.login
    }

    /// When ping `n` is due since the play started, with ping `n - 1` sent at `sent`,
    /// skipping stale scheduled offsets `<= sent`.
    pub fn due_coalesced(&self, n: usize, sent: Duration, coalesced: bool) -> Duration {
        if coalesced {
            return sent
                + Duration::from_secs(self.every.max(Self::COALESCED_INTERVAL_SECS).into());
        }
        if let Some(rest) = self.scheduled.get(n..)
            && let Some(&next) = rest.iter().find(|&&at| {
                (n == 0 && at == 0 && sent.is_zero()) || Duration::from_secs(at.into()) > sent
            })
        {
            return Duration::from_secs(next.into());
        }
        sent + Duration::from_secs(self.every.max(1).into())
    }

    /// The ping reporting `watched`.
    pub fn url(&self, watched: &Watched) -> Url {
        let secs = |s: f64| format!("{s:.3}");
        let join = |end: fn(&(f64, f64)) -> f64| {
            let ends: Vec<String> = watched.segments.iter().map(|s| secs(end(s))).collect();
            ends.join(",")
        };
        let mut url = self.url.clone();
        {
            let mut query = url.query_pairs_mut();
            // The last ping may have nothing new to add.
            if !watched.segments.is_empty() {
                query
                    .append_pair("st", &join(|s| s.0))
                    .append_pair("et", &join(|s| s.1));
            }
            query
                .append_pair("cmt", &secs(watched.position))
                .append_pair("rt", &secs(watched.elapsed.as_secs_f64()))
                .append_pair("state", if watched.paused { "paused" } else { "playing" });
            if watched.last {
                query.append_pair("final", "1");
            }
        }
        url
    }
}

/// What a watch-time ping reports.
pub struct Watched {
    /// Stretches heard since the last ping, in song seconds.
    pub segments: Vec<(f64, f64)>,
    /// Where the sound got to.
    pub position: f64,
    /// Since the play started.
    pub elapsed: Duration,
    pub paused: bool,
    /// The play has ended.
    pub last: bool,
}

async fn ping(url: Url, cookie: &str) -> Result<()> {
    if !crate::http::within(&url, &["youtube.com"]) {
        return Err("the stats URL is not on youtube.com".into());
    }
    crate::http::client()
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            crate::streams::premium::WEB_USER_AGENT,
        )
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        // Its URL carries the session's tracking tokens.
        .map_err(|e| err(e.without_url()))?;
    Ok(())
}

impl Api {
    /// Adds `video_id` to the signed-in account's history, as YouTube
    /// Music's web player does: the account's player response for the song
    /// carries a stats URL, which is then requested with the session's
    /// cookie. Returns where the play's watch time goes, should it say. A
    /// play the Premium path just resolved for this login reuses its answer's.
    pub async fn report_play(&self, video_id: &str) -> Result<Option<Watchtime>> {
        let pinned = self.pinned();
        let login_info = pinned
            .pin
            .as_ref()
            .and_then(|pin| pin.login())
            .ok_or("signed out")?;
        // A ping can't name the channel, so it would land in the login's own history.
        if login_info.is_brand_channel() {
            return Ok(None);
        }
        let cookie = login_info.cookie.as_str();
        let Some(login_hash) = login(cookie) else {
            return Ok(None);
        };
        let kept = KEPT.lock().unwrap().take(video_id, cookie, Instant::now());
        let tracking = match kept {
            Some(tracking) => tracking,
            None => {
                let body = serde_json::json!({ "videoId": super::video_id(video_id)? });
                let json = pinned
                    .user_query()
                    .field_mask(masks::PLAYBACK_TRACKING)
                    .locale(ContentLocale::ENGLISH)
                    .post("player", body)
                    .await
                    .map_err(err)?;
                let parsed =
                    tracking(&json).ok_or("the player response has no playback tracking")?;
                if let Some(kept_entry) = entry(
                    video_id,
                    cookie,
                    &json,
                    Some(parsed.clone()),
                    Instant::now(),
                ) && self.tube.login().is_some_and(|cur| {
                    !cur.is_brand_channel() && login(&cur.cookie) == Some(kept_entry.login)
                }) {
                    KEPT.lock().unwrap().keep(kept_entry);
                }
                parsed
            }
        };
        let playback = tracking
            .videostats_playback_url
            .ok_or("the player response has no playback stats URL")?;
        // Switched meanwhile, so the ping would go as another account.
        let current = self.tube.login().ok_or("signed out")?;
        if current.is_brand_channel() || login(&current.cookie) != Some(login_hash) {
            return Ok(None);
        }
        // Both pings carry the same nonce, which ties the watch time to the play.
        let cpn = cpn();
        ping(stats_url(&playback.base_url, &cpn)?, &current.cookie).await?;
        let Some(url) = tracking
            .videostats_watchtime_url
            .and_then(|u| stats_url(&u.base_url, &cpn).ok())
        else {
            return Ok(None);
        };
        let scheduled = match tracking.videostats_scheduled_flush_walltime_seconds {
            scheduled if scheduled.is_empty() => vec![10, 20, 30],
            scheduled => scheduled,
        };
        Ok(Some(Watchtime {
            url,
            scheduled,
            every: tracking
                .videostats_default_flush_interval_seconds
                .unwrap_or(40),
            login: login_hash,
        }))
    }

    /// Sends a watch-time ping from `Watchtime::url`, while `expected_login`
    /// is still the one signed in on its own channel.
    pub async fn report_watchtime(&self, url: Url, expected_login: u64) -> Result<()> {
        let cur = self.tube.login().ok_or("signed out")?;
        if cur.is_brand_channel() {
            return Err("brand channel".into());
        }
        if login(&cur.cookie) != Some(expected_login) {
            return Err("another account is signed in".into());
        }
        ping(url, &cur.cookie).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_stats_urls_and_schedule() {
        let json = r#"{"playabilityStatus":{"status":"OK"},"playbackTracking":{
            "videostatsPlaybackUrl":{"baseUrl":"https://s.youtube.com/api/stats/playback?ns=yt&docid=abc"},
            "videostatsWatchtimeUrl":{"baseUrl":"https://s.youtube.com/api/stats/watchtime?ns=yt"},
            "videostatsScheduledFlushWalltimeSeconds":[10,20,30],
            "videostatsDefaultFlushIntervalSeconds":40}}"#;
        let tracking = tracking(json).unwrap();
        assert_eq!(
            tracking.videostats_playback_url.unwrap().base_url,
            "https://s.youtube.com/api/stats/playback?ns=yt&docid=abc"
        );
        assert_eq!(
            tracking.videostats_watchtime_url.unwrap().base_url,
            "https://s.youtube.com/api/stats/watchtime?ns=yt"
        );
        assert_eq!(
            tracking.videostats_scheduled_flush_walltime_seconds,
            [10, 20, 30]
        );
        assert_eq!(tracking.videostats_default_flush_interval_seconds, Some(40));
        assert!(super::tracking(r#"{"playabilityStatus":{}}"#).is_none());
        assert!(super::tracking("not json").is_none());
    }

    const COOKIE: &str = "SID=a; SAPISID=one";
    const PLAYER: &str = r#"{"streamingData":{"adaptiveFormats":[]},"playbackTracking":{
        "videostatsPlaybackUrl":{"baseUrl":"https://s.youtube.com/api/stats/playback?ns=yt"}}}"#;

    /// As the Premium path's parse hands it over.
    fn answer(video_id: &str, cookie: &str, json: &str, at: Instant) -> Option<Entry> {
        entry(video_id, cookie, json, tracking(json), at)
    }

    #[test]
    fn reuses_tracking_across_replays_for_60_minutes() {
        let now = Instant::now();
        let mut kept = Kept(Vec::new());
        let keep = |kept: &mut Kept, id: &str| kept.keep(answer(id, COOKIE, PLAYER, now).unwrap());
        keep(&mut kept, "a");
        let rotated = "SID=b; SAPISID=one";
        let taken = kept
            .take("a", rotated, now + Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            taken.videostats_playback_url.unwrap().base_url,
            "https://s.youtube.com/api/stats/playback?ns=yt"
        );
        assert!(
            kept.take("a", COOKIE, now + Duration::from_secs(30 * 60))
                .is_some(),
            "sticky across replays within 60 minutes"
        );
        assert!(
            kept.take("a", COOKIE, now + TRACKING_FRESH_FOR).is_none(),
            "expired after 60 minutes"
        );

        keep(&mut kept, "b");
        assert!(
            kept.take("b", "SAPISID=two", now).is_none(),
            "another login"
        );
        assert!(kept.take("b", COOKIE, now).is_none(), "and gone with it");
        keep(&mut kept, "c");
        assert!(kept.take("c", "SID=a", now).is_none(), "no login");
        keep(&mut kept, "d");
        assert!(
            kept.take("d", COOKIE, now + TRACKING_FRESH_FOR).is_none(),
            "stale"
        );
    }

    #[test]
    fn keeps_only_tracking_a_report_can_use() {
        let now = Instant::now();
        assert!(answer("a", "SID=a", PLAYER, now).is_none(), "no login");
        let no_stats = r#"{"playbackTracking":{"videostatsWatchtimeUrl":{"baseUrl":"https://s.youtube.com/x"}}}"#;
        assert!(answer("a", COOKIE, no_stats, now).is_none(), "no stats URL");
        let signed_out = r#"{"responseContext":{"serviceTrackingParams":[{"params":[
            {"key":"logged_in","value":"0"}]}]},
            "playbackTracking":{"videostatsPlaybackUrl":{"baseUrl":"https://s.youtube.com/x"}}}"#;
        assert!(
            answer("a", COOKIE, signed_out, now).is_none(),
            "answered signed out"
        );
    }

    #[test]
    fn keeps_only_so_many_tracking_answers() {
        let now = Instant::now();
        let mut kept = Kept(Vec::new());
        for n in 0..=TRACKING_LIMIT {
            let at = now + Duration::from_millis(n as u64);
            kept.keep(answer(&n.to_string(), COOKIE, PLAYER, at).unwrap());
        }
        assert!(kept.take("0", COOKIE, now).is_none(), "the oldest goes");
        assert!(
            kept.take(&TRACKING_LIMIT.to_string(), COOKIE, now)
                .is_some()
        );
    }

    #[test]
    fn sends_the_cookie_only_to_youtube() {
        assert!(stats_url("https://s.youtube.com/api/stats/playback", "x").is_ok());
        assert!(stats_url("https://evil.example/api/stats/playback", "x").is_err());
    }

    #[test]
    fn pings_on_the_schedule_then_at_the_interval() {
        let watch = Watchtime {
            url: Url::parse("https://s.youtube.com/api/stats/watchtime").unwrap(),
            scheduled: vec![10, 20, 30],
            every: 40,
            login: 0,
        };
        let secs = Duration::from_secs;
        assert_eq!(watch.due_coalesced(0, Duration::ZERO, false), secs(10));
        assert_eq!(
            watch.due_coalesced(1, secs(5), false),
            secs(20),
            "a pause ping keeps the schedule"
        );
        assert_eq!(
            watch.due_coalesced(3, secs(31), false),
            secs(71),
            "then 40 s after the last"
        );
    }

    #[test]
    fn due_coalesced_skips_stale_offsets_and_uses_120s_interval() {
        let watch = Watchtime {
            url: Url::parse("https://s.youtube.com/api/stats/watchtime").unwrap(),
            scheduled: vec![10, 20, 30],
            every: 40,
            login: 0,
        };
        let secs = Duration::from_secs;
        // Skips scheduled offsets already passed by `sent`.
        assert_eq!(watch.due_coalesced(0, secs(20), false), secs(30));
        assert_eq!(watch.due_coalesced(0, secs(30), false), secs(70));
        // Coalesced mode stretches the steady-state interval to at least 120s.
        assert_eq!(watch.due_coalesced(0, secs(30), true), secs(150));
        assert_eq!(
            watch.due_coalesced(3, secs(100), true),
            secs(100 + u64::from(Watchtime::COALESCED_INTERVAL_SECS))
        );
    }

    #[test]
    fn reports_each_stretch_heard() {
        let watch = Watchtime {
            url: stats_url("https://s.youtube.com/api/stats/watchtime?ns=yt", "nonce").unwrap(),
            scheduled: Vec::new(),
            every: 40,
            login: 0,
        };
        let watched = |segments, last| Watched {
            segments,
            position: 64.25,
            elapsed: Duration::from_millis(20_500),
            paused: false,
            last,
        };
        let query = |watched| -> Vec<(String, String)> {
            watch.url(&watched).query_pairs().into_owned().collect()
        };
        let get = |query: &[(String, String)], k: &str| {
            query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let ping = query(watched(vec![(0.0, 12.5), (60.0, 64.25)], false));
        assert_eq!(get(&ping, "cpn").as_deref(), Some("nonce"));
        assert_eq!(get(&ping, "st").as_deref(), Some("0.000,60.000"));
        assert_eq!(get(&ping, "et").as_deref(), Some("12.500,64.250"));
        assert_eq!(get(&ping, "cmt").as_deref(), Some("64.250"));
        assert_eq!(get(&ping, "rt").as_deref(), Some("20.500"));
        assert_eq!(get(&ping, "state").as_deref(), Some("playing"));
        assert_eq!(get(&ping, "final"), None);

        let last = query(watched(Vec::new(), true));
        assert_eq!(get(&last, "final").as_deref(), Some("1"));
        assert_eq!(get(&last, "st"), None, "nothing new heard");
        assert_eq!(get(&last, "cmt").as_deref(), Some("64.250"));
    }

    #[test]
    fn makes_nonces_like_the_web_player() {
        let (a, b) = (cpn(), cpn());
        assert_eq!(a.len(), 16);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
        assert_ne!(a, b, "random each time");
    }

    struct TempApiDir(std::path::PathBuf);

    impl TempApiDir {
        fn new(tag: &str, sign_in_json: Option<&str>) -> (Self, Api) {
            let dir =
                std::env::temp_dir().join(format!("lily-history-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(json) = sign_in_json {
                crate::platform::secret::write(&dir.join("sign-in.bin"), json).unwrap();
            }
            let api = Api::in_dir(&dir, None);
            (Self(dir), api)
        }
    }

    impl Drop for TempApiDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn report_play_skips_brand_channel_and_requires_sign_in() {
        let (_out_dir, signed_out) = TempApiDir::new("play-out", None);
        assert!(signed_out.report_play("dQw4w9WgXcQ").await.is_err());

        let (_brand_dir, brand) = TempApiDir::new(
            "play-brand",
            Some(r#"{"list":[{"id":1,"cookie":"SID=a; SAPISID=one","page":"111"}],"active":1}"#),
        );
        assert!(brand.report_play("dQw4w9WgXcQ").await.unwrap().is_none());

        // switching an own-channel session onto a brand channel skips reporting too
        let (_switch_dir, switched) = TempApiDir::new(
            "play-switch",
            Some(r#"{"list":[{"id":1,"cookie":"SID=a; SAPISID=one"}],"active":1}"#),
        );
        assert!(switched.choose_channel(1, Some("222".into())).await);
        assert!(switched.report_play("dQw4w9WgXcQ").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn report_watchtime_rejects_brand_channel_and_mismatched_login() {
        let url = Url::parse("https://s.youtube.com/api/stats/watchtime?ns=yt").unwrap();
        let one = login("SID=a; SAPISID=one").unwrap();
        let two = login("SID=b; SAPISID=two").unwrap();
        assert_ne!(one, two);

        let (_out_dir, signed_out) = TempApiDir::new("watch-out", None);
        assert!(signed_out.report_watchtime(url.clone(), one).await.is_err());

        // brand channels are rejected even when the underlying login hash matches
        let (_brand_dir, brand) = TempApiDir::new(
            "watch-brand",
            Some(r#"{"list":[{"id":1,"cookie":"SID=a; SAPISID=one","page":"111"}],"active":1}"#),
        );
        assert!(brand.report_watchtime(url.clone(), one).await.is_err());

        // own channel rejects pings carrying another account's login
        let (_own_dir, own) = TempApiDir::new(
            "watch-own",
            Some(
                r#"{"list":[{"id":1,"cookie":"SID=a; SAPISID=one"},{"id":2,"cookie":"SID=b; SAPISID=two"}],"active":1}"#,
            ),
        );
        assert!(own.report_watchtime(url.clone(), two).await.is_err());

        // switching to account 2 rejects an in-flight ping created for account 1
        assert!(own.switch_account(2).await);
        assert!(own.report_watchtime(url.clone(), one).await.is_err());

        // a cookie without SAPISID reports nothing
        let (_nosapi_dir, nosapi) = TempApiDir::new(
            "watch-nosapi",
            Some(r#"{"list":[{"id":1,"cookie":"SID=only"}],"active":1}"#),
        );
        assert!(nosapi.report_play("dQw4w9WgXcQ").await.unwrap().is_none());
        assert!(nosapi.report_watchtime(url, one).await.is_err());

        // ping refuses any URL outside youtube.com before sending cookies
        let off_host = Url::parse("https://evil.example/api/stats/watchtime").unwrap();
        assert!(ping(off_host, "SID=a; SAPISID=one").await.is_err());
    }
}
