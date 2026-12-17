//! Premium audio (256 kbps Opus), offered only to signed-in web clients whose
//! URLs the player JavaScript scrambles. The player is trimmed once per
//! version (`trim`); songs are unscrambled on one warmed QuickJS solver thread.

mod player;
mod trim;

use std::{
    borrow::Cow,
    fmt::Write as _,
    fs::File,
    io::Write,
    sync::{Arc, Mutex, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::json;
use sha1::{Digest, Sha1};

use crate::{
    api::{CREATOR, Client, REMIX},
    http::{FetchError, percent_decode, percent_encode},
    streams::{self, ResolvedStream},
};

#[cfg(test)]
pub use player::load_current;
pub use player::{LoadError, Player, current_version, evict_solver, load_player, saved_player};
pub(crate) use player::{cached_player, suspect_player};

pub(crate) const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";
/// Formats only Premium accounts get: 256 kbps Opus and AAC.
const PREMIUM_ITAGS: &[u32] = &[774, 141];

pub(crate) fn is_premium_itag(itag: u32) -> bool {
    PREMIUM_ITAGS.contains(&itag)
}
const LOG_LIMIT: u64 = 256 * 1024;

/// Web clients that skip PO tokens for Premium accounts, in order of trial.
const CLIENTS: &[Client] = &[REMIX, CREATOR];

pub enum Outcome {
    /// A Premium stream, or with `any_format` the best the web client has.
    Stream(Box<ResolvedStream>),
    /// No Premium version of this song: music videos and uploads often
    /// have none, so this says nothing about the account on its own.
    NoPremiumFormats,
}

fn log_path() -> std::path::PathBuf {
    crate::settings::data_dir().join("premium.log")
}

pub(crate) fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Appends a line to `premium.log`, for checking what the Premium path did.
/// Never records cookies or URLs.
pub fn diag(line: impl AsRef<str>) {
    // Kept open with its length, so a line costs one write, not an open and a stat.
    static LOG: Mutex<Option<(File, u64)>> = Mutex::new(None);
    let text = format!(
        "[{}] {}\n",
        unix_secs(),
        crate::logger::redact(line.as_ref())
    );
    let mut sink = LOG.lock().unwrap_or_else(PoisonError::into_inner);
    append_capped(&mut sink, log_path, &text, LOG_LIMIT);
    drop(sink);
    log::info!("{}", line.as_ref());
}

/// Appends `text`, starting the file afresh once it's past `limit`.
fn append_capped(
    sink: &mut Option<(File, u64)>,
    path: impl FnOnce() -> std::path::PathBuf,
    text: &str,
    limit: u64,
) {
    let full = sink.as_ref().is_some_and(|(_, len)| *len > limit);
    if full || sink.is_none() {
        // Closed first; an append-only handle can't truncate on Windows, so recreate.
        *sink = None;
        let path = path();
        let opened = if full {
            File::create(path)
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        };
        *sink = opened.ok().map(|file| {
            let len = file.metadata().map_or(0, |m| m.len());
            (file, len)
        });
    }
    if let Some((file, len)) = sink.as_mut()
        && file.write_all(text.as_bytes()).is_ok()
    {
        *len += text.len() as u64;
    }
}

fn cookie_value<'c>(cookie: &'c str, name: &str) -> Option<&'c str> {
    cookie.split(';').find_map(|pair| {
        let (key, value) = pair.trim().split_once('=')?;
        (key == name).then_some(value)
    })
}

/// The session cookie that names the login.
pub(crate) fn sapisid(cookie: &str) -> Option<&str> {
    cookie_value(cookie, "SAPISID").or_else(|| cookie_value(cookie, "__Secure-3PAPISID"))
}

fn format_u64_stack(mut n: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[i..]).unwrap_or("0")
}

/// The `Authorization` header YouTube's web player sends: SHA-1 hashes of
/// the session cookies, the time and the origin.
pub(crate) fn authorization(cookie: &str, origin: &str, now: u64) -> Option<String> {
    let schemes = [
        ("SAPISIDHASH", sapisid(cookie)),
        ("SAPISID1PHASH", cookie_value(cookie, "__Secure-1PAPISID")),
        ("SAPISID3PHASH", cookie_value(cookie, "__Secure-3PAPISID")),
    ];
    let mut ts_buf = [0u8; 20];
    let ts = format_u64_stack(now, &mut ts_buf);
    let mut out = String::new();
    for (scheme, sid) in schemes {
        let Some(sid) = sid else { continue };
        let mut hasher = Sha1::new();
        hasher.update(ts.as_bytes());
        hasher.update(b" ");
        hasher.update(sid.as_bytes());
        hasher.update(b" ");
        hasher.update(origin.as_bytes());
        let digest = hasher.finalize();
        if out.is_empty() {
            out.reserve(schemes.len() * 68);
        } else {
            out.push(' ');
        }
        let _ = write!(out, "{scheme} {ts}_{digest:x}");
    }
    (!out.is_empty()).then_some(out)
}

