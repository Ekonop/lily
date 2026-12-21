//! Playback self-test probes for bug reports.
//! Runs each check in parallel and strips URLs, tokens and passwords.

use std::{
    fmt,
    time::{Duration, Instant},
};

use reqwest::StatusCode;
use time::{OffsetDateTime, UtcOffset};

use crate::{
    api::{Api, ArtistRef, Track, lyrics},
    http::FetchError,
    i18n::tr_noop,
    streams::ResolvedStream,
};

/// Long-standing audio track with lyrics, used for the probes.
pub const TEST_VIDEO_ID: &str = "J7p4bzqLvCw";
/// Bytes fetched at 0 and past 1 MB to catch CDN cut-offs.
pub const PROBE_LENGTH: u64 = 16 * 1024;
pub const CUT_OFF_POINT: u64 = 1024 * 1024;
/// Past the 20 s Turnstile check limit and the pass exchange.
pub const HUB_PASS_TIMEOUT: Duration = Duration::from_secs(30);
pub const HUB_TIMEOUT: Duration = Duration::from_secs(10);

const EDGE_PUNCT: &[char] = &[
    '"', '\'', '(', ')', '[', ']', '{', '}', '<', '>', ',', ';', '“', '”', '‘', '’',
];

pub fn test_track() -> Track {
    Track {
        id: TEST_VIDEO_ID.to_owned(),
        title: "Blinding Lights".to_owned(),
        artists: vec![ArtistRef {
            id: None,
            name: "The Weeknd".to_owned(),
        }],
        duration: Some(202),
        ..Track::default()
    }
}

/// One probe shown under Settings > About > "Is playback working?".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Probe {
    Network,
    /// Plain-URL stream client by its InnerTube name.
    Client(&'static str),
    PremiumPlayer,
    LyricsHub,
}

impl Probe {
    /// Ordered probes for the given plain-URL client names.
    pub fn all_for_clients(clients: &[&'static str]) -> Vec<Self> {
        let mut list = Vec::with_capacity(clients.len() + 3);
        list.push(Self::Network);
        list.extend(clients.iter().copied().map(Self::Client));
        list.push(Self::PremiumPlayer);
        list.push(Self::LyricsHub);
        list
    }

    /// Every probe in display order.
    pub fn all() -> Vec<Self> {
        let names: Vec<&'static str> = crate::streams::CLIENTS.iter().map(|c| c.name).collect();
        Self::all_for_clients(&names)
    }

    pub fn title(&self) -> String {
        match self {
            Self::Network => tr_noop!("Network").to_owned(),
            Self::Client(name) => format!("Stream client {name}"),
            Self::PremiumPlayer => tr_noop!("Premium player").to_owned(),
            Self::LyricsHub => tr_noop!("Better Lyrics' hub").to_owned(),
        }
    }
}

/// One probe's result, safe to paste into a public bug report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub passed: bool,
    pub summary: String,
    /// Untranslated technical detail with URLs, tokens and passwords stripped.
    pub detail: String,
    pub elapsed_ms: u64,
}

