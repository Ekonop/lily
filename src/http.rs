//! The HTTP clients the app's own requests use, limited to the hosts YouTube
//! Music needs, and sharing connections per host.

use std::{
    io::{self, Read},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::{Buf, Bytes};
use reqwest::{Url, redirect};

use crate::i18n::{tr, tr_noop};

/// Domains the app talks to, with their subdomains: YouTube's API and
/// player, the audio streams, and artwork.
const ALLOWED_DOMAINS: &[&str] = &[
    "googleusercontent.com",
    "ggpht.com",
    "ytimg.com",
    "googlevideo.com",
    "youtube.com",
    // Built-in artwork, such as Liked music's.
    "gstatic.com",
];
pub(crate) const MAX_REDIRECTS: usize = 10;
// Drop idle sockets after 75s so unused connections don't linger forever.
const POOL_IDLE: Duration = Duration::from_secs(75);
// Outlasts a typical track, so the next song's requests skip a fresh TLS handshake.
const YOUTUBE_POOL_IDLE: Duration = Duration::from_secs(240);
const POOL_MAX_IDLE: usize = 2;
// Idle pooled media sockets only need probing now and then.
const TCP_KEEP_ALIVE_EVERY: Duration = Duration::from_secs(60);

pub fn open_in_browser(url: &Url) {
    if !browsable(url) {
        log::warn!("refused to open a link in the browser");
        return;
    }
    crate::platform::shell_open(url.as_str().as_ref());
}

/// Only web links, as the shell runs whatever it's given, and none with a `"`,
/// which the url crate keeps in hosts and could break out of the browser's
/// command-line quotes.
fn browsable(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && !url.as_str().contains('"')
}

/// HTTPS on an allowed domain. Every URL from YouTube's responses is checked
/// with this before it is fetched.
pub fn allowed(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        let authority_end = rest
            .bytes()
            .position(|b| matches!(b, b'/' | b'?' | b'#'))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if !authority.is_empty()
            && authority.len() <= 253
            && !authority.starts_with('.')
            && !authority.ends_with('.')
            && !authority.contains("..")
            && !authority.contains("xn--")
            && authority
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            return host_within(authority, ALLOWED_DOMAINS);
        }
    }
    Url::parse(url).is_ok_and(|url| within(&url, ALLOWED_DOMAINS))
}

/// HTTPS host with no userinfo and only the default TLS port.
fn plain_https_host(url: &Url) -> Option<&str> {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != 443)
    {
        return None;
    }
    url.host_str().filter(|host| !host.is_empty())
}

/// Whether `url` is HTTPS on one of `domains` or a subdomain of one.
pub fn within(url: &Url, domains: &[&str]) -> bool {
    plain_https_host(url).is_some_and(|host| host_within(host, domains))
}

fn host_within(host: &str, domains: &[&str]) -> bool {
    domains.iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|sub| sub.ends_with('.'))
    })
}

/// Follows redirects only within `domains`; any other fails the request.
pub fn redirects(domains: &'static [&'static str]) -> redirect::Policy {
    redirects_if(move |url| within(url, domains))
}

fn redirects_if(allowed: impl Fn(&Url) -> bool + Send + Sync + 'static) -> redirect::Policy {
    redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if allowed(attempt.url()) {
            attempt.follow()
        } else {
            let origin = attempt.url().origin().ascii_serialization();
            attempt.error(format!("blocked a redirect to {origin}"))
        }
    })
}

/// The user's proxy, read once at startup; unset follows Windows, `None` goes direct.
// shortcut: reqwest reads only Windows' manual proxy address, not PAC; WinHttpGetProxyForUrl would.
static PROXY: OnceLock<Option<(Url, reqwest::Proxy)>> = OnceLock::new();

/// Saved for no proxy at all; older versions read it as a bad address and follow Windows.
const DIRECT: &str = "direct://";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProxyChoice<'a> {
    /// Follows Windows' setting and the `HTTPS_PROXY` variables.
    System,
    Direct,
    Custom(&'a str),
}

fn proxy_path() -> std::path::PathBuf {
    crate::settings::data_dir().join("proxy.bin")
}

/// Takes the saved proxy into use. Encrypted, as its address may hold a
/// password.
pub fn load_proxy() {
    let Some(saved) = crate::platform::secret::read(&proxy_path()) else {
        return;
    };
    if saved == DIRECT {
        log::info!("connecting without a proxy");
        let _ = PROXY.set(None);
        return;
    }
    match parse_proxy(&saved) {
        Ok(proxy) => {
            log::info!(
                "connecting through the proxy at {}",
                proxy_address(&proxy.0)
            );
            let _ = PROXY.set(Some(proxy));
        }
        Err(e) => log::warn!("ignoring the saved proxy: {e}"),
    }
}

/// Saves `choice` for the next start, giving its address less any password and
/// whether it differs from the one in use. Errors are in English.
pub fn save_proxy(choice: ProxyChoice) -> Result<(Option<String>, bool), &'static str> {
    let write = |text: &str| {
        crate::platform::secret::write(&proxy_path(), text)
            .map_err(|_| tr_noop!("Couldn't save the proxy."))
    };
    // As `PROXY` holds it: unset for Windows', `None` for direct.
    let chosen = match choice {
        ProxyChoice::Custom(text) => {
            let (url, _) = parse_proxy(text)?;
            write(url.as_str())?;
            Some(Some(url))
        }
        ProxyChoice::Direct => {
            write(DIRECT)?;
            Some(None)
        }
        ProxyChoice::System => match std::fs::remove_file(proxy_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(tr_noop!("Couldn't clear the saved proxy."));
            }
            _ => None,
        },
    };
    let in_use = PROXY.get().map(|p| p.as_ref().map(|(url, _)| url));
    let pending = in_use != chosen.as_ref().map(Option::as_ref);
    Ok((chosen.flatten().as_ref().map(proxy_address), pending))
}

/// The custom proxy in use, without any password.
pub fn proxy_in_use() -> Option<String> {
    PROXY.get()?.as_ref().map(|(url, _)| proxy_address(url))
}

/// Whether Lily goes direct, ignoring Windows' proxy.
pub fn proxy_off() -> bool {
    matches!(PROXY.get(), Some(None))
}

/// WebView2's flag for the proxy choice in use.
pub fn proxy_server_arg() -> Option<String> {
    Some(match PROXY.get()? {
        Some((url, _)) => proxy_server_flag(url),
        None => "--no-proxy-server".to_owned(),
    })
}

/// Built from the parsed parts, never the text typed, as it joins a command
/// line. Chromium takes no password, and resolves names through SOCKS5 itself.
fn proxy_server_flag(url: &Url) -> String {
    let address = proxy_address(url).replacen("socks5h://", "socks5://", 1);
    format!("--proxy-server={address}")
}

/// A proxy address as typed: HTTP, HTTPS or SOCKS5, with a host and a port.
/// Without a scheme, HTTP. Its error is in English, for Settings to show
/// through `i18n::text` and the log as it is.
fn parse_proxy(text: &str) -> Result<(Url, reqwest::Proxy), &'static str> {
    let text = text.trim();
    // A sign-in's @, # or / otherwise end the user name or password early.
    let bad = if text.contains('@') {
        tr_noop!(
            "That isn't a proxy address. Write @, # or / in a user name or password as %40, %23 or %2F."
        )
    } else {
        tr_noop!("That isn't a proxy address, like http://127.0.0.1:8080.")
    };
    let bare = !text.contains("://");
    let url = if bare {
        Url::parse(&format!("http://{text}"))
    } else {
        Url::parse(text)
    }
    .map_err(|_| bad)?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err(tr_noop!("Use an http:// or socks5:// address."));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(tr_noop!("The address needs a host."));
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(bad);
    }
    // Without a scheme, as `ftp:/x` reads as host `ftp`, only a port makes it an address.
    let port = if bare {
        url.port()
    } else {
        url.port_or_known_default()
    };
    if port.is_none_or(|port| port == 0) {
        return Err(tr_noop!("The address needs a port, like :1080."));
    }
    // hyper-util parses it again as an `http::Uri`, and goes direct should
    // that fail.
    if url.as_str().parse::<::http::Uri>().is_err() {
        return Err(bad);
    }
    let proxy = reqwest::Proxy::all(url.as_str()).map_err(|_| bad)?;
    Ok((url, proxy))
}

