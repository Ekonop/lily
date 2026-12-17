//! Scrobbling to Last.fm. The key and secret are built in from
//! `LASTFM_API_KEY` and `LASTFM_API_SECRET`; a build without them hides it.

use std::{sync::OnceLock, time::Duration};

use md5::{Digest, Md5};
use serde::{Deserialize, de::DeserializeOwned};

use crate::scrobbling::{Error, Play, Session, failed};

const API_URL: &str = "https://ws.audioscrobbler.com/2.0/";
const API_HOSTS: &[&str] = &["ws.audioscrobbler.com"];
const AUTH_URL: &str = "https://www.last.fm/api/auth/";
const API_KEY: Option<&str> = option_env!("LASTFM_API_KEY");
const API_SECRET: Option<&str> = option_env!("LASTFM_API_SECRET");
const RECENT_MAX_LIMIT: u32 = 200;
/// Retries per page for history imports, as long reads can hit passing refusals.
const RECENT_ATTEMPTS: u32 = 3;
/// Far past any 200-track page or scrobble reply.
const MAX_BODY: usize = 4 << 20;

/// One scrobbled track returned by `user.getRecentTracks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentTrack {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Unix seconds when the track was scrobbled.
    pub timestamp: i64,
}

/// One page of `user.getRecentTracks` results.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentPage {
    pub tracks: Vec<RecentTrack>,
    #[cfg(test)]
    pub page: u32,
    pub total_pages: u32,
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http::site_client(
            crate::scrobbling::USER_AGENT,
            crate::scrobbling::TIMEOUT,
            crate::scrobbling::TIMEOUT,
            API_HOSTS,
        )
    })
}

fn keys() -> Option<(&'static str, &'static str)> {
    let (key, secret) = (API_KEY?, API_SECRET?);
    (!key.is_empty() && !secret.is_empty()).then_some((key, secret))
}

pub fn available() -> bool {
    keys().is_some()
}

type Params = Vec<(String, String)>;

/// Adds `api_sig`: the MD5 of every parameter's name and value in name
/// order, then the secret, as Last.fm requires of every signed call.
fn sign(params: &mut Params, secret: &str) {
    params.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut md5 = Md5::new();
    for (name, value) in params.iter() {
        md5.update(name);
        md5.update(value);
    }
    md5.update(secret);
    params.push(("api_sig".into(), format!("{:x}", md5.finalize())));
}

#[derive(Deserialize)]
struct Failure {
    error: u32,
    #[serde(default)]
    message: String,
}

fn prepare_params(method: &str, mut params: Params, key: &str, secret: &str) -> Params {
    params.push(("method".into(), method.into()));
    params.push(("api_key".into(), key.into()));
    sign(&mut params, secret);
    // Unsigned, as Last.fm leaves it out of the signature.
    params.push(("format".into(), "json".into()));
    params
}