/// Strips URLs, proxy logins, cookies and tokens from report text.
pub fn sanitise(text: &str) -> String {
    let redacted = crate::logger::redact(text);
    let mut out = String::with_capacity(redacted.len());
    let mut rest = redacted.as_str();
    while let Some(at) = rest.find("://") {
        let scheme_start = rest[..at]
            .char_indices()
            .rfind(|&(_, c)| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.'))
            .map_or(0, |(i, c)| i + c.len_utf8());
        out.push_str(&rest[..scheme_start]);
        out.push_str("<url>");
        let after = &rest[at + 3..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '”' | '’'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    strip_secrets(&out)
}

/// Redacts auth headers, schemes, JWTs, credentials and secret query params.
fn strip_secrets(text: &str) -> String {
    let mut words = Vec::new();
    for line in text.lines() {
        let mut iter = line.split_whitespace().peekable();
        let mut redact_next = false;
        while let Some(word) = iter.next() {
            if redact_next {
                words.push("<redacted>");
                redact_next = false;
                continue;
            }
            let trimmed = word.trim_matches(EDGE_PUNCT);
            let lower = trimmed.to_ascii_lowercase();
            if let Some(has_value) = is_secret_header(&lower) {
                if has_value {
                    words.push("<redacted>");
                } else {
                    words.push(word);
                    if iter.peek().is_some() {
                        words.push("<redacted>");
                    }
                }
                break;
            }
            if matches!(lower.as_str(), "bearer" | "basic") {
                words.push(word);
                redact_next = true;
                continue;
            }
            if lower.starts_with("sapisid") && !lower.contains('=') {
                words.push("<redacted>");
                redact_next = true;
                continue;
            }
            if is_jwt_token(trimmed)
                || has_user_pass(trimmed)
                || is_sensitive_param(&lower)
                || lower.contains("sapisid")
            {
                words.push("<redacted>");
            } else {
                words.push(word);
            }
        }
    }
    words.join(" ")
}

/// Checks for secret HTTP headers; `Some(true)` if the value is glued to the colon.
fn is_secret_header(trimmed_lower: &str) -> Option<bool> {
    let (name, rest) = trimmed_lower.split_once(':')?;
    let name = name.trim_matches(EDGE_PUNCT);
    matches!(
        name,
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    )
    .then_some(!rest.is_empty())
}

fn is_jwt_token(trimmed: &str) -> bool {
    trimmed.starts_with("eyJ")
        || trimmed
            .split(['=', ':'])
            .any(|part| part.trim_matches(EDGE_PUNCT).starts_with("eyJ"))
}

fn has_user_pass(trimmed: &str) -> bool {
    let Some((creds, host)) = trimmed.rsplit_once('@') else {
        return false;
    };
    let Some((user, pass)) = creds.split_once(':') else {
        return false;
    };
    !user.is_empty() && !pass.is_empty() && !host.is_empty()
}

fn is_sensitive_param(trimmed_lower: &str) -> bool {
    trimmed_lower.split(['&', ';', '?']).any(|part| {
        let Some((key, _)) = part.split_once('=') else {
            return false;
        };
        let key = key.trim_matches(EDGE_PUNCT);
        matches!(
            key,
            "sig"
                | "lsig"
                | "pot"
                | "token"
                | "key"
                | "cookie"
                | "pass"
                | "password"
                | "sid"
                | "hsid"
                | "ssid"
                | "apisid"
        ) || key.contains("sapisid")
            || key.ends_with("psid")
            || key.ends_with("_token")
            || key.ends_with("_key")
    })
}

/// Turns a `FetchError` into a safe failure without leaking URLs.
pub fn failure_from_fetch(error: &FetchError) -> Outcome {
    let detail = if error.offline {
        "offline".to_owned()
    } else {
        sanitise(&error.message)
    };
    Outcome {
        passed: false,
        summary: if error.offline {
            tr_noop!("No internet connection.").to_owned()
        } else {
            tr_noop!("It failed.").to_owned()
        },
        detail,
        elapsed_ms: 0,
    }
}

/// Runs `probes` concurrently while keeping their slots and order, calling
/// `on_done` as each finishes.
pub async fn run_probes(
    api: &Api,
    probes: Vec<Probe>,
    mut on_done: impl FnMut(usize, &Probe, &Outcome),
) -> Vec<(Probe, Outcome)> {
    run_probes_with(
        probes,
        |probe| {
            let api = api.clone();
            async move { run_probe(&api, &probe).await }
        },
        &mut on_done,
    )
    .await
}

async fn run_probes_with<F, Fut>(
    probes: Vec<Probe>,
    run: F,
    on_done: &mut impl FnMut(usize, &Probe, &Outcome),
) -> Vec<(Probe, Outcome)>
where
    F: Fn(Probe) -> Fut,
    Fut: Future<Output = Outcome> + Send + 'static,
{
    let mut set = tokio::task::JoinSet::new();
    // Pre-fill every slot so a panicking probe still leaves a failure in place.
    let mut ordered: Vec<(Probe, Outcome)> = Vec::with_capacity(probes.len());
    for (index, probe) in probes.into_iter().enumerate() {
        let fut = run(probe.clone());
        ordered.push((
            probe,
            Outcome {
                passed: false,
                summary: tr_noop!("It failed.").to_owned(),
                detail: "probe panicked".to_owned(),
                elapsed_ms: 0,
            },
        ));
        set.spawn(async move { (index, fut.await) });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok((index, outcome)) = joined {
            ordered[index].1 = outcome;
            on_done(index, &ordered[index].0, &ordered[index].1);
        }
    }
    ordered
}

/// Runs one probe, stamps its time and sanitises its text.
pub async fn run_probe(api: &Api, probe: &Probe) -> Outcome {
    let started = Instant::now();
    let mut outcome = match probe {
        Probe::Network => probe_network().await,
        Probe::Client(name) => probe_client(api, name).await,
        Probe::PremiumPlayer => probe_premium_player().await,
        Probe::LyricsHub => probe_lyrics_hub().await,
    };
    outcome.elapsed_ms = started.elapsed().as_millis() as u64;
    outcome.summary = sanitise(&outcome.summary);
    outcome.detail = sanitise(&outcome.detail);
    outcome
}

/// `HEAD` to YouTube's 204 endpoint, noting if a proxy is set without its login.
pub async fn probe_network() -> Outcome {
    let request = crate::http::client().head("https://www.youtube.com/generate_204");
    match request.send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            let proxy = network_proxy_tag(
                crate::http::proxy_in_use().is_some(),
                crate::http::proxy_off(),
            );
            let passed = response.status().is_success();
            Outcome {
                passed,
                summary: if passed {
                    tr_noop!("Reached YouTube.").to_owned()
                } else {
                    tr_noop!("YouTube returned an error.").to_owned()
                },
                detail: format!("{status}{proxy}"),
                elapsed_ms: 0,
            }
        }
        Err(e) => failure_from_fetch(&FetchError::from(e)),
    }
}

/// Formats the proxy suffix appended to the network probe status.
fn network_proxy_tag(has_proxy: bool, direct: bool) -> &'static str {
    if has_proxy {
        ", proxy"
    } else if direct {
        ", direct"
    } else {
        ""
    }
}