/// Scheme, host and port, leaving out any user name and password.
fn proxy_address(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or_default();
    format!("{}://{host}:{port}", url.scheme())
}

/// The user's proxy, or none at all, should they have chosen; otherwise
/// reqwest follows Windows' setting and the `HTTPS_PROXY` variables.
pub fn proxied(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match PROXY.get() {
        Some(Some((_, proxy))) => builder.proxy(proxy.clone()),
        Some(None) => builder.no_proxy(),
        None => builder,
    }
}

/// Caps idle pool slots and timeout without waking idle HTTP/2 connections.
pub fn pooled(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .pool_idle_timeout(POOL_IDLE)
        .pool_max_idle_per_host(POOL_MAX_IDLE)
}

/// Keeps connections to YouTube's hosts open longer for reuse.
/// Idle ones get reqwest's TCP keep-alive only, never HTTP/2 pings.
fn keep_alive(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    pooled(builder)
        .pool_idle_timeout(YOUTUBE_POOL_IDLE)
        .http2_adaptive_window(true)
}

pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        proxied(keep_alive(reqwest::Client::builder()))
            .timeout(Duration::from_secs(15))
            // The sign-in check's page sends ~20 KB of headers; hyper allows 16.
            .http2_max_header_list_size(64 * 1024)
            .redirect(redirects(ALLOWED_DOMAINS))
            .build()
            .expect("HTTP client builds")
    })
}

/// Apple Music's and Spotify's web players, APIs and clips, Deezer's search
/// and Tidal's API and clips, for animated artwork. Exact hosts, as nothing
/// else on those domains is needed.
const MOTION_HOSTS: &[&str] = &[
    "music.apple.com",
    "amp-api.music.apple.com",
    "mvod.itunes.apple.com",
    "open.spotify.com",
    "open.spotifycdn.com",
    "api-partner.spotify.com",
    "spclient.wg.spotify.com",
    "canvaz.scdn.co",
    "api.deezer.com",
    "api.tidal.com",
    "resources.tidal.com",
];

/// HTTPS on exactly one of `hosts`, with no userinfo or custom port.
fn on_host(url: &Url, hosts: &[&str]) -> bool {
    plain_https_host(url).is_some_and(|host| hosts.contains(&host))
}

/// Every URL from Apple's, Spotify's and Tidal's answers is checked with this.
pub fn motion_allowed(url: &Url) -> bool {
    on_host(url, MOTION_HOSTS)
}

/// For sites besides YouTube: read timeouts rather than a whole one, as
/// their answers stream in or run to megabytes, and redirects kept to `hosts`.
pub fn site_client(
    user_agent: &str,
    connect: Duration,
    read: Duration,
    hosts: &'static [&'static str],
) -> reqwest::Client {
    proxied(pooled(reqwest::Client::builder()))
        .http2_adaptive_window(true)
        .user_agent(user_agent)
        .connect_timeout(connect)
        .read_timeout(read)
        .redirect(redirects_if(move |url| on_host(url, hosts)))
        .build()
        .expect("HTTP client builds")
}

/// For animated artwork, whose scripts and clips run to megabytes.
/// Redirects are checked in `send_unless_busy` so custom headers never cross hosts.
pub fn motion_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        proxied(pooled(reqwest::Client::builder()))
            .http2_adaptive_window(true)
            .user_agent(crate::streams::premium::WEB_USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(20))
            .redirect(redirect::Policy::none())
            .build()
            .expect("HTTP client builds")
    })
}

/// Lyrics sites besides YouTube. Exact hosts, as nothing else on those
/// domains is needed.
const LYRICS_HOSTS: &[&str] = &[
    crate::api::lyrics::hub::HOST,
    LRC_RED_HOST,
    LRCLIB_HOST,
    NETEASE_HOST,
    KUGOU_SEARCH_HOST,
    KUGOU_LYRIC_HOST,
];
pub const LRC_RED_HOST: &str = "lrc.red";
pub const LRCLIB_HOST: &str = "lrclib.net";
pub const NETEASE_HOST: &str = "music.163.com";
pub const KUGOU_SEARCH_HOST: &str = "mobileservice.kugou.com";
pub const KUGOU_LYRIC_HOST: &str = "krcs.kugou.com";

/// For lyrics sites, whose hub answer streams in site by site; short, as
/// lyrics wait on them. Redirects are checked in `send_unless_busy`.
pub fn lyrics_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        proxied(pooled(reqwest::Client::builder()))
            .http2_adaptive_window(true)
            // LRCLIB asks clients to name themselves.
            .user_agent(concat!("Lily/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(4))
            .read_timeout(Duration::from_secs(4))
            .redirect(redirect::Policy::none())
            .build()
            .expect("HTTP client builds")
    })
}

/// Better Lyrics' translation service, and Google's keyless one after it.
/// Exact hosts, as nothing else on those domains is needed.
const TRANSLATE_HOSTS: &[&str] = &[
    "unison.betterlyrics.org",
    "translate.googleapis.com",
    "clients5.google.com",
];

/// For translating lyrics, asked only once the user turns it on.
pub fn translate_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        site_client(
            concat!("Lily/", env!("CARGO_PKG_VERSION")),
            Duration::from_secs(5),
            Duration::from_secs(10),
            TRANSLATE_HOSTS,
        )
    })
}

/// SponsorBlock's skip-segment API, exact host only.
const SPONSORBLOCK_HOSTS: &[&str] = &["sponsor.ajay.app"];

/// For SponsorBlock, asked ahead of play for music videos and episodes.
pub fn sponsorblock_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        site_client(
            concat!("Lily/", env!("CARGO_PKG_VERSION")),
            Duration::from_secs(5),
            Duration::from_secs(10),
            SPONSORBLOCK_HOSTS,
        )
    })
}

/// Fixed release prefix and signed asset host for the Automix models.
const BEAT_MODEL_RELEASE: &str = "/Visxoz/lily/releases/download/models-v1/";
const BEAT_MODEL_ASSET_HOST: &str = "release-assets.githubusercontent.com";

/// Whether `url` points at the pinned Automix models release on github.com.
pub fn is_beat_model_release(url: &Url) -> bool {
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Some(file) = url.path().strip_prefix(BEAT_MODEL_RELEASE) else {
        return false;
    };
    !file.is_empty() && file != "." && !file.contains("..") && !file.contains(['/', '\\', '%'])
}

/// One hop only, from the pinned release to GitHub's signed asset host.
pub fn may_redirect_beat_model(from: &Url, to: &Url) -> bool {
    is_beat_model_release(from)
        && to.scheme() == "https"
        && to.host_str() == Some(BEAT_MODEL_ASSET_HOST)
        && to.port().is_none()
        && to.username().is_empty()
        && to.password().is_none()
}

/// For the beat model weights: one redirect hop to GitHub's asset host only.
pub fn beat_model_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        proxied(pooled(reqwest::Client::builder()))
            .user_agent(concat!("Lily/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .no_gzip()
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() != 1 {
                    attempt.error("too many redirects")
                } else if may_redirect_beat_model(&attempt.previous()[0], attempt.url()) {
                    attempt.follow()
                } else {
                    let origin = attempt.url().origin().ascii_serialization();
                    attempt.error(format!("blocked a redirect to {origin}"))
                }
            }))
            .build()
            .expect("beat model HTTP client builds")
    })
}

/// A busy answer without `Retry-After` seconds holds its host this long.
const BUSY_HOLD: Duration = Duration::from_secs(60);
/// So a wrong `Retry-After` can't silence a site for long.
const LONGEST_HOLD: Duration = Duration::from_secs(5 * 60);

/// Lyrics and motion hosts that answered busy, and until when; at most one
/// entry per allowed host.
static HOLDS: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn holds() -> MutexGuard<'static, Vec<(String, Instant)>> {
    HOLDS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn held_at(holds: &[(String, Instant)], host: &str, at: Instant) -> bool {
    holds.iter().any(|(h, until)| h == host && *until > at)
}

pub fn held(host: &str) -> bool {
    held_since(host, Instant::now())
}