fn player_mask(signed_in: bool, keep_tracking: bool, client_name: &str) -> &'static str {
    if !signed_in {
        streams::response::SABR_FIELD_MASK
    } else if keep_tracking && client_name == "WEB_REMIX" {
        streams::response::PREMIUM_FIELD_MASK
    } else {
        streams::response::PREMIUM_FORMAT_MASK
    }
}

async fn player_request(
    client: &Client,
    video_id: &str,
    cookie: Option<&str>,
    visitor_data: &str,
    sts: u32,
    keep_tracking: bool,
) -> Result<streams::PlayerResponse, FetchError> {
    let origin = client.origin;
    let body = json!({
        "context": {
            "client": {
                "clientName": client.name,
                "clientVersion": client.version(),
                "hl": "en",
                "visitorData": visitor_data,
            }
        },
        "playbackContext": {
            "contentPlaybackContext": {
                "html5Preference": "HTML5_PREF_WANTS",
                "signatureTimestamp": sts,
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    });
    let mask = player_mask(cookie.is_some(), keep_tracking, client.name);
    let mut request = streams::player_post(
        origin,
        WEB_USER_AGENT,
        (client.id, client.version()),
        visitor_data,
        mask,
    )
    .header("X-Origin", origin);
    if let Some(cookie) = cookie {
        request = request
            .header("Cookie", cookie)
            .header("X-Goog-AuthUser", "0");
        if let Some(auth) = authorization(cookie, origin, unix_secs()) {
            request = request.header("Authorization", auth);
        }
    }
    let failed = format!("{} player request failed", client.name);
    let text = crate::http::text(streams::post_json(request, &body), &failed).await?;
    let response = streams::parse_response(&text)?;
    // The stats URLs carry the client's name, which the report sends as WEB_REMIX.
    if keep_tracking
        && client.name == "WEB_REMIX"
        && let Some(cookie) = cookie
    {
        let tracking = response.playback_tracking.as_deref();
        crate::api::keep_tracking(video_id, cookie, &text, tracking);
    }
    Ok(response)
}

/// Signed-out `WEB_REMIX` player call used by the PO-token stream path.
pub(crate) async fn web_remix_player(
    video_id: &str,
    visitor_data: &str,
    sts: u32,
) -> Result<streams::PlayerResponse, FetchError> {
    player_request(&CLIENTS[0], video_id, None, visitor_data, sts, false).await
}

type CipherParts<'a> = (Cow<'a, str>, Cow<'a, str>, Cow<'a, str>);

fn parse_cipher(cipher: &str) -> Result<CipherParts<'_>, String> {
    let (mut url, mut sig, mut sp) = (None, None, None);
    for (k, v) in url::form_urlencoded::parse(cipher.as_bytes()) {
        match k.as_ref() {
            "url" => url = Some(v),
            "s" => sig = Some(v),
            "sp" => sp = Some(v),
            _ => {}
        }
    }
    let url = url.ok_or("cipher without URL")?;
    let sig = sig.ok_or("cipher without signature")?;
    let sp = sp.unwrap_or(Cow::Borrowed("signature"));
    Ok((url, sig, sp))
}

struct PreparedUrl<'a> {
    base: &'a str,
    frag: Option<&'a str>,
    pairs: Vec<Cow<'a, str>>,
    n_pos: Option<usize>,
    challenge: Option<String>,
}

impl<'a> PreparedUrl<'a> {
    fn parse(address: &'a str) -> Result<Self, String> {
        if !crate::http::allowed(address) {
            return Err("unexpected stream host".into());
        }
        let (without_frag, frag) = match address.split_once('#') {
            Some((before, f)) => (before, Some(f)),
            None => (address, None),
        };
        let (base, query) = match without_frag.split_once('?') {
            Some((b, q)) => (b, Some(q)),
            None => (without_frag, None),
        };
        let pairs: Vec<Cow<'a, str>> = query
            .into_iter()
            .flat_map(|q| q.split('&'))
            .filter(|p| !p.is_empty())
            .map(Cow::Borrowed)
            .collect();
        let n_pos = pairs.iter().position(|p| p.starts_with("n="));
        let challenge = n_pos.map(|i| percent_decode(&pairs[i][2..]));
        Ok(Self {
            base,
            frag,
            pairs,
            n_pos,
            challenge,
        })
    }