/// Fetches a 16 KB byte range from `start`, expecting HTTP 206.
pub async fn fetch_range(stream: &ResolvedStream, start: u64) -> Result<usize, String> {
    if !crate::http::allowed(&stream.url) {
        return Err("blocked stream host".to_owned());
    }
    let end = start.saturating_add(PROBE_LENGTH);
    let end = if stream.size > 0 {
        end.min(stream.size)
    } else {
        end
    };
    if end <= start {
        return Err("empty range".to_owned());
    }
    let mut request = crate::http::client()
        .get(&stream.url)
        .header(reqwest::header::RANGE, format!("bytes={start}-{}", end - 1))
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    for (name, value) in &stream.headers {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|e| sanitise(&e.without_url().to_string()))?;
    let status = response.status();
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(format!("http {}", status.as_u16()));
    }
    let expected = (end - start) as usize;
    let bytes = crate::http::body(response, expected + 1024).await?;
    let ok = if stream.size > 0 {
        bytes.len() == expected
    } else {
        (1..=expected).contains(&bytes.len())
    };
    if ok {
        Ok(bytes.len())
    } else {
        Err(format!("short read ({} of {expected} B)", bytes.len()))
    }
}

/// Checks a resolved stream at 0 B and, if large enough, past 1 MB.
pub async fn probe_resolved_stream(stream: &ResolvedStream) -> Outcome {
    if let Err(e) = fetch_range(stream, 0).await {
        return Outcome {
            passed: false,
            summary: tr_noop!("YouTube stopped sending the stream.").to_owned(),
            detail: format!("at 0 B: {e}"),
            elapsed_ms: 0,
        };
    }
    let deep = stream.size >= CUT_OFF_POINT + PROBE_LENGTH;
    if deep && let Err(e) = fetch_range(stream, CUT_OFF_POINT).await {
        return Outcome {
            passed: false,
            summary: tr_noop!("YouTube cut the stream off past 1 MB.").to_owned(),
            detail: format!("itag {}, past 1 MB: {e}", stream.itag),
            elapsed_ms: 0,
        };
    }
    let mut detail = format!(
        "itag {} {} {} kbps",
        stream.itag,
        stream.codec,
        stream.bitrate_kbps.round() as u32
    );
    if stream.size > 0 {
        detail.push_str(&format!(", {} KB", stream.size >> 10));
    }
    if deep {
        detail.push_str(", past 1 MB");
    }
    Outcome {
        passed: true,
        summary: tr_noop!("Gave a stream that downloads.").to_owned(),
        detail,
        elapsed_ms: 0,
    }
}

