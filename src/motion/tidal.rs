//! Tidal's moving album covers, found by ISRC through Deezer's keyless
//! search, as Tidal's own search wants an account.

use std::{
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::StatusCode;
use serde_json::Value;
use url::Url;

use super::{get, names};
use crate::http::motion_allowed;

/// Tidal's embed player's, shipped to every visitor, which lookups by ISRC
/// take without an account.
const TOKEN: &str = "vNVdglQOjFJJGG2U";
const REFUSED: &str = "Tidal refused its embed player's token.";
const QUOTA_EXCEEDED: &str = "Deezer's search quota was reached; try again shortly.";
const QUOTA_COOLDOWN: Duration = Duration::from_secs(60);
/// Far past any answer, so a hostile one can't fill the memory.
const ANSWER_LIMIT: usize = 4 << 20;
/// 640px square clip, keeping downloads compact without a second sharper pass.
const CLIP: &str = "640x640.mp4";

/// Distinguishes transient network/auth/server failures from permanent 4xx/parse refusals.
enum LookupError {
    Transient(String),
    Permanent(String),
}

impl LookupError {
    fn into_message(self) -> String {
        match self {
            Self::Transient(msg) | Self::Permanent(msg) => msg,
        }
    }
}

/// What Tidal answered for a song.
pub struct Found {
    /// The album's 640px square cover clip.
    pub clip: Option<Url>,
    /// Whether the answer holds for the album's other songs: not when Deezer
    /// had no sure match or Tidal no edition of the album.
    pub for_album: bool,
}

pub struct Tidal {
    /// Tidal lists only the editions licensed in it.
    country: String,
    /// Tidal refused its token, so it isn't asked again this run.
    withdrawn: AtomicBool,
    /// Deezer HTTP 200 error code 4 cooldown to avoid hammering a spent quota.
    quota_until: Mutex<Option<Instant>>,
}

impl Tidal {
    pub fn new(country: String) -> Self {
        Self {
            country,
            withdrawn: AtomicBool::new(false),
            quota_until: Mutex::new(None),
        }
    }

    fn deezer_quota_active(&self, now: Instant) -> bool {
        self.quota_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|until| now < until)
    }

    /// Reads Deezer's track array, arming a 60s cooldown on HTTP 200 quota error code 4.
    fn parse_deezer_tracks<'a>(
        &self,
        found: &'a Value,
        now: Instant,
    ) -> Result<&'a [Value], String> {
        if found["error"]["code"].as_u64() == Some(4) {
            *self
                .quota_until
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(now + QUOTA_COOLDOWN);
            return Err(QUOTA_EXCEEDED.to_owned());
        }
        found["data"]
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| "Deezer's search answer couldn't be read.".to_owned())
    }

    /// Err when it couldn't be asked.
    pub async fn square_cover(
        &self,
        client: &reqwest::Client,
        title: &str,
        artist: &str,
        album: &str,
        duration: Option<u32>,
    ) -> Result<Found, String> {
        // No edition's name matches it, so no song of it ever has one.
        if names::album(album).is_empty() {
            return Ok(Found {
                clip: None,
                for_album: true,
            });
        }
        // `names::sure` rejects symbol-only titles and artists, so skip Deezer.
        if names::normalised(title).is_empty() || names::normalised(artist).is_empty() {
            return Ok(Found {
                clip: None,
                for_album: false,
            });
        }
        if self.withdrawn.load(Ordering::Relaxed) {
            return Err(REFUSED.to_owned());
        }
        if self.deezer_quota_active(Instant::now()) {
            return Err(QUOTA_EXCEEDED.to_owned());
        }
        let search = search_url(title, artist);
        let found = read(get(client, search.as_str()).await?)
            .await
            .map_err(LookupError::into_message)?;
        // A refusal, as a spent quota, comes as 200 with an error in place of results.
        let tracks = self.parse_deezer_tracks(&found, Instant::now())?;
        let isrcs = isrcs(tracks, title, artist, album, duration);
        resolve_isrcs(&isrcs, |isrc| self.cover_of(client, isrc, album)).await
    }

    fn editions_url(&self, isrc: &str) -> Url {
        let mut editions = Url::parse("https://api.tidal.com/v1/tracks").expect("a valid URL");
        // Enough editions to find the album's cover without pulling a huge list.
        editions
            .query_pairs_mut()
            .append_pair("isrc", isrc)
            .append_pair("countryCode", &self.country)
            .append_pair("limit", "25");
        editions
    }

    async fn cover_of(
        &self,
        client: &reqwest::Client,
        isrc: &str,
        album: &str,
    ) -> Result<(Option<Url>, bool), LookupError> {
        let editions = self.editions_url(isrc);
        let request = client.get(editions).header("x-tidal-token", TOKEN);
        let response = crate::http::send_unless_busy(request)
            .await
            .map_err(|e| LookupError::Transient(format!("Tidal failed: {e}")))?;
        match response.status() {
            // Tidal hasn't this recording, which says nothing of the album's others.
            StatusCode::NOT_FOUND => return Ok((None, false)),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                self.withdrawn.store(true, Ordering::Relaxed);
                return Err(LookupError::Transient(REFUSED.to_owned()));
            }
            _ => {}
        }
        let status = response.status();
        let response = response.error_for_status().map_err(|e| {
            let msg = format!("Tidal failed: {}", e.without_url());
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                LookupError::Transient(msg)
            } else {
                LookupError::Permanent(msg)
            }
        })?;
        let items = read(response).await?;
        let items = items["items"]
            .as_array()
            .ok_or_else(|| LookupError::Permanent("Tidal's answer couldn't be read.".to_owned()))?;
        Ok(cover(items, album))
    }
}