fn contains_error_key(bytes: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"error\"";
    bytes.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

async fn call<T: DeserializeOwned>(method: &str, params: Params) -> Result<T, Error> {
    let (key, secret) = keys().ok_or_else(|| failed("Last.fm isn't available in this build"))?;
    let params = prepare_params(method, params, key, secret);
    let response = client()
        .post(API_URL)
        .form(&params)
        .timeout(crate::scrobbling::TIMEOUT)
        .send()
        .await
        .map_err(|e| failed(e.without_url()))?;
    let status = response.status();
    let rate_limit = crate::scrobbling::rate_limit_delay(status, response.headers(), false);
    if let Some(wait) = rate_limit {
        return Err(Error::RateLimited(wait));
    }
    let bytes = crate::http::body(response, MAX_BODY)
        .await
        .map_err(failed)?;
    // Errors come as `{"error": code, "message": ...}`, usually on a 4xx
    // status but not always, so the body is read before the status.
    if contains_error_key(&bytes)
        && let Ok(failure) = serde_json::from_slice::<Failure>(&bytes)
    {
        let message = format!("Last.fm error {}: {}", failure.error, failure.message);
        return Err(match failure.error {
            // An invalid or expired token: connecting has to start again.
            4 | 15 if method.starts_with("auth.") => Error::Rejected(message),
            // Invalid parameters.
            6 => Error::Rejected(message),
            // Invalid session key.
            9 => Error::SignedOut,
            // Unauthorised token.
            14 => Error::NotYetAllowed,
            // Rate limit exceeded.
            29 => Error::RateLimited(Duration::from_secs(60)),
            // Anything else, 4 on a scrobble among them, is about the account
            // or Last.fm rather than the play, so the plays wait for later.
            _ => Error::Failed(message),
        });
    }
    // Something other than Last.fm answering, as a gateway's JSON error,
    // which would otherwise pass for a scrobble taken.
    if !status.is_success() {
        return Err(failed(format!("Last.fm answered {status}")));
    }
    serde_json::from_slice(&bytes).map_err(failed)
}

/// Starts connecting an account, returning the page where the user allows
/// access and the token to pass to `session` once they have.
pub async fn authorise() -> Result<(url::Url, String), Error> {
    #[derive(Deserialize)]
    struct Token {
        token: String,
    }
    let Token { token } = call("auth.getToken", Params::new()).await?;
    let (key, _) = keys().ok_or_else(|| failed("Last.fm isn't available in this build"))?;
    let page = url::Url::parse_with_params(AUTH_URL, [("api_key", key), ("token", &token)])
        .map_err(failed)?;
    Ok((page, token))
}

/// The session for `token`, once the user has allowed access.
pub async fn session(token: &str) -> Result<Session, Error> {
    #[derive(Deserialize)]
    struct Reply {
        session: Session,
    }
    let params = vec![("token".into(), token.into())];
    Ok(call::<Reply>("auth.getSession", params).await?.session)
}

/// The parameters describing `play`, with `suffix` after each name, as
/// `[0]` in a batch.
fn push_play(params: &mut Params, play: &Play, suffix: &str) {
    params.push((format!("artist{suffix}"), play.artist.clone()));
    params.push((format!("track{suffix}"), play.track.clone()));
    if let Some(album) = &play.album {
        params.push((format!("album{suffix}"), album.clone()));
    }
    if let Some(duration) = play.duration {
        params.push((format!("duration{suffix}"), duration.to_string()));
    }
}

pub async fn now_playing(session: &Session, play: &Play) -> Result<(), Error> {
    let mut params = vec![("sk".into(), session.key.clone())];
    push_play(&mut params, play, "");
    call::<serde::de::IgnoredAny>("track.updateNowPlaying", params)
        .await
        .map(drop)
}

pub async fn scrobble(session: &Session, plays: &[Play]) -> Result<(), Error> {
    let mut params = vec![("sk".into(), session.key.clone())];
    for (i, play) in plays.iter().enumerate() {
        let suffix = format!("[{i}]");
        push_play(&mut params, play, &suffix);
        params.push((format!("timestamp{suffix}"), play.timestamp.to_string()));
    }
    let reply: serde_json::Value = call("track.scrobble", params).await?;
    // Ignored plays will never be taken, so they go like the others, but
    // are logged so missing scrobbles can be explained.
    for reason in ignored(&reply) {
        log::warn!("Last.fm ignored a play: {reason}");
    }
    Ok(())
}

fn love_request(
    session: &Session,
    artist: &str,
    track: &str,
    loved: bool,
) -> (&'static str, Params) {
    let method = if loved { "track.love" } else { "track.unlove" };
    let params = vec![
        ("sk".into(), session.key.clone()),
        ("artist".into(), artist.into()),
        ("track".into(), track.into()),
    ];
    (method, params)
}

/// Loves or unloves a track, once; the caller retries.
pub async fn love(session: &Session, artist: &str, track: &str, loved: bool) -> Result<(), Error> {
    let (method, params) = love_request(session, artist, track, loved);
    call::<serde::de::IgnoredAny>(method, params)
        .await
        .map(drop)
}

/// Fetches one page of `user`'s scrobbles, optionally capped at `to` (Unix seconds),
/// retrying passing failures.
pub async fn recent_tracks_in(
    user: &str,
    from: Option<i64>,
    to: Option<i64>,
    page: u32,
    limit: u32,
) -> Result<RecentPage, Error> {
    let page = page.max(1);
    let limit = limit.clamp(1, RECENT_MAX_LIMIT);
    let mut base = vec![
        ("user".into(), user.into()),
        ("page".into(), page.to_string()),
        ("limit".into(), limit.to_string()),
    ];
    if let Some(from) = from {
        base.push(("from".into(), from.to_string()));
    }
    if let Some(to) = to {
        base.push(("to".into(), to.to_string()));
    }
    let mut attempt = 1;
    loop {
        match call::<serde_json::Value>("user.getRecentTracks", base.clone()).await {
            Ok(reply) => return Ok(parse_recent_tracks(&reply)),
            Err(Error::Failed(_)) if attempt < RECENT_ATTEMPTS => {
                tokio::time::sleep(Duration::from_secs(u64::from(2 * attempt))).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn json_u32(value: &serde_json::Value) -> Option<u32> {
    match value {
        serde_json::Value::String(s) => s.parse().ok(),
        v => v.as_u64().and_then(|n| u32::try_from(n).ok()),
    }
}

fn json_i64(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::String(s) => s.parse().ok(),
        v => v.as_i64(),
    }
}

/// Parses a `user.getRecentTracks` reply, skipping any currently-playing entry without a date.
fn parse_recent_tracks(reply: &serde_json::Value) -> RecentPage {
    let recent = &reply["recenttracks"];
    let attr = &recent["@attr"];
    #[cfg(test)]
    let page = json_u32(&attr["page"]).unwrap_or(1);
    let total_pages = json_u32(&attr["totalPages"]).unwrap_or(0);
    let raw = &recent["track"];
    let items = match raw {
        serde_json::Value::Array(list) => list.as_slice(),
        serde_json::Value::Object(_) => std::slice::from_ref(raw),
        _ => &[],
    };
    let tracks = items
        .iter()
        .filter_map(|item| {
            // The song playing right now has no `date.uts` timestamp.
            let timestamp = json_i64(&item["date"]["uts"])?;
            let title = item["name"].as_str()?.trim().to_owned();
            let artist = item["artist"]["#text"].as_str()?.trim().to_owned();
            if title.is_empty() || artist.is_empty() {
                return None;
            }
            let album = item["album"]["#text"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned();
            Some(RecentTrack {
                title,
                artist,
                album,
                timestamp,
            })
        })
        .collect();
    RecentPage {
        tracks,
        #[cfg(test)]
        page,
        total_pages,
    }
}

/// Why Last.fm ignored each play in a `track.scrobble` reply it ignored:
/// an artist or track it filters, a timestamp too old or new, the daily
/// limit. One play comes back as an object and more as a list, with the
/// codes as strings.
fn ignored(reply: &serde_json::Value) -> Vec<String> {
    let plays = &reply["scrobbles"]["scrobble"];
    let plays = plays
        .as_array()
        .map_or(std::slice::from_ref(plays), Vec::as_slice);
    plays
        .iter()
        .filter_map(|play| {
            let message = &play["ignoredMessage"];
            let code = match &message["code"] {
                serde_json::Value::String(code) => code.parse().ok(),
                code => code.as_u64(),
            }?;
            let text = message["#text"].as_str().unwrap_or_default();
            (code != 0).then(|| format!("code {code}: {text}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_parameters_in_name_order() {
        let mut params: Params = vec![
            ("token".into(), "tok\u{e9}".into()),
            ("method".into(), "auth.getSession".into()),
            ("api_key".into(), "key".into()),
        ];
        sign(&mut params, "secret");
        assert_eq!(
            params.last(),
            Some(&(
                "api_sig".to_owned(),
                "d918bc2b2785863c1487e7a79435acb2".to_owned()
            )),
            "md5 of api_keykeymethodauth.getSessiontokentok\u{e9}secret"
        );
    }

    #[test]
    fn signs_love_and_unlove_parameters_in_name_order() {
        let session = Session {
            name: "alice".into(),
            key: "sess-key".into(),
        };
        let md5_hex = |raw: &str| {
            let mut md5 = Md5::new();
            md5.update(raw);
            format!("{:x}", md5.finalize())
        };

        // love signs api_key, artist, method, sk, track in order and leaves format unsigned
        let (method, params) = love_request(&session, "Bj\u{f6}rk", "J\u{f3}ga", true);
        assert_eq!(method, "track.love");
        let signed = prepare_params(method, params, "api-key", "api-secret");
        let expected_love = md5_hex(
            "api_keyapi-keyartistBj\u{f6}rkmethodtrack.lovesksess-keytrackJ\u{f3}gaapi-secret",
        );
        let expected: Params = vec![
            ("api_key".into(), "api-key".into()),
            ("artist".into(), "Bj\u{f6}rk".into()),
            ("method".into(), "track.love".into()),
            ("sk".into(), "sess-key".into()),
            ("track".into(), "J\u{f3}ga".into()),
            ("api_sig".into(), expected_love),
            ("format".into(), "json".into()),
        ];
        assert_eq!(signed, expected);

        // unlove switches only the method name and recalculates the signature
        let (method, params) = love_request(&session, "Bj\u{f6}rk", "J\u{f3}ga", false);
        assert_eq!(method, "track.unlove");
        let signed = prepare_params(method, params, "api-key", "api-secret");
        let expected_unlove = md5_hex(
            "api_keyapi-keyartistBj\u{f6}rkmethodtrack.unlovesksess-keytrackJ\u{f3}gaapi-secret",
        );
        let expected: Params = vec![
            ("api_key".into(), "api-key".into()),
            ("artist".into(), "Bj\u{f6}rk".into()),
            ("method".into(), "track.unlove".into()),
            ("sk".into(), "sess-key".into()),
            ("track".into(), "J\u{f3}ga".into()),
            ("api_sig".into(), expected_unlove),
            ("format".into(), "json".into()),
        ];
        assert_eq!(signed, expected);
    }

    #[test]
    fn reads_why_plays_were_ignored() {
        let one: serde_json::Value = serde_json::from_str(
            r##"{"scrobbles":{"scrobble":{"ignoredMessage":{"code":"5","#text":"Daily scrobble limit exceeded"}},"@attr":{"accepted":0,"ignored":1}}}"##,
        )
        .unwrap();
        assert_eq!(ignored(&one), ["code 5: Daily scrobble limit exceeded"]);

        let many: serde_json::Value = serde_json::from_str(
            r##"{"scrobbles":{"scrobble":[{"ignoredMessage":{"code":"0","#text":""}},{"ignoredMessage":{"code":"3","#text":"Timestamp too old"}}]}}"##,
        )
        .unwrap();
        assert_eq!(ignored(&many), ["code 3: Timestamp too old"]);

        assert!(ignored(&serde_json::json!({})).is_empty(), "an odd reply");
    }

    #[test]
    fn parses_recent_tracks_array_single_object_and_skips_now_playing() {
        let many: serde_json::Value = serde_json::from_str(
            r##"{
                "recenttracks": {
                    "@attr": {"page": "2", "totalPages": "5"},
                    "track": [
                        {
                            "name": "Playing Now",
                            "artist": {"#text": "Band"},
                            "album": {"#text": "Record"},
                            "@attr": {"nowplaying": "true"}
                        },
                        {
                            "name": "Let It Happen",
                            "artist": {"#text": "Tame Impala"},
                            "album": {"#text": "Currents"},
                            "date": {"uts": "1762776000"}
                        }
                    ]
                }
            }"##,
        )
        .unwrap();
        let parsed = parse_recent_tracks(&many);
        assert_eq!(parsed.page, 2);
        assert_eq!(parsed.total_pages, 5);
        assert_eq!(
            parsed.tracks,
            [RecentTrack {
                title: "Let It Happen".into(),
                artist: "Tame Impala".into(),
                album: "Currents".into(),
                timestamp: 1_762_776_000,
            }]
        );

        let single: serde_json::Value = serde_json::from_str(
            r##"{
                "recenttracks": {
                    "@attr": {"page": "1", "totalPages": "1"},
                    "track": {
                        "name": "Solo",
                        "artist": {"#text": "Artist"},
                        "album": {"#text": ""},
                        "date": {"uts": 1762776100}
                    }
                }
            }"##,
        )
        .unwrap();
        let one = parse_recent_tracks(&single);
        assert_eq!(one.tracks.len(), 1);
        assert_eq!(one.tracks[0].title, "Solo");
        assert_eq!(one.tracks[0].timestamp, 1_762_776_100);

        assert!(
            parse_recent_tracks(&serde_json::json!({}))
                .tracks
                .is_empty()
        );
        assert!(contains_error_key(
            br#"{"error":9,"message":"Invalid session key"}"#
        ));
        assert!(!contains_error_key(
            br#"{"scrobbles":{"@attr":{"accepted":1}}}"#
        ));
    }
}