/// Resolves and range-checks `TEST_VIDEO_ID` signed out on one plain client.
async fn probe_client(api: &Api, name: &str) -> Outcome {
    let Some(client) = crate::streams::CLIENTS.iter().find(|c| c.name == name) else {
        return Outcome {
            passed: false,
            summary: tr_noop!("Unknown stream client.").to_owned(),
            detail: name.to_owned(),
            elapsed_ms: 0,
        };
    };
    let visitor = match api.visitor_data(false).await {
        Ok(visitor) => visitor,
        Err(e) => return failure_from_fetch(&e),
    };
    match crate::streams::resolve_with(client, TEST_VIDEO_ID, &visitor, None, None).await {
        Ok(Ok(stream)) => probe_resolved_stream(&stream).await,
        Ok(Err(e)) | Err(e) => failure_from_fetch(&e),
    }
}

fn player_failure(error: impl fmt::Display) -> Outcome {
    Outcome {
        passed: false,
        summary: tr_noop!("Could not prepare YouTube's player.").to_owned(),
        detail: sanitise(&error.to_string()),
        elapsed_ms: 0,
    }
}

/// Checks YouTube's current web player, reusing the saved copy if up to date.
pub async fn probe_premium_player() -> Outcome {
    let version = match crate::streams::premium::current_version().await {
        Ok(version) => version,
        Err(e) => return player_failure(e),
    };
    let player = match crate::streams::premium::saved_player().await {
        Some(saved) if saved.id == version => {
            let check = saved.clone();
            match tokio::task::spawn_blocking(move || check.verify()).await {
                Ok(Ok(())) => saved,
                Ok(Err(e)) => {
                    return Outcome {
                        passed: false,
                        summary: tr_noop!("YouTube's player didn't unscramble a test URL.")
                            .to_owned(),
                        detail: sanitise(&e),
                        elapsed_ms: 0,
                    };
                }
                Err(e) => return player_failure(e),
            }
        }
        _ => match crate::streams::premium::load_player(version).await {
            Ok(fresh) => fresh,
            Err(crate::streams::premium::LoadError::Unreadable(e)) => {
                return Outcome {
                    passed: false,
                    summary: tr_noop!("YouTube's player didn't unscramble a test URL.").to_owned(),
                    detail: sanitise(&e),
                    elapsed_ms: 0,
                };
            }
            Err(e) => return player_failure(e),
        },
    };
    Outcome {
        passed: true,
        summary: tr_noop!("Unscrambles YouTube's streams, as Premium needs.").to_owned(),
        detail: format!("player {}, sts {}", player.id, player.sts),
        elapsed_ms: 0,
    }
}

fn hub_outcome(found: Option<Vec<String>>) -> Outcome {
    match found {
        Some(mut providers) if !providers.is_empty() => {
            providers.sort();
            providers.dedup();
            Outcome {
                passed: true,
                summary: tr_noop!("Answers with lyrics.").to_owned(),
                detail: providers.join(" "),
                elapsed_ms: 0,
            }
        }
        Some(_) => Outcome {
            passed: false,
            summary: tr_noop!(
                "The hub answered with no lyrics, so lyrics come from the other sites meanwhile."
            )
            .to_owned(),
            detail: "no lyrics".to_owned(),
            elapsed_ms: 0,
        },
        None => Outcome {
            passed: false,
            summary: tr_noop!(
                "The hub didn't answer, so lyrics come from the other sites meanwhile."
            )
            .to_owned(),
            detail: "no answer".to_owned(),
            elapsed_ms: 0,
        },
    }
}