/// Whether a hold on `host` lasted past `at`, so a fetch begun then may have
/// been refused.
pub fn held_since(host: &str, at: Instant) -> bool {
    held_at(&holds(), host, at)
}

/// Never shortens a longer hold.
fn hold(holds: &mut Vec<(String, Instant)>, host: &str, until: Instant) {
    match holds.iter_mut().find(|(h, _)| h == host) {
        Some((_, kept)) => *kept = (*kept).max(until),
        None => holds.push((host.to_owned(), until)),
    }
}

/// Parses `Retry-After` as delta-seconds or an RFC 7231 IMF-fixdate relative to `now`.
fn parse_retry_after_at(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let target = parse_http_date(trimmed)?;
    let now_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target.saturating_sub(now_secs)))
}

pub(crate) fn parse_retry_after(value: &reqwest::header::HeaderValue) -> Option<Duration> {
    parse_retry_after_at(value.to_str().ok()?, SystemTime::now())
}

/// Parses an RFC 7231 IMF-fixdate (e.g. `Wed, 21 Oct 2015 07:28:00 GMT`) into UTC Unix seconds.
fn parse_http_date(raw: &str) -> Option<u64> {
    let rest = raw.strip_suffix(" GMT")?;
    let (_, date_time) = rest.split_once(", ")?;
    let mut parts = date_time.split_ascii_whitespace();
    let day: u8 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => time::Month::January,
        "Feb" => time::Month::February,
        "Mar" => time::Month::March,
        "Apr" => time::Month::April,
        "May" => time::Month::May,
        "Jun" => time::Month::June,
        "Jul" => time::Month::July,
        "Aug" => time::Month::August,
        "Sep" => time::Month::September,
        "Oct" => time::Month::October,
        "Nov" => time::Month::November,
        "Dec" => time::Month::December,
        _ => return None,
    };
    let year: i32 = parts.next()?.parse().ok()?;
    let hms = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut hms_parts = hms.split(':');
    let hour: u8 = hms_parts.next()?.parse().ok()?;
    let min: u8 = hms_parts.next()?.parse().ok()?;
    let sec: u8 = hms_parts.next()?.parse().ok()?;
    if hms_parts.next().is_some() {
        return None;
    }
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    let clock = time::Time::from_hms(hour, min, sec).ok()?;
    u64::try_from(
        time::PrimitiveDateTime::new(date, clock)
            .assume_utc()
            .unix_timestamp(),
    )
    .ok()
}

/// Holds 429 using `Retry-After` or `BUSY_HOLD`; holds 503 only when `Retry-After` is present.
fn hold_after_at(
    status: reqwest::StatusCode,
    retry_after: Option<&reqwest::header::HeaderValue>,
    now: SystemTime,
) -> Option<Duration> {
    use reqwest::StatusCode;
    let asked = retry_after.and_then(|v| parse_retry_after_at(v.to_str().ok()?, now));
    match status {
        StatusCode::TOO_MANY_REQUESTS => Some(asked.unwrap_or(BUSY_HOLD).min(LONGEST_HOLD)),
        StatusCode::SERVICE_UNAVAILABLE => asked.map(|wait| wait.min(LONGEST_HOLD)),
        _ => None,
    }
}

fn hold_after(
    status: reqwest::StatusCode,
    retry_after: Option<&reqwest::header::HeaderValue>,
) -> Option<Duration> {
    hold_after_at(status, retry_after, SystemTime::now())
}

/// Keeps only safe content-negotiation headers when a redirect changes host.
fn strip_cross_host_headers(headers: &mut reqwest::header::HeaderMap) {
    use reqwest::header;
    headers.retain(|name, _| {
        matches!(
            *name,
            header::ACCEPT
                | header::ACCEPT_ENCODING
                | header::ACCEPT_LANGUAGE
                | header::RANGE
                | header::USER_AGENT
        )
    });
}

fn has_credential_headers(headers: &reqwest::header::HeaderMap) -> bool {
    headers.keys().any(|name| {
        let s = name.as_str();
        s == "authorization"
            || s == "cookie"
            || s == "x-tidal-token"
            || s == "x-goog-visitor-id"
            || s == "client-token"
    })
}

fn allowed_redirect_for(initial: &Url) -> fn(&Url, Option<&str>) -> bool {
    if on_host(initial, MOTION_HOSTS) {
        |u, _| on_host(u, MOTION_HOSTS)
    } else if on_host(initial, LYRICS_HOSTS) {
        |u, _| on_host(u, LYRICS_HOSTS)
    } else if on_host(initial, SPONSORBLOCK_HOSTS) {
        |u, _| on_host(u, SPONSORBLOCK_HOSTS)
    } else if on_host(initial, TRANSLATE_HOSTS) {
        |u, _| on_host(u, TRANSLATE_HOSTS)
    } else if within(initial, ALLOWED_DOMAINS) {
        |u, _| within(u, ALLOWED_DOMAINS)
    } else {
        |u, origin| u.scheme() == "https" && u.host_str().is_some() && u.host_str() == origin
    }
}

/// Sends unless the host is held, following allowlisted redirects and stripping custom
/// headers on cross-host hops. Errors leave out the URL, as some carry tokens.
pub async fn send_unless_busy(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, String> {
    let (client, req) = request.build_split();
    let mut current = req.map_err(|e| e.without_url().to_string())?;
    let allow_hop = allowed_redirect_for(current.url());
    let initial_host = current.url().host_str().map(str::to_owned);
    for hops in 0..=MAX_REDIRECTS {
        let host = current.url().host_str().unwrap_or_default().to_owned();
        if held(&host) {
            return Err(tr_noop!("the site is busy, so left alone a while").to_owned());
        }
        let method = current.method().clone();
        let headers = current.headers().clone();
        let had_body = current.body().is_some();
        let prev_url = current.url().clone();

        let response = client
            .execute(current)
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status();
        let retry_after = response.headers().get(reqwest::header::RETRY_AFTER);
        if let Some(wait) = hold_after(status, retry_after) {
            hold(&mut holds(), &host, Instant::now() + wait);
            log::info!("{host} is busy, so left alone for {} s", wait.as_secs());
        }
        if !status.is_redirection() {
            return Ok(response);
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
        else {
            return Ok(response);
        };
        if hops >= MAX_REDIRECTS {
            return Err("too many redirects".to_owned());
        }
        let next_url = prev_url
            .join(location)
            .map_err(|_| "blocked an invalid redirect".to_owned())?;
        if !allow_hop(&next_url, initial_host.as_deref()) {
            let origin = next_url.origin().ascii_serialization();
            return Err(format!("blocked a redirect to {origin}"));
        }
        let cross_host = !prev_url
            .host_str()
            .zip(next_url.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
        let mut next_headers = headers;
        let next_method = if matches!(
            status,
            reqwest::StatusCode::MOVED_PERMANENTLY
                | reqwest::StatusCode::FOUND
                | reqwest::StatusCode::SEE_OTHER
        ) && method != reqwest::Method::HEAD
        {
            reqwest::Method::GET
        } else {
            method.clone()
        };
        if cross_host {
            if had_body
                || !matches!(method, reqwest::Method::GET | reqwest::Method::HEAD)
                || has_credential_headers(&next_headers)
            {
                let origin = next_url.origin().ascii_serialization();
                return Err(format!("blocked a cross-host redirect to {origin}"));
            }
            strip_cross_host_headers(&mut next_headers);
        } else if had_body {
            // Re-sending a streamed body on redirect isn't supported.
            return Ok(response);
        }
        let mut next_req = reqwest::Request::new(next_method, next_url);
        *next_req.headers_mut() = next_headers;
        current = next_req;
    }
    Err("too many redirects".to_owned())
}

/// Where the AI music list and AutoEq's corrections are kept.
const GITHUB_HOSTS: &[&str] = &["raw.githubusercontent.com"];

/// Whether `url` is one of Google's BotGuard interpreter scripts.
pub fn is_botguard_script(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("www.google.com")
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .path()
            .strip_prefix("/js/th/")
            .and_then(|rest| rest.strip_suffix(".js"))
            .is_some_and(|id| {
                (20..=256).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
}

/// Fetches a BotGuard script from `www.google.com/js/th/`, with no redirects.
pub async fn botguard_script(
    url: &Url,
    user_agent: &str,
    limit: usize,
) -> Result<String, FetchError> {
    if !is_botguard_script(url) {
        return Err(FetchError::from("unexpected BotGuard script URL"));
    }
    // Short-lived client so rare BotGuard script downloads don't pin an idle pool forever.
    let client = proxied(pooled(reqwest::Client::builder()))
        .timeout(Duration::from_secs(15))
        .redirect(redirect::Policy::none())
        .build()
        .expect("HTTP client builds");
    let response = client
        .get(url.clone())
        .header(reqwest::header::USER_AGENT, user_agent)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(FetchError::from)?;
    read_text(response, limit).await
}

/// Replaces or appends `name=raw_value` on a raw URL without re-encoding signed params.
pub fn set_raw_query_param(url: &str, name: &str, raw_value: &str) -> String {
    let (without_frag, frag) = match url.split_once('#') {
        Some((before, after)) => (before, Some(after)),
        None => (url, None),
    };
    let mut out = String::with_capacity(url.len() + name.len() + raw_value.len() + 2);
    match without_frag.split_once('?') {
        Some((base, query)) => {
            out.push_str(base);
            out.push('?');
            let mut first = true;
            for part in query.split('&') {
                if part.is_empty() {
                    continue;
                }
                let key = part.split_once('=').map_or(part, |(k, _)| k);
                if key == name {
                    continue;
                }
                if !first {
                    out.push('&');
                }
                out.push_str(part);
                first = false;
            }
            if !first {
                out.push('&');
            }
        }
        None => {
            out.push_str(without_frag);
            out.push('?');
        }
    }
    out.push_str(name);
    out.push('=');
    out.push_str(raw_value);
    if let Some(frag) = frag {
        out.push('#');
        out.push_str(frag);
    }
    out
}

/// Percent-encodes everything outside RFC 3986 unreserved characters.
pub fn percent_encode(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0xf) as usize] as char);
        }
    }
    out
}