/// Top few Deezer matches for ISRC lookup.
fn search_url(title: &str, artist: &str) -> Url {
    let mut search = Url::parse("https://api.deezer.com/search/track").expect("a valid URL");
    search
        .query_pairs_mut()
        .append_pair("q", &format!("{artist} {title}"))
        .append_pair("limit", "5");
    search
}

/// Checks the first ISRC, and a second edition if Tidal named the album without a
/// cover; transient errors propagate while permanent 4xx/parse refusals keep the first.
async fn resolve_isrcs<'a, F, Fut>(isrcs: &'a [String], mut ask: F) -> Result<Found, String>
where
    F: FnMut(&'a str) -> Fut,
    Fut: Future<Output = Result<(Option<Url>, bool), LookupError>>,
{
    let Some(first) = isrcs.first() else {
        return Ok(Found {
            clip: None,
            for_album: false,
        });
    };
    let (clip, named) = ask(first).await.map_err(LookupError::into_message)?;
    if clip.is_none()
        && named
        && let Some(second) = isrcs.get(1)
    {
        match ask(second).await {
            Ok((Some(other), _)) => {
                return Ok(Found {
                    clip: Some(other),
                    for_album: true,
                });
            }
            Ok((None, _)) | Err(LookupError::Permanent(_)) => {}
            Err(LookupError::Transient(e)) => return Err(e),
        }
    }
    Ok(Found {
        clip,
        for_album: named,
    })
}

async fn read(response: reqwest::Response) -> Result<Value, LookupError> {
    let body = crate::http::body(response, ANSWER_LIMIT)
        .await
        .map_err(LookupError::Transient)?;
    serde_json::from_slice(&body)
        .map_err(|_| LookupError::Permanent("A motion cover's answer isn't JSON.".to_owned()))
}

/// Up to two distinct ISRCs of Deezer's tracks that surely are the song, on
/// its album first, as one more edition is all Tidal is asked for.
fn isrcs(
    tracks: &[Value],
    title: &str,
    artist: &str,
    album: &str,
    duration: Option<u32>,
) -> Vec<String> {
    let text = |value: &Value, path: &str| value.pointer(path)?.as_str().map(str::to_owned);
    let candidates: Vec<names::Candidate> = tracks
        .iter()
        .filter_map(|track| {
            // Checked and uppercased so mixed-case repeats deduplicate before Tidal is asked.
            let isrc = text(track, "/isrc")?.trim().to_ascii_uppercase();
            if isrc.len() != 12 || !isrc.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            Some(names::Candidate {
                id: isrc,
                name: text(track, "/title")?,
                artists: text(track, "/artist/name").into_iter().collect(),
                album: text(track, "/album/title"),
                seconds: track["duration"].as_f64(),
            })
        })
        .collect();
    names::sure(&candidates, title, artist, Some(album), duration)
        .into_iter()
        .take(2)
        .collect()
}

/// The first edition named as the song's album with a moving cover, and
/// whether any edition is so named, as only then is none the album's.
fn cover(tracks: &[Value], album: &str) -> (Option<Url>, bool) {
    let album = names::album(album);
    if album.is_empty() {
        return (None, false);
    }
    let mut named = false;
    for track in tracks {
        let on_album = (track.pointer("/album/title").and_then(Value::as_str))
            .is_some_and(|name| names::album(name) == album);
        if !on_album {
            continue;
        }
        named = true;
        if let Some(clip) = track
            .pointer("/album/videoCover")
            .and_then(Value::as_str)
            .and_then(clip)
        {
            return (Some(clip), true);
        }
    }
    (None, named)
}

/// The 640px clip of a cover ID of five hex parts, the folders it sits in;
/// None for any other ID.
fn clip(id: &str) -> Option<Url> {
    let parts: Vec<&str> = id.split('-').collect();
    let hex = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit());
    if parts.len() != 5 || !parts.iter().all(hex) {
        return None;
    }
    let folder = parts.join("/");
    Url::parse(&format!(
        "https://resources.tidal.com/videos/{folder}/{CLIP}"
    ))
    .ok()
    .filter(motion_allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deezer(isrc: &str, title: &str, artist: &str, album: &str, seconds: u32) -> Value {
        serde_json::json!({
            "isrc": isrc, "title": title, "duration": seconds,
            "artist": {"name": artist}, "album": {"title": album},
        })
    }

    #[test]
    fn picks_the_isrcs_of_the_sure_matches_on_their_album_first() {
        let tracks = [
            deezer("USSM11600001", "Formation", "Beyoncé", "Hits", 206),
            deezer("USSM11600002", "Formation", "Beyoncé", "Lemonade", 206),
            deezer("USSM11600003", "Formation", "Beyoncé", "Lemonade", 260),
            deezer("USSM11600002", "Formation", "Beyoncé", "Lemonade", 206),
            deezer("USSM11600004", "Formation", "Beyoncé", "Lemonade", 206),
        ];
        let pick = |album, duration| isrcs(&tracks, "Formation", "Beyonce", album, duration);
        assert_eq!(
            pick("Lemonade", Some(205)),
            ["USSM11600002", "USSM11600004"]
        );
        assert_eq!(pick("Other", Some(206)), ["USSM11600001", "USSM11600002"]);
        assert!(isrcs(&tracks, "Sorry", "Beyoncé", "Lemonade", None).is_empty());
    }

    #[test]
    fn takes_only_a_well_formed_isrc() {
        let pick = |code| {
            isrcs(&[deezer(code, "A", "B", "C", 1)], "A", "B", "C", None)
                .into_iter()
                .next()
        };
        assert_eq!(pick(" USSM11600001 ").as_deref(), Some("USSM11600001"));
        assert_eq!(
            isrcs(
                &[
                    deezer("ussm11600001", "A", "B", "C", 1),
                    deezer("USSM11600001", "A", "B", "C", 1),
                    deezer("USSM11600002", "A", "B", "C", 1),
                ],
                "A",
                "B",
                "C",
                None,
            ),
            ["USSM11600001", "USSM11600002"],
            "mixed-case duplicate ISRCs deduplicate"
        );
        for bad in [
            "",
            "USSM1160000",
            "USSM11600001X",
            "US-M11600001",
            "US&M11600001",
        ] {
            assert_eq!(pick(bad), None, "{bad:?}");
        }
    }

    fn edition(album: &str, video: Option<&str>) -> Value {
        serde_json::json!({"album": {"title": album, "videoCover": video}})
    }

    #[test]
    fn takes_the_named_editions_cover() {
        let id = "0f00d544-9d83-4455-b728-fbecd82b1917";
        let (clip, named) = cover(
            &[
                edition("Lemonade (Deluxe)", Some(id)),
                edition("LEMONADE", None),
                edition("Lemonade", Some(id)),
            ],
            "Lemonade",
        );
        assert!(named);
        assert_eq!(
            clip.unwrap().as_str(),
            "https://resources.tidal.com/videos/0f00d544/9d83/4455/b728/fbecd82b1917/640x640.mp4"
        );
        assert_eq!(
            cover(&[edition("Lemonade", None)], "Lemonade"),
            (None, true),
            "named without a cover: none for the album"
        );
        assert_eq!(
            cover(&[edition("Lemonade (Deluxe)", Some(id))], "Lemonade"),
            (None, false),
            "another edition says nothing of this one"
        );
    }

    #[test]
    fn matches_a_symbol_only_album_by_itself() {
        let divide = "07942bd5-bddc-4301-95bf-dc4cd2c593fa";
        let star = "83d3cdf1-2d24-4a65-94b3-9979cb17695e";
        let items = [
            edition("★", Some(star)),
            edition("÷ (Deluxe)", Some("83d3cdf1-2d24-4a65-94b3-9979cb17695f")),
            edition(" ÷ ", Some(divide)),
        ];
        let (found, named) = cover(&items, "÷");
        assert!(named);
        assert_eq!(
            found.unwrap().as_str(),
            "https://resources.tidal.com/videos/07942bd5/bddc/4301/95bf/dc4cd2c593fa/640x640.mp4"
        );
        assert!(cover(&items, "★").0.is_some());
        assert_eq!(cover(&items, "+"), (None, false));
        assert_eq!(cover(&items, "   "), (None, false));
    }

    #[tokio::test]
    async fn retries_second_isrc_and_propagates_errors() {
        let url = clip("0f00d544-9d83-4455-b728-fbecd82b1917").unwrap();
        let both = vec!["USSM11600001".to_owned(), "USSM11600002".to_owned()];

        let hit = resolve_isrcs(&both, |code| {
            let url = url.clone();
            async move {
                if code == "USSM11600001" {
                    Ok((None, true))
                } else {
                    Ok((Some(url), true))
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(hit.clip, Some(url.clone()));
        assert!(hit.for_album);

        // A transient network or HTTP error on the second ISRC must never cache "no cover".
        let failed = resolve_isrcs(&both, |code| async move {
            if code == "USSM11600001" {
                Ok((None, true))
            } else {
                Err(LookupError::Transient(
                    "Tidal failed: connection reset".to_owned(),
                ))
            }
        })
        .await;
        assert!(failed.is_err());

        // A permanent 400/parse refusal on the second ISRC keeps the first edition's named=true.
        let refused = resolve_isrcs(&both, |code| async move {
            if code == "USSM11600001" {
                Ok((None, true))
            } else {
                Err(LookupError::Permanent("Tidal failed: 400".to_owned()))
            }
        })
        .await
        .unwrap();
        assert_eq!((refused.clip, refused.for_album), (None, true));

        // A 404 on the second edition keeps the first edition's named=true answer.
        let miss = resolve_isrcs(&both, |code| async move {
            if code == "USSM11600001" {
                Ok((None, true))
            } else {
                Ok((None, false))
            }
        })
        .await
        .unwrap();
        assert_eq!((miss.clip, miss.for_album), (None, true));

        // When the first ISRC wasn't named as the album, the second isn't asked.
        let mut asked = Vec::new();
        let unnamed = resolve_isrcs(&both, |code| {
            asked.push(code.to_owned());
            async move { Ok((None, false)) }
        })
        .await
        .unwrap();
        assert_eq!(asked, ["USSM11600001"]);
        assert_eq!((unnamed.clip, unnamed.for_album), (None, false));
    }

    #[test]
    fn makes_a_clip_only_from_five_hex_parts() {
        for bad in [
            "",
            "0f00d544-9d83-4455-b728",
            "0f00d544-9d83-4455-b728-fbecd82b1917-1",
            "0f00d544--4455-b728-fbecd82b1917",
            "0f00d544-9d83-4455-b728-../../x",
            "0f00d544-9d83-4455-b728-fbecd82b191g",
        ] {
            assert_eq!(clip(bad), None, "{bad:?}");
        }
        let video = clip("0f00d544-9d83-4455-b728-fbecd82b1917").unwrap();
        assert_eq!(
            video.as_str(),
            "https://resources.tidal.com/videos/0f00d544/9d83/4455/b728/fbecd82b1917/640x640.mp4"
        );
        let search = search_url("Formation", "Beyonce");
        assert!(search.as_str().contains("limit=5"));
        let editions = Tidal::new("US".to_owned()).editions_url("USSM11600001");
        assert!(editions.as_str().contains("limit=25"));
    }

    #[tokio::test]
    async fn square_cover_short_circuits_symbol_only_title_or_artist() {
        let client = reqwest::Client::new();
        let tidal = Tidal::new("US".to_owned());
        let no_title = tidal
            .square_cover(&client, "!!!", "Artist", "Album", None)
            .await
            .unwrap();
        assert_eq!((no_title.clip, no_title.for_album), (None, false));
        let no_artist = tidal
            .square_cover(&client, "Song", "???", "Album", None)
            .await
            .unwrap();
        assert_eq!((no_artist.clip, no_artist.for_album), (None, false));
        let no_album = tidal
            .square_cover(&client, "Song", "Artist", "   ", None)
            .await
            .unwrap();
        assert_eq!((no_album.clip, no_album.for_album), (None, true));
    }

    #[tokio::test]
    async fn deezer_quota_error_arms_sixty_second_cooldown() {
        let tidal = Tidal::new("US".to_owned());
        let now = Instant::now();
        assert!(!tidal.deezer_quota_active(now));

        let quota = serde_json::json!({"error": {"type": "Exception", "message": "Quota limit exceeded", "code": 4}});
        assert_eq!(
            tidal.parse_deezer_tracks(&quota, now).unwrap_err(),
            QUOTA_EXCEEDED
        );
        assert!(tidal.deezer_quota_active(now + Duration::from_secs(59)));
        assert!(!tidal.deezer_quota_active(now + QUOTA_COOLDOWN));

        // While active, `square_cover` returns the quota error before hitting the network.
        let client = reqwest::Client::new();
        let err = tidal
            .square_cover(&client, "Song", "Artist", "Album", None)
            .await
            .err()
            .expect("cooldown should short-circuit");
        assert_eq!(err, QUOTA_EXCEEDED);
    }
}