/// Checks Lyrics Hub hold and pass state, then runs `fetch` with a 10 s cap.
pub async fn probe_lyrics_hub_with<P, F, Fut>(pass_ready: P, fetch: F) -> Outcome
where
    P: Future<Output = bool>,
    F: FnOnce(Track) -> Fut,
    Fut: Future<Output = Option<Vec<String>>>,
{
    if crate::http::held(lyrics::hub::HOST) {
        return Outcome {
            passed: false,
            summary: tr_noop!(
                "The hub asked Lily to wait a while, so lyrics come from the other sites meanwhile."
            )
            .to_owned(),
            detail: "held".to_owned(),
            elapsed_ms: 0,
        };
    }
    if !pass_ready.await {
        return Outcome {
            passed: false,
            summary: tr_noop!("Cloudflare's check for the hub hasn't passed lately, so lyrics come from the other sites meanwhile.").to_owned(),
            detail: "no pass".to_owned(),
            elapsed_ms: 0,
        };
    }
    let found = tokio::time::timeout(HUB_TIMEOUT, fetch(test_track()))
        .await
        .ok()
        .flatten();
    hub_outcome(found)
}

async fn probe_lyrics_hub() -> Outcome {
    probe_lyrics_hub_with(
        async { lyrics::hub::pass_within(HUB_PASS_TIMEOUT).await.is_some() },
        |track| async move {
            let empty = std::collections::HashSet::new();
            let found = lyrics::hub::lyrics(&track, &empty).await?;
            let providers: Vec<String> = found.providers.into_iter().map(str::to_owned).collect();
            if providers.is_empty() && !found.answered {
                return None;
            }
            Some(providers)
        },
    )
    .await
}

/// The desktop's name and version, as the report names the system it ran on.
#[cfg(not(windows))]
pub fn windows_version() -> String {
    let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let field = |name: &str| {
        os.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .map(|value| value.trim_matches('"').to_owned())
    };
    match (field("NAME"), field("VERSION_ID")) {
        (Some(name), Some(version)) => format!("{name} {version}"),
        (Some(name), None) => name,
        _ => format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    }
}

/// Reads the Windows build from the registry (e.g. `Windows 11 (26100.2605)`).
#[cfg(windows)]
pub fn windows_version() -> String {
    let Ok(key) =
        windows_registry::LOCAL_MACHINE.open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
    else {
        return "Windows".to_owned();
    };
    let build = key.get_string("CurrentBuildNumber").ok();
    let ubr = key.get_u32("UBR").ok();
    format_windows_version(build.as_deref(), ubr)
}

#[allow(dead_code)] // the Windows report's own formatting.
fn format_windows_version(build: Option<&str>, ubr: Option<u32>) -> String {
    let Some(build_str) = build.map(str::trim).filter(|s| !s.is_empty()) else {
        return "Windows".to_owned();
    };
    let major = match build_str.parse::<u32>() {
        Ok(n) if n >= 22_000 => "Windows 11",
        Ok(_) => "Windows 10",
        Err(_) => "Windows",
    };
    match ubr {
        Some(ubr) => format!("{major} ({build_str}.{ubr})"),
        None => format!("{major} ({build_str})"),
    }
}

/// UTC ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn utc_timestamp(now: OffsetDateTime) -> String {
    let utc = now.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        utc.year(),
        utc.month() as u8,
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    )
}

