//! Signing in on Google's or Spotify's own page, in a WebView2 window. Once
//! Google's reaches YouTube Music signed in, its cookies sign the app in as
//! pasted ones do; Spotify's hands over the web player's session cookie.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

#[cfg(windows)]
use raw_window_handle::HasWindowHandle;
use slint::ComponentHandle;
use url::Url;
#[cfg(windows)]
use wry::{NewWindowResponse, PageLoadEvent, WebView};
#[cfg(windows)]
use wry::{
    Rect,
    dpi::{LogicalPosition, PhysicalSize},
};
#[cfg(windows)]
use wry::{WebContext, WebViewBuilder};

#[cfg(windows)]
use wry::WebViewBuilderExtWindows;

use crate::SignInWindow;

const START_URL: &str = "https://accounts.google.com/ServiceLogin?service=youtube&passive=true\
    &continue=https%3A%2F%2Fmusic.youtube.com%2F";
const MUSIC_URL: &str = "https://music.youtube.com/";
/// A signed-in session has one of these.
const SESSION_COOKIES: &[&str] = &["SAPISID", "__Secure-3PAPISID"];
/// Google sets __Secure-1PSIDRTS and __Secure-3PSIDRTS, which last minutes,
/// only on a session bound to the browser.
const BOUND_SESSION_COOKIE: &str = "PSIDRTS";
/// Turns off Device Bound Session Credentials, which bind the session to a key
/// only WebView2 holds, so Google would sign out the app's copy. The runtime
/// ignores names it lacks, so each variant is listed. These replace wry's
/// arguments, so its flags are repeated, except autoplay, as sign-in plays nothing.
#[allow(dead_code)] // part of the platform API; see docs/linux-port/PLAN.md
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,\
    DeviceBoundSessions,DeviceBoundSessionsForRestrictedSites,EnableBoundSessionCredentials";

/// With the user's proxy, which WebView2 would otherwise go around for
/// Windows' own. WebKitGTK follows the session's proxy itself, so there is
/// nothing to pass it.
#[cfg(windows)]
fn browser_args() -> String {
    match crate::http::proxy_server_arg() {
        Some(proxy) => format!("{BROWSER_ARGS} {proxy}"),
        None => BROWSER_ARGS.to_owned(),
    }
}

const MUSIC_HOST: &str = "music.youtube.com";
/// Sign-in and cookie consent hosts, allowed on any path.
const SIGN_IN_HOSTS: &[&str] = &[
    "accounts.youtube.com",
    "consent.google.com",
    "consent.youtube.com",
    "gds.google.com",
];
/// Sign-in hands over to YouTube Music through www.youtube.com/signin.
const HANDOFF_HOST: &str = "www.youtube.com";
const HANDOFF_PATH: &str = "/signin";
/// Google also sets cookies on regional accounts hosts, such as
/// accounts.google.co.uk.
const ACCOUNTS_SUBDOMAIN: &str = "accounts.";
/// From https://www.google.com/supported_domains, one `.google.<tld>` per line.
const GOOGLE_DOMAINS: &str = include_str!("google_domains.txt");

fn is_google_accounts_host(host: &str) -> bool {
    host.strip_prefix(ACCOUNTS_SUBDOMAIN).is_some_and(|domain| {
        GOOGLE_DOMAINS
            .lines()
            .any(|d| d.trim().strip_prefix('.') == Some(domain))
    })
}

/// Pages the sign-in window may show. WebView2 reports only top-level
/// navigations, so the frames inside Google's pages are unaffected.
fn is_allowed(url: &Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    match url.host_str() {
        Some(MUSIC_HOST) => true,
        Some(HANDOFF_HOST) => url.path() == HANDOFF_PATH,
        Some(host) => is_google_sign_in_host(host),
        None => false,
    }
}

fn is_google_sign_in_host(host: &str) -> bool {
    SIGN_IN_HOSTS.contains(&host) || is_google_accounts_host(host)
}