/// Decodes `%XX` escapes, leaving `+` as it is.
pub fn percent_decode(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

pub fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Shared client for `raw.githubusercontent.com` community lists and profiles.
pub fn github_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        site_client(
            crate::scrobbling::USER_AGENT,
            Duration::from_secs(10),
            Duration::from_secs(10),
            GITHUB_HOSTS,
        )
    })
}

/// A file from `GITHUB_HOSTS`, refused past `limit` bytes. Errors leave out
/// the URL.
pub async fn github_file(url: impl reqwest::IntoUrl, limit: usize) -> Result<Vec<u8>, String> {
    let response = (github_client().get(url).send().await)
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.without_url().to_string())?;
    body(response, limit).await
}

/// Why an HTTP fetch failed; `offline` when no HTTP answer arrived, `lasting`
/// when YouTube refused a song for good.
#[derive(Debug, Clone)]
pub struct FetchError {
    pub message: String,
    pub offline: bool,
    pub lasting: bool,
}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        let offline = is_offline(&error);
        Self {
            message: error.without_url().to_string(),
            offline,
            lasting: false,
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<String> for FetchError {
    fn from(message: String) -> Self {
        Self {
            message,
            offline: false,
            lasting: false,
        }
    }
}

impl From<&str> for FetchError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl FetchError {
    /// What the user is shown: reqwest's words for a dropped connection mean
    /// little, so those read in the language shown; the rest stay English.
    pub fn text(&self) -> &str {
        if self.offline {
            tr!("No internet connection")
        } else {
            &self.message
        }
    }
}

impl From<FetchError> for String {
    fn from(error: FetchError) -> Self {
        error.text().to_owned()
    }
}

/// Whether a reqwest error means no HTTP answer arrived, excluding blocked
/// redirects and malformed requests.
fn is_offline(error: &reqwest::Error) -> bool {
    error.status().is_none() && !error.is_redirect() && !error.is_builder()
}

/// Sends `request` and reads its answer as text, failing on an error status.
/// Errors start with `what` and leave out the URL, as premium.log keeps none.
pub async fn text(request: reqwest::RequestBuilder, what: &str) -> Result<String, FetchError> {
    let fail = |error: FetchError| FetchError {
        message: format!("{what}: {error}"),
        ..error
    };
    let response = request
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| fail(e.into()))?;
    // Roomy for the ~3 MB player JS.
    read_text(response, 16 << 20).await.map_err(fail)
}

/// A response's body as text, refused past `limit` bytes.
pub async fn read_text(response: reqwest::Response, limit: usize) -> Result<String, FetchError> {
    let bytes = fetch_body(response, limit).await?;
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// A response's body, refused past `limit` bytes so a hostile answer can't
/// fill the memory.
pub async fn body(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    fetch_body(response, limit).await.map_err(|e| e.message)
}

// `body`, keeping reqwest's offline flag.
async fn fetch_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, FetchError> {
    let too_large = || FetchError::from(tr_noop!("the answer was far too large"));
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(too_large());
    }
    let expected = response.content_length().unwrap_or(0).min(limit as u64) as usize;
    let Some(first) = response.chunk().await? else {
        return Ok(Vec::new());
    };
    if first.len() > limit {
        return Err(too_large());
    }
    let Some(second) = response.chunk().await? else {
        return Ok(Vec::from(first));
    };
    let mut total = first
        .len()
        .checked_add(second.len())
        .filter(|&n| n <= limit)
        .ok_or_else(too_large)?;
    let cap = if expected > 0 {
        expected.max(total)
    } else {
        total.max(16 * 1024).min(limit)
    };
    let mut bytes = Vec::with_capacity(cap);
    bytes.extend_from_slice(&first);
    bytes.extend_from_slice(&second);
    while let Some(chunk) = response.chunk().await? {
        total = total
            .checked_add(chunk.len())
            .filter(|&n| n <= limit)
            .ok_or_else(too_large)?;
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Hands `take` the body a chunk at a time, failing past `limit` bytes; one
/// said to be larger isn't downloaded at all.
pub async fn each_chunk(
    response: reqwest::Response,
    limit: usize,
    mut take: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    read_chunks(response, limit, |chunk| {
        take(chunk).map_err(FetchError::from)
    })
    .await
    .map_err(|e| e.message)
}

// `each_chunk`, keeping reqwest's offline flag.
async fn read_chunks(
    mut response: reqwest::Response,
    limit: usize,
    mut take: impl FnMut(&[u8]) -> Result<(), FetchError>,
) -> Result<(), FetchError> {
    let too_large = || FetchError::from(tr_noop!("the answer was far too large"));
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(too_large());
    }
    let mut total = 0;
    while let Some(chunk) = response.chunk().await? {
        total += chunk.len();
        if total > limit {
            return Err(too_large());
        }
        take(&chunk)?;
    }
    Ok(())
}

/// Answer from `conditional_get`: either unchanged (HTTP 304) or fresh bytes.
pub enum ConditionalReply {
    NotModified {
        etag: Option<String>,
    },
    Modified {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

/// Sends `request` with `If-None-Match` when `etag` is valid, handling 304 and capping the body.
pub async fn conditional_get(
    mut request: reqwest::RequestBuilder,
    etag: Option<&str>,
    limit: usize,
) -> Result<ConditionalReply, FetchError> {
    if let Some(tag) = etag.filter(|e| crate::settings::etag_is_valid(e)) {
        request = request.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    let response = request.send().await.map_err(FetchError::from)?;
    let reply_etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|e| crate::settings::etag_is_valid(e))
        .map(str::to_owned);
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ConditionalReply::NotModified { etag: reply_etag });
    }
    let response = response.error_for_status().map_err(FetchError::from)?;
    let bytes = fetch_body(response, limit).await?;
    Ok(ConditionalReply::Modified {
        bytes,
        etag: reply_etag,
    })
}

/// Gzip-compresses JSON payloads when doing so saves bytes past the header overhead.
pub fn gzip_body(raw: &[u8]) -> Option<Vec<u8>> {
    const MIN_BYTES: usize = 512;
    const HEADER_OVERHEAD: usize = 24;
    const MAX_BYTES: usize = 64 << 20;
    if raw.len() < MIN_BYTES || raw.len() > MAX_BYTES {
        return None;
    }
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(
        Vec::with_capacity(raw.len() / 2),
        flate2::Compression::default(),
    );
    enc.write_all(raw).ok()?;
    let compressed = enc.finish().ok()?;
    (compressed.len() + HEADER_OVERHEAD < raw.len()).then_some(compressed)
}

static RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

// Registers the shared Tokio runtime handle so sync HTTP callers reuse it.
pub fn set_runtime(handle: tokio::runtime::Handle) {
    let _ = RUNTIME.set(handle);
}

// Exposes the registered Tokio runtime handle without starting a fallback runtime.
pub fn runtime() -> Option<&'static tokio::runtime::Handle> {
    RUNTIME.get()
}