/// Formats a plain-text report ready to copy into a bug report.
pub fn format_report(results: &[(Probe, Outcome)], now: OffsetDateTime) -> String {
    let header = format!(
        "Lily {}, {}, {}",
        env!("CARGO_PKG_VERSION"),
        windows_version(),
        utc_timestamp(now)
    );
    let mut lines = Vec::with_capacity(results.len() + 1);
    lines.push(header);
    for (probe, outcome) in results {
        let status = if outcome.passed { "PASS" } else { "FAIL" };
        let summary = sanitise(&outcome.summary);
        let detail = sanitise(&outcome.detail);
        lines.push(format!(
            "{status} {}: {summary} ({detail}, {} ms)",
            probe.title(),
            outcome.elapsed_ms
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_plain_clients_between_network_and_the_rest() {
        let probes = Probe::all_for_clients(&["VISIONOS", "IOS_PRODUCER"]);
        assert_eq!(
            probes,
            [
                Probe::Network,
                Probe::Client("VISIONOS"),
                Probe::Client("IOS_PRODUCER"),
                Probe::PremiumPlayer,
                Probe::LyricsHub,
            ]
        );
        assert_eq!(probes[1].title(), "Stream client VISIONOS");
    }

    #[test]
    fn sanitises_urls_curly_quotes_credentials_and_tokens() {
        let leaked = "error for (https://rr1.googlevideo.com/videoplayback?sig=secret&pot=abc)";
        let clean = sanitise(leaked);
        assert!(!clean.contains("googlevideo"), "{clean}");
        assert!(!clean.contains("secret"), "{clean}");

        let curly =
            "failed on “https://rr1.googlevideo.com/path?sig=secret” and …https://example.com";
        let clean = sanitise(curly);
        assert!(!clean.contains("googlevideo"), "{clean}");
        assert!(!clean.contains("example.com"), "{clean}");
        assert!(!clean.contains("secret"), "{clean}");

        let proxy = "proxy socks5h://alice:hunter2@10.0.0.1:1080 failed";
        let clean = sanitise(proxy);
        assert!(!clean.contains("hunter2"), "{clean}");
        assert!(!clean.contains("10.0.0.1"), "{clean}");

        let bare_proxy = "proxy alice:hunter2@10.0.0.1:1080 failed";
        let clean = sanitise(bare_proxy);
        assert!(!clean.contains("hunter2"), "{clean}");
        assert!(!clean.contains("10.0.0.1"), "{clean}");
        assert!(
            clean.contains("proxy") && clean.contains("failed"),
            "{clean}"
        );

        for case in [
            ("Authorization: Bearer secret_token_123", "secret_token_123"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("Proxy-Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("Cookie: SID=a; HSID=b; PSID=secret", "PSID"),
            ("Set-Cookie: __Secure-3PSID=xyz; Path=/", "xyz"),
            ("got Bearer secret_token_123 ok", "secret_token_123"),
            ("got (Basic dXNlcjpwYXNz) ok", "dXNlcjpwYXNz"),
            ("SAPISIDHASH 1700000000_2f3ec0abcdef failed", "2f3ec0"),
            ("failed: \"eyJhbGciOiJIUzI1NiJ9.payload.sig\"", "payload"),
            ("(eyJhbGciOiJIUzI1NiJ9.payload.sig)", "eyJ"),
            ("“eyJhbGciOiJIUzI1NiJ9.payload.sig”", "payload"),
            (
                "params sig=a pot=b token=tok123 key=k1 lsig=l1 cookie=c1 pass=p1 password=p2 sapisid1p=sp sid=s1",
                "tok123",
            ),
        ] {
            let clean = sanitise(case.0);
            assert!(
                !clean.contains(case.1),
                "leaked {:?} in {clean:?} from {:?}",
                case.1,
                case.0
            );
        }

        let params = sanitise(
            "sig=s1 pot=p1 token=t1 key=k1 lsig=l1 cookie=c1 pass=pw1 password=pw2 sapisidhash=h1 sid=id1",
        );
        for leaked in [
            "s1", "p1", "t1", "k1", "l1", "c1", "pw1", "pw2", "h1", "id1",
        ] {
            assert!(!params.contains(leaked), "leaked {leaked} in {params}");
        }

        // Header redaction stops at line end without swallowing the next line.
        let multi = "Cookie: SID=a; HSID=b; PSID=secret\nhttp 403";
        let clean = sanitise(multi);
        assert!(
            !clean.contains("HSID") && !clean.contains("secret"),
            "{clean}"
        );
        assert!(clean.contains("http 403"), "{clean}");
    }

    #[test]
    fn hub_outcome_distinguishes_no_lyrics_from_no_answer() {
        let answered_empty = hub_outcome(Some(Vec::new()));
        assert!(!answered_empty.passed);
        assert_eq!(answered_empty.detail, "no lyrics");

        let silent = hub_outcome(None);
        assert!(!silent.passed);
        assert_eq!(silent.detail, "no answer");

        let ok = hub_outcome(Some(vec![
            "lrclib".into(),
            "golyrics".into(),
            "lrclib".into(),
        ]));
        assert!(ok.passed);
        assert_eq!(ok.detail, "golyrics lrclib");
    }

    #[tokio::test]
    async fn panicking_probe_keeps_ordered_slots() {
        let probes = vec![Probe::Network, Probe::Client("VISIONOS"), Probe::LyricsHub];
        let mut streamed = Vec::new();
        let results = run_probes_with(
            probes.clone(),
            |probe| async move {
                match probe {
                    Probe::Client(_) => panic!("boom"),
                    _ => Outcome {
                        passed: true,
                        summary: "ok".into(),
                        detail: "200".into(),
                        elapsed_ms: 1,
                    },
                }
            },
            &mut |index, _, _| streamed.push(index),
        )
        .await;
        streamed.sort_unstable();
        assert_eq!(streamed, [0, 2]);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, Probe::Network);
        assert!(results[0].1.passed);
        assert_eq!(results[1].0, Probe::Client("VISIONOS"));
        assert!(!results[1].1.passed);
        assert_eq!(results[1].1.detail, "probe panicked");
        assert_eq!(results[2].0, Probe::LyricsHub);
        assert!(results[2].1.passed);
    }

    #[test]
    fn formats_windows_version_timestamp_and_plain_text_report() {
        assert_eq!(
            format_windows_version(Some("26100"), Some(2605)),
            "Windows 11 (26100.2605)"
        );
        assert_eq!(
            format_windows_version(Some("19045"), Some(5131)),
            "Windows 10 (19045.5131)"
        );
        assert_eq!(format_windows_version(None, None), "Windows");

        let ts = OffsetDateTime::from_unix_timestamp(1_765_324_805).unwrap();
        assert_eq!(utc_timestamp(ts), "2025-12-10T00:00:05Z");

        let results = vec![
            (
                Probe::Network,
                Outcome {
                    passed: true,
                    summary: "Reached YouTube.".into(),
                    detail: "204".into(),
                    elapsed_ms: 42,
                },
            ),
            (
                Probe::Client("VISIONOS"),
                Outcome {
                    passed: false,
                    summary: "Failed https://rr1.googlevideo.com/videoplayback?sig=secret".into(),
                    detail: "http 403".into(),
                    elapsed_ms: 115,
                },
            ),
        ];
        let report = format_report(&results, ts);
        assert!(report.starts_with(&format!("Lily {}, ", env!("CARGO_PKG_VERSION"))));
        assert!(report.contains("2025-12-10T00:00:05Z"));
        assert!(report.contains("PASS Network: Reached YouTube. (204, 42 ms)"));
        assert!(report.contains("FAIL Stream client VISIONOS:"));
        assert!(!report.contains("googlevideo"));
        assert!(!report.contains("secret"));
    }

    #[tokio::test]
    async fn lyrics_hub_probe_reports_missing_pass_cleanly() {
        let outcome = probe_lyrics_hub_with(async { false }, |_| async {
            panic!("should not query the hub without a pass")
        })
        .await;
        assert!(!outcome.passed);
        assert_eq!(outcome.detail, "no pass");
    }

    #[tokio::test]
    async fn lyrics_hub_probe_succeeds_once_pass_is_ready() {
        let outcome = probe_lyrics_hub_with(
            async {
                tokio::task::yield_now().await;
                true
            },
            |_| async { Some(vec!["lrclib".into(), "golyrics".into()]) },
        )
        .await;
        assert!(outcome.passed);
        assert_eq!(outcome.detail, "golyrics lrclib");
    }

    #[test]
    fn network_proxy_tag_marks_proxy_direct_or_system() {
        assert_eq!(network_proxy_tag(true, false), ", proxy");
        assert_eq!(network_proxy_tag(false, true), ", direct");
        assert_eq!(network_proxy_tag(false, false), "");
    }
}