/// Spotify's sign-in, and its login partners'. Exact hosts, so lookalikes
/// such as accounts.spotify.com.example.com are refused.
const SPOTIFY_HOSTS: &[&str] = &[
    "accounts.spotify.com",
    "challenge.spotify.com",
    SPOTIFY_PLAYER_HOST,
    "www.spotify.com",
    "appleid.apple.com",
    "www.facebook.com",
    "m.facebook.com",
];
const SPOTIFY_PLAYER_HOST: &str = "open.spotify.com";
const SPOTIFY_PLAYER_URL: &str = "https://open.spotify.com/";
const SPOTIFY_START_URL: &str =
    "https://accounts.spotify.com/login?continue=https%3A%2F%2Fopen.spotify.com%2F";
/// The web player's session, the only sign-in Spotify gives Canvas to.
const SPOTIFY_SESSION_COOKIE: &str = "sp_dc";

/// Continuing with Google passes through its own sign-in's hosts.
fn is_spotify_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| SPOTIFY_HOSTS.contains(&host) || is_google_sign_in_host(host))
}

/// Where a signed-in page is, and the cookies it holds there: what the
/// session check reads, gathered from the page on whichever desktop it runs.
pub(crate) struct PageState {
    /// The address the page is on now.
    pub(crate) url: String,
    /// The session URL's cookies, by name and value.
    pub(crate) cookies: Vec<(String, String)>,
}

impl PageState {
    pub(crate) fn cookie(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn has_cookie(&self, name: &str) -> bool {
        self.cookies.iter().any(|(key, _)| key == name)
    }
}

/// A site whose own page signs in, and what its cookies hand the app.
pub struct Site {
    /// Named in the window's title.
    name: &'static str,
    start: &'static str,
    /// The page whose cookies carry the session.
    session_url: &'static str,
    allows: fn(&Url) -> bool,
    session: fn(&PageState) -> Option<String>,
}

pub static GOOGLE: Site = Site {
    name: "YouTube Music",
    start: START_URL,
    session_url: MUSIC_URL,
    allows: is_allowed,
    session: google_session,
};

pub static SPOTIFY: Site = Site {
    name: "Spotify",
    start: SPOTIFY_START_URL,
    session_url: SPOTIFY_PLAYER_URL,
    allows: is_spotify_allowed,
    session: spotify_session,
};

impl Site {
    pub fn is_google(&self) -> bool {
        std::ptr::eq(self, &GOOGLE)
    }
}

fn on_navigation(url: &str, allows: fn(&Url) -> bool) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let allowed = allows(&parsed);
    if !allowed {
        // Automatic redirects stay inside the gate without handing URLs to the shell.
        log::info!(
            "sign-in window: blocked {}{}",
            parsed.origin().ascii_serialization(),
            parsed.path()
        );
    }
    allowed
}

/// Only HTTPS links outside kept sign-in hosts open externally.
fn should_open_in_browser(url: &Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    !host.starts_with(ACCOUNTS_SUBDOMAIN)
        && !is_google_sign_in_host(host)
        && !SPOTIFY_HOSTS.contains(&host)
        && host != MUSIC_HOST
        && host != HANDOFF_HOST
        && host != "youtube.com"
        && !host.ends_with(".youtube.com")
}

/// Opens a new-window request's HTTPS link externally, whether a click or the page's own
/// `window.open` asked for it.
fn open_in_browser(url: &str) {
    let Ok(url) = Url::parse(url) else { return };
    if should_open_in_browser(&url) {
        crate::http::open_in_browser(&url);
    }
}

#[cfg(windows)]
fn build_web_view<'a>(
    context: &'a mut WebContext,
    url: &str,
    incognito: bool,
) -> WebViewBuilder<'a> {
    let builder = WebViewBuilder::new_with_web_context(context)
        .with_url(url)
        .with_incognito(incognito)
        .with_download_started_handler(|_, _| false);
    #[cfg(windows)]
    let builder = builder.with_additional_browser_args(browser_args());
    builder
}