// Picks the shared runtime, any current Tokio handle, or a 1-worker fallback for tests.
fn runtime_handle() -> tokio::runtime::Handle {
    if let Some(handle) = RUNTIME.get() {
        return handle.clone();
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return handle;
    }
    static FALLBACK: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    FALLBACK
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("fallback Tokio runtime starts")
        })
        .handle()
        .clone()
}

// Drives an async future on the shared runtime or fallback during tests.
#[cfg(test)]
pub fn block_on<F: Future>(fut: F) -> F::Output {
    runtime_handle().block_on(fut)
}

// Spawns a future onto `rt` before blocking so runtime shutdown yields JoinError cleanly.
fn run_on<F>(rt: &tokio::runtime::Handle, fut: F) -> Result<F::Output, tokio::task::JoinError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let task = rt.spawn(fut);
    rt.block_on(task)
}

fn run_on_runtime<F>(fut: F) -> Result<F::Output, tokio::task::JoinError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    run_on(&runtime_handle(), fut)
}

// Not `Interrupted`, which std's `read_to_end` retries forever.
fn runtime_stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "HTTP runtime stopped")
}

// Also never `Interrupted`, so cancelled sync reads bail out immediately.
fn request_cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "request cancelled")
}

// Makes a status-less reqwest error without touching Tokio when stopped or cancelled.
fn io_reqwest_error(err: io::Error) -> reqwest::Error {
    struct ErrorBody(Option<io::Error>);

    impl http_body::Body for ErrorBody {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
            match self.0.take() {
                Some(err) => std::task::Poll::Ready(Some(Err(err))),
                None => std::task::Poll::Ready(None),
            }
        }
    }

    let resp = reqwest::Response::from(::http::Response::new(reqwest::Body::wrap(ErrorBody(
        Some(err),
    ))));
    let mut fut = std::pin::pin!(resp.bytes());
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(Err(err)) => err,
        _ => unreachable!("ErrorBody fails on its first poll"),
    }
}

fn runtime_stopped_error() -> reqwest::Error {
    io_reqwest_error(runtime_stopped())
}

fn request_cancelled_error() -> reqwest::Error {
    io_reqwest_error(request_cancelled())
}

#[derive(Debug)]
enum SyncBody {
    Ready(reqwest::Response),
    Streaming(tokio::sync::mpsc::Receiver<io::Result<Option<Bytes>>>),
    Done,
    // A body error stays, so a cut-short body never reads as complete on a later read.
    Failed,
    Stopped,
}

// Resolves once `cancel` fires, or never without one.
async fn cancel_fired(cancel: Option<&crate::streams::sabr::Cancel>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

// Sync wrapper over an async `reqwest::Response` pipelining chunks from one background Tokio task.
#[derive(Debug)]
pub struct SyncResponse {
    body: SyncBody,
    chunk: Bytes,
    cancel: Option<Arc<crate::streams::sabr::Cancel>>,
}

impl SyncResponse {
    pub fn new(inner: reqwest::Response) -> Self {
        Self {
            body: SyncBody::Ready(inner),
            chunk: Bytes::new(),
            cancel: None,
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
    }

    fn response(&self) -> Option<&reqwest::Response> {
        match &self.body {
            SyncBody::Ready(resp) => Some(resp),
            _ => None,
        }
    }

    pub fn status(&self) -> reqwest::StatusCode {
        self.response().map_or(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::Response::status,
        )
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        static EMPTY: OnceLock<reqwest::header::HeaderMap> = OnceLock::new();
        self.response().map_or_else(
            || EMPTY.get_or_init(reqwest::header::HeaderMap::new),
            reqwest::Response::headers,
        )
    }

    pub fn content_length(&self) -> Option<u64> {
        self.response().and_then(reqwest::Response::content_length)
    }

    pub fn url(&self) -> &Url {
        static EMPTY: OnceLock<Url> = OnceLock::new();
        self.response().map_or_else(
            || {
                EMPTY.get_or_init(|| {
                    Url::parse("http://no.url.provided.local").expect("fallback URL parses")
                })
            },
            reqwest::Response::url,
        )
    }

    pub fn error_for_status(self) -> Result<Self, reqwest::Error> {
        match self.body {
            SyncBody::Ready(inner) => inner.error_for_status().map(|inner| Self {
                body: SyncBody::Ready(inner),
                chunk: self.chunk,
                cancel: self.cancel,
            }),
            _ => Err(runtime_stopped_error()),
        }
    }

    #[cfg(test)]
    pub fn bytes(mut self) -> Result<Bytes, reqwest::Error> {
        if self.is_cancelled() {
            return Err(request_cancelled_error());
        }
        let SyncBody::Ready(inner) = std::mem::replace(&mut self.body, SyncBody::Stopped) else {
            return Err(runtime_stopped_error());
        };
        let cancel = self.cancel.take();
        match run_on_runtime(async move {
            tokio::select! {
                biased;
                () = cancel_fired(cancel.as_deref()) => Err(request_cancelled_error()),
                res = inner.bytes() => res,
            }
        }) {
            Ok(res) => res,
            Err(_) => Err(runtime_stopped_error()),
        }
    }
}

impl Read for SyncResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.is_cancelled() {
            self.body = SyncBody::Failed;
            self.chunk = Bytes::new();
            return Err(request_cancelled());
        }
        while self.chunk.is_empty() {
            if matches!(self.body, SyncBody::Ready(_)) {
                let SyncBody::Ready(mut resp) =
                    std::mem::replace(&mut self.body, SyncBody::Stopped)
                else {
                    unreachable!();
                };
                let cancel = self.cancel.clone();
                let (tx, rx) = tokio::sync::mpsc::channel(4);
                runtime_handle().spawn(async move {
                    loop {
                        let next = tokio::select! {
                            biased;
                            () = cancel_fired(cancel.as_deref()) => {
                                let _ = tx.send(Err(request_cancelled())).await;
                                break;
                            }
                            () = tx.closed() => break,
                            res = resp.chunk() => res,
                        };
                        match next {
                            Ok(Some(chunk)) => {
                                if chunk.is_empty() {
                                    continue;
                                }
                                if tx.send(Ok(Some(chunk))).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {
                                let _ = tx.send(Ok(None)).await;
                                break;
                            }
                            Err(e) => {
                                let _ = tx.send(Err(io::Error::other(e.without_url()))).await;
                                break;
                            }
                        }
                    }
                });
                self.body = SyncBody::Streaming(rx);
            }
            match &mut self.body {
                SyncBody::Streaming(rx) => match rx.blocking_recv() {
                    Some(Ok(Some(chunk))) => self.chunk = chunk,
                    Some(Ok(None)) => {
                        self.body = SyncBody::Done;
                        return Ok(0);
                    }
                    Some(Err(e)) => {
                        self.body = SyncBody::Failed;
                        return Err(e);
                    }
                    None => {
                        self.body = SyncBody::Stopped;
                        return Err(runtime_stopped());
                    }
                },
                SyncBody::Done => return Ok(0),
                SyncBody::Failed => return Err(io::Error::other("response body failed")),
                SyncBody::Stopped => return Err(runtime_stopped()),
                SyncBody::Ready(_) => unreachable!(),
            }
        }
        let n = self.chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&self.chunk[..n]);
        if n == self.chunk.len() {
            self.chunk = Bytes::new();
        } else {
            self.chunk.advance(n);
        }
        Ok(n)
    }
}