    fn finish(
        mut self,
        solved_n: Option<String>,
        signature: Option<(&str, &str)>,
        solved_sig: Option<String>,
    ) -> String {
        if let (Some(i), Some(value)) = (self.n_pos, solved_n) {
            self.pairs[i] = Cow::Owned(format!("n={}", percent_encode(&value)));
        }
        if let (Some((_, sp)), Some(value)) = (signature, solved_sig) {
            self.pairs.push(Cow::Owned(format!(
                "{}={}",
                percent_encode(sp),
                percent_encode(&value)
            )));
        }
        let mut out = if self.pairs.is_empty() {
            self.base.to_owned()
        } else {
            let cap = self.base.len()
                + 1
                + self.pairs.iter().map(|p| p.len() + 1).sum::<usize>()
                + self.frag.map_or(0, |f| f.len() + 1);
            let mut s = String::with_capacity(cap);
            s.push_str(self.base);
            s.push('?');
            for (idx, pair) in self.pairs.iter().enumerate() {
                if idx > 0 {
                    s.push('&');
                }
                s.push_str(pair);
            }
            s
        };
        if let Some(f) = self.frag {
            out.push('#');
            out.push_str(f);
        }
        out
    }
}

/// Rewrites a stream URL with its unscrambled `n` and signature asynchronously.
pub(crate) async fn unscramble_async(
    format: &streams::Format,
    player: &Player,
) -> Result<String, String> {
    match (&format.url, &format.signature_cipher) {
        (Some(url), _) => unscramble_url_async(url, None, player).await,
        (None, Some(cipher)) => {
            let (url, s, sp) = parse_cipher(cipher)?;
            unscramble_url_async(&url, Some((&s, &sp)), player).await
        }
        (None, None) => Err("format without URL".into()),
    }
}

/// Unscrambles `n` and optional `(sig, param)` asynchronously without re-encoding other params.
pub(crate) async fn unscramble_url_async(
    address: &str,
    signature: Option<(&str, &str)>,
    player: &Player,
) -> Result<String, String> {
    let prepared = PreparedUrl::parse(address)?;
    let (solved_n, solved_sig) = if prepared.challenge.is_some() || signature.is_some() {
        player
            .solve_parts_async(prepared.challenge.as_deref(), signature.map(|(s, _)| s))
            .await?
    } else {
        (None, None)
    };
    Ok(prepared.finish(solved_n, signature, solved_sig))
}

/// `Err` when signed in without `any_format` and no Premium format plays,
/// `Ok(None)` when no audio does. Premium comes first, so AAC 141 beats free
/// Opus; a bitrate cap, which Premium never fits, goes to the rest.
fn choose(
    formats: &[streams::Format],
    signed_in: bool,
    any_format: bool,
    max_kbps: Option<u64>,
) -> Result<Option<streams::Format>, ()> {
    match streams::best_audio_where(formats, None, false, |f| is_premium_itag(f.itag)) {
        Some(format) if signed_in && max_kbps.is_none() => Ok(Some(format.clone())),
        _ if signed_in && !any_format => Err(()),
        _ => Ok(streams::best_audio(formats, max_kbps, false).cloned()),
    }
}

/// Records the client as `web_client`, so plain-client cut-offs never count it.
fn build_stream(
    response: &streams::PlayerResponse,
    format: &streams::Format,
    url: String,
    client: &Client,
) -> ResolvedStream {
    let mut stream = response.stream(format, url, WEB_USER_AGENT, is_premium_itag(format.itag));
    stream.web_client = Some(client.name);
    stream
}