/// In private mode a page's cookies stay in memory; the folder only keeps
/// WebView2's own files out of the exe's directory.
#[cfg(windows)]
pub fn web_context() -> WebContext {
    WebContext::new(Some(crate::settings::data_dir().join("webview")))
}

/// Sign-in WebView2: private, without downloads, and with consistent Chromium flags.
#[cfg(windows)]
pub fn web_view<'a>(context: &'a mut WebContext, url: &str) -> WebViewBuilder<'a> {
    build_web_view(context, url, true)
}

#[allow(dead_code)] // part of the platform API; see docs/linux-port/PLAN.md
const LYRICS_PASS_STORAGE: &[&str] = &[
    "Local Storage",
    "Session Storage",
    "IndexedDB",
    "Service Worker",
];
/// Bumped on every Turnstile launch so a prior drop's background sweep stops early.
static LYRICS_PASS_GEN: AtomicU64 = AtomicU64::new(0);

/// Dedicated profile folder for Cloudflare Turnstile so HTTP assets stay cached on disk.
fn lyrics_pass_dir() -> PathBuf {
    crate::settings::data_dir().join("webview-lyrics-pass")
}

/// Removes Turnstile cookies and DOM storage while keeping `Cache` and `Code Cache`;
/// returns `true` when no target files or folders remain.
///
/// WebKitGTK keeps cookies and DOM storage together in the profile's site
/// data, apart from its network cache, so this wins that folder.
#[cfg(not(windows))]
pub fn clear_lyrics_pass_site_data(dir: &Path) -> bool {
    let mut clean = true;
    for path in [
        dir.join("site-data"),
        dir.join("cookies.sqlite"),
        dir.join("localstorage"),
        dir.join("databases"),
    ] {
        if !path.exists() {
            continue;
        }
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if removed.is_err() {
            clean = false;
        }
    }
    clean
}

#[cfg(windows)]
pub fn clear_lyrics_pass_site_data(dir: &Path) -> bool {
    let default = dir.join("EBWebView").join("Default");
    let mut clean = true;
    for cookie_dir in [default.join("Network"), default.clone()] {
        let Ok(entries) = std::fs::read_dir(&cookie_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with("Cookies")
                && entry.file_type().is_ok_and(|t| t.is_file())
                && let Err(e) = std::fs::remove_file(entry.path())
                && e.kind() != std::io::ErrorKind::NotFound
            {
                clean = false;
            }
        }
    }
    for folder in LYRICS_PASS_STORAGE {
        if let Err(e) = std::fs::remove_dir_all(default.join(folder))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            clean = false;
        }
    }
    clean
}

/// Retries `clear_lyrics_pass_site_data` after brief settle delays while `still_current` holds.
fn clear_lyrics_pass_with_retries(
    dir: &Path,
    delays: &[Duration],
    mut still_current: impl FnMut() -> bool,
) {
    for &delay in delays {
        std::thread::sleep(delay);
        if !still_current() || clear_lyrics_pass_site_data(dir) {
            return;
        }
    }
}

const LYRICS_PASS_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(500),
    Duration::from_millis(1000),
];
const LYRICS_PASS_CLEAN_STACK: usize = 256 * 1024;

/// Sweeps Turnstile cookies and storage off the UI thread once WebView2 releases file locks.
pub fn clear_lyrics_pass_site_data_async() {
    let dir = lyrics_pass_dir();
    let generation = LYRICS_PASS_GEN.load(Ordering::Acquire);
    let rt = crate::http::runtime()
        .cloned()
        .or_else(|| tokio::runtime::Handle::try_current().ok());
    if let Some(rt) = rt {
        rt.spawn(async move {
            for delay in LYRICS_PASS_RETRY_DELAYS {
                tokio::time::sleep(delay).await;
                if LYRICS_PASS_GEN.load(Ordering::Acquire) != generation {
                    return;
                }
                let dir_clone = dir.clone();
                let done =
                    tokio::task::spawn_blocking(move || clear_lyrics_pass_site_data(&dir_clone))
                        .await
                        .unwrap_or(true);
                if done {
                    return;
                }
            }
        });
        return;
    }
    let _ = std::thread::Builder::new()
        .name("lyrics-pass-clean".into())
        .stack_size(LYRICS_PASS_CLEAN_STACK)
        .spawn(move || {
            clear_lyrics_pass_with_retries(&dir, &LYRICS_PASS_RETRY_DELAYS, || {
                LYRICS_PASS_GEN.load(Ordering::Acquire) == generation
            });
        });
}