// Sends a request on a spawned Tokio task so runtime shutdown fails cleanly without panicking.
pub fn send_sync(req: reqwest::RequestBuilder) -> Result<SyncResponse, reqwest::Error> {
    match run_on_runtime(async move { req.send().await }) {
        Ok(res) => res.map(SyncResponse::new),
        Err(_) => Err(runtime_stopped_error()),
    }
}

/// Sends a request on the shared Tokio runtime, aborting both the send and any subsequent
/// `SyncResponse` body reads promptly once `cancel` fires.
pub fn send_sync_cancel(
    req: reqwest::RequestBuilder,
    cancel: Arc<crate::streams::sabr::Cancel>,
) -> Result<SyncResponse, reqwest::Error> {
    if cancel.is_cancelled() {
        return Err(request_cancelled_error());
    }
    let cancel_send = Arc::clone(&cancel);
    match run_on_runtime(async move {
        tokio::select! {
            biased;
            () = cancel_send.cancelled() => Err(request_cancelled_error()),
            res = req.send() => res,
        }
    }) {
        Ok(res) => res.map(|resp| SyncResponse {
            body: SyncBody::Ready(resp),
            chunk: Bytes::new(),
            cancel: Some(cancel),
        }),
        Err(_) => Err(runtime_stopped_error()),
    }
}

// Shared base builder for audio download and upload clients with TCP keepalive.
fn stream_client_builder(connect_timeout: Duration) -> reqwest::ClientBuilder {
    proxied(pooled(reqwest::Client::builder()))
        .tcp_keepalive(TCP_KEEP_ALIVE_EVERY)
        .connect_timeout(connect_timeout)
}

// Shared builder for ranged audio clients with gzip off so wire offsets stay exact.
fn audio_client_builder(policy: redirect::Policy) -> reqwest::ClientBuilder {
    // Leave an unresponsive host quickly while still allowing room for a slow proxy.
    stream_client_builder(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .no_gzip()
        .redirect(policy)
}

// Client for audio downloads and covers with gzip off so byte ranges match wire bytes.
pub fn blocking_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        audio_client_builder(redirects(ALLOWED_DOMAINS))
            .build()
            .expect("HTTP client builds")
    })
}

// Client with redirects off so ranged and SABR fetches check googlevideo.com hops manually.
pub fn googlevideo_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        audio_client_builder(redirect::Policy::none())
            .http2_adaptive_window(true)
            .build()
            .expect("googlevideo HTTP client builds")
    })
}