/// `cookie` is `None` only for dry runs. With `any_format`, a song without a
/// Premium stream takes the web client's best within `max_kbps`, saving a
/// second request for a known Premium account, or as the last resort.
/// `keep_tracking` keeps the answer's tracking for the song's next play to
/// report, so only a resolve for playing it, with that play to be reported
/// and signed in as the primary identity this request asks as, sets it.
pub async fn resolve(
    video_id: &str,
    cookie: Option<&str>,
    visitor_data: &str,
    player: &Arc<Player>,
    any_format: bool,
    max_kbps: Option<u64>,
    keep_tracking: bool,
) -> Result<Outcome, FetchError> {
    let started = Instant::now();
    let mut last_error = String::from("no clients");
    let mut all_offline = true;
    let mut all_lasting = true;
    for client in CLIENTS {
        let response = match player_request(
            client,
            video_id,
            cookie,
            visitor_data,
            player.sts,
            keep_tracking,
        )
        .await
        {
            Ok(response) => response,
            Err(e) => {
                diag(format!("{video_id}: {} failed: {e}", client.name));
                // A lone timeout or reset still tries the next client; only a dead link stops.
                if e.offline && crate::platform::network::offline() {
                    return Err(e);
                }
                all_offline &= e.offline;
                all_lasting &= e.lasting;
                last_error = e.message;
                continue;
            }
        };
        all_offline = false;
        let requested = started.elapsed();
        let itags: Vec<u32> = response.audio_formats().iter().map(|f| f.itag).collect();
        let Ok(chosen) = choose(
            response.audio_formats(),
            cookie.is_some(),
            any_format,
            max_kbps,
        ) else {
            diag(format!(
                "{video_id}: {} has no Premium version ({itags:?}); playing the free stream",
                client.name
            ));
            return Ok(Outcome::NoPremiumFormats);
        };
        let Some(format) = chosen else {
            last_error = "no audio formats".into();
            all_lasting = false;
            continue;
        };
        let solve_started = Instant::now();
        let url = unscramble_async(&format, player).await?;
        diag(format!(
            "{video_id}: {} itag {} ({} kbps) of {itags:?}; request {} ms, unscramble {} ms",
            client.name,
            format.itag,
            format.bitrate / 1000,
            requested.as_millis(),
            solve_started.elapsed().as_millis()
        ));
        return Ok(Outcome::Stream(Box::new(build_stream(
            &response, &format, url, client,
        ))));
    }
    Err(FetchError {
        message: last_error,
        offline: all_offline,
        lasting: all_lasting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::http::block_on;

    #[test]
    fn the_log_starts_afresh_past_its_limit() {
        let path = std::env::temp_dir().join(format!("lily-premium-log-{}", std::process::id()));
        std::fs::write(&path, "kept\n").unwrap();
        let mut sink = None;
        append_capped(&mut sink, || path.clone(), "0123456789\n", 10);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "kept\n0123456789\n"
        );
        append_capped(&mut sink, || path.clone(), "new\n", 10);
        append_capped(&mut sink, || path.clone(), "more\n", 10);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\nmore\n");
        drop(sink);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn builds_sapisid_authorization() {
        let cookie = "SID=a; SAPISID=abc; __Secure-3PAPISID=def";
        let auth = authorization(cookie, "https://music.youtube.com", 1_700_000_000).unwrap();
        // sha1("1700000000 abc https://music.youtube.com")
        assert_eq!(
            auth,
            "SAPISIDHASH 1700000000_2f3ec011e870f3fbd0238c090c2062c208cead32 \
             SAPISID3PHASH 1700000000_b38b56d67b7362e62fd452ce74b55b7cce306020"
        );
        assert!(!auth.contains("SAPISID1PHASH"), "no 1P cookie, no 1P hash");
        assert!(authorization("SID=a", "https://x", 0).is_none());
    }

    #[test]
    fn skips_a_premium_dub_for_the_free_original() {
        let format = |itag: u32, default: bool, xtags: &str| {
            serde_json::from_value::<streams::Format>(serde_json::json!({
                "itag": itag, "url": "https://a", "mimeType": r#"audio/webm; codecs="opus""#,
                "bitrate": 140_000, "audioTrack": {"audioIsDefault": default}, "xtags": xtags,
            }))
            .unwrap()
        };
        let formats = [
            format(774, true, "acont=dubbed-auto"),
            format(251, true, "acont=dubbed-auto"),
            format(251, false, "acont=original"),
        ];
        assert!(
            choose(&formats, true, false, None).is_err(),
            "no Premium original"
        );
        let chosen = choose(&formats, true, true, None).unwrap().unwrap();
        assert_eq!(chosen.xtags.as_deref(), Some("acont=original"));
    }

    #[test]
    fn chooses_premium_formats_first() {
        let format = |itag: u32, mime: &str, bitrate: u32| {
            serde_json::from_value::<streams::Format>(serde_json::json!({
                "itag": itag, "url": "https://a", "mimeType": mime, "bitrate": bitrate,
            }))
            .unwrap()
        };
        let opus = r#"audio/webm; codecs="opus""#;
        let free = format(251, opus, 140_000);
        let premium_opus = format(774, opus, 260_000);
        let premium_aac = format(141, r#"audio/mp4; codecs="mp4a.40.2""#, 260_000);
        let itag = |chosen: Result<Option<streams::Format>, ()>| chosen.map(|f| f.map(|f| f.itag));
        let all = [free.clone(), premium_aac.clone(), premium_opus];
        let no_774 = [free.clone(), premium_aac];
        let only_free = [free];

        assert_eq!(itag(choose(&all, true, false, None)), Ok(Some(774)));
        assert_eq!(
            itag(choose(&no_774, true, false, None)),
            Ok(Some(141)),
            "Premium AAC over free Opus"
        );
        assert_eq!(itag(choose(&only_free, true, false, None)), Err(()));
        assert_eq!(
            itag(choose(&only_free, true, true, None)),
            Ok(Some(251)),
            "a known Premium account plays the free one from the same answer"
        );
        assert_eq!(
            itag(choose(&all, true, true, Some(192))),
            Ok(Some(251)),
            "a cap goes to the free formats"
        );
        assert_eq!(
            itag(choose(&only_free, false, false, None)),
            Ok(Some(251)),
            "a dry run takes what there is"
        );
    }

    #[test]
    fn unscrambles_urls_preserving_signed_query_escaping() {
        let player = Player {
            id: "test".into(),
            sts: 1,
            code: Arc::from(trim::trim(trim::TEST_PLAYER).unwrap()),
            checked_at: None,
            iframe_etag: None,
            code_hash: std::sync::OnceLock::new(),
        };
        let url = "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb&n=abc&sig0=x%2By%3D";
        let solved = block_on(unscramble_url_async(url, Some(("x/y", "sig")), &player)).unwrap();
        assert_eq!(
            solved,
            "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb&n=cba&sig0=x%2By%3D&sig=y%2Fx"
        );
        // SABR URL unscrambles `n` alone with no signature.
        let sabr = block_on(unscramble_url_async(url, None, &player)).unwrap();
        assert_eq!(
            sabr,
            "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb&n=cba&sig0=x%2By%3D"
        );
        assert!(
            block_on(unscramble_url_async(
                "https://evil.example/v?n=abc",
                None,
                &player
            ))
            .is_err()
        );
    }

    #[test]
    fn selects_minimal_mask_for_web_client_and_tracking() {
        assert_eq!(
            player_mask(false, false, "WEB_REMIX"),
            streams::response::SABR_FIELD_MASK
        );
        assert_eq!(
            player_mask(false, true, "WEB_REMIX"),
            streams::response::SABR_FIELD_MASK
        );
        assert_eq!(
            player_mask(true, true, "WEB_REMIX"),
            streams::response::PREMIUM_FIELD_MASK
        );
        assert_eq!(
            player_mask(true, false, "WEB_REMIX"),
            streams::response::PREMIUM_FORMAT_MASK
        );
        assert_eq!(
            player_mask(true, true, "WEB_CREATOR"),
            streams::response::PREMIUM_FORMAT_MASK
        );
    }

    #[test]
    fn records_web_client_separately_from_plain_client() {
        let json = r#"{"playabilityStatus":{"status":"OK"},
            "streamingData":{"adaptiveFormats":[
                {"itag":774,"url":"https://a/774","mimeType":"audio/webm; codecs=\"opus\"","bitrate":260000},
                {"itag":251,"url":"https://a/251","mimeType":"audio/webm; codecs=\"opus\"","bitrate":140000}
            ]}}"#;
        let response = streams::parse_response(json).unwrap();
        let formats = response.audio_formats();

        let premium = build_stream(&response, &formats[0], "https://a/774".into(), &REMIX);
        assert_eq!(premium.client, None);
        assert_eq!(premium.web_client, Some("WEB_REMIX"));
        assert_eq!(premium.serving_client(), Some("WEB_REMIX"));
        assert!(premium.premium);
        assert!(!premium.is_lesser());

        let free = build_stream(&response, &formats[1], "https://a/251".into(), &CREATOR);
        assert_eq!(free.client, None);
        assert_eq!(free.web_client, Some("WEB_CREATOR"));
        assert_eq!(free.serving_client(), Some("WEB_CREATOR"));
        assert!(!free.premium);
        assert!(!free.is_lesser());
    }
}