/// Dedicated non-incognito context for Turnstile, cleared of cookies/storage before launch.
#[cfg(windows)]
pub fn lyrics_pass_context() -> WebContext {
    LYRICS_PASS_GEN.fetch_add(1, Ordering::AcqRel);
    let dir = lyrics_pass_dir();
    clear_lyrics_pass_site_data(&dir);
    WebContext::new(Some(dir))
}

/// Turnstile WebView2 sharing the persistent HTTP disk cache with downloads disabled.
#[cfg(windows)]
pub fn lyrics_pass_view<'a>(context: &'a mut WebContext, url: &str) -> WebViewBuilder<'a> {
    build_web_view(context, url, false)
}

pub struct SignIn {
    site: &'static Site,
    window: SignInWindow,
    /// Windows fills the app's own window with the page.
    #[cfg(windows)]
    webview: Option<WebView>,
    #[cfg(windows)]
    context: WebContext,
    /// Elsewhere the page opens a window of its own, which wry builds over
    /// the desktop's own toolkit, and the app is told of a loaded page from
    /// its own thread.
    #[cfg(not(windows))]
    page: Option<linux::Page>,
    #[cfg(not(windows))]
    loaded: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(not(windows))]
    on_page: std::rc::Rc<std::cell::RefCell<Option<Box<dyn Fn()>>>>,
}

impl SignIn {
    /// Shows the window; `attach` then places the page in it.
    pub fn open(site: &'static Site) -> Result<Self, String> {
        let window = SignInWindow::new().map_err(|e| e.to_string())?;
        window.set_site(site.name.into());
        // Windows fills this window with the page, so it is shown first.
        // Elsewhere the page has a window of its own, and this one only
        // carries the app's close and size handling.
        #[cfg(windows)]
        window.show().map_err(|e| e.to_string())?;
        Ok(Self::blank(site, window))
    }

    #[cfg(windows)]
    fn blank(site: &'static Site, window: SignInWindow) -> Self {
        Self {
            site,
            window,
            webview: None,
            context: web_context(),
        }
    }

    #[cfg(not(windows))]
    fn blank(site: &'static Site, window: SignInWindow) -> Self {
        Self {
            site,
            window,
            page: None,
            loaded: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            on_page: std::rc::Rc::new(std::cell::RefCell::new(None)),
        }
    }

    pub fn window(&self) -> &SignInWindow {
        &self.window
    }

    pub fn site(&self) -> &'static Site {
        self.site
    }

    /// Brings the sign-in page in front of the user again.
    pub fn present(&self) {
        #[cfg(windows)]
        let _ = self.window.show();
        #[cfg(not(windows))]
        if let Some(page) = &self.page {
            page.present();
        } else {
            let _ = self.window.show();
        }
    }
}