// Short-lived client for resumable song uploads with youtube.com redirects and no overall timeout.
pub fn upload_client() -> reqwest::Client {
    stream_client_builder(Duration::from_secs(30))
        .redirect(redirects(&["youtube.com"]))
        .build()
        .expect("upload HTTP client builds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_youtube_hosts_over_https() {
        assert!(allowed("https://music.youtube.com/youtubei/v1/player"));
        assert!(allowed("https://www.youtube.com/s/player/abc/base.js"));
        assert!(allowed(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?x=1"
        ));
        assert!(allowed("https://i.ytimg.com/vi/x/hqdefault.jpg"));
        assert!(allowed("https://lh3.googleusercontent.com/abc=w120-h120"));
        assert!(allowed("https://yt3.ggpht.com/abc=s88"));
        assert!(allowed(
            "https://www.gstatic.com/youtube/media/ytm/images/pbg/liked-music-@576.png"
        ));
    }

    #[test]
    fn a_dropped_connection_shows_as_offline() {
        let error = |offline| FetchError {
            message: "error sending request".into(),
            offline,
            lasting: false,
        };
        assert_eq!(String::from(error(true)), "No internet connection");
        assert_eq!(String::from(error(false)), "error sending request");
        assert_eq!(error(true).to_string(), "error sending request");
    }

    #[test]
    fn lyrics_keep_to_their_sites() {
        let allowed = |url: &str| on_host(&Url::parse(url).unwrap(), LYRICS_HOSTS);
        assert!(allowed("https://lrclib.net/api/get"));
        assert!(allowed("https://lyrics.api.dacubeking.com/v2/lyrics"));
        assert!(allowed("https://music.163.com/api/song/lyric?id=1"));
        assert!(!allowed("http://lrclib.net/"), "plain HTTP");
        assert!(
            !allowed("http://music.163.com/api/song/lyric?id=1"),
            "plain HTTP"
        );
        assert!(!allowed("https://sub.music.163.com/api/song/lyric?id=1"));
        assert!(!allowed("https://music.163.com.evil.com/"));
        assert!(!allowed("https://kugou.com/"));
        assert!(!allowed("https://lrc.red.evil.com/"));
    }

    #[test]
    fn translations_keep_to_their_services() {
        let allowed = |url: &str| on_host(&Url::parse(url).unwrap(), TRANSLATE_HOSTS);
        assert!(allowed("https://unison.betterlyrics.org/translate"));
        assert!(allowed(
            "https://translate.googleapis.com/translate_a/single"
        ));
        assert!(allowed("https://clients5.google.com/translate_a/t"));
        assert!(!allowed("http://translate.googleapis.com/"), "plain HTTP");
        assert!(!allowed("https://translate.google.com/"));
        assert!(!allowed("https://betterlyrics.org/"));
    }

    #[test]
    fn sponsorblock_keeps_to_its_host() {
        let allowed = |url: &str| on_host(&Url::parse(url).unwrap(), SPONSORBLOCK_HOSTS);
        assert!(allowed("https://sponsor.ajay.app/api/skipSegments/abcd"));
        assert!(!allowed("http://sponsor.ajay.app/api/skipSegments/abcd"));
        assert!(!allowed("https://sub.sponsor.ajay.app/"));
        assert!(!allowed("https://sponsor.ajay.app.evil.com/"));
    }

    #[test]
    fn upload_hosts_stay_strictly_on_youtube_com() {
        let ok = |u: &str| within(&Url::parse(u).unwrap(), &["youtube.com"]);
        assert!(ok("https://upload.youtube.com/upload/usermusic/http"));
        assert!(ok("https://music.youtube.com/"));
        assert!(!ok("http://upload.youtube.com/upload"));
        assert!(!ok("https://rr1.googlevideo.com/upload"));
        assert!(!ok("https://lh3.googleusercontent.com/upload"));
    }

    #[test]
    fn holds_a_busy_host_as_long_as_it_asks_within_five_minutes() {
        use reqwest::{StatusCode, header::HeaderValue};
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let after = |status: u16, header: Option<&str>| {
            let header = header.map(|h| HeaderValue::from_str(h).unwrap());
            hold_after_at(StatusCode::from_u16(status).unwrap(), header.as_ref(), now)
        };
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(after(429, None), secs(60));
        assert_eq!(after(429, Some(" 30 ")), secs(30));
        assert_eq!(
            after(503, None),
            None,
            "503 without Retry-After is not held"
        );
        assert_eq!(after(503, Some("120")), secs(120));
        assert_eq!(after(429, Some("86400")), secs(300), "capped");
        assert_eq!(after(429, Some("0")), secs(0));
        // 1_700_000_000 is Tue, 14 Nov 2023 22:13:20 GMT; +45 s is 22:14:05 GMT.
        assert_eq!(
            after(503, Some("Tue, 14 Nov 2023 22:14:05 GMT")),
            secs(45),
            "parses HTTP-date Retry-After"
        );
        assert_eq!(
            after(503, Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            secs(0),
            "past HTTP-date clamps to zero"
        );
        assert_eq!(after(503, Some("nonsense")), None);
        assert_eq!(after(429, Some("-5")), secs(60));
        for status in [200, 404, 500] {
            assert_eq!(after(status, Some("30")), None, "{status}");
        }
    }

    #[test]
    fn a_hold_lapses_and_is_never_shortened() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut holds = Vec::new();
        hold(&mut holds, "busy.example", at(60));
        assert!(held_at(&holds, "busy.example", start));
        assert!(!held_at(&holds, "other.example", start));
        assert!(!held_at(&holds, "busy.example", at(60)), "lapsed");
        hold(&mut holds, "busy.example", at(10));
        assert!(held_at(&holds, "busy.example", at(59)), "kept the longer");
        hold(&mut holds, "busy.example", at(90));
        assert!(held_at(&holds, "busy.example", at(89)));
        assert_eq!(holds.len(), 1);
    }

    #[test]
    fn held_since_checks_active_holds_against_an_instant() {
        struct Clear(&'static str);
        impl Drop for Clear {
            fn drop(&mut self) {
                holds().retain(|(h, _)| h != self.0);
            }
        }
        let host = "held-since-test.invalid";
        let _clear = Clear(host);
        let start = Instant::now();
        let expiry = start + Duration::from_secs(60);
        hold(&mut holds(), host, expiry);
        assert!(held_since(host, start));
        assert!(held_since(host, start + Duration::from_secs(59)));
        assert!(!held_since(host, expiry));
        assert!(!held_since(host, expiry + Duration::from_secs(1)));
        assert!(!held_since("other-host.invalid", start));
    }

    #[test]
    fn blocks_everything_else() {
        assert!(!allowed("http://music.youtube.com/"), "plain HTTP");
        assert!(!allowed("https://youtube.com.evil.com/"));
        assert!(!allowed("https://evilyoutube.com/"));
        assert!(!allowed("https://example.com/image.jpg"));
        assert!(!allowed("https://accounts.google.com/"));
        assert!(!allowed("file:///C:/Windows/System32/calc.exe"));
        assert!(!allowed("not a url"));
        // Non-simple URLs fall back to Url::parse and preserve identical semantics.
        assert!(allowed("https://MUSIC.YOUTUBE.COM/youtubei/v1/browse"));
        assert!(allowed("https://music.youtube.com:443/youtubei/v1/browse"));
        assert!(!allowed("https://evil.com\\music.youtube.com/"));
        assert!(!allowed("https://music.youtube.com@evil.com/"));
        assert!(!allowed("https://music.youtube.com:80@evil.com/"));
        assert!(!allowed("https://user@music.youtube.com/"));
        assert!(!allowed("https://user:pass@music.youtube.com/"));
        assert!(!allowed("https://music.youtube.com:8443/"));
        assert!(allowed("https://youtube.com"));
        assert!(!on_host(
            &Url::parse("https://user@lrclib.net/api/get").unwrap(),
            LYRICS_HOSTS
        ));
        assert!(!on_host(
            &Url::parse("https://lrclib.net:8443/api/get").unwrap(),
            LYRICS_HOSTS
        ));
    }

    #[test]
    fn cross_host_redirect_strips_custom_and_sensitive_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::ACCEPT, "application/json".parse().unwrap());
        headers.insert(reqwest::header::RANGE, "bytes=0-10".parse().unwrap());
        headers.insert(
            reqwest::header::REFERER,
            "https://music.apple.com/".parse().unwrap(),
        );
        headers.insert(
            reqwest::header::ORIGIN,
            "https://music.apple.com".parse().unwrap(),
        );
        headers.insert("x-tidal-token", "secret".parse().unwrap());
        headers.insert("x-goog-visitor-id", "visitor".parse().unwrap());
        headers.insert(
            reqwest::header::AUTHORIZATION,
            "Bearer tok".parse().unwrap(),
        );
        assert!(has_credential_headers(&headers));
        strip_cross_host_headers(&mut headers);
        assert!(headers.contains_key(reqwest::header::ACCEPT));
        assert!(headers.contains_key(reqwest::header::RANGE));
        assert!(!headers.contains_key(reqwest::header::REFERER));
        assert!(!headers.contains_key(reqwest::header::ORIGIN));
        assert!(!headers.contains_key("x-tidal-token"));
        assert!(!headers.contains_key("x-goog-visitor-id"));
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
    }

    #[test]
    fn takes_proxy_addresses_with_a_host_and_port() {
        let address = |text| parse_proxy(text).map(|(url, _)| proxy_address(&url));
        assert_eq!(address("127.0.0.1:8080").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(
            address(" socks5h://user:secret@proxy.example:1080 ").unwrap(),
            "socks5h://proxy.example:1080",
            "no password shown"
        );
        assert_eq!(address("https://[::1]:3128").unwrap(), "https://[::1]:3128");
        assert_eq!(address("http://proxy").unwrap(), "http://proxy:80");
        assert!(address("ftp://proxy:21").is_err());
        assert!(address("socks5://proxy").is_err(), "no port to assume");
        assert!(address("http://:8080").is_err());
        assert!(address("not a proxy").is_err());
        assert_eq!(address("proxy.lan:3128/").unwrap(), "http://proxy.lan:3128");
        for typed in [
            "ftp:/bad",
            "proxy.lan",
            "proxy:0",
            "proxy:0x50",
            "proxy:99999",
        ] {
            assert!(address(typed).is_err(), "{typed}");
        }
        for typed in [
            "http://proxy:8080/path",
            "http://proxy:8080?a",
            "socks5://proxy:1080#a",
        ] {
            assert!(address(typed).is_err(), "{typed}");
        }
        assert!(address("socks5://prøxy.lan:1080").is_err(), "not a URI");
        assert!(
            address("http://user:pa#ss@proxy:8080")
                .unwrap_err()
                .contains("%23"),
            "says how to write a password's #"
        );
        assert!(address("http://user:pa%23ss@proxy:8080").is_ok());
        assert!(
            address(DIRECT).is_err(),
            "older versions fall back to Windows'"
        );
    }

    #[test]
    fn gives_webview2_the_proxy_without_its_password() {
        let flag = |text| proxy_server_flag(&parse_proxy(text).unwrap().0);
        assert_eq!(
            flag("socks5h://user:secret@127.0.0.1:1080"),
            "--proxy-server=socks5://127.0.0.1:1080"
        );
        assert_eq!(flag("10.0.0.1:3128"), "--proxy-server=http://10.0.0.1:3128");
    }

    #[test]
    fn allows_only_google_botguard_scripts() {
        let ok = |s: &str| is_botguard_script(&Url::parse(s).unwrap());
        let id = "aB3_4-5678901234567890";
        assert!(ok(&format!("https://www.google.com/js/th/{id}.js")));
        assert!(!ok(&format!("http://www.google.com/js/th/{id}.js")));
        assert!(!ok(&format!("https://google.com/js/th/{id}.js")));
        assert!(!ok(&format!(
            "https://www.google.com.evil.com/js/th/{id}.js"
        )));
        assert!(!ok(&format!("https://www.google.com:8443/js/th/{id}.js")));
        assert!(!ok(&format!("https://www.google.com/js/th/{id}.js?x=1")));
        assert!(!ok(&format!("https://www.google.com/js/th/{id}.js#x")));
        assert!(!ok("https://www.google.com/js/th/short.js"));
        assert!(!ok(&format!("https://www.google.com/js/th/sub/{id}.js")));
        assert!(!ok("https://www.google.com/search?q=test"));
        assert!(!allowed(&format!("https://www.google.com/js/th/{id}.js")));
    }

    #[test]
    fn opens_only_plain_web_links() {
        let browsable = |s: &str| browsable(&Url::parse(s).unwrap());
        assert!(browsable("https://www.last.fm/api/auth/?api_key=k&token=t"));
        assert!(browsable("http://example.com/a b?q=\"x\""), "escaped");
        assert!(!browsable("https://a\"b.com/"), "kept in the host");
        assert!(!browsable("file:///C:/Windows/System32/calc.exe"));
        assert!(!browsable("ms-settings:privacy"));
        assert!(!browsable("javascript:alert(1)"));
    }

    #[test]
    fn beat_model_allows_only_the_pinned_release() {
        let ok = |s: &str| is_beat_model_release(&Url::parse(s).unwrap());
        assert!(ok(
            "https://github.com/Visxoz/lily/releases/download/models-v1/lily-beat-v1.bin"
        ));
        assert!(ok(
            "https://github.com/Visxoz/lily/releases/download/models-v1/LilyEvents-fmn10-fp16-v1.weight.bin"
        ));
        assert!(ok(
            "https://github.com/Visxoz/lily/releases/download/models-v1/LilyVocals-umxhq-fp16-v1.weight.bin"
        ));
        for refused in [
            "http://github.com/Visxoz/lily/releases/download/models-v1/x",
            "https://github.com.example.com/Visxoz/lily/releases/download/models-v1/x",
            "https://www.github.com/Visxoz/lily/releases/download/models-v1/x",
            "https://github.com/Visxoz/Other/releases/download/models-v1/x",
            "https://github.com/Visxoz/Lily-ios/releases/download/models-v1/LilyEvents-fmn10-fp16-v1.weight.bin",
            "https://user@github.com/Visxoz/lily/releases/download/models-v1/LilyEvents-fmn10-fp16-v1.weight.bin",
            "https://github.com/Visxoz/lily/releases/latest/download/lily-beat-v1.bin",
            "https://github.com/Visxoz/lily/releases/download/models-v1/../v9/x",
            "https://github.com/Visxoz/lily/releases/download/models-v1/%2e%2e/v9/x",
            "https://github.com/Visxoz/lily/releases/download/models-v1/",
            "https://github.com:8443/Visxoz/lily/releases/download/models-v1/x",
        ] {
            assert!(!ok(refused), "{refused}");
        }
    }

    #[test]
    fn beat_model_redirects_one_hop_to_github_assets_only() {
        let release = Url::parse(
            "https://github.com/Visxoz/lily/releases/download/models-v1/lily-beat-v1.bin",
        )
        .unwrap();
        let assets = Url::parse(
            "https://release-assets.githubusercontent.com/github-production-release-asset/1?sig=x",
        )
        .unwrap();
        assert!(may_redirect_beat_model(&release, &assets));
        for refused in [
            "https://objects.githubusercontent.com/x",
            "https://raw.githubusercontent.com/x",
            "https://a.release-assets.githubusercontent.com/x",
            "https://release-assets.githubusercontent.com.example.com/x",
            "http://release-assets.githubusercontent.com/x",
            "https://release-assets.githubusercontent.com:8443/x",
        ] {
            assert!(
                !may_redirect_beat_model(&release, &Url::parse(refused).unwrap()),
                "{refused}"
            );
        }
        assert!(!may_redirect_beat_model(&assets, &assets), "no onward hop");
        assert!(!may_redirect_beat_model(
            &Url::parse("https://github.com/Visxoz/lily/releases/latest/download/x").unwrap(),
            &assets
        ));
    }

    #[test]
    fn sync_response_reads_in_partial_chunks_and_checks_status() {
        let raw = ::http::Response::builder()
            .status(200)
            .header("x-test", "ok")
            .body("hello world")
            .unwrap();
        let mut resp = SyncResponse::new(reqwest::Response::from(raw));
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers()["x-test"], "ok");
        assert_eq!(resp.content_length(), Some(11));
        assert!(!resp.url().as_str().is_empty());

        let mut buf = [0u8; 4];
        assert_eq!(resp.read(&mut []).unwrap(), 0);
        let mut out = Vec::new();
        loop {
            let n = resp.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out, b"hello world");

        let ok = SyncResponse::new(reqwest::Response::from(
            ::http::Response::builder()
                .status(200)
                .body("bytes")
                .unwrap(),
        ));
        assert_eq!(
            ok.error_for_status().unwrap().bytes().unwrap(),
            Bytes::from_static(b"bytes")
        );

        let err = SyncResponse::new(reqwest::Response::from(
            ::http::Response::builder().status(403).body("").unwrap(),
        ));
        assert_eq!(
            err.error_for_status().unwrap_err().status(),
            Some(reqwest::StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn run_on_shutdown_runtime_fails_without_panicking_and_builds_statusless_error() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        rt.shutdown_background();

        // Spawning a timer future on a stopped runtime must return Err rather than panic.
        assert!(
            run_on(&handle, async {
                tokio::time::sleep(Duration::from_secs(10)).await;
            })
            .is_err()
        );

        let err = runtime_stopped_error();
        assert_eq!(err.status(), None);
        assert!(!err.is_builder());

        // `read_to_end` would spin for ever on an `Interrupted` here.
        let mut stopped = SyncResponse {
            body: SyncBody::Stopped,
            chunk: Bytes::new(),
            cancel: None,
        };
        assert!(stopped.read_to_end(&mut Vec::new()).is_err());
        let mut failed = SyncResponse {
            body: SyncBody::Failed,
            chunk: Bytes::new(),
            cancel: None,
        };
        assert!(failed.read(&mut [0; 4]).is_err() && failed.read(&mut [0; 4]).is_err());

        // Fallback runtime drives real timers when called outside Tokio.
        block_on(async {
            tokio::time::sleep(Duration::from_millis(1)).await;
        });
    }

    /// Reads one request's head from a test TCP stream.
    async fn read_http_head(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading request headers");
            buf.extend_from_slice(&tmp[..n]);
        }
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn gzip_body_compresses_long_posts_only() {
        assert!(gzip_body(b"too short").is_none());
        let payload = format!(
            r#"{{"context":{{"client":{{"clientName":"WEB_REMIX","hl":"en"}}}},"continuation":"{}"}}"#,
            "4qmFsgI9EhhGRW11c2lj".repeat(32)
        );
        let compressed = gzip_body(payload.as_bytes()).expect("long InnerTube JSON compresses");
        let mut unpacked = String::new();
        flate2::read::GzDecoder::new(compressed.as_slice())
            .read_to_string(&mut unpacked)
            .unwrap();
        assert_eq!(unpacked, payload);
    }

    #[tokio::test]
    async fn conditional_get_sends_the_etag_and_reads_304_as_not_modified() {
        let body = "x".repeat(4096);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_clone = body.clone();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let head = read_http_head(&mut sock).await;
                let has_tag = head
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("if-none-match: \"v1\""));
                let resp = if has_tag {
                    b"HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n"
                        .to_vec()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_clone.len(),
                        body_clone
                    )
                    .into_bytes()
                };
                sock.write_all(&resp).await.unwrap();
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/item");
        let first = conditional_get(client.get(&url), None, 64 * 1024)
            .await
            .unwrap();
        let etag = match first {
            ConditionalReply::Modified { bytes, etag } => {
                assert_eq!(bytes, body.as_bytes());
                etag.expect("etag returned")
            }
            ConditionalReply::NotModified { .. } => panic!("unexpected 304 without etag"),
        };
        let second = conditional_get(client.get(&url), Some(&etag), 64 * 1024)
            .await
            .unwrap();
        assert!(matches!(second, ConditionalReply::NotModified { .. }));
        server.await.unwrap();
    }

    #[test]
    fn send_sync_cancel_aborts_inflight_send_and_streaming_read() {
        use crate::streams::sabr::Cancel;

        // Pre-cancelled token fails immediately without touching the network.
        let pre = Arc::new(Cancel::default());
        pre.cancel();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = send_sync_cancel(client.get("http://127.0.0.1:1/never"), pre).unwrap_err();
        assert_eq!(err.status(), None);

        // Cancel while the server holds response headers aborts send_sync_cancel promptly.
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let rt_handle = runtime_handle();
        let hold_server = rt_handle.spawn(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let (mut sock, _) = listener.accept().await.unwrap();
            read_http_head(&mut sock).await;
            // Hold the connection open without sending headers until client cancels.
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let addr = addr_rx.recv().unwrap();
        let cancel_send = Arc::new(Cancel::default());
        let trigger = Arc::clone(&cancel_send);
        rt_handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let res = send_sync_cancel(client.get(format!("http://{addr}/hang")), cancel_send);
        assert!(res.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "in-flight send must abort promptly on cancel"
        );
        hold_server.abort();

        // Cancel mid-stream aborts SyncResponse::read() promptly.
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let stream_server = rt_handle.spawn(async move {
            use tokio::io::AsyncWriteExt;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let (mut sock, _) = listener.accept().await.unwrap();
            read_http_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\nabcd")
                .await
                .unwrap();
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let addr = addr_rx.recv().unwrap();
        let cancel_body = Arc::new(Cancel::default());
        let mut resp = send_sync_cancel(
            client.get(format!("http://{addr}/slow")),
            Arc::clone(&cancel_body),
        )
        .unwrap();
        let mut first = [0u8; 4];
        assert_eq!(resp.read(&mut first).unwrap(), 4);
        assert_eq!(&first, b"abcd");

        let trigger = Arc::clone(&cancel_body);
        rt_handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = resp.read(&mut [0u8; 64]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "mid-stream read must abort promptly on cancel"
        );
        stream_server.abort();
    }
}