/// Windows: the page is a child of the app's own window, as WebView2 asks.
#[cfg(windows)]
impl SignIn {
    /// Returns `false` until Windows has created the window. `on_page` runs
    /// inside WebView2's page-load event, so it should only schedule work.
    pub fn attach(&mut self, on_page: impl Fn() + 'static) -> Result<bool, String> {
        let handle = self.window.window().window_handle();
        if handle.window_handle().is_err() {
            return Ok(false);
        }
        let allows = self.site.allows;
        let webview = web_view(&mut self.context, self.site.start)
            .with_bounds(bounds(&self.window))
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, PageLoadEvent::Finished) {
                    on_page();
                }
            })
            .with_navigation_handler(move |url| on_navigation(&url, allows))
            .with_new_window_req_handler(|url, _| {
                open_in_browser(&url);
                NewWindowResponse::Deny
            })
            .build_as_child(&handle)
            .map_err(|e| format!("could not open {}'s sign-in page: {e}", self.site.name))?;
        self.webview = Some(webview);
        Ok(true)
    }

    pub fn fit(&self) {
        if let Some(webview) = &self.webview {
            let _ = webview.set_bounds(bounds(&self.window));
        }
    }

    /// The session the site hands over, once its page is signed in.
    pub fn session(&self) -> Option<String> {
        let webview = self.webview.as_ref()?;
        let cookies = webview
            .cookies_for_url(self.site.session_url)
            .ok()?
            .into_iter()
            .map(|c| (c.name().to_owned(), c.value().to_owned()))
            .collect();
        let page = PageState {
            url: webview.url().ok()?,
            cookies,
        };
        (self.site.session)(&page)
    }
}

/// Elsewhere: the page is a window of its own, on a thread with its own
/// toolkit loop, because a Linux webview may not cross threads.
#[cfg(not(windows))]
impl SignIn {
    /// Opens the page's window. `on_page` runs inside the webview's load
    /// handler, so it is handed to the UI thread to schedule work there.
    pub fn attach(&mut self, on_page: impl Fn() + 'static) -> Result<bool, String> {
        // Already open: the app's polling timer asks again, without stealing
        // the window's focus each time.
        if self.page.is_some() {
            return Ok(true);
        }
        let allows = self.site.allows;
        let loaded = self.loaded.clone();
        let page = linux::Page::open(
            self.site.start,
            self.site.name,
            Box::new(move |url| on_navigation(url, allows)),
            Box::new(move || loaded.store(true, std::sync::atomic::Ordering::Relaxed)),
        )?;
        *self.on_page.borrow_mut() = Some(Box::new(on_page));
        self.page = Some(page);
        Ok(true)
    }

    /// The page's window is the desktop's to size.
    pub fn fit(&self) {}

    /// The session the site hands over, once its page is signed in.
    pub fn session(&self) -> Option<String> {
        let page = self.page.as_ref()?;
        if page.closed() {
            // Closed from the desktop: the app's own close path runs, as it
            // would for a window the app owned.
            self.window
                .window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
            return None;
        }
        if self.loaded.swap(false, std::sync::atomic::Ordering::Relaxed)
            && let Some(on_page) = self.on_page.borrow().as_ref()
        {
            on_page();
        }
        let state = page.state(self.site.session_url)?;
        (self.site.session)(&state)
    }
}

/// The session's `Cookie` header, once the page is on YouTube Music signed in.
fn google_session(page: &PageState) -> Option<String> {
    if !page.url.starts_with(MUSIC_URL) {
        return None;
    }
    if !SESSION_COOKIES.iter().any(|name| page.has_cookie(name)) {
        return None;
    }
    if page
        .cookies
        .iter()
        .any(|(name, _)| name.ends_with(BOUND_SESSION_COOKIE))
    {
        // BROWSER_ARGS did not take (renamed feature, policy or env
        // override). Kept rather than refused, as it works for a while.
        log::warn!("Google bound the sign-in to the sign-in window, so it will lapse");
    }
    Some(format_google_cookies(
        page.cookies
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    ))
}

/// Joins and prunes captured YouTube Music cookies to the essential session set.
fn format_google_cookies<'a>(cookies: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let raw = cookies
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    crate::api::prune_cookies(&raw)
}

/// The `sp_dc` cookie's value, once the page is on the web player.
fn spotify_session(page: &PageState) -> Option<String> {
    let url = Url::parse(&page.url).ok()?;
    if url.host_str() != Some(SPOTIFY_PLAYER_HOST) {
        return None;
    }
    page.cookie(SPOTIFY_SESSION_COOKIE)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(windows)]
fn bounds(window: &SignInWindow) -> Rect {
    let size = window.window().size();
    Rect {
        position: LogicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(size.width, size.height).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(url: &str) -> bool {
        is_allowed(&Url::parse(url).unwrap())
    }

    #[test]
    fn allows_the_sign_in_chain() {
        assert!(allowed("https://accounts.google.com/v3/signin/identifier"));
        assert!(allowed("https://accounts.google.co.uk/accounts/SetSID"));
        assert!(allowed("https://accounts.google.de/accounts/SetSID"));
        assert!(allowed("https://accounts.youtube.com/accounts/SetSID"));
        assert!(allowed("https://consent.youtube.com/m?continue=x"));
        assert!(allowed(
            "https://www.youtube.com/signin?action_handle_signin=true"
        ));
        assert!(allowed("https://music.youtube.com/"));
    }

    #[test]
    fn blocks_lookalike_hosts() {
        assert!(!allowed("https://accounts.google.evil.com/accounts/SetSID"));
        assert!(!allowed("https://accounts.google.co.uk.evil.com/"));
        assert!(!allowed("https://accounts.google/"));
        assert!(!allowed("https://myaccounts.google.com/"));
        assert!(!allowed("https://accounts.evil.com/"));
        assert!(!allowed("https://music.youtube.com.evil.com/"));
    }

    #[test]
    fn blocks_everything_else() {
        assert!(!allowed("http://accounts.google.com/"), "plain HTTP");
        assert!(!allowed("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!allowed("https://www.youtube.com/signin/extra"));
        assert!(!allowed("https://www.google.co.uk/"));
        assert!(!allowed("https://support.google.com/accounts"));
        assert!(!allowed("https://example.com/"));
        assert!(!allowed("file:///C:/Windows/System32/calc.exe"));
        assert!(!on_navigation("javascript:alert(1)", is_allowed));
        assert!(!on_navigation("not a url", is_allowed));
    }

    #[test]
    fn spotify_keeps_to_its_sign_in() {
        let allowed = |url: &str| is_spotify_allowed(&Url::parse(url).unwrap());
        assert!(allowed("https://accounts.spotify.com/en/login"));
        assert!(allowed("https://open.spotify.com/"));
        assert!(allowed("https://accounts.google.com/o/oauth2/auth"));
        assert!(allowed("https://appleid.apple.com/auth/authorize"));
        assert!(!allowed("http://accounts.spotify.com/"), "plain HTTP");
        assert!(!allowed("https://accounts.spotify.com.evil.com/"));
        assert!(!allowed("https://spotify.com/"));
        assert!(!allowed("https://music.youtube.com/"));
        assert!(!allowed("https://www.spotify.com.evil.com/"));
    }

    #[test]
    fn browser_handoff_requires_https_and_never_exports_sign_in_hosts() {
        let opens = |url: &str| should_open_in_browser(&Url::parse(url).unwrap());
        assert!(opens("https://support.google.com/accounts"));
        assert!(opens("https://policies.google.com/privacy"));
        assert!(!opens("http://support.google.com/accounts"), "HTTPS only");
        assert!(!opens("https://accounts.google.com/o/oauth2/auth"));
        assert!(!opens("https://consent.google.com/m"));
        assert!(!opens("https://accounts.spotify.com/login"));
        assert!(!opens("https://open.spotify.com/"));
        assert!(!opens("https://appleid.apple.com/auth"));
        assert!(!opens("https://music.youtube.com/"));
        assert!(!opens("https://www.youtube.com/signin"));
        assert!(!opens("file:///C:/Windows/System32/calc.exe"));
    }

    #[test]
    fn prunes_captured_google_cookies_to_essential_names() {
        let header = format_google_cookies([
            ("SAPISID", "s1"),
            ("VISITOR_INFO1_LIVE", "bloat"),
            ("SID", "a1"),
            ("YSC", "drop"),
            ("__Secure-3PAPISID", "s3"),
            ("PREF", "tz=UTC"),
        ]);
        assert_eq!(header, "SAPISID=s1; SID=a1; __Secure-3PAPISID=s3");
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn clears_turnstile_cookies_and_storage_while_preserving_http_caches() {
        let dir = std::env::temp_dir().join(format!("lily-turnstile-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let default = dir.join("EBWebView").join("Default");

        // Safe no-op before the profile exists.
        assert!(clear_lyrics_pass_site_data(&dir));

        let files = [
            "Network/Cookies",
            "Network/Cookies-journal",
            "Local Storage/leveldb/000001.ldb",
            "Session Storage/000001.ldb",
            "IndexedDB/https_lyrics/000001.ldb",
            "Service Worker/ScriptCache/item",
            "Cache/Cache_Data/f_000001",
            "Code Cache/js/turnstile",
            "Code Cache/wasm/module",
        ];
        for rel in files {
            let path = default.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"data").unwrap();
        }

        assert!(clear_lyrics_pass_site_data(&dir));

        assert!(!default.join("Network/Cookies").exists());
        assert!(!default.join("Network/Cookies-journal").exists());
        assert!(!default.join("Local Storage").exists());
        assert!(!default.join("Session Storage").exists());
        assert!(!default.join("IndexedDB").exists());
        assert!(!default.join("Service Worker").exists());
        assert!(default.join("Cache/Cache_Data/f_000001").exists());
        assert!(default.join("Code Cache/js/turnstile").exists());
        assert!(default.join("Code Cache/wasm/module").exists());

        // Superseded background sweep leaves a new Turnstile session untouched.
        let cookies = default.join("Network/Cookies");
        std::fs::write(&cookies, b"fresh").unwrap();
        clear_lyrics_pass_with_retries(&dir, &[Duration::ZERO], || false);
        assert!(cookies.exists());

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .share_mode(0)
                .open(&cookies)
                .unwrap();
            assert!(
                !clear_lyrics_pass_site_data(&dir),
                "locked file reports incomplete"
            );
            drop(lock);
            clear_lyrics_pass_with_retries(&dir, &[Duration::ZERO], || true);
            assert!(!cookies.exists(), "retry sweeps once lock releases");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The sign-in page's own window on a desktop whose webview is WebKitGTK.
///
/// wry hands a Linux page a GTK container to live in, and GTK may only be
/// called from one thread, so the window and the page run on the app's shared
/// GTK thread (`platform::gtk_host`). The app asks it questions over a channel.
#[cfg(not(windows))]
mod linux {
    use std::{
        cell::Cell,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::{Receiver, Sender, channel},
        },
        time::Duration,
    };

    use gtk::prelude::*;
    use wry::{NewWindowResponse, PageLoadEvent, WebViewBuilder, WebViewBuilderExtUnix};

    use super::PageState;
    use crate::platform::gtk_host::{self, Tick};

    /// A command for the page's own thread.
    enum Cmd {
        /// Where the page is and the cookies it holds there.
        State {
            url: String,
            reply: Sender<PageState>,
        },
        /// Bring the window to the front.
        Present,
        /// Close the window, as the app's own close button does.
        Close,
    }

    /// The handle the app holds: the page lives on the GTK thread.
    pub(super) struct Page {
        commands: Sender<Cmd>,
        closed: Arc<AtomicBool>,
    }

    impl Page {
        /// Opens the page in a window of its own, or says why it could not.
        pub(super) fn open(
            start: &'static str,
            title: &'static str,
            allows: Box<dyn Fn(&str) -> bool + Send + 'static>,
            on_page: Box<dyn Fn() + Send + 'static>,
        ) -> Result<Self, String> {
            let (commands, inbox) = channel::<Cmd>();
            let (ready, opened) = channel::<Result<(), String>>();
            let closed = Arc::new(AtomicBool::new(false));
            let page_closed = closed.clone();
            gtk_host::spawn("sign-in", move |ticks| {
                start_page(
                    start, title, allows, on_page, inbox, page_closed, ready, ticks,
                );
            })
            .map_err(|e| format!("could not start {title}'s sign-in page: {e}"))?;
            match opened.recv() {
                Ok(Ok(())) => Ok(Self { commands, closed }),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(format!("{title}'s sign-in page closed at once")),
            }
        }

        /// Where the page is and its cookies, asked of the thread that owns it.
        /// `None` while the page has not answered, so nothing blocks the UI.
        pub(super) fn state(&self, session_url: &str) -> Option<PageState> {
            let (reply, answer) = channel();
            self.commands
                .send(Cmd::State {
                    url: session_url.to_owned(),
                    reply,
                })
                .ok()?;
            answer.recv_timeout(Duration::from_millis(250)).ok()
        }

        pub(super) fn present(&self) {
            let _ = self.commands.send(Cmd::Present);
        }

        /// Whether the user closed the page's window.
        pub(super) fn closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }
    }

    impl Drop for Page {
        fn drop(&mut self) {
            let _ = self.commands.send(Cmd::Close);
        }
    }

    /// The page's whole life, as a step on the shared GTK thread.
    #[allow(clippy::too_many_arguments)]
    fn start_page(
        start: &'static str,
        title: &'static str,
        allows: Box<dyn Fn(&str) -> bool + Send + 'static>,
        on_page: Box<dyn Fn() + Send + 'static>,
        inbox: Receiver<Cmd>,
        closed: Arc<AtomicBool>,
        ready: Sender<Result<(), String>>,
        ticks: &mut Vec<Tick>,
    ) {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title(title);
        window.set_default_size(1000, 720);
        let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.add(&holder);

        let page = match WebViewBuilder::new()
            .with_url(start)
            .with_incognito(true)
            .with_download_started_handler(|_, _| false)
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, PageLoadEvent::Finished) {
                    on_page();
                }
            })
            .with_navigation_handler(move |url| allows(&url))
            .with_new_window_req_handler(|url, _| {
                super::open_in_browser(&url);
                NewWindowResponse::Deny
            })
            .build_gtk(&holder)
        {
            Ok(page) => page,
            Err(e) => {
                let message = format!("could not open {title}'s sign-in page: {e}");
                let _ = ready.send(Err(message.clone()));
                log::debug!("the sign-in page stopped: {message}");
                return;
            }
        };

        window.show_all();
        let _ = ready.send(Ok(()));

        let user_closed = Rc::new(Cell::new(false));
        let flag = user_closed.clone();
        // The window stays until the step below lets go of it, so the page
        // goes with it rather than out from under a closing callback.
        window.connect_delete_event(move |_, _| {
            flag.set(true);
            gtk::glib::Propagation::Proceed
        });

        let mut window = Some(window);
        let mut page = Some(page);
        ticks.push(Box::new(move || {
            if user_closed.get() {
                closed.store(true, Ordering::Relaxed);
                drop(page.take());
                drop(window.take());
                return false;
            }
            let (Some(win), Some(view)) = (window.as_ref(), page.as_ref()) else {
                return false;
            };
            while let Ok(cmd) = inbox.try_recv() {
                match cmd {
                    // The page answers questions on this thread. Its own
                    // cookie lookup runs GTK's loop, so commands are handled
                    // out here between turns.
                    Cmd::State { url, reply } => {
                        let cookies = view
                            .cookies_for_url(&url)
                            .map(|cookies| {
                                cookies
                                    .into_iter()
                                    .map(|c| (c.name().to_owned(), c.value().to_owned()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let _ = reply.send(PageState {
                            url: view.url().unwrap_or_default(),
                            cookies,
                        });
                    }
                    Cmd::Present => win.present(),
                    Cmd::Close => {
                        let _ = win.close();
                    }
                }
            }
            if user_closed.get() {
                closed.store(true, Ordering::Relaxed);
                drop(page.take());
                drop(window.take());
                return false;
            }
            if gtk::events_pending() {
                gtk::main_iteration_do(false);
            } else {
                // Nothing to draw: sleep a moment rather than spin.
                std::thread::sleep(Duration::from_millis(8));
            }
            true
        }));
    }
}
